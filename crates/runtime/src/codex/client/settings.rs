//! Codex live thread collaboration-mode, model, and reasoning-effort update methods.

use nmd_protocol::chat::ChatConfigOption;
use serde_json::{Map, Value, json};

use super::CodexClient;
use super::notifications::is_codex_method_unavailable;
use crate::codex::normalize::{
    CODEX_DEFAULT_MODE_ID, CODEX_FULL_ACCESS_UI_MODE, build_codex_config_options,
    build_codex_sandbox_policy, get_codex_mode_preset,
};
use crate::error::RuntimeError;

impl CodexClient {
    pub(super) async fn sync_mode_to_thread(
        &self,
        thread_id: &str,
        mode_id: &str,
    ) -> Result<(), RuntimeError> {
        let preset = get_codex_mode_preset(mode_id).ok_or_else(|| {
            RuntimeError::invalid_request(format!("Unsupported Codex mode '{mode_id}'"))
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
                json!({
                    "mode": preset.collaboration_mode,
                    "settings": {
                        "model": model,
                        "reasoning_effort": current_effort,
                        "developer_instructions": Value::Null,
                    }
                }),
            );
        }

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

    pub(super) async fn apply_mode_change(
        &self,
        thread_id: &str,
        mode_id: &str,
    ) -> Result<Vec<ChatConfigOption>, RuntimeError> {
        let preset = get_codex_mode_preset(mode_id).ok_or_else(|| {
            RuntimeError::invalid_request(format!("Unsupported Codex mode '{mode_id}'"))
        })?;

        let allow_bypass = self.state.lock().config.allow_bypass_permissions;

        if preset.id == CODEX_FULL_ACCESS_UI_MODE && !allow_bypass {
            return Err(RuntimeError::invalid_request(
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
    ) -> Result<Vec<ChatConfigOption>, RuntimeError> {
        let next_model = value.trim();

        if next_model.is_empty() {
            return Err(RuntimeError::invalid_request("Model id cannot be empty"));
        }

        let (next_effort, mode_id, active_turn_id) = {
            let guard = self.state.lock();

            let model_info = guard
                .config
                .models
                .iter()
                .find(|entry| entry.slug == next_model);

            let effort = if let Some(info) = model_info {
                if info.supported_efforts.is_empty() {
                    None
                } else if guard
                    .config
                    .current_effort
                    .as_ref()
                    .is_some_and(|cur| info.supported_efforts.contains(cur))
                {
                    guard.config.current_effort.clone()
                } else {
                    info.default_effort
                        .clone()
                        .or_else(|| info.supported_efforts.first().cloned())
                }
            } else {
                guard.config.current_effort.clone()
            };

            let turn_id = guard
                .active_turn
                .as_ref()
                .and_then(|turn| turn.turn_id.clone());

            (effort, guard.config.mode_id.clone(), turn_id)
        };

        let preset = get_codex_mode_preset(&mode_id)
            .or_else(|| get_codex_mode_preset(CODEX_DEFAULT_MODE_ID))
            .expect("default Codex mode preset exists");

        let mut params = Map::new();

        params.insert("threadId".to_string(), Value::String(thread_id.to_string()));
        params.insert("model".to_string(), Value::String(next_model.to_string()));

        if let Some(ref effort) = next_effort {
            params.insert("effort".to_string(), Value::String(effort.clone()));
        }

        params.insert(
            "collaborationMode".to_string(),
            json!({
                "mode": preset.collaboration_mode,
                "settings": {
                    "model": next_model,
                    "reasoning_effort": next_effort,
                    "developer_instructions": Value::Null,
                }
            }),
        );

        match self
            .server
            .request("thread/settings/update", Value::Object(params))
            .await
        {
            Ok(_) => {}
            Err(error) if is_codex_method_unavailable(&error) => {}
            Err(error) => return Err(error),
        }

        if let Some(turn_id) = active_turn_id {
            let mut turn_params = Map::new();

            turn_params.insert("threadId".to_string(), Value::String(thread_id.to_string()));
            turn_params.insert("turnId".to_string(), Value::String(turn_id));
            turn_params.insert("model".to_string(), Value::String(next_model.to_string()));

            if let Some(ref effort) = next_effort {
                turn_params.insert("effort".to_string(), Value::String(effort.clone()));
            }

            let _ = self
                .server
                .request("turn/settings/update", Value::Object(turn_params))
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
    ) -> Result<Vec<ChatConfigOption>, RuntimeError> {
        let next_effort = value.trim();

        if next_effort.is_empty() {
            return Err(RuntimeError::invalid_request(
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
            let preset = get_codex_mode_preset(&mode_id)
                .or_else(|| get_codex_mode_preset(CODEX_DEFAULT_MODE_ID))
                .expect("default Codex mode preset exists");

            params.insert(
                "collaborationMode".to_string(),
                json!({
                    "mode": preset.collaboration_mode,
                    "settings": {
                        "model": model,
                        "reasoning_effort": next_effort,
                        "developer_instructions": Value::Null,
                    }
                }),
            );
        }

        match self
            .server
            .request("thread/settings/update", Value::Object(params))
            .await
        {
            Ok(_) => {}
            Err(error) if is_codex_method_unavailable(&error) => {}
            Err(error) => return Err(error),
        }

        if let Some(turn_id) = active_turn_id {
            let _ = self
                .server
                .request(
                    "turn/settings/update",
                    json!({
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "effort": next_effort,
                    }),
                )
                .await;
        }

        let mut guard = self.state.lock();

        guard.config.current_effort = Some(next_effort.to_string());

        Ok(build_codex_config_options(&guard.config))
    }
}
