//! Codex live thread collaboration-mode, model, and reasoning-effort update methods.

use nmd_agent_core::error::ChatError;
use nmd_protocol::chat::ChatConfigOption;
use serde_json::{Map, Value, json};

use super::CodexClient;
use super::notifications::is_codex_method_unavailable;
use crate::codex::normalize::{
    CODEX_DEFAULT_MODE_ID, CODEX_FULL_ACCESS_UI_MODE, build_codex_config_options,
    build_codex_sandbox_policy, get_codex_mode_preset,
};

impl CodexClient {
    fn build_collaboration_mode(mode_id: &str, model: &str, effort: Option<&str>) -> Value {
        let preset = get_codex_mode_preset(mode_id)
            .or_else(|| get_codex_mode_preset(CODEX_DEFAULT_MODE_ID))
            .expect("default Codex mode preset exists");

        json!({
            "mode": preset.collaboration_mode,
            "settings": {
                "model": model,
                "reasoning_effort": effort,
                "developer_instructions": Value::Null,
            }
        })
    }

    async fn send_thread_settings_update(
        &self,
        params: Map<String, Value>,
    ) -> Result<(), ChatError> {
        match self
            .server
            .request("thread/settings/update", Value::Object(params))
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if is_codex_method_unavailable(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn send_turn_settings_update(
        &self,
        thread_id: &str,
        turn_id: String,
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        let mut params = Map::new();
        params.insert("threadId".to_string(), Value::String(thread_id.to_string()));
        params.insert("turnId".to_string(), Value::String(turn_id));

        if let Some(model) = model {
            params.insert("model".to_string(), Value::String(model.to_string()));
        }
        if let Some(effort) = effort {
            params.insert("effort".to_string(), Value::String(effort.to_string()));
        }

        let _ = self
            .server
            .request("turn/settings/update", Value::Object(params))
            .await;
    }

    pub(super) async fn sync_mode_to_thread(
        &self,
        thread_id: &str,
        mode_id: &str,
    ) -> Result<(), ChatError> {
        let preset = get_codex_mode_preset(mode_id).ok_or_else(|| {
            ChatError::invalid_request(format!("Unsupported Codex mode '{mode_id}'"))
        })?;

        let (roots, current_model, current_effort) = {
            let guard = self.state.lock();

            let roots = if !guard.active_workspace_roots.is_empty() {
                guard.active_workspace_roots.clone()
            } else if !guard.active_cwd.is_empty() {
                vec![guard.active_cwd.clone()]
            } else {
                Vec::new()
            };

            (
                roots,
                guard.config.current_model.clone(),
                guard.config.current_effort.clone(),
            )
        };

        let mut params = Map::new();
        params.insert("threadId".to_string(), Value::String(thread_id.to_string()));
        params.insert(
            "approvalPolicy".to_string(),
            Value::String(preset.approval_policy.to_string()),
        );

        params.insert(
            "approvalsReviewer".to_string(),
            Value::String(preset.approvals_reviewer.to_string()),
        );
        params.insert(
            "sandboxPolicy".to_string(),
            build_codex_sandbox_policy(preset.sandbox_mode, &roots),
        );

        if let Some(model) = current_model {
            params.insert(
                "collaborationMode".to_string(),
                Self::build_collaboration_mode(preset.id, &model, current_effort.as_deref()),
            );
        }

        self.send_thread_settings_update(params).await
    }

    pub(super) async fn apply_mode_change(
        &self,
        thread_id: &str,
        mode_id: &str,
    ) -> Result<Vec<ChatConfigOption>, ChatError> {
        let preset = get_codex_mode_preset(mode_id).ok_or_else(|| {
            ChatError::invalid_request(format!("Unsupported Codex mode '{mode_id}'"))
        })?;
        let allow_bypass = self.state.lock().config.allow_bypass_permissions;

        if preset.id == CODEX_FULL_ACCESS_UI_MODE && !allow_bypass {
            return Err(ChatError::invalid_request(
                "Bypass permissions is disabled for this Codex provider",
            ));
        }

        self.sync_mode_to_thread(thread_id, preset.id).await?;
        let mut guard = self.state.lock();
        guard.config.mode_id = preset.id.to_string();

        Ok(build_codex_config_options(&guard.config))
    }

    pub(super) async fn apply_model_change(
        &self,
        thread_id: &str,
        value: &str,
    ) -> Result<Vec<ChatConfigOption>, ChatError> {
        let next_model = value.trim();

        if next_model.is_empty() {
            return Err(ChatError::invalid_request("Model id cannot be empty"));
        }

        let (next_effort, mode_id, active_turn_id) = {
            let guard = self.state.lock();

            let effort = match guard
                .config
                .models
                .iter()
                .find(|entry| entry.slug == next_model)
            {
                Some(info) if info.supported_efforts.is_empty() => None,
                Some(info)
                    if guard
                        .config
                        .current_effort
                        .as_ref()
                        .is_some_and(|cur| info.supported_efforts.contains(cur)) =>
                {
                    guard.config.current_effort.clone()
                }
                Some(info) => info
                    .default_effort
                    .clone()
                    .or_else(|| info.supported_efforts.first().cloned()),
                None => guard.config.current_effort.clone(),
            };

            let turn_id = guard
                .active_turn
                .as_ref()
                .and_then(|turn| turn.turn_id.clone());

            (effort, guard.config.mode_id.clone(), turn_id)
        };

        let mut params = Map::new();
        params.insert("threadId".to_string(), Value::String(thread_id.to_string()));
        params.insert("model".to_string(), Value::String(next_model.to_string()));

        if let Some(ref effort) = next_effort {
            params.insert("effort".to_string(), Value::String(effort.clone()));
        }

        params.insert(
            "collaborationMode".to_string(),
            Self::build_collaboration_mode(&mode_id, next_model, next_effort.as_deref()),
        );

        self.send_thread_settings_update(params).await?;

        if let Some(turn_id) = active_turn_id {
            self.send_turn_settings_update(
                thread_id,
                turn_id,
                Some(next_model),
                next_effort.as_deref(),
            )
            .await;
        }

        let mut guard = self.state.lock();
        guard.config.current_model = Some(next_model.to_string());
        guard.config.current_effort = next_effort;

        Ok(build_codex_config_options(&guard.config))
    }

    pub(super) async fn apply_effort_change(
        &self,
        thread_id: &str,
        value: &str,
    ) -> Result<Vec<ChatConfigOption>, ChatError> {
        let next_effort = value.trim();

        if next_effort.is_empty() {
            return Err(ChatError::invalid_request(
                "Reasoning effort cannot be empty",
            ));
        }

        let (current_model, mode_id, active_turn_id) = {
            let guard = self.state.lock();

            (
                guard.config.current_model.clone(),
                guard.config.mode_id.clone(),
                guard
                    .active_turn
                    .as_ref()
                    .and_then(|turn| turn.turn_id.clone()),
            )
        };

        let mut params = Map::new();
        params.insert("threadId".to_string(), Value::String(thread_id.to_string()));
        params.insert("effort".to_string(), Value::String(next_effort.to_string()));

        if let Some(model) = current_model {
            params.insert(
                "collaborationMode".to_string(),
                Self::build_collaboration_mode(&mode_id, &model, Some(next_effort)),
            );
        }

        self.send_thread_settings_update(params).await?;

        if let Some(turn_id) = active_turn_id {
            self.send_turn_settings_update(thread_id, turn_id, None, Some(next_effort))
                .await;
        }

        let mut guard = self.state.lock();
        guard.config.current_effort = Some(next_effort.to_string());

        Ok(build_codex_config_options(&guard.config))
    }
}
