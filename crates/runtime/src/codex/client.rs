use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nmd_protocol::chat::{
    ChatConfigOption, ContextUsage, SlashCommand, SteeringMode, SubagentStatus,
    SubagentStopOutcome, ToolCallKind, ToolCallStatus,
};
use nmd_protocol::id::{ExternalChatId, SubagentId, ToolCallId};
use nmd_protocol::mcp::McpServerConfig;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::active_chat::now_ms;
use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, LoadedSubagentHistory, PermissionDecision, PromptOutcome, PromptStopReason,
    PromptSubmission, QuestionDecision, RewindChatOutcome, RewindChatRequest, SubagentDelta,
    ToolCallUpdateData, TranscriptEvent, TurnCheckpointKind, UrlDecision, build_workspace_roots,
    extract_inline_images_from_value, normalize_chat_title,
};
use crate::codex::normalize::{
    CODEX_DEFAULT_MODE_ID, CODEX_FULL_ACCESS_UI_MODE, CodexConfigSnapshot,
    CodexNormalizedServerRequest, build_codex_approval_response, build_codex_config_options,
    build_codex_mcp_question_response, build_codex_mcp_url_response, build_codex_sandbox_policy,
    build_codex_user_input_response, extract_codex_context_usage, extract_codex_parent_thread_id,
    extract_codex_subagent_total_tokens, extract_codex_turn_usage_metrics,
    extract_reasoning_item_text, get_codex_mode_preset, infer_codex_mode_id, is_codex_auth_error,
    is_codex_subagent_item_type, map_mcp_servers_to_codex_config, map_prompt_to_codex_inputs,
    normalize_codex_collab_subagent_deltas, normalize_codex_item_completed_event,
    normalize_codex_item_started_event, normalize_codex_plan_steps, normalize_codex_server_request,
    normalize_codex_skills, normalize_codex_thread_read_history,
};
use crate::codex::pool::{CodexServerMessage, CodexSharedServer};
use crate::codex::title::CodexTitleGenerator;
use crate::error::RuntimeError;
use crate::json_rpc::{JsonRpcId, JsonRpcResponder};
use crate::stdio_transport::{WriteCancelOutcome, WriteCancelToken};

const MAX_COMMAND_OUTPUT_TAIL_BYTES: usize = 65_536;

struct ActiveCodexTurn {
    thread_id: String,
    turn_id: Option<String>,
    cancel_token: Option<WriteCancelToken>,
    cancel_requested: bool,
    interrupt_sent: bool,
    done_tx: Option<oneshot::Sender<Result<PromptOutcome, RuntimeError>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexCompactionSource {
    ItemCompleted,
    ThreadCompacted,
}

struct CodexClientState {
    initialized: bool,
    closed: bool,
    active_thread_id: Option<String>,
    active_cwd: String,
    active_workspace_roots: Vec<String>,
    config: CodexConfigSnapshot,
    active_turn: Option<ActiveCodexTurn>,
    last_turn_usage: Option<ContextUsage>,
    last_compaction: Option<(Option<String>, CodexCompactionSource)>,
    streamed_agent_items: HashSet<String>,
    streamed_reasoning_items: HashSet<String>,
    command_output_tails: HashMap<String, String>,
    skills_by_name: HashMap<String, SlashCommand>,
    pending_server_requests: HashMap<JsonRpcId, oneshot::Sender<()>>,
    child_parent_threads: HashMap<String, String>,
    child_active_turn_ids: HashMap<String, String>,
    child_streamed_agent_items: HashMap<String, HashSet<String>>,
    child_streamed_reasoning_items: HashMap<String, HashSet<String>>,
    child_command_output_tails: HashMap<String, String>,
}

/// Per-chat `AgentClient` multiplexed onto a shared `CodexSharedServer`.
/// Closing this client unsubscribes its thread without stopping the shared app-server.
pub struct CodexClient {
    server: Arc<CodexSharedServer>,
    subscriber_id: u64,
    state: Arc<Mutex<CodexClientState>>,
    title_gen: Arc<CodexTitleGenerator>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    config_mutation_lock: AsyncMutex<()>,
    pump_handle: Mutex<Option<JoinHandle<()>>>,
}

impl CodexClient {
    pub fn new(
        server: Arc<CodexSharedServer>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        let (subscriber_id, server_rx) = server.attach_subscriber();
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let state = Arc::new(Mutex::new(CodexClientState {
            initialized: false,
            closed: false,
            active_thread_id: None,
            active_cwd: String::new(),
            active_workspace_roots: Vec::new(),
            config: CodexConfigSnapshot {
                mode_id: CODEX_DEFAULT_MODE_ID.to_string(),
                models: Vec::new(),
                current_model: None,
                current_effort: None,
                allow_bypass_permissions: server.allow_bypass_permissions(),
            },
            active_turn: None,
            last_turn_usage: None,
            last_compaction: None,
            streamed_agent_items: HashSet::new(),
            streamed_reasoning_items: HashSet::new(),
            command_output_tails: HashMap::new(),
            skills_by_name: HashMap::new(),
            pending_server_requests: HashMap::new(),
            child_parent_threads: HashMap::new(),
            child_active_turn_ids: HashMap::new(),
            child_streamed_agent_items: HashMap::new(),
            child_streamed_reasoning_items: HashMap::new(),
            child_command_output_tails: HashMap::new(),
        }));

        let title_gen =
            CodexTitleGenerator::new(Arc::clone(&server), subscriber_id, events_tx.clone());

        let pump_handle = spawn_message_pump(
            Arc::clone(&server),
            Arc::clone(&state),
            Arc::clone(&title_gen),
            server_rx,
            events_tx.clone(),
        );

        let client = Arc::new(Self {
            server,
            subscriber_id,
            state,
            title_gen,
            events_tx,
            config_mutation_lock: AsyncMutex::new(()),
            pump_handle: Mutex::new(Some(pump_handle)),
        });

        (client, events_rx)
    }

    fn require_initialized(&self) -> Result<(), RuntimeError> {
        let guard = self.state.lock();

        if guard.closed {
            return Err(RuntimeError::not_ready("Codex client is closed"));
        }

        if !guard.initialized {
            return Err(RuntimeError::not_ready("Codex client is not initialized"));
        }

        Ok(())
    }

    fn bind_thread(
        &self,
        thread_id: &str,
        cwd: String,
        workspace_roots: Vec<String>,
        response: &Value,
        infer_mode: bool,
    ) -> (Vec<ChatConfigOption>, bool) {
        let mut guard = self.state.lock();

        if let Some(prev) = guard.active_thread_id.take()
            && prev != thread_id
        {
            self.server.unregister_thread(&prev, self.subscriber_id);
        }

        guard.active_thread_id = Some(thread_id.to_string());
        guard.active_cwd = cwd;
        guard.active_workspace_roots = workspace_roots;
        guard.last_compaction = None;

        if let Some(model) = response
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            guard.config.current_model = Some(model.to_string());
        }

        if let Some(effort) = response
            .get("reasoningEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            guard.config.current_effort = Some(effort.to_string());
        }

        let mut downgraded_bypass = false;

        if infer_mode {
            let approval_policy = response.get("approvalPolicy").and_then(Value::as_str);
            let approvals_reviewer = response.get("approvalsReviewer").and_then(Value::as_str);

            let sandbox_type = response.get("sandbox").and_then(|val| {
                val.get("type")
                    .and_then(Value::as_str)
                    .or_else(|| val.as_str())
            });

            let collaboration_mode = response.get("collaborationMode").and_then(|val| {
                val.get("mode")
                    .and_then(Value::as_str)
                    .or_else(|| val.as_str())
            });

            let mut inferred = infer_codex_mode_id(
                approval_policy,
                approvals_reviewer,
                sandbox_type,
                collaboration_mode,
            );

            if inferred == CODEX_FULL_ACCESS_UI_MODE && !guard.config.allow_bypass_permissions {
                inferred = CODEX_DEFAULT_MODE_ID;
                downgraded_bypass = true;
            }

            guard.config.mode_id = inferred.to_string();
        }

        let options = build_codex_config_options(&guard.config);

        drop(guard);

        self.server
            .register_thread(thread_id.to_string(), self.subscriber_id);

        (options, downgraded_bypass)
    }

    fn build_base_thread_params(
        &self,
        cwd: &str,
        additional_dirs: &[String],
        mcp_servers: &[McpServerConfig],
    ) -> (Vec<String>, Map<String, Value>) {
        let mode_id = self.state.lock().config.mode_id.clone();

        let preset = get_codex_mode_preset(&mode_id)
            .or_else(|| get_codex_mode_preset(CODEX_DEFAULT_MODE_ID))
            .expect("default Codex mode preset exists");

        let workspace_roots = build_workspace_roots(cwd, additional_dirs);

        let mut params = Map::new();

        params.insert("cwd".to_string(), Value::String(cwd.to_string()));

        params.insert(
            "runtimeWorkspaceRoots".to_string(),
            Value::Array(workspace_roots.iter().cloned().map(Value::String).collect()),
        );

        params.insert(
            "approvalPolicy".to_string(),
            Value::String(preset.approval_policy.to_string()),
        );

        params.insert(
            "approvalsReviewer".to_string(),
            Value::String(preset.approvals_reviewer.to_string()),
        );

        params.insert(
            "sandbox".to_string(),
            Value::String(preset.sandbox_mode.to_string()),
        );

        let mut config = Map::new();

        // Unload threads immediately on unsubscribe so closed tabs do not retain MCP subprocesses.
        config.insert("thread_unload_delay_secs".to_string(), json!(0));

        if let Some(mcp_map) = map_mcp_servers_to_codex_config(mcp_servers) {
            config.insert("mcp_servers".to_string(), mcp_map);
        }

        params.insert("config".to_string(), Value::Object(config));

        (workspace_roots, params)
    }

    async fn fetch_workspace_skills(&self, cwd: &str) -> Vec<SlashCommand> {
        let trimmed = cwd.trim();

        if trimmed.is_empty() {
            return Vec::new();
        }

        let response = match self
            .server
            .request("skills/list", json!({ "cwds": [trimmed] }))
            .await
        {
            Ok(value) => value,
            Err(error) => {
                tracing::debug!(
                    error = %error,
                    cwd = trimmed,
                    "Codex skills/list unavailable"
                );

                return Vec::new();
            }
        };

        let skills = normalize_codex_skills(&response);

        {
            let mut guard = self.state.lock();

            guard.skills_by_name.clear();

            for skill in &skills {
                guard
                    .skills_by_name
                    .insert(skill.name.to_ascii_lowercase(), skill.clone());
            }
        }

        skills
    }

    async fn sync_mode_to_thread(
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

    async fn apply_mode_change(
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

    async fn apply_model_change(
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

    async fn apply_effort_change(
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

impl AgentClient for CodexClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
        Box::pin(async move {
            let catalog = self.server.ensure_ready().await?;

            if catalog.requires_auth {
                return Err(RuntimeError::auth_required(
                    "Codex account is not signed in.",
                ));
            }

            {
                let mut guard = self.state.lock();

                if guard.closed {
                    return Err(RuntimeError::not_ready("Codex client is closed"));
                }

                guard.initialized = true;
                guard.config.models = catalog.models.clone();

                if guard.config.current_model.is_none()
                    && let Some(default_model) = catalog
                        .models
                        .iter()
                        .find(|entry| entry.is_default)
                        .or_else(|| catalog.models.first())
                {
                    guard.config.current_model = Some(default_model.slug.clone());

                    if guard.config.current_effort.is_none() {
                        guard.config.current_effort = default_model
                            .default_effort
                            .clone()
                            .or_else(|| default_model.supported_efforts.first().cloned());
                    }
                }
            }

            Ok(InitializeOutcome {
                agent_name: Some("Codex".to_string()),
                agent_version: catalog.agent_version,
                capabilities: ClientCapabilities {
                    supports_images: true,
                    supports_load: true,
                    supports_resume: true,
                    supports_fork: true,
                    supports_list: true,
                    supports_additional_dirs: true,
                    supports_rewind_conversation: true,
                    supports_rewind_files: false,
                    steering_mode: Some(SteeringMode::Extension),
                },
            })
        })
    }

    fn start_chat(
        &self,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let (workspace_roots, mut params) =
                self.build_base_thread_params(&cwd, &additional_dirs, &mcp_servers);

            if let Some(model) = self.state.lock().config.current_model.clone() {
                params.insert("model".to_string(), Value::String(model));
            }

            let response = self
                .server
                .request("thread/start", Value::Object(params))
                .await
                .map_err(map_codex_error)?;

            let thread_id = extract_response_thread_id(&response)?;
            let skills_cwd = cwd.clone();

            let (config_options, _) =
                self.bind_thread(&thread_id, cwd, workspace_roots, &response, false);

            let commands = self.fetch_workspace_skills(&skills_cwd).await;

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(thread_id),
                config_options,
                commands,
            })
        })
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        self.resume_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let (workspace_roots, mut params) =
                self.build_base_thread_params(&cwd, &additional_dirs, &mcp_servers);

            params.insert(
                "threadId".to_string(),
                Value::String(external_chat_id.as_str().to_string()),
            );

            params.insert("excludeTurns".to_string(), Value::Bool(false));

            let response = self
                .server
                .request("thread/resume", Value::Object(params))
                .await
                .map_err(|error| map_codex_resume_error(external_chat_id.as_str(), error))?;

            let thread_id = extract_response_thread_id(&response)
                .unwrap_or_else(|_| external_chat_id.as_str().to_string());

            let skills_cwd = cwd.clone();

            let (config_options, downgraded_bypass) =
                self.bind_thread(&thread_id, cwd, workspace_roots, &response, true);

            if downgraded_bypass {
                let _ = self
                    .sync_mode_to_thread(&thread_id, CODEX_DEFAULT_MODE_ID)
                    .await;
            }

            if let Some(name) = response
                .get("thread")
                .and_then(|thread| thread.get("name"))
                .and_then(Value::as_str)
                .map(normalize_chat_title)
                .filter(|val| !val.is_empty())
            {
                let _ = self.events_tx.send(ClientEvent::SessionInfoUpdated {
                    title: Some(name),
                    updated_at_ms: None,
                });
            }

            let commands = self.fetch_workspace_skills(&skills_cwd).await;

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(thread_id),
                config_options,
                commands,
            })
        })
    }

    fn fork_chat(
        &self,
        source_external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let (workspace_roots, mut params) =
                self.build_base_thread_params(&cwd, &additional_dirs, &mcp_servers);

            params.insert(
                "threadId".to_string(),
                Value::String(source_external_chat_id.as_str().to_string()),
            );

            params.insert("excludeTurns".to_string(), Value::Bool(true));

            let response = self
                .server
                .request("thread/fork", Value::Object(params))
                .await
                .map_err(map_codex_error)?;

            let thread_id = extract_response_thread_id(&response)?;
            let skills_cwd = cwd.clone();

            let (config_options, _) =
                self.bind_thread(&thread_id, cwd, workspace_roots, &response, false);

            let commands = self.fetch_workspace_skills(&skills_cwd).await;

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(thread_id),
                config_options,
                commands,
            })
        })
    }

    fn list_chats(
        &self,
        cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let mut params = Map::new();

            if let Some(dir) = cwd.filter(|val| !val.trim().is_empty()) {
                params.insert("cwd".to_string(), Value::String(dir));
            }

            let response = self
                .server
                .request("thread/list", Value::Object(params))
                .await
                .map_err(map_codex_error)?;

            let entries = response
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let listed = entries
                .iter()
                .filter_map(|entry| {
                    let obj = entry.as_object()?;
                    let id = obj.get("id")?.as_str()?.trim();

                    if id.is_empty() {
                        return None;
                    }

                    let title = obj
                        .get("name")
                        .or_else(|| obj.get("preview"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string);

                    let updated_at_ms = obj.get("updatedAt").and_then(Value::as_u64).map(|ts| {
                        if ts < 1_000_000_000_000 {
                            ts * 1000
                        } else {
                            ts
                        }
                    });

                    Some(ListedExternalChat {
                        external_chat_id: ExternalChatId::from(id),
                        cwd: obj.get("cwd").and_then(Value::as_str).map(str::to_string),
                        title,
                        updated_at_ms,
                    })
                })
                .collect();

            Ok(listed)
        })
    }

    fn send_prompt(
        &self,
        external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
        Box::pin(async move {
            let thread_id = external_chat_id.as_str().to_string();
            let title_prompt = submission.title_prompt.clone();

            let turn_params = {
                let guard = self.state.lock();

                if guard.closed {
                    return Err(RuntimeError::not_ready("Codex client is closed"));
                }

                if !guard.initialized {
                    return Err(RuntimeError::not_ready("Codex client is not initialized"));
                }

                if guard.active_turn.is_some() {
                    return Err(RuntimeError::busy("Codex turn is already in progress"));
                }

                let preset = get_codex_mode_preset(&guard.config.mode_id)
                    .or_else(|| get_codex_mode_preset(CODEX_DEFAULT_MODE_ID))
                    .expect("default Codex mode preset exists");

                let roots = if !guard.active_workspace_roots.is_empty() {
                    guard.active_workspace_roots.clone()
                } else if !guard.active_cwd.is_empty() {
                    vec![guard.active_cwd.clone()]
                } else {
                    Vec::new()
                };

                let mut params = Map::new();

                params.insert("threadId".to_string(), Value::String(thread_id.clone()));

                params.insert(
                    "input".to_string(),
                    Value::Array(map_prompt_to_codex_inputs(
                        &submission,
                        &guard.skills_by_name,
                    )),
                );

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

                if let Some(ref model) = guard.config.current_model {
                    params.insert("model".to_string(), Value::String(model.clone()));
                }

                if let Some(ref effort) = guard.config.current_effort {
                    params.insert("effort".to_string(), Value::String(effort.clone()));
                }

                if preset.collaboration_mode == "plan"
                    && let Some(ref model) = guard.config.current_model
                {
                    params.insert(
                        "collaborationMode".to_string(),
                        json!({
                            "mode": "plan",
                            "settings": {
                                "model": model,
                                "reasoning_effort": guard.config.current_effort,
                                "developer_instructions": Value::Null,
                            }
                        }),
                    );
                }

                Value::Object(params)
            };

            let pending_call = self
                .server
                .enqueue_request("turn/start", turn_params)
                .await?;

            let (done_tx, mut done_rx) = oneshot::channel();

            {
                let mut guard = self.state.lock();

                if guard.closed {
                    let _ = pending_call.cancel_token.cancel();

                    return Err(RuntimeError::not_ready("Codex client is closed"));
                }

                if guard.active_turn.is_some() {
                    let _ = pending_call.cancel_token.cancel();

                    return Err(RuntimeError::busy("Codex turn is already in progress"));
                }

                guard.streamed_agent_items.clear();
                guard.streamed_reasoning_items.clear();
                guard.command_output_tails.clear();

                guard.last_turn_usage = None;

                guard.active_turn = Some(ActiveCodexTurn {
                    thread_id: thread_id.clone(),
                    turn_id: None,
                    cancel_token: Some(pending_call.cancel_token),
                    cancel_requested: false,
                    interrupt_sent: false,
                    done_tx: Some(done_tx),
                });
            }

            let start_result = pending_call.response.await;

            match start_result {
                Ok(response) => {
                    let resp_turn = response.get("turn").and_then(Value::as_object);

                    let resp_turn_id = resp_turn
                        .and_then(|obj| obj.get("id"))
                        .and_then(Value::as_str)
                        .or_else(|| response.get("turnId").and_then(Value::as_str))
                        .map(str::to_string);

                    if let Some(ref tid) = resp_turn_id {
                        let _ = self.events_tx.send(ClientEvent::TurnCheckpointRecorded {
                            kind: TurnCheckpointKind::RemoteTurn,
                            id: tid.clone(),
                        });
                    }

                    let immediate_interrupt = {
                        let mut guard = self.state.lock();

                        if let Some(turn) = guard.active_turn.as_mut() {
                            turn.cancel_token = None;

                            if turn.turn_id.is_none() {
                                turn.turn_id = resp_turn_id.clone();
                            }

                            if turn.cancel_requested
                                && !turn.interrupt_sent
                                && let Some(tid) = turn.turn_id.clone()
                            {
                                turn.interrupt_sent = true;

                                Some((turn.thread_id.clone(), tid))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };

                    if let Some((tid_thread, tid_turn)) = immediate_interrupt {
                        let _ = self
                            .server
                            .request(
                                "turn/interrupt",
                                json!({ "threadId": tid_thread, "turnId": tid_turn }),
                            )
                            .await;
                    } else if let Some(prompt) = title_prompt {
                        // Start ephemeral title generation only after the primary thread accepts
                        // `turn/start` so the main turn owns initial thread setup ordering.
                        let context = {
                            let guard = self.state.lock();

                            (!guard.closed
                                && guard.initialized
                                && guard.active_thread_id.as_deref() == Some(thread_id.as_str()))
                            .then(|| (guard.active_cwd.clone(), guard.config.current_model.clone()))
                        };

                        if let Some((cwd, model)) = context {
                            self.title_gen.spawn(thread_id.clone(), cwd, model, prompt);
                        }
                    }

                    if let Some(turn_obj) = resp_turn
                        && let Some(status) = turn_obj.get("status").and_then(Value::as_str)
                        && matches!(status, "completed" | "interrupted" | "failed")
                    {
                        settle_turn_from_status(&self.state, turn_obj);
                    }
                }
                Err(error) => {
                    if let Ok(settled) = done_rx.try_recv() {
                        return settled;
                    }

                    let mut guard = self.state.lock();

                    guard.active_turn = None;

                    drop(guard);

                    return Err(map_codex_error(error));
                }
            }

            done_rx.await.unwrap_or_else(|_| {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::Cancelled,
                    usage: None,
                })
            })
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async move {
            let interrupt_target = {
                let mut guard = self.state.lock();

                let Some(turn) = guard.active_turn.as_mut() else {
                    return Ok(());
                };

                turn.cancel_requested = true;

                if let Some(token) = turn.cancel_token.take()
                    && token.cancel() == WriteCancelOutcome::RemovedFromQueue
                {
                    if let Some(mut finished) = guard.active_turn.take()
                        && let Some(tx) = finished.done_tx.take()
                    {
                        let _ = tx.send(Ok(PromptOutcome {
                            stop_reason: PromptStopReason::Cancelled,
                            usage: None,
                        }));
                    }

                    return Ok(());
                }

                if !turn.interrupt_sent
                    && let Some(turn_id) = turn.turn_id.clone()
                {
                    turn.interrupt_sent = true;

                    Some((turn.thread_id.clone(), turn_id))
                } else {
                    None
                }
            };

            if let Some((thread_id, turn_id)) = interrupt_target {
                let _ = self
                    .server
                    .request(
                        "turn/interrupt",
                        json!({
                            "threadId": thread_id,
                            "turnId": turn_id,
                        }),
                    )
                    .await;
            }

            Ok(())
        })
    }

    fn set_mode(
        &self,
        external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let _mutation_guard = self.config_mutation_lock.lock().await;

            self.apply_mode_change(external_chat_id.as_str(), &mode_id)
                .await?;

            Ok(())
        })
    }

    fn set_config_option(
        &self,
        external_chat_id: ExternalChatId,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let _mutation_guard = self.config_mutation_lock.lock().await;
            let thread_id = external_chat_id.as_str();

            match config_id.as_str() {
                "mode" => self.apply_mode_change(thread_id, &value).await,
                "model" => self.apply_model_change(thread_id, &value).await,
                "thought_level" | "reasoning_effort" | "effort" => {
                    self.apply_effort_change(thread_id, &value).await
                }
                other => Err(RuntimeError::unsupported(format!(
                    "Unsupported Codex config option '{other}'"
                ))),
            }
        })
    }

    fn rewind_chat(
        &self,
        request: RewindChatRequest,
    ) -> BoxFuture<'_, Result<RewindChatOutcome, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            if request.scope.includes_files() {
                return Err(RuntimeError::invalid_request(
                    "Codex does not support native file rewind",
                ));
            }

            if self.state.lock().active_turn.is_some() {
                return Err(RuntimeError::busy("Cannot rewind while a turn is running"));
            }

            let _mutation_guard = self.config_mutation_lock.lock().await;
            let thread_id = request.external_chat_id.as_str().to_string();

            if let Some(before_turn_id) = request
                .target_remote_turn_id
                .as_deref()
                .map(str::trim)
                .filter(|val| !val.is_empty())
            {
                let revert_result = self
                    .server
                    .request(
                        "thread/revert",
                        json!({
                            "threadId": thread_id,
                            "beforeTurnId": before_turn_id,
                        }),
                    )
                    .await;

                match revert_result {
                    Ok(_) => return Ok(RewindChatOutcome::default()),
                    Err(error) if is_codex_method_unavailable(&error) => {}
                    Err(error) => return Err(map_codex_error(error)),
                }
            }

            if request.turns_to_rollback == 0 {
                return Err(RuntimeError::invalid_request("No Codex turns to roll back"));
            }

            self.server
                .request(
                    "thread/rollback",
                    json!({
                        "threadId": thread_id,
                        "numTurns": request.turns_to_rollback,
                    }),
                )
                .await
                .map_err(map_codex_error)?;

            Ok(RewindChatOutcome::default())
        })
    }

    fn stop_subagent(
        &self,
        _external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, RuntimeError>> {
        Box::pin(async move {
            let turn_id = self
                .state
                .lock()
                .child_active_turn_ids
                .get(subagent_id.as_str())
                .cloned();

            let Some(turn_id) = turn_id else {
                return Ok(SubagentStopOutcome::NotRunning);
            };

            match self
                .server
                .request(
                    "turn/interrupt",
                    json!({
                        "threadId": subagent_id.as_str(),
                        "turnId": turn_id,
                    }),
                )
                .await
            {
                Ok(_) => Ok(SubagentStopOutcome::Stopped),
                Err(err) => {
                    let lower = err.user_message().to_ascii_lowercase();

                    if lower.contains("not found")
                        || lower.contains("not running")
                        || lower.contains("not active")
                        || lower.contains("already")
                        || lower.contains("no active turn")
                    {
                        Ok(SubagentStopOutcome::NotRunning)
                    } else {
                        Err(map_codex_error(err))
                    }
                }
            }
        })
    }

    fn load_subagent_history(
        &self,
        _external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
        _cwd: String,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let response = match self
                .server
                .request(
                    "thread/read",
                    json!({
                        "threadId": subagent_id.as_str(),
                        "includeTurns": true,
                    }),
                )
                .await
            {
                Ok(val) => val,
                Err(err) => {
                    let lower = err.user_message().to_ascii_lowercase();

                    if lower.contains("not found")
                        || lower.contains("unknown thread")
                        || lower.contains("no rollout")
                        || is_codex_method_unavailable(&err)
                    {
                        return Ok(None);
                    }

                    return Err(map_codex_error(err));
                }
            };

            Ok(normalize_codex_thread_read_history(&response, &subagent_id))
        })
    }

    fn rename_session(&self, external_chat_id: ExternalChatId, title: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let trimmed = normalize_chat_title(&title);

            if trimmed.is_empty() {
                return;
            }

            self.title_gen.cancel();

            let thread_id = {
                let guard = self.state.lock();

                if guard.closed || !guard.initialized {
                    return;
                }

                guard
                    .active_thread_id
                    .clone()
                    .unwrap_or_else(|| external_chat_id.as_str().to_string())
            };

            if let Err(error) = self
                .server
                .request(
                    "thread/name/set",
                    json!({
                        "threadId": thread_id,
                        "name": trimmed,
                    }),
                )
                .await
            {
                tracing::debug!(
                    error = %error,
                    thread_id = %thread_id,
                    "Codex thread/name/set failed"
                );
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            {
                let mut guard = self.state.lock();

                if guard.closed {
                    return;
                }

                guard.closed = true;

                if let Some(mut turn) = guard.active_turn.take() {
                    if let Some(token) = turn.cancel_token.take() {
                        let _ = token.cancel();
                    }

                    if let Some(tx) = turn.done_tx.take() {
                        let _ = tx.send(Ok(PromptOutcome {
                            stop_reason: PromptStopReason::Cancelled,
                            usage: None,
                        }));
                    }
                }

                for (_, cancel_tx) in guard.pending_server_requests.drain() {
                    let _ = cancel_tx.send(());
                }
            }

            self.title_gen.close();

            if let Some(handle) = self.pump_handle.lock().take() {
                handle.abort();
            }

            self.server.detach_subscriber(self.subscriber_id);
        })
    }
}

fn spawn_message_pump(
    server: Arc<CodexSharedServer>,
    state: Arc<Mutex<CodexClientState>>,
    title_gen: Arc<CodexTitleGenerator>,
    mut server_rx: mpsc::UnboundedReceiver<CodexServerMessage>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(message) = server_rx.recv().await {
            match message {
                CodexServerMessage::Notification {
                    method,
                    params,
                    thread_id,
                } => {
                    if title_gen.route_notification(thread_id.as_deref(), &method, &params) {
                        continue;
                    }

                    handle_notification(
                        &server,
                        &state,
                        &events_tx,
                        &method,
                        &params,
                        thread_id.as_deref(),
                    );
                }
                CodexServerMessage::ServerRequest {
                    id,
                    method,
                    params,
                    thread_id,
                    responder,
                } => {
                    if title_gen.is_ephemeral_thread(thread_id.as_deref()) {
                        let _ = responder
                            .respond_error(-32601, "not supported during title generation");

                        continue;
                    }

                    handle_server_request(
                        &state,
                        &events_tx,
                        id,
                        &method,
                        &params,
                        thread_id.as_deref(),
                        responder,
                    );
                }
                CodexServerMessage::ServerClosed { reason } => {
                    title_gen.close();

                    let should_emit = {
                        let mut guard = state.lock();

                        if let Some(mut turn) = guard.active_turn.take()
                            && let Some(tx) = turn.done_tx.take()
                        {
                            let _ = tx.send(Err(RuntimeError::not_ready(reason.clone())));
                        }

                        for (_, cancel_tx) in guard.pending_server_requests.drain() {
                            let _ = cancel_tx.send(());
                        }

                        !guard.closed
                    };

                    if should_emit {
                        let _ = events_tx.send(ClientEvent::Disconnected { reason });
                    }

                    break;
                }
            }
        }
    })
}

fn emit_main_transcript_event(
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    event: TranscriptEvent,
) {
    let client_event = match event {
        TranscriptEvent::AssistantTextDelta(delta) => ClientEvent::AssistantTextDelta { delta },
        TranscriptEvent::AssistantImage(image) => ClientEvent::AssistantImage(image),
        TranscriptEvent::ThoughtTextDelta(delta) => ClientEvent::ThoughtTextDelta { delta },
        TranscriptEvent::ToolCallStarted {
            tool_call_id,
            name,
            title,
            tool_kind,
            status,
            locations,
            input_text,
        } => ClientEvent::ToolCallStarted {
            tool_call_id,
            name,
            title,
            tool_kind,
            status,
            locations,
            input_text,
        },
        TranscriptEvent::ToolCallUpdated(update) => ClientEvent::ToolCallUpdated(update),
        TranscriptEvent::UserMessage { .. } | TranscriptEvent::Notice { .. } => return,
    };

    let _ = events_tx.send(client_event);
}

fn resolve_child_parent_subagent(
    guard: &CodexClientState,
    child_thread_id: &str,
) -> Option<SubagentId> {
    let parent_tid = guard.child_parent_threads.get(child_thread_id)?;

    if guard.active_thread_id.as_deref() == Some(parent_tid.as_str()) {
        None
    } else {
        Some(SubagentId::from(parent_tid.as_str()))
    }
}

fn handle_notification(
    server: &Arc<CodexSharedServer>,
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    method: &str,
    params: &Value,
    incoming_thread_id: Option<&str>,
) {
    let (active_thread_id, is_child_thread) = {
        let guard = state.lock();

        let is_child = incoming_thread_id
            .is_some_and(|tid| !tid.is_empty() && guard.active_thread_id.as_deref() != Some(tid));

        (guard.active_thread_id.clone(), is_child)
    };

    if is_child_thread && let Some(child_tid) = incoming_thread_id {
        handle_child_thread_notification(server, state, events_tx, child_tid, method, params);

        return;
    }

    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                let mut guard = state.lock();

                guard.last_compaction = None;

                if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                    guard.streamed_agent_items.insert(item_id.to_string());
                }

                drop(guard);

                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: delta.to_string(),
                });
            }
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                let mut guard = state.lock();

                guard.last_compaction = None;

                if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                    guard.streamed_reasoning_items.insert(item_id.to_string());
                }

                drop(guard);

                let _ = events_tx.send(ClientEvent::ThoughtTextDelta {
                    delta: delta.to_string(),
                });
            }
        }
        "item/commandExecution/outputDelta" => {
            if let (Some(item_id), Some(delta)) = (
                params.get("itemId").and_then(Value::as_str),
                params.get("delta").and_then(Value::as_str),
            ) && !delta.is_empty()
            {
                let updated_tail = {
                    let mut guard = state.lock();

                    let entry = guard
                        .command_output_tails
                        .entry(item_id.to_string())
                        .or_default();

                    entry.push_str(delta);

                    if entry.len() > MAX_COMMAND_OUTPUT_TAIL_BYTES {
                        let mut cut = entry.len() - MAX_COMMAND_OUTPUT_TAIL_BYTES;

                        while !entry.is_char_boundary(cut) {
                            cut += 1;
                        }

                        entry.drain(..cut);
                    }

                    entry.clone()
                };

                let _ = events_tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                    tool_call_id: ToolCallId::from(item_id),
                    name: Some("commandExecution".to_string()),
                    title: None,
                    tool_kind: Some(ToolCallKind::Execute),
                    status: Some(ToolCallStatus::InProgress),
                    locations: Vec::new(),
                    diffs: Vec::new(),
                    images: Vec::new(),
                    input_text: None,
                    output_text: Some(updated_tail),
                    exit_code: None,
                }));
            }
        }
        "item/started" => {
            let Some(item) = params.get("item").and_then(Value::as_object) else {
                return;
            };

            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

            if is_codex_subagent_item_type(item_type) {
                emit_codex_collab_deltas(
                    server,
                    state,
                    events_tx,
                    item,
                    false,
                    active_thread_id.as_deref(),
                    None,
                );

                return;
            }

            if let Some(event) = normalize_codex_item_started_event(item) {
                state.lock().last_compaction = None;

                emit_main_transcript_event(events_tx, event);
            }
        }
        "item/completed" => {
            let Some(item) = params.get("item").and_then(Value::as_object) else {
                return;
            };

            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

            if is_codex_subagent_item_type(item_type) {
                emit_codex_collab_deltas(
                    server,
                    state,
                    events_tx,
                    item,
                    true,
                    active_thread_id.as_deref(),
                    None,
                );

                return;
            }

            match item_type {
                "contextCompaction" | "context_compaction" | "compaction" => {
                    let turn_id = extract_codex_compaction_turn_id(params);
                    let message = extract_codex_compaction_message(item);

                    emit_codex_compaction_once(
                        state,
                        events_tx,
                        turn_id,
                        CodexCompactionSource::ItemCompleted,
                        message,
                    );
                }
                "agentMessage" => {
                    let already_streamed = {
                        let mut guard = state.lock();

                        guard.last_compaction = None;

                        guard.streamed_agent_items.contains(item_id)
                    };

                    if !already_streamed
                        && let Some(text) = item.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                            delta: text.to_string(),
                        });
                    }

                    for image in extract_inline_images_from_value(item.get("content")) {
                        let _ = events_tx.send(ClientEvent::AssistantImage(image));
                    }
                }
                "reasoning" => {
                    let already_streamed = {
                        let mut guard = state.lock();

                        guard.last_compaction = None;

                        guard.streamed_reasoning_items.contains(item_id)
                    };

                    if !already_streamed {
                        let text = extract_reasoning_item_text(item);

                        if !text.is_empty() {
                            let _ = events_tx.send(ClientEvent::ThoughtTextDelta { delta: text });
                        }
                    }
                }
                _ => {
                    let buffered = {
                        let mut guard = state.lock();

                        guard.last_compaction = None;

                        guard.command_output_tails.remove(item_id)
                    };

                    if let Some(event) = normalize_codex_item_completed_event(item, buffered) {
                        emit_main_transcript_event(events_tx, event);
                    }
                }
            }
        }
        "thread/compacted" => {
            let turn_id = extract_codex_compaction_turn_id(params);

            let message = params
                .as_object()
                .and_then(extract_codex_compaction_message);

            emit_codex_compaction_once(
                state,
                events_tx,
                turn_id,
                CodexCompactionSource::ThreadCompacted,
                message,
            );
        }
        "turn/started" => {
            let turn_id = params
                .get("turn")
                .and_then(|val| val.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);

            if let Some(ref tid) = turn_id {
                let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
                    kind: TurnCheckpointKind::RemoteTurn,
                    id: tid.clone(),
                });
            }

            let interrupt_target = {
                let mut guard = state.lock();

                guard.last_compaction = None;

                if let Some(turn) = guard.active_turn.as_mut() {
                    if turn.turn_id.is_none() {
                        turn.turn_id = turn_id;
                    }

                    if turn.cancel_requested
                        && !turn.interrupt_sent
                        && let Some(tid) = turn.turn_id.clone()
                    {
                        turn.interrupt_sent = true;

                        Some((turn.thread_id.clone(), tid))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some((thread_id, tid)) = interrupt_target {
                let shared_server = Arc::clone(server);

                tokio::spawn(async move {
                    let _ = shared_server
                        .request(
                            "turn/interrupt",
                            json!({ "threadId": thread_id, "turnId": tid }),
                        )
                        .await;
                });
            }
        }
        "turn/completed" => {
            if let Some(turn_obj) = params.get("turn").and_then(Value::as_object) {
                settle_turn_from_status(state, turn_obj);
            }
        }
        "error" => {
            let will_retry = params
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if !will_retry {
                let message = params
                    .get("error")
                    .and_then(|err| {
                        err.get("message")
                            .and_then(Value::as_str)
                            .or_else(|| err.as_str())
                    })
                    .or_else(|| params.get("message").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .unwrap_or("Codex turn failed");

                settle_turn_with_error(state, message);
            }
        }
        "turn/plan/updated" => {
            let steps = normalize_codex_plan_steps(params.get("plan"));
            let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
        }
        "thread/tokenUsage/updated" => {
            let token_usage = params.get("tokenUsage");

            if let Some(usage) = token_usage.and_then(extract_codex_context_usage) {
                state.lock().last_turn_usage = Some(usage);

                let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
            }

            if let Some(sample) = token_usage.and_then(extract_codex_turn_usage_metrics) {
                let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
            }
        }
        "thread/name/updated" => {
            if let Some(name) = params
                .get("threadName")
                .or_else(|| params.get("name"))
                .and_then(Value::as_str)
                .map(normalize_chat_title)
                .filter(|val| !val.is_empty())
            {
                let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                    title: Some(name),
                    updated_at_ms: None,
                });
            }
        }
        "serverRequest/resolved" => {
            if let Some(req_id) = params.get("requestId").and_then(JsonRpcId::from_value)
                && let Some(cancel_tx) = state.lock().pending_server_requests.remove(&req_id)
            {
                let _ = cancel_tx.send(());
            }
        }
        _ => {}
    }
}

fn extract_codex_compaction_turn_id(params: &Value) -> Option<String> {
    params
        .get("turnId")
        .or_else(|| params.get("turn_id"))
        .or_else(|| params.get("turn").and_then(|turn| turn.get("id")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

fn extract_codex_compaction_message(obj: &Map<String, Value>) -> Option<String> {
    obj.get("message")
        .or_else(|| obj.get("summary"))
        .or_else(|| obj.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

fn emit_codex_compaction_once(
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    turn_id: Option<String>,
    source: CodexCompactionSource,
    message: Option<String>,
) {
    let should_emit = {
        let mut guard = state.lock();

        let effective_turn = turn_id.or_else(|| {
            guard
                .active_turn
                .as_ref()
                .and_then(|turn| turn.turn_id.clone())
        });

        let duplicate = guard
            .last_compaction
            .as_ref()
            .is_some_and(|(prev_turn, prev_source)| {
                *prev_source != source
                    && match (prev_turn.as_deref(), effective_turn.as_deref()) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    }
            });

        if duplicate {
            guard.last_compaction = None;

            false
        } else {
            guard.last_compaction = Some((effective_turn, source));

            true
        }
    };

    if should_emit {
        let _ = events_tx.send(ClientEvent::ContextCompacted { message });
    }
}

fn emit_codex_collab_deltas(
    server: &Arc<CodexSharedServer>,
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    item: &Map<String, Value>,
    phase_completed: bool,
    host_thread_id: Option<&str>,
    parent_subagent_id: Option<SubagentId>,
) {
    let deltas = normalize_codex_collab_subagent_deltas(item, phase_completed, parent_subagent_id);

    for delta in deltas {
        if let Some(host_tid) = host_thread_id
            && delta.subagent_id.as_str() != host_tid
        {
            state
                .lock()
                .child_parent_threads
                .entry(delta.subagent_id.as_str().to_string())
                .or_insert_with(|| host_tid.to_string());

            server.register_child_thread(
                delta.subagent_id.as_str().to_string(),
                host_tid.to_string(),
            );
        }

        let _ = events_tx.send(ClientEvent::SubagentUpserted(delta));
    }
}

fn handle_child_thread_notification(
    server: &Arc<CodexSharedServer>,
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    child_tid: &str,
    method: &str,
    params: &Value,
) {
    let subagent_id = SubagentId::from(child_tid);

    let parent_subagent_id = {
        let mut guard = state.lock();

        if let Some(parent_tid) = extract_codex_parent_thread_id(params)
            && parent_tid != child_tid
        {
            guard
                .child_parent_threads
                .insert(child_tid.to_string(), parent_tid.clone());

            server.register_child_thread(child_tid.to_string(), parent_tid);
        }

        resolve_child_parent_subagent(&guard, child_tid)
    };

    match method {
        "thread/started" => {
            let thread_obj = params.get("thread").and_then(Value::as_object);

            let label = thread_obj
                .and_then(|obj| obj.get("name").or_else(|| obj.get("agentNickname")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let agent_type = thread_obj
                .and_then(|obj| obj.get("agentRole"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let model = thread_obj
                .and_then(|obj| obj.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let effort = thread_obj
                .and_then(|obj| obj.get("reasoningEffort"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id,
                parent_subagent_id,
                label,
                agent_type,
                model,
                effort,
                status: Some(SubagentStatus::Running),
                started_at_ms: Some(now_ms()),
                can_stop: Some(true),
                has_transcript: Some(true),
                ..SubagentDelta::default()
            }));
        }
        "turn/started" => {
            if let Some(turn_id) = params
                .get("turn")
                .and_then(|val| val.get("id"))
                .and_then(Value::as_str)
                .or_else(|| params.get("turnId").and_then(Value::as_str))
            {
                let mut guard = state.lock();

                guard
                    .child_active_turn_ids
                    .insert(child_tid.to_string(), turn_id.to_string());

                guard.child_streamed_agent_items.remove(child_tid);
                guard.child_streamed_reasoning_items.remove(child_tid);
            }

            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id,
                parent_subagent_id,
                status: Some(SubagentStatus::Running),
                can_stop: Some(true),
                has_transcript: Some(true),
                reopen: true,
                ..SubagentDelta::default()
            }));
        }
        "turn/completed" => {
            state.lock().child_active_turn_ids.remove(child_tid);

            let turn_obj = params.get("turn").and_then(Value::as_object);

            let raw_status = turn_obj
                .and_then(|obj| obj.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("completed");

            let (status, error) = match raw_status {
                "interrupted" => (SubagentStatus::Stopped, None),
                "failed" => {
                    let message = turn_obj
                        .and_then(|obj| obj.get("error"))
                        .and_then(|err| {
                            err.get("message")
                                .and_then(Value::as_str)
                                .or_else(|| err.as_str())
                        })
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string)
                        .or_else(|| Some("Codex subagent failed".to_string()));

                    (SubagentStatus::Failed, message)
                }
                _ => (SubagentStatus::Completed, None),
            };

            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id,
                parent_subagent_id,
                status: Some(status),
                settled_at_ms: Some(now_ms()),
                current_operation: Some(None),
                error,
                can_stop: Some(false),
                has_transcript: Some(true),
                ..SubagentDelta::default()
            }));
        }
        "thread/tokenUsage/updated" => {
            if let Some(total) = params
                .get("tokenUsage")
                .and_then(extract_codex_subagent_total_tokens)
            {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    tokens: Some(total),
                    ..SubagentDelta::default()
                }));
            }
        }
        "thread/name/updated" => {
            if let Some(name) = params
                .get("name")
                .or_else(|| params.get("threadName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    label: Some(name.to_string()),
                    ..SubagentDelta::default()
                }));
            }
        }
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                    state
                        .lock()
                        .child_streamed_agent_items
                        .entry(child_tid.to_string())
                        .or_default()
                        .insert(item_id.to_string());
                }

                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                    subagent_id,
                    parent_subagent_id,
                    event: TranscriptEvent::AssistantTextDelta(delta.to_string()),
                });
            }
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                    state
                        .lock()
                        .child_streamed_reasoning_items
                        .entry(child_tid.to_string())
                        .or_default()
                        .insert(item_id.to_string());
                }

                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                    subagent_id,
                    parent_subagent_id,
                    event: TranscriptEvent::ThoughtTextDelta(delta.to_string()),
                });
            }
        }
        "item/commandExecution/outputDelta" => {
            if let (Some(item_id), Some(delta)) = (
                params.get("itemId").and_then(Value::as_str),
                params.get("delta").and_then(Value::as_str),
            ) && !delta.is_empty()
            {
                let tail_key = format!("{child_tid}:{item_id}");

                let updated_tail = {
                    let mut guard = state.lock();

                    let entry = guard
                        .child_command_output_tails
                        .entry(tail_key)
                        .or_default();

                    entry.push_str(delta);

                    if entry.len() > MAX_COMMAND_OUTPUT_TAIL_BYTES {
                        let mut cut = entry.len() - MAX_COMMAND_OUTPUT_TAIL_BYTES;

                        while !entry.is_char_boundary(cut) {
                            cut += 1;
                        }

                        entry.drain(..cut);
                    }

                    entry.clone()
                };

                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                    subagent_id,
                    parent_subagent_id,
                    event: TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from(item_id),
                        name: Some("commandExecution".to_string()),
                        title: None,
                        tool_kind: Some(ToolCallKind::Execute),
                        status: Some(ToolCallStatus::InProgress),
                        locations: Vec::new(),
                        diffs: Vec::new(),
                        images: Vec::new(),
                        input_text: None,
                        output_text: Some(updated_tail),
                        exit_code: None,
                    }),
                });
            }
        }
        "item/started" => {
            let Some(item) = params.get("item").and_then(Value::as_object) else {
                return;
            };

            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

            if is_codex_subagent_item_type(item_type) {
                emit_codex_collab_deltas(
                    server,
                    state,
                    events_tx,
                    item,
                    false,
                    Some(child_tid),
                    Some(subagent_id),
                );

                return;
            }

            if let Some(event) = normalize_codex_item_started_event(item) {
                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                    subagent_id,
                    parent_subagent_id,
                    event,
                });
            }
        }
        "item/completed" => {
            let Some(item) = params.get("item").and_then(Value::as_object) else {
                return;
            };

            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

            if is_codex_subagent_item_type(item_type) {
                emit_codex_collab_deltas(
                    server,
                    state,
                    events_tx,
                    item,
                    true,
                    Some(child_tid),
                    Some(subagent_id),
                );

                return;
            }

            match item_type {
                "agentMessage" => {
                    let already_streamed = state
                        .lock()
                        .child_streamed_agent_items
                        .get(child_tid)
                        .is_some_and(|set| set.contains(item_id));

                    if !already_streamed
                        && let Some(text) = item.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id: subagent_id.clone(),
                            parent_subagent_id: parent_subagent_id.clone(),
                            event: TranscriptEvent::AssistantTextDelta(text.to_string()),
                        });
                    }

                    for image in extract_inline_images_from_value(item.get("content")) {
                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id: subagent_id.clone(),
                            parent_subagent_id: parent_subagent_id.clone(),
                            event: TranscriptEvent::AssistantImage(image),
                        });
                    }
                }
                "reasoning" => {
                    let already_streamed = state
                        .lock()
                        .child_streamed_reasoning_items
                        .get(child_tid)
                        .is_some_and(|set| set.contains(item_id));

                    if !already_streamed {
                        let text = extract_reasoning_item_text(item);

                        if !text.is_empty() {
                            let _ = events_tx.send(ClientEvent::SubagentTranscript {
                                subagent_id,
                                parent_subagent_id,
                                event: TranscriptEvent::ThoughtTextDelta(text),
                            });
                        }
                    }
                }
                _ => {
                    let tail_key = format!("{child_tid}:{item_id}");
                    let buffered = state.lock().child_command_output_tails.remove(&tail_key);

                    if let Some(event) = normalize_codex_item_completed_event(item, buffered) {
                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id,
                            parent_subagent_id,
                            event,
                        });
                    }
                }
            }
        }
        "error" => {
            let will_retry = params
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if !will_retry {
                state.lock().child_active_turn_ids.remove(child_tid);

                let message = params
                    .get("error")
                    .and_then(|err| {
                        err.get("message")
                            .and_then(Value::as_str)
                            .or_else(|| err.as_str())
                    })
                    .or_else(|| params.get("message").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .unwrap_or("Codex subagent failed");

                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    status: Some(SubagentStatus::Failed),
                    settled_at_ms: Some(now_ms()),
                    current_operation: Some(None),
                    error: Some(message.to_string()),
                    can_stop: Some(false),
                    ..SubagentDelta::default()
                }));
            }
        }
        "serverRequest/resolved" => {
            if let Some(req_id) = params.get("requestId").and_then(JsonRpcId::from_value)
                && let Some(cancel_tx) = state.lock().pending_server_requests.remove(&req_id)
            {
                let _ = cancel_tx.send(());
            }
        }
        _ => {}
    }
}

fn handle_server_request(
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    id: JsonRpcId,
    method: &str,
    params: &Value,
    incoming_thread_id: Option<&str>,
    responder: JsonRpcResponder,
) {
    let attributed_subagent = incoming_thread_id.and_then(|tid| {
        let guard = state.lock();

        (!tid.is_empty() && guard.active_thread_id.as_deref() != Some(tid))
            .then(|| SubagentId::from(tid))
    });

    match normalize_codex_server_request(method, params) {
        CodexNormalizedServerRequest::Permission {
            mut prompt,
            decision_map,
            kind,
        } => {
            prompt.subagent_id = attributed_subagent;

            let (resp_tx, resp_rx) = oneshot::channel::<PermissionDecision>();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            state
                .lock()
                .pending_server_requests
                .insert(id.clone(), cancel_tx);

            if events_tx
                .send(ClientEvent::PermissionRequested {
                    prompt,
                    responder: resp_tx,
                })
                .is_err()
            {
                state.lock().pending_server_requests.remove(&id);

                let _ = responder.respond_ok(build_codex_approval_response(
                    PermissionDecision::Cancelled,
                    &decision_map,
                    &kind,
                ));

                return;
            }

            let state_clone = Arc::clone(state);

            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel_rx => {}

                    res = resp_rx => {
                        state_clone.lock().pending_server_requests.remove(&id);

                        let decision = res.unwrap_or(PermissionDecision::Cancelled);
                        let payload = build_codex_approval_response(decision, &decision_map, &kind);
                        let _ = responder.respond_ok(payload);
                    }
                }
            });
        }
        CodexNormalizedServerRequest::UserInput {
            mut prompt,
            question_ids,
        } => {
            prompt.subagent_id = attributed_subagent;

            let (resp_tx, resp_rx) = oneshot::channel::<QuestionDecision>();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            state
                .lock()
                .pending_server_requests
                .insert(id.clone(), cancel_tx);

            if events_tx
                .send(ClientEvent::QuestionRequested {
                    prompt,
                    responder: resp_tx,
                })
                .is_err()
            {
                state.lock().pending_server_requests.remove(&id);

                let _ = responder.respond_ok(build_codex_user_input_response(
                    QuestionDecision::Cancelled,
                    &question_ids,
                ));

                return;
            }

            let state_clone = Arc::clone(state);

            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel_rx => {}

                    res = resp_rx => {
                        state_clone.lock().pending_server_requests.remove(&id);

                        let decision = res.unwrap_or(QuestionDecision::Cancelled);
                        let payload = build_codex_user_input_response(decision, &question_ids);
                        let _ = responder.respond_ok(payload);
                    }
                }
            });
        }
        CodexNormalizedServerRequest::McpElicitationForm(mut prompt) => {
            prompt.subagent_id = attributed_subagent;

            let (resp_tx, resp_rx) = oneshot::channel::<QuestionDecision>();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            state
                .lock()
                .pending_server_requests
                .insert(id.clone(), cancel_tx);

            if events_tx
                .send(ClientEvent::QuestionRequested {
                    prompt,
                    responder: resp_tx,
                })
                .is_err()
            {
                state.lock().pending_server_requests.remove(&id);

                let _ = responder.respond_ok(build_codex_mcp_question_response(
                    QuestionDecision::Cancelled,
                ));

                return;
            }

            let state_clone = Arc::clone(state);

            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel_rx => {}

                    res = resp_rx => {
                        state_clone.lock().pending_server_requests.remove(&id);

                        let decision = res.unwrap_or(QuestionDecision::Cancelled);
                        let payload = build_codex_mcp_question_response(decision);
                        let _ = responder.respond_ok(payload);
                    }
                }
            });
        }
        CodexNormalizedServerRequest::McpElicitationUrl(mut prompt) => {
            prompt.subagent_id = attributed_subagent;

            let (resp_tx, resp_rx) = oneshot::channel::<UrlDecision>();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            state
                .lock()
                .pending_server_requests
                .insert(id.clone(), cancel_tx);

            if events_tx
                .send(ClientEvent::UrlRequested {
                    prompt,
                    responder: resp_tx,
                })
                .is_err()
            {
                state.lock().pending_server_requests.remove(&id);

                let _ = responder.respond_ok(build_codex_mcp_url_response(UrlDecision::Cancelled));

                return;
            }

            let state_clone = Arc::clone(state);

            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel_rx => {}

                    res = resp_rx => {
                        state_clone.lock().pending_server_requests.remove(&id);

                        let decision = res.unwrap_or(UrlDecision::Cancelled);
                        let payload = build_codex_mcp_url_response(decision);
                        let _ = responder.respond_ok(payload);
                    }
                }
            });
        }
        CodexNormalizedServerRequest::Unsupported => {
            let _ =
                responder.respond_error(-32601, &format!("Unsupported server request '{method}'"));
        }
    }
}

fn settle_turn_with_error(state: &Arc<Mutex<CodexClientState>>, message: &str) {
    let finished = state.lock().active_turn.take();

    let Some(mut turn) = finished else {
        return;
    };

    let Some(done_tx) = turn.done_tx.take() else {
        return;
    };

    let err = if is_codex_auth_error(message) {
        RuntimeError::auth_required(message)
    } else {
        RuntimeError::internal(message)
    };

    let _ = done_tx.send(Err(err));
}

fn settle_turn_from_status(state: &Arc<Mutex<CodexClientState>>, turn_obj: &Map<String, Value>) {
    let status = turn_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");

    let (finished, usage) = {
        let mut guard = state.lock();

        (guard.active_turn.take(), guard.last_turn_usage)
    };

    let Some(mut turn) = finished else {
        return;
    };

    let Some(done_tx) = turn.done_tx.take() else {
        return;
    };

    let result = match status {
        "completed" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::EndTurn,
            usage,
        }),
        "interrupted" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Cancelled,
            usage,
        }),
        "failed" => {
            let message = turn_obj
                .get("error")
                .and_then(|err| {
                    err.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| err.as_str())
                })
                .unwrap_or("Codex turn failed");

            if is_codex_auth_error(message) {
                Err(RuntimeError::auth_required(message))
            } else {
                Err(RuntimeError::internal(message))
            }
        }
        _ => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Other,
            usage,
        }),
    };

    let _ = done_tx.send(result);
}

fn extract_response_thread_id(response: &Value) -> Result<String, RuntimeError> {
    response
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| response.get("threadId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
        .ok_or_else(|| RuntimeError::internal("Codex server response missing thread.id"))
}

fn map_codex_error(error: RuntimeError) -> RuntimeError {
    let message = error.user_message();

    if is_codex_auth_error(&message) {
        RuntimeError::auth_required(message)
    } else {
        error
    }
}

fn is_codex_method_unavailable(error: &RuntimeError) -> bool {
    let lower = error.to_string().to_ascii_lowercase();

    lower.contains("method not found")
        || lower.contains("unknown variant")
        || lower.contains("unknown method")
        || lower.contains("-32601")
        || (lower.contains("-32600") && lower.contains("thread/revert"))
}

fn map_codex_resume_error(thread_id: &str, error: RuntimeError) -> RuntimeError {
    let message = error.to_string();
    let lower = message.to_ascii_lowercase();

    if lower.contains("not found")
        || lower.contains("no rollout")
        || lower.contains("unknown thread")
        || lower.contains("does not exist")
    {
        return RuntimeError::not_found(format!(
            "Codex thread '{thread_id}' could not be found: {message}"
        ));
    }

    map_codex_error(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> Arc<Mutex<CodexClientState>> {
        Arc::new(Mutex::new(CodexClientState {
            initialized: true,
            closed: false,
            active_thread_id: Some("thread-1".to_string()),
            active_cwd: String::new(),
            active_workspace_roots: Vec::new(),
            config: CodexConfigSnapshot {
                mode_id: CODEX_DEFAULT_MODE_ID.to_string(),
                models: Vec::new(),
                current_model: None,
                current_effort: None,
                allow_bypass_permissions: false,
            },
            active_turn: None,
            last_turn_usage: None,
            last_compaction: None,
            streamed_agent_items: HashSet::new(),
            streamed_reasoning_items: HashSet::new(),
            command_output_tails: HashMap::new(),
            skills_by_name: HashMap::new(),
            pending_server_requests: HashMap::new(),
            child_parent_threads: HashMap::new(),
            child_active_turn_ids: HashMap::new(),
            child_streamed_agent_items: HashMap::new(),
            child_streamed_reasoning_items: HashMap::new(),
            child_command_output_tails: HashMap::new(),
        }))
    }

    #[test]
    fn codex_compaction_deduplicates_item_and_thread_notifications_for_same_turn() {
        let state = test_state();

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        emit_codex_compaction_once(
            &state,
            &events_tx,
            Some("turn-1".to_string()),
            CodexCompactionSource::ItemCompleted,
            None,
        );

        emit_codex_compaction_once(
            &state,
            &events_tx,
            Some("turn-1".to_string()),
            CodexCompactionSource::ThreadCompacted,
            None,
        );

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompacted { message: None })
        ));
        assert!(events_rx.try_recv().is_err());

        // Reverse order on the next turn also deduplicates.
        emit_codex_compaction_once(
            &state,
            &events_tx,
            Some("turn-2".to_string()),
            CodexCompactionSource::ThreadCompacted,
            Some("Compacted".to_string()),
        );

        emit_codex_compaction_once(
            &state,
            &events_tx,
            Some("turn-2".to_string()),
            CodexCompactionSource::ItemCompleted,
            None,
        );

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompacted { message: Some(ref msg) }) if msg == "Compacted"
        ));
        assert!(events_rx.try_recv().is_err());
    }
}
