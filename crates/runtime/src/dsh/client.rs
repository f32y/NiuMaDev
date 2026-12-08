use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use nmt_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ChatConfigOption, ContextUsage,
    SlashCommand, SlashCommandKind, SteeringMode, ToolCallStatus,
};
use nmt_protocol::id::{BackgroundTaskId, ExternalChatId, ToolCallId};
use nmt_protocol::mcp::McpServerConfig;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, PermissionDecision, PromptOutcome, PromptStopReason, PromptSubmission,
    QuestionDecision, ToolCallUpdateData, extract_inline_image_from_block,
};
use crate::dsh::normalize::{
    DSH_BYPASS_MODE_ID, DSH_CUSTOM_MODE_ID, DSH_DEFAULT_MODE_ID, DSH_DEFAULT_PROVIDER_ID,
    DSH_PLAN_MODE_ID, DshConfigSnapshot, DshNormalizedWaterfall, DshPlanProjection,
    ParsedDshToolCall, build_dsh_approval_outcome, build_dsh_config_options,
    build_dsh_user_question_outcome, decode_dsh_model_slug, encode_dsh_model_slug,
    extract_assistant_stream_record_updates, extract_dsh_assistant_usage_metrics,
    extract_dsh_session_title, extract_dsh_tool_result_call_id, extract_dsh_tool_result_patch,
    is_dsh_auth_error, map_prompt_to_dsh_content, normalize_dsh_commands_and_skills,
    normalize_dsh_context_pressure, normalize_dsh_job_view, normalize_dsh_todos_to_plan,
    normalize_dsh_tool_call, normalize_dsh_waterfall_request, parse_dsh_model_selection,
    parse_dsh_permission_select, parse_dsh_plan_projection, resolve_effective_dsh_mode_id,
};
use crate::dsh::pool::{DshServerMessage, DshSharedServer};
use crate::dsh::transport::{DshRpcError, DshStreamEvent, DshStreamHandle};
use crate::error::RuntimeError;

const MAX_STREAMED_MESSAGE_SEQS: usize = 64;
const MAX_TOOL_CALL_CACHE: usize = 256;
const FOLLOW_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

struct ActiveDshTurn {
    bound_turn: Option<i64>,
    request_sent: bool,
    cancel_requested: bool,
    done_tx: Option<oneshot::Sender<Result<PromptOutcome, RuntimeError>>>,
}

struct DshClientState {
    initialized: bool,
    closed: bool,
    active_session_id: Option<String>,
    config: DshConfigSnapshot,
    registered_commands: HashSet<String>,
    active_turn: Option<ActiveDshTurn>,
    last_turn_usage: Option<ContextUsage>,
    streamed_message_seqs: VecDeque<i64>,
    tool_calls_by_id: HashMap<String, ParsedDshToolCall>,
    pending_waterfalls: HashMap<String, oneshot::Sender<()>>,
}

impl DshClientState {
    fn record_streamed_seq(&mut self, seq: i64) {
        if self.streamed_message_seqs.contains(&seq) {
            return;
        }

        self.streamed_message_seqs.push_back(seq);

        while self.streamed_message_seqs.len() > MAX_STREAMED_MESSAGE_SEQS {
            self.streamed_message_seqs.pop_front();
        }
    }

    fn cache_tool_call(&mut self, parsed: ParsedDshToolCall) {
        if self.tool_calls_by_id.len() >= MAX_TOOL_CALL_CACHE {
            self.tool_calls_by_id.clear();
        }

        self.tool_calls_by_id.insert(parsed.call_id.clone(), parsed);
    }

    fn apply_projection_key(&mut self, key: &str, value: &Value) -> bool {
        match key {
            "modelSelection" => {
                if let Some(sel) = parse_dsh_model_selection(value) {
                    let slug = encode_dsh_model_slug(&sel.provider, &sel.model);

                    let changed = self.config.current_model_slug.as_deref() != Some(slug.as_str())
                        || self.config.current_effort != sel.reasoning_effort;

                    self.config.current_model_slug = Some(slug);
                    self.config.current_effort = sel.reasoning_effort;

                    return changed;
                }

                false
            }
            "permissions" => {
                if let Some(perms) = parse_dsh_permission_select(value) {
                    let changed = self.config.permissions.as_ref() != Some(&perms);

                    if !self.config.plan.active && !self.config.plan.pending {
                        self.config.fallback_mode_id = perms.current_value.clone();
                    }

                    self.config.permissions = Some(perms);

                    return changed;
                }

                false
            }
            "plan" => {
                if let Some(plan) = parse_dsh_plan_projection(value) {
                    let changed = self.config.plan != plan;

                    self.config.plan = plan;

                    return changed;
                }

                false
            }
            _ => false,
        }
    }
}

/// Per-chat `AgentClient` multiplexed onto a shared `DshSharedServer`.
/// Closing this client cancels its `session/follow` stream and unsubscribes without
/// terminating the shared `dsh --profile web` server.
pub struct DshClient {
    server: Arc<DshSharedServer>,
    subscriber_id: u64,
    state: Arc<Mutex<DshClientState>>,
    config_mutation_lock: AsyncMutex<()>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    server_pump_handle: Mutex<Option<JoinHandle<()>>>,
    follow_stream: Mutex<Option<DshStreamHandle>>,
    follow_task: Mutex<Option<JoinHandle<()>>>,
}

impl DshClient {
    pub fn new(server: Arc<DshSharedServer>) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        let (subscriber_id, server_rx) = server.attach_subscriber();
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let allow_bypass = server.allow_bypass_permissions();

        let fallback_mode = if allow_bypass {
            DSH_BYPASS_MODE_ID
        } else {
            DSH_DEFAULT_MODE_ID
        };

        let state = Arc::new(Mutex::new(DshClientState {
            initialized: false,
            closed: false,
            active_session_id: None,
            config: DshConfigSnapshot {
                catalog: None,
                permission_catalog: None,
                permissions: None,
                plan: DshPlanProjection::default(),
                fallback_mode_id: fallback_mode.to_string(),
                current_model_slug: None,
                current_effort: None,
                allow_bypass_permissions: allow_bypass,
            },
            registered_commands: HashSet::new(),
            active_turn: None,
            last_turn_usage: None,
            streamed_message_seqs: VecDeque::new(),
            tool_calls_by_id: HashMap::new(),
            pending_waterfalls: HashMap::new(),
        }));

        let server_pump_handle = spawn_server_message_pump(
            Arc::clone(&server),
            Arc::clone(&state),
            server_rx,
            events_tx.clone(),
        );

        let client = Arc::new(Self {
            server,
            subscriber_id,
            state,
            config_mutation_lock: AsyncMutex::new(()),
            events_tx,
            server_pump_handle: Mutex::new(Some(server_pump_handle)),
            follow_stream: Mutex::new(None),
            follow_task: Mutex::new(None),
        });

        (client, events_rx)
    }

    fn require_initialized(&self) -> Result<(), RuntimeError> {
        let guard = self.state.lock();

        if guard.closed {
            return Err(RuntimeError::not_ready("DeepSeek Harness client is closed"));
        }

        if !guard.initialized {
            return Err(RuntimeError::not_ready(
                "DeepSeek Harness client is not initialized",
            ));
        }

        Ok(())
    }

    fn bind_session_route(&self, session_id: &str) {
        let prev = {
            let mut guard = self.state.lock();

            guard.active_session_id.replace(session_id.to_string())
        };

        if let Some(old_id) = prev
            && old_id != session_id
        {
            self.server.unregister_session(&old_id, self.subscriber_id);
        }

        self.server
            .register_session(session_id.to_string(), self.subscriber_id);
    }

    async fn attach_follow_stream(&self, session_id: &str) -> Result<(), RuntimeError> {
        if let Some(old) = self.follow_stream.lock().take() {
            old.cancel();
        }

        if let Some(old_task) = self.follow_task.lock().take() {
            old_task.abort();
        }

        let (stream_handle, mut stream_rx) = self
            .server
            .open_stream(
                "session/follow",
                json!({
                    "request": {
                        "address": { "kind": "session", "sessionId": session_id },
                        "assistantStream": true,
                        "maxMessages": 100,
                    }
                }),
            )
            .await?;

        let (snapshot_tx, snapshot_rx) = oneshot::channel::<Result<(), RuntimeError>>();
        let server_ref = Arc::clone(&self.server);
        let state_ref = Arc::clone(&self.state);
        let events_tx = self.events_tx.clone();
        let sid = session_id.to_string();

        let task = tokio::spawn(async move {
            let mut snapshot_tx = Some(snapshot_tx);
            let mut snapshot_done = false;
            let mut buffered_frames: Vec<Value> = Vec::new();

            while let Some(ev) = stream_rx.recv().await {
                match ev {
                    DshStreamEvent::Item(frame) => {
                        let frame_type = frame.get("type").and_then(Value::as_str).unwrap_or("");

                        if frame_type == "snapshot" && !snapshot_done {
                            apply_follow_snapshot(
                                &server_ref,
                                &state_ref,
                                &events_tx,
                                &sid,
                                &frame,
                            );

                            snapshot_done = true;

                            if let Some(tx) = snapshot_tx.take() {
                                let _ = tx.send(Ok(()));
                            }

                            for queued in buffered_frames.drain(..) {
                                handle_live_follow_frame(&state_ref, &events_tx, &queued);
                            }

                            continue;
                        }

                        if !snapshot_done {
                            buffered_frames.push(frame);

                            continue;
                        }

                        handle_live_follow_frame(&state_ref, &events_tx, &frame);
                    }
                    DshStreamEvent::Error(err) => {
                        let runtime_err = err.to_runtime_error();

                        if let Some(tx) = snapshot_tx.take() {
                            let _ = tx.send(Err(runtime_err));
                        } else {
                            fail_active_turn(&state_ref, runtime_err);
                        }

                        break;
                    }
                    DshStreamEvent::End => {
                        if let Some(tx) = snapshot_tx.take() {
                            let _ = tx.send(Err(RuntimeError::internal(
                                "DSH session/follow stream closed before snapshot",
                            )));
                        }

                        break;
                    }
                }
            }
        });

        *self.follow_stream.lock() = Some(stream_handle);
        *self.follow_task.lock() = Some(task);

        match timeout(FOLLOW_SNAPSHOT_TIMEOUT, snapshot_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(RuntimeError::internal(
                "DSH session/follow task terminated before snapshot",
            )),
            Err(_) => Err(RuntimeError::internal(
                "Timed out waiting for DSH session/follow snapshot",
            )),
        }
    }

    async fn fetch_commands_and_skills(&self, session_id: &str) -> Vec<SlashCommand> {
        let commands_val = self
            .server
            .call("commands/list", json!({ "agentId": session_id }))
            .await
            .ok();

        let skills_val = self
            .server
            .call(
                "skills/list",
                json!({ "request": { "sessionId": session_id } }),
            )
            .await
            .ok();

        let commands =
            normalize_dsh_commands_and_skills(commands_val.as_ref(), skills_val.as_ref());

        {
            let mut guard = self.state.lock();

            guard.registered_commands.clear();

            for cmd in &commands {
                if cmd.kind == SlashCommandKind::Command {
                    guard
                        .registered_commands
                        .insert(cmd.name.to_ascii_lowercase());
                }
            }
        }

        commands
    }

    async fn execute_slash_command(
        &self,
        session_id: &str,
        line: &str,
    ) -> Result<Option<String>, RuntimeError> {
        let response = self
            .server
            .call(
                "commands/execute",
                json!({
                    "agentId": session_id,
                    "line": line,
                    "submittedAttachments": [],
                }),
            )
            .await
            .map_err(|err| err.to_runtime_error())?;

        if response.is_null() {
            return Err(RuntimeError::unsupported(format!(
                "DeepSeek Harness did not recognize command '{line}'"
            )));
        }

        if response
            .get("result")
            .and_then(|r| r.get("kind"))
            .and_then(Value::as_str)
            == Some("error")
        {
            let text = response
                .get("result")
                .and_then(|r| r.get("text"))
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .unwrap_or("Command execution failed");

            return Err(RuntimeError::invalid_request(text));
        }

        let output_text = response
            .get("result")
            .and_then(|r| r.get("text").or_else(|| r.get("message")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string);

        Ok(output_text)
    }

    async fn execute_mode_command(&self, session_id: &str, line: &str) -> Result<(), RuntimeError> {
        let _ = self.execute_slash_command(session_id, line).await?;

        Ok(())
    }

    async fn apply_mode_change(
        &self,
        session_id: &str,
        mode_id: &str,
    ) -> Result<Vec<ChatConfigOption>, RuntimeError> {
        let normalized = mode_id.trim();

        if normalized.is_empty() {
            return Err(RuntimeError::invalid_request(
                "Mode identifier cannot be empty",
            ));
        }

        if normalized == DSH_CUSTOM_MODE_ID {
            return Err(RuntimeError::invalid_request(
                "Custom permission mode cannot be selected directly",
            ));
        }

        let (allow_bypass, currently_in_plan, current_perm_value) = {
            let guard = self.state.lock();

            (
                guard.config.allow_bypass_permissions,
                guard.config.plan.active || guard.config.plan.pending,
                guard
                    .config
                    .permissions
                    .as_ref()
                    .map(|p| p.current_value.clone()),
            )
        };

        if !allow_bypass && normalized == DSH_BYPASS_MODE_ID {
            return Err(RuntimeError::invalid_request(
                "Full Access mode is disabled for this DeepSeek Harness provider",
            ));
        }

        if normalized == DSH_PLAN_MODE_ID {
            self.execute_mode_command(session_id, "/plan").await?;

            let mut guard = self.state.lock();

            guard.config.plan.pending = true;
            guard.config.fallback_mode_id = DSH_PLAN_MODE_ID.to_string();

            return Ok(build_dsh_config_options(&guard.config));
        }

        if currently_in_plan {
            self.execute_mode_command(session_id, "/plan off").await?;
        }

        if current_perm_value.as_deref() != Some(normalized) {
            self.execute_mode_command(session_id, &format!("/permission {normalized}"))
                .await?;
        }

        let mut guard = self.state.lock();

        guard.config.plan = DshPlanProjection {
            active: false,
            pending: false,
        };

        if let Some(perms) = guard.config.permissions.as_mut() {
            perms.current_value = normalized.to_string();
        }

        guard.config.fallback_mode_id = normalized.to_string();

        Ok(build_dsh_config_options(&guard.config))
    }

    async fn select_model_remote(
        &self,
        session_id: &str,
        model_slug: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<Vec<ChatConfigOption>, RuntimeError> {
        let trimmed = model_slug.trim();

        if trimmed.is_empty() {
            return Err(RuntimeError::invalid_request("Model id cannot be empty"));
        }

        let fallback_provider = self
            .state
            .lock()
            .config
            .catalog
            .as_ref()
            .map(|c| c.default.provider.clone())
            .unwrap_or_else(|| DSH_DEFAULT_PROVIDER_ID.to_string());

        let (provider, model) = decode_dsh_model_slug(trimmed, &fallback_provider);

        let mut req = Map::new();

        req.insert(
            "sessionId".to_string(),
            Value::String(session_id.to_string()),
        );

        req.insert("provider".to_string(), Value::String(provider.clone()));
        req.insert("model".to_string(), Value::String(model.clone()));

        if let Some(effort) = reasoning_effort.filter(|v| !v.trim().is_empty()) {
            req.insert(
                "reasoningEffort".to_string(),
                Value::String(effort.to_string()),
            );
        }

        let response = self
            .server
            .call(
                "session/selectModel",
                json!({ "request": Value::Object(req) }),
            )
            .await
            .map_err(|err| err.to_runtime_error())?;

        let mut guard = self.state.lock();

        if let Some(selected) = response.get("selected").and_then(parse_dsh_model_selection) {
            guard.config.current_model_slug =
                Some(encode_dsh_model_slug(&selected.provider, &selected.model));

            guard.config.current_effort = selected.reasoning_effort;
        } else {
            guard.config.current_model_slug = Some(encode_dsh_model_slug(&provider, &model));
            guard.config.current_effort = reasoning_effort.map(str::to_string);
        }

        Ok(build_dsh_config_options(&guard.config))
    }
}

impl AgentClient for DshClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
        Box::pin(async move {
            let catalog = self.server.ensure_ready().await?;

            {
                let mut guard = self.state.lock();

                if guard.closed {
                    return Err(RuntimeError::not_ready("DeepSeek Harness client is closed"));
                }

                guard.initialized = true;
                guard.config.permission_catalog = catalog.permissions.clone();

                if let Some(ref model_cat) = catalog.models {
                    if guard.config.current_model_slug.is_none() {
                        guard.config.current_model_slug = Some(encode_dsh_model_slug(
                            &model_cat.default.provider,
                            &model_cat.default.model,
                        ));

                        guard.config.current_effort = model_cat.default.reasoning_effort.clone();
                    }

                    guard.config.catalog = Some(model_cat.clone());
                }
            }

            Ok(InitializeOutcome {
                agent_name: Some("dsh".to_string()),
                agent_version: catalog.agent_version,
                capabilities: ClientCapabilities {
                    supports_images: true,
                    supports_load: true,
                    supports_resume: true,
                    supports_fork: true,
                    supports_list: true,
                    supports_additional_dirs: false,
                    supports_rewind_conversation: false,
                    supports_rewind_files: false,
                    steering_mode: Some(SteeringMode::Extension),
                },
            })
        })
    }

    fn start_chat(
        &self,
        cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let created = self
                .server
                .call("session/create", json!({ "request": { "cwd": cwd } }))
                .await
                .map_err(|err| err.to_runtime_error())?;

            let session_id = created
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| RuntimeError::internal("DSH session/create missing sessionId"))?
                .to_string();

            self.bind_session_route(&session_id);

            if let Err(error) = self.attach_follow_stream(&session_id).await {
                self.server
                    .unregister_session(&session_id, self.subscriber_id);

                self.state.lock().active_session_id = None;

                return Err(error);
            }

            let commands = self.fetch_commands_and_skills(&session_id).await;
            let config_options = build_dsh_config_options(&self.state.lock().config);

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(session_id),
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
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let session_id = external_chat_id.as_str().to_string();

            self.bind_session_route(&session_id);

            if let Err(error) = self.attach_follow_stream(&session_id).await {
                self.server
                    .unregister_session(&session_id, self.subscriber_id);

                self.state.lock().active_session_id = None;

                return Err(error);
            }

            let commands = self.fetch_commands_and_skills(&session_id).await;
            let config_options = build_dsh_config_options(&self.state.lock().config);

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(session_id),
                config_options,
                commands,
            })
        })
    }

    fn fork_chat(
        &self,
        source_external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let forked = self
                .server
                .call(
                    "session/fork",
                    json!({
                        "request": {
                            "sessionId": source_external_chat_id.as_str(),
                        }
                    }),
                )
                .await
                .map_err(|err| err.to_runtime_error())?;

            let session_id = forked
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| RuntimeError::internal("DSH session/fork missing sessionId"))?
                .to_string();

            self.bind_session_route(&session_id);

            if let Err(error) = self.attach_follow_stream(&session_id).await {
                self.server
                    .unregister_session(&session_id, self.subscriber_id);

                self.state.lock().active_session_id = None;

                return Err(error);
            }

            let commands = self.fetch_commands_and_skills(&session_id).await;
            let config_options = build_dsh_config_options(&self.state.lock().config);

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(session_id),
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

            let response = self
                .server
                .call("session/list", json!({ "request": {} }))
                .await
                .map_err(|err| err.to_runtime_error())?;

            let items = response
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let filter_cwd = cwd.as_deref().map(str::trim).filter(|val| !val.is_empty());

            let listed = items
                .iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;

                    if obj.get("origin").and_then(Value::as_str) == Some("subagent") {
                        return None;
                    }

                    let sid = obj.get("sessionId")?.as_str()?.trim();

                    if sid.is_empty() {
                        return None;
                    }

                    let item_cwd = obj
                        .get("cwd")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string);

                    if let Some(target_dir) = filter_cwd
                        && item_cwd.as_deref() != Some(target_dir)
                    {
                        return None;
                    }

                    let title = obj
                        .get("projections")
                        .and_then(|p| p.get("values"))
                        .and_then(extract_dsh_session_title);

                    let updated_at_ms = obj.get("updatedAt").and_then(Value::as_u64);

                    Some(ListedExternalChat {
                        external_chat_id: ExternalChatId::from(sid),
                        cwd: item_cwd,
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
            self.require_initialized()?;

            let content = map_prompt_to_dsh_content(&submission);

            if content.is_empty() {
                return Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                });
            }

            let session_id = external_chat_id.as_str().to_string();

            // Intercept direct registered slash commands (e.g. /compact).
            if content.len() == 1
                && let Some(text) = content[0].get("text").and_then(Value::as_str)
            {
                let trimmed = text.trim();

                if let Some(after_slash) = trimmed.strip_prefix('/')
                    && let Some(cmd_token) = after_slash.split_whitespace().next()
                {
                    let lower = cmd_token.to_ascii_lowercase();
                    let is_registered = self.state.lock().registered_commands.contains(&lower);

                    if is_registered {
                        if let Some(output_text) =
                            self.execute_slash_command(&session_id, trimmed).await?
                        {
                            let _ = self
                                .events_tx
                                .send(ClientEvent::AssistantTextDelta { delta: output_text });
                        }

                        return Ok(PromptOutcome {
                            stop_reason: PromptStopReason::EndTurn,
                            usage: None,
                        });
                    }
                }
            }

            let (done_tx, mut done_rx) = oneshot::channel();

            {
                let mut guard = self.state.lock();

                if guard.closed {
                    return Err(RuntimeError::not_ready("DeepSeek Harness client is closed"));
                }

                if guard.active_turn.is_some() {
                    return Err(RuntimeError::busy(
                        "A turn is already in progress on this DeepSeek Harness session",
                    ));
                }

                guard.last_turn_usage = None;

                guard.active_turn = Some(ActiveDshTurn {
                    bound_turn: None,
                    request_sent: false,
                    cancel_requested: false,
                    done_tx: Some(done_tx),
                });
            }

            let request_id = Uuid::new_v4().to_string();

            let prompt_res = self
                .server
                .call(
                    "session/prompt",
                    json!({
                        "request": {
                            "requestId": request_id,
                            "sessionId": session_id,
                            "mode": "queue",
                            "content": content,
                        }
                    }),
                )
                .await;

            match prompt_res {
                Ok(_) => {
                    let should_cancel = {
                        let mut guard = self.state.lock();

                        if let Some(turn) = guard.active_turn.as_mut() {
                            turn.request_sent = true;

                            turn.cancel_requested
                        } else {
                            false
                        }
                    };

                    if should_cancel {
                        let _ = self
                            .server
                            .call(
                                "session/cancel",
                                json!({ "request": { "sessionId": session_id } }),
                            )
                            .await;
                    }
                }
                Err(rpc_err) => {
                    if let Ok(settled) = done_rx.try_recv() {
                        return settled;
                    }

                    let was_cancelled = {
                        let mut guard = self.state.lock();

                        let cancelled = guard
                            .active_turn
                            .as_ref()
                            .is_some_and(|turn| turn.cancel_requested);

                        guard.active_turn = None;

                        cancelled
                    };

                    if was_cancelled {
                        return Ok(PromptOutcome {
                            stop_reason: PromptStopReason::Cancelled,
                            usage: None,
                        });
                    }

                    return Err(map_prompt_rpc_error(rpc_err));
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
        external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async move {
            let should_call_remote = {
                let mut guard = self.state.lock();

                for (_, cancel_tx) in guard.pending_waterfalls.drain() {
                    let _ = cancel_tx.send(());
                }

                if let Some(turn) = guard.active_turn.as_mut() {
                    turn.cancel_requested = true;

                    turn.request_sent
                } else {
                    true
                }
            };

            if should_call_remote {
                let _ = self
                    .server
                    .call(
                        "session/cancel",
                        json!({
                            "request": { "sessionId": external_chat_id.as_str() }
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

            let options = self
                .apply_mode_change(external_chat_id.as_str(), &mode_id)
                .await?;

            let current_mode = resolve_effective_dsh_mode_id(&self.state.lock().config);

            let _ = self.events_tx.send(ClientEvent::ModeChanged {
                mode_id: current_mode,
            });

            let _ = self
                .events_tx
                .send(ClientEvent::ConfigOptionsUpdated(options));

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
            let session_id = external_chat_id.as_str();

            let options = match config_id.as_str() {
                "mode" => self.apply_mode_change(session_id, &value).await?,
                "model" => {
                    let next_effort = self.state.lock().config.current_effort.clone();

                    self.select_model_remote(session_id, &value, next_effort.as_deref())
                        .await?
                }
                "thought_level" | "reasoning_effort" | "effort" => {
                    let current_model = {
                        let guard = self.state.lock();

                        guard.config.current_model_slug.clone().or_else(|| {
                            guard.config.catalog.as_ref().map(|c| {
                                encode_dsh_model_slug(&c.default.provider, &c.default.model)
                            })
                        })
                    };

                    let Some(model_slug) = current_model else {
                        return Err(RuntimeError::invalid_request(
                            "Cannot set reasoning effort before a model is selected",
                        ));
                    };

                    self.select_model_remote(session_id, &model_slug, Some(value.trim()))
                        .await?
                }
                other => {
                    return Err(RuntimeError::unsupported(format!(
                        "Unsupported DeepSeek Harness config option '{other}'"
                    )));
                }
            };

            let _ = self
                .events_tx
                .send(ClientEvent::ConfigOptionsUpdated(options.clone()));

            if config_id == "mode" {
                let current_mode = resolve_effective_dsh_mode_id(&self.state.lock().config);

                let _ = self.events_tx.send(ClientEvent::ModeChanged {
                    mode_id: current_mode,
                });
            }

            Ok(options)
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

                if let Some(mut turn) = guard.active_turn.take()
                    && let Some(tx) = turn.done_tx.take()
                {
                    let _ = tx.send(Ok(PromptOutcome {
                        stop_reason: PromptStopReason::Cancelled,
                        usage: None,
                    }));
                }

                for (_, cancel_tx) in guard.pending_waterfalls.drain() {
                    let _ = cancel_tx.send(());
                }
            }

            if let Some(stream) = self.follow_stream.lock().take() {
                stream.cancel();
            }

            if let Some(handle) = self.follow_task.lock().take() {
                handle.abort();
            }

            if let Some(handle) = self.server_pump_handle.lock().take() {
                handle.abort();
            }

            self.server.detach_subscriber(self.subscriber_id);
        })
    }
}

fn spawn_server_message_pump(
    server: Arc<DshSharedServer>,
    state: Arc<Mutex<DshClientState>>,
    mut server_rx: mpsc::UnboundedReceiver<DshServerMessage>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(message) = server_rx.recv().await {
            match message {
                DshServerMessage::ProjectionUpdated { key, value, .. } => {
                    let (config_changed, options, mode_id) = {
                        let mut guard = state.lock();

                        if guard.closed {
                            continue;
                        }

                        let changed = guard.apply_projection_key(&key, &value);
                        let opts = changed.then(|| build_dsh_config_options(&guard.config));

                        let mode = (changed && matches!(key.as_str(), "permissions" | "plan"))
                            .then(|| resolve_effective_dsh_mode_id(&guard.config));

                        (changed, opts, mode)
                    };

                    if config_changed {
                        if let Some(opts) = options {
                            let _ = events_tx.send(ClientEvent::ConfigOptionsUpdated(opts));
                        }

                        if let Some(mode) = mode_id {
                            let _ = events_tx.send(ClientEvent::ModeChanged { mode_id: mode });
                        }

                        continue;
                    }

                    if key == "contextPressure"
                        && let Some(usage) = normalize_dsh_context_pressure(&value)
                    {
                        state.lock().last_turn_usage = Some(usage);

                        let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
                    } else if key == "todos" {
                        let steps = normalize_dsh_todos_to_plan(&value);
                        let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
                    }
                }
                DshServerMessage::JobsUpdated { jobs } => {
                    for job in &jobs {
                        if let Some(task) = normalize_dsh_job_view(job) {
                            let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(task));
                        }
                    }
                }
                DshServerMessage::ModelCatalogUpdated(catalog) => {
                    let options = {
                        let mut guard = state.lock();

                        guard.config.catalog = Some(catalog);

                        build_dsh_config_options(&guard.config)
                    };

                    let _ = events_tx.send(ClientEvent::ConfigOptionsUpdated(options));
                }
                DshServerMessage::PermissionCatalogUpdated(catalog) => {
                    let options = {
                        let mut guard = state.lock();

                        guard.config.permission_catalog = Some(catalog);

                        build_dsh_config_options(&guard.config)
                    };

                    let _ = events_tx.send(ClientEvent::ConfigOptionsUpdated(options));
                }
                DshServerMessage::CommandsChanged => {
                    let sid = state.lock().active_session_id.clone();

                    if let Some(session_id) = sid {
                        let srv = Arc::clone(&server);
                        let st = Arc::clone(&state);
                        let tx = events_tx.clone();

                        tokio::spawn(async move {
                            let cmds_val = srv
                                .call("commands/list", json!({ "agentId": session_id }))
                                .await
                                .ok();

                            let skills_val = srv
                                .call(
                                    "skills/list",
                                    json!({ "request": { "sessionId": session_id } }),
                                )
                                .await
                                .ok();

                            let commands = normalize_dsh_commands_and_skills(
                                cmds_val.as_ref(),
                                skills_val.as_ref(),
                            );

                            {
                                let mut guard = st.lock();

                                guard.registered_commands.clear();

                                for cmd in &commands {
                                    if cmd.kind == SlashCommandKind::Command {
                                        guard
                                            .registered_commands
                                            .insert(cmd.name.to_ascii_lowercase());
                                    }
                                }
                            }

                            let _ = tx.send(ClientEvent::CommandsUpdated(commands));
                        });
                    }
                }
                DshServerMessage::SessionError { message } => {
                    tracing::warn!(message, "DSH session reported error event");
                }
                DshServerMessage::WaterfallRequest {
                    event,
                    event_id,
                    request,
                } => {
                    handle_waterfall_request(
                        &server, &state, &events_tx, &event, event_id, &request,
                    );
                }
                DshServerMessage::WaterfallCancelled { event_id } => {
                    if let Some(cancel_tx) = state.lock().pending_waterfalls.remove(&event_id) {
                        let _ = cancel_tx.send(());
                    }
                }
                DshServerMessage::ServerClosed { reason } => {
                    let should_emit = {
                        let mut guard = state.lock();

                        if let Some(mut turn) = guard.active_turn.take()
                            && let Some(tx) = turn.done_tx.take()
                        {
                            let _ = tx.send(Err(RuntimeError::not_ready(reason.clone())));
                        }

                        for (_, cancel_tx) in guard.pending_waterfalls.drain() {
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

fn handle_waterfall_request(
    server: &Arc<DshSharedServer>,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    event: &str,
    event_id: String,
    request: &Value,
) {
    let cached_tool = request
        .get("callId")
        .and_then(Value::as_str)
        .and_then(|cid| state.lock().tool_calls_by_id.get(cid).cloned());

    match normalize_dsh_waterfall_request(event, &event_id, request, cached_tool.as_ref()) {
        DshNormalizedWaterfall::Approval(prompt) => {
            let (resp_tx, resp_rx) = oneshot::channel::<PermissionDecision>();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            state
                .lock()
                .pending_waterfalls
                .insert(event_id.clone(), cancel_tx);

            if events_tx
                .send(ClientEvent::PermissionRequested {
                    prompt,
                    responder: resp_tx,
                })
                .is_err()
            {
                state.lock().pending_waterfalls.remove(&event_id);

                let srv = Arc::clone(server);

                tokio::spawn(async move {
                    srv.send_waterfall_result(
                        &event_id,
                        build_dsh_approval_outcome(PermissionDecision::Cancelled),
                    )
                    .await;
                });

                return;
            }

            let srv = Arc::clone(server);
            let st = Arc::clone(state);

            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel_rx => {}

                    res = resp_rx => {
                        st.lock().pending_waterfalls.remove(&event_id);

                        let decision = res.unwrap_or(PermissionDecision::Cancelled);

                        srv.send_waterfall_result(&event_id, build_dsh_approval_outcome(decision))
                            .await;
                    }
                }
            });
        }
        DshNormalizedWaterfall::UserQuestions { prompt, specs } => {
            let (resp_tx, resp_rx) = oneshot::channel::<QuestionDecision>();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            state
                .lock()
                .pending_waterfalls
                .insert(event_id.clone(), cancel_tx);

            if events_tx
                .send(ClientEvent::QuestionRequested {
                    prompt,
                    responder: resp_tx,
                })
                .is_err()
            {
                state.lock().pending_waterfalls.remove(&event_id);

                let srv = Arc::clone(server);

                tokio::spawn(async move {
                    srv.send_waterfall_result(
                        &event_id,
                        build_dsh_user_question_outcome(QuestionDecision::Cancelled, &specs),
                    )
                    .await;
                });

                return;
            }

            let srv = Arc::clone(server);
            let st = Arc::clone(state);

            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel_rx => {}

                    res = resp_rx => {
                        st.lock().pending_waterfalls.remove(&event_id);

                        let decision = res.unwrap_or(QuestionDecision::Cancelled);
                        let outcome = build_dsh_user_question_outcome(decision, &specs);

                        srv.send_waterfall_result(&event_id, outcome).await;
                    }
                }
            });
        }
        DshNormalizedWaterfall::Unsupported => {
            let srv = Arc::clone(server);

            tokio::spawn(async move {
                srv.send_waterfall_result(&event_id, json!({ "kind": "next" }))
                    .await;
            });
        }
    }
}

fn apply_follow_snapshot(
    server: &Arc<DshSharedServer>,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    session_id: &str,
    snapshot: &Value,
) {
    let mut merged = server
        .get_session_projections(session_id)
        .unwrap_or_default();

    if let Some(snap_proj) = snapshot
        .get("projections")
        .and_then(|p| p.get("values"))
        .and_then(Value::as_object)
    {
        for (k, v) in snap_proj {
            merged.insert(k.clone(), v.clone());
        }
    }

    let (usage, plan) = {
        let mut guard = state.lock();

        for (key, value) in &merged {
            guard.apply_projection_key(key, value);
        }

        if let Some(records) = snapshot.get("records").and_then(Value::as_array) {
            for entry in records {
                if let Some(event) = entry.get("event")
                    && event.get("type").and_then(Value::as_str) == Some("tool/call")
                    && let Some(data) = event.get("data").and_then(Value::as_object)
                    && let (Some(cid), Some(name)) = (
                        data.get("callId").and_then(Value::as_str),
                        data.get("name").and_then(Value::as_str),
                    )
                {
                    let raw_args = data.get("arguments").and_then(Value::as_str).unwrap_or("");

                    guard.cache_tool_call(normalize_dsh_tool_call(cid, name, raw_args));
                }
            }
        }

        let usage = merged
            .get("contextPressure")
            .and_then(normalize_dsh_context_pressure);

        let plan = merged.get("todos").map(normalize_dsh_todos_to_plan);

        if let Some(u) = usage {
            guard.last_turn_usage = Some(u);
        }

        (usage, plan)
    };

    if let Some(u) = usage {
        let _ = events_tx.send(ClientEvent::UsageUpdated(u));
    }

    if let Some(steps) = plan
        && !steps.is_empty()
    {
        let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
    }

    if let Some(active_stream) = snapshot
        .get("assistantStream")
        .and_then(|s| s.get("activeAttempt"))
        .and_then(|a| a.get("stream"))
        .and_then(Value::as_array)
    {
        for update in extract_assistant_stream_record_updates(active_stream) {
            let _ = events_tx.send(update);
        }
    }

    for job in server.get_session_jobs(session_id) {
        if let Some(task) = normalize_dsh_job_view(&job) {
            let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(task));
        }
    }
}

fn handle_live_follow_frame(
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    frame: &Value,
) {
    match frame.get("type").and_then(Value::as_str) {
        Some("assistant-stream") => {
            if let Some(inner) = frame.get("frame").and_then(Value::as_object) {
                handle_assistant_stream_frame(state, events_tx, inner);
            }
        }
        Some("event") => {
            if let Some(event) = frame.get("event").and_then(Value::as_object) {
                handle_session_event(state, events_tx, event);
            }
        }
        _ => {}
    }
}

fn handle_assistant_stream_frame(
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    frame: &Map<String, Value>,
) {
    match frame.get("type").and_then(Value::as_str) {
        Some("chunk") => {
            let Some(chunk) = frame.get("chunk").and_then(Value::as_object) else {
                return;
            };

            let chunk_type = chunk.get("type").and_then(Value::as_str);

            let text = chunk
                .get("text")
                .and_then(Value::as_str)
                .filter(|val| !val.is_empty());

            if let Some(delta) = text {
                if chunk_type == Some("text-delta") {
                    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                        delta: delta.to_string(),
                    });
                } else if chunk_type == Some("reasoning-delta") {
                    let _ = events_tx.send(ClientEvent::ThoughtTextDelta {
                        delta: delta.to_string(),
                    });
                }
            }
        }
        Some("end") => {
            if let Some(outcome) = frame.get("outcome").and_then(Value::as_object)
                && outcome.get("kind").and_then(Value::as_str) == Some("committed")
                && outcome.get("eventType").and_then(Value::as_str) == Some("assistant/message")
                && let Some(seq) = outcome.get("seq").and_then(Value::as_i64)
            {
                state.lock().record_streamed_seq(seq);
            }
        }
        _ => {}
    }
}

fn handle_session_event(
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    event: &Map<String, Value>,
) {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let seq = event.get("seq").and_then(Value::as_i64).unwrap_or(0);
    let data = event.get("data");

    match event_type {
        "turn/start" => {
            if let Some(turn_num) = data.and_then(|d| d.get("turn")).and_then(Value::as_i64) {
                let mut guard = state.lock();

                if let Some(turn) = guard.active_turn.as_mut()
                    && turn.bound_turn.is_none()
                {
                    turn.bound_turn = Some(turn_num);
                }
            }
        }
        "turn/end" => {
            let turn_num = data.and_then(|d| d.get("turn")).and_then(Value::as_i64);
            let reason = data.and_then(|d| d.get("reason"));

            let (finished, usage) = {
                let mut guard = state.lock();

                let matches_turn = guard.active_turn.as_ref().is_some_and(|turn| {
                    turn.bound_turn.is_none() || turn_num.is_none() || turn.bound_turn == turn_num
                });

                if !matches_turn {
                    return;
                }

                for (_, cancel_tx) in guard.pending_waterfalls.drain() {
                    let _ = cancel_tx.send(());
                }

                (guard.active_turn.take(), guard.last_turn_usage)
            };

            if let Some(mut turn) = finished
                && let Some(tx) = turn.done_tx.take()
            {
                let result = map_turn_end_reason(reason, usage);
                let _ = tx.send(result);
            }
        }
        "assistant/message" => {
            let already_streamed = state.lock().streamed_message_seqs.contains(&seq);

            if !already_streamed
                && let Some(content) = data
                    .and_then(|d| d.get("message"))
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
            {
                for block in content {
                    let Some(obj) = block.as_object() else {
                        continue;
                    };

                    let block_type = obj.get("type").and_then(Value::as_str);

                    if let Some(image) = extract_inline_image_from_block(Some(block)) {
                        let _ = events_tx.send(ClientEvent::AssistantImage(image));
                    } else if let Some(text) = obj
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty())
                    {
                        if block_type == Some("reasoning") {
                            let _ = events_tx.send(ClientEvent::ThoughtTextDelta {
                                delta: text.to_string(),
                            });
                        } else if block_type == Some("text") {
                            let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                                delta: text.to_string(),
                            });
                        }
                    }
                }
            }

            if let Some(sample) = data.and_then(extract_dsh_assistant_usage_metrics) {
                let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
            }
        }
        "tool/call" => {
            if let Some(obj) = data.and_then(Value::as_object)
                && let (Some(call_id), Some(name)) = (
                    obj.get("callId").and_then(Value::as_str),
                    obj.get("name").and_then(Value::as_str),
                )
            {
                let raw_args = obj.get("arguments").and_then(Value::as_str).unwrap_or("");
                let parsed = normalize_dsh_tool_call(call_id, name, raw_args);

                state.lock().cache_tool_call(parsed.clone());

                let _ = events_tx.send(ClientEvent::ToolCallStarted {
                    tool_call_id: ToolCallId::from(parsed.call_id),
                    name: parsed.name,
                    title: parsed.title,
                    tool_kind: parsed.tool_kind,
                    status: ToolCallStatus::InProgress,
                    locations: parsed.locations,
                });
            }
        }
        "tool/result" => {
            let is_replace = event
                .get("surfaceOp")
                .and_then(|op| op.get("op"))
                .and_then(Value::as_str)
                == Some("replace");

            if is_replace {
                return;
            }

            let Some(data_val) = data else {
                return;
            };

            let cached_name = extract_dsh_tool_result_call_id(data_val).and_then(|cid| {
                state
                    .lock()
                    .tool_calls_by_id
                    .get(&cid)
                    .map(|tc| tc.name.clone())
            });

            if let Some(patch) = extract_dsh_tool_result_patch(data_val, cached_name.as_deref()) {
                let _ = events_tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                    tool_call_id: ToolCallId::from(patch.tool_call_id),
                    name: cached_name,
                    title: None,
                    tool_kind: None,
                    status: Some(patch.status),
                    locations: Vec::new(),
                    diffs: patch.diffs,
                    images: patch.images,
                    output_text: patch.output_text,
                    exit_code: patch.exit_code,
                }));
            }
        }
        "todo/write" => {
            if let Some(todos) = data.and_then(|d| d.get("todos")) {
                let steps = normalize_dsh_todos_to_plan(todos);
                let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
            }
        }
        "job/registered" | "job/settled" => {
            if let Some(obj) = data.and_then(Value::as_object)
                && let Some(job_id) = obj
                    .get("jobId")
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
            {
                let status = if event_type == "job/registered" {
                    BackgroundTaskStatus::Running
                } else {
                    match obj.get("status").and_then(Value::as_str) {
                        Some("completed") => BackgroundTaskStatus::Completed,
                        Some("killed") => BackgroundTaskStatus::Stopped,
                        Some("failed") => BackgroundTaskStatus::Failed,
                        _ => BackgroundTaskStatus::Unknown,
                    }
                };

                let is_active = status == BackgroundTaskStatus::Running;

                let task = BackgroundTask {
                    task_id: BackgroundTaskId::from(job_id),
                    group_id: "default".to_string(),
                    turn: 0,
                    task_kind: BackgroundTaskKind::Command,
                    label: obj
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("Background job")
                        .to_string(),
                    command: None,
                    cwd: None,
                    status,
                    started_at_ms: obj.get("startedAt").and_then(Value::as_u64).unwrap_or(0),
                    settled_at_ms: obj.get("finishedAt").and_then(Value::as_u64),
                    duration_ms: None,
                    exit_code: None,
                    progress: None,
                    summary: obj
                        .get("detail")
                        .and_then(Value::as_str)
                        .filter(|_| status != BackgroundTaskStatus::Failed)
                        .map(str::to_string),
                    error: obj
                        .get("detail")
                        .and_then(Value::as_str)
                        .filter(|_| status == BackgroundTaskStatus::Failed)
                        .map(str::to_string),
                    output_preview: None,
                    output_file: None,
                    resource_links: None,
                    parent_tool_call_id: None,
                    parent_subagent_id: None,
                    can_stop: Some(is_active),
                    has_output: Some(true),
                    is_daemon: None,
                };

                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(task));
            }
        }
        _ => {}
    }
}

fn fail_active_turn(state: &Arc<Mutex<DshClientState>>, error: RuntimeError) {
    let finished = state.lock().active_turn.take();

    if let Some(mut turn) = finished
        && let Some(tx) = turn.done_tx.take()
    {
        let _ = tx.send(Err(error));
    }
}

fn map_turn_end_reason(
    reason: Option<&Value>,
    usage: Option<ContextUsage>,
) -> Result<PromptOutcome, RuntimeError> {
    let kind = reason
        .and_then(|r| r.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("completed");

    match kind {
        "completed" | "forked" | "blocked" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::EndTurn,
            usage,
        }),
        "aborted" | "interrupted" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Cancelled,
            usage,
        }),
        "max-tokens" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::MaxTokens,
            usage,
        }),
        "error" => {
            let msg = reason
                .and_then(|r| r.get("error"))
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("DeepSeek Harness turn failed");

            if is_dsh_auth_error(msg) {
                Err(RuntimeError::auth_required(msg))
            } else {
                Err(RuntimeError::internal(msg))
            }
        }
        _ => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Other,
            usage,
        }),
    }
}

fn map_prompt_rpc_error(error: DshRpcError) -> RuntimeError {
    if error.code == "session/attachment-invalid" {
        return RuntimeError::invalid_request(error.message);
    }

    if is_dsh_auth_error(&error.message) {
        return RuntimeError::auth_required(error.message);
    }

    error.to_runtime_error()
}
