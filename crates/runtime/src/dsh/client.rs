use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ChatConfigOption, ContextUsage,
    SlashCommand, SlashCommandKind, SteeringMode, SubagentStatus, SubagentStopOutcome,
    ToolCallStatus,
};
use nmd_protocol::id::{BackgroundTaskId, ExternalChatId, SubagentId, ToolCallId};
use nmd_protocol::mcp::McpServerConfig;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use crate::active_chat::now_ms;
use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    InlineImageSource, ListedExternalChat, LoadedSubagentHistory, PermissionDecision,
    PromptOutcome, PromptStopReason, PromptSubmission, QuestionDecision, SubagentDelta,
    ToolCallUpdateData, TranscriptEvent, extract_inline_image_from_block, normalize_chat_title,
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
const MAX_DSH_SUBAGENTS: usize = 128;
const MAX_DSH_SUBAGENT_DEPTH: usize = 8;
const MAX_CONCURRENT_CHILD_FOLLOWS: usize = 16;
const DSH_SUBAGENT_DISCOVERY_DEBOUNCE: Duration = Duration::from_millis(250);
const MAX_DSH_HISTORY_PAGES: usize = 50;
const MAX_DSH_SUMMARY_CHARS: usize = 4_000;

struct ChildFollowEntry {
    stream: Option<DshStreamHandle>,
    task: Option<JoinHandle<()>>,
}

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
    child_parent_sessions: HashMap<String, String>,
    known_child_sessions: HashSet<String>,
    child_follows: HashMap<String, ChildFollowEntry>,
    discovery_task: Option<JoinHandle<()>>,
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
            child_parent_sessions: HashMap::new(),
            known_child_sessions: HashSet::new(),
            child_follows: HashMap::new(),
            discovery_task: None,
        }));

        let server_pump_handle = spawn_server_message_pump(
            Arc::clone(&server),
            subscriber_id,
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
        let subscriber_id = self.subscriber_id;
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
                                handle_live_follow_frame(
                                    &server_ref,
                                    subscriber_id,
                                    &state_ref,
                                    &events_tx,
                                    &queued,
                                );
                            }

                            continue;
                        }

                        if !snapshot_done {
                            buffered_frames.push(frame);

                            continue;
                        }

                        handle_live_follow_frame(
                            &server_ref,
                            subscriber_id,
                            &state_ref,
                            &events_tx,
                            &frame,
                        );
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

            schedule_subagent_discovery(
                &self.server,
                self.subscriber_id,
                &self.state,
                &self.events_tx,
            );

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
                        let output_text = self.execute_slash_command(&session_id, trimmed).await?;

                        if lower == "compact" {
                            let _ = self.events_tx.send(ClientEvent::ContextCompacted {
                                message: output_text,
                            });
                        } else if let Some(output_text) = output_text {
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

    fn stop_subagent(
        &self,
        _external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, RuntimeError>> {
        Box::pin(async move {
            self.require_initialized()?;

            match self
                .server
                .call(
                    "session/cancel",
                    json!({ "request": { "sessionId": subagent_id.as_str() } }),
                )
                .await
            {
                Ok(_) => Ok(SubagentStopOutcome::Stopped),
                Err(err) => {
                    let lower = err.message.to_ascii_lowercase();

                    if lower.contains("not found")
                        || lower.contains("not running")
                        || lower.contains("idle")
                        || lower.contains("already")
                    {
                        Ok(SubagentStopOutcome::NotRunning)
                    } else {
                        Err(err.to_runtime_error())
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

            let sid = subagent_id.as_str().to_string();

            let mut all_records: Vec<Value> = Vec::new();
            let mut after_seq: Option<i64> = None;

            for _ in 0..MAX_DSH_HISTORY_PAGES {
                let mut req = Map::new();

                req.insert("sessionId".to_string(), Value::String(sid.clone()));
                req.insert("limit".to_string(), json!(200));

                if let Some(seq) = after_seq {
                    req.insert("afterSeq".to_string(), json!(seq));
                }

                let response = match self
                    .server
                    .call("session/events", json!({ "request": Value::Object(req) }))
                    .await
                {
                    Ok(val) => val,
                    Err(_) => break,
                };

                let page_items = response
                    .get("events")
                    .or_else(|| response.get("records"))
                    .or_else(|| response.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();

                if page_items.is_empty() {
                    break;
                }

                let mut max_seq_in_page = after_seq;

                for record in &page_items {
                    if let Some(seq) = record
                        .get("seq")
                        .or_else(|| record.get("event").and_then(|e| e.get("seq")))
                        .and_then(Value::as_i64)
                    {
                        max_seq_in_page = Some(max_seq_in_page.map_or(seq, |prev| prev.max(seq)));
                    }
                }

                let has_more = response
                    .get("hasMore")
                    .or_else(|| response.get("has_more"))
                    .and_then(Value::as_bool)
                    .unwrap_or(page_items.len() >= 200);

                all_records.extend(page_items);

                if !has_more || max_seq_in_page == after_seq {
                    break;
                }

                after_seq = max_seq_in_page;
            }

            let projections = self.server.get_session_projections(&sid);

            Ok(normalize_dsh_subagent_history(
                &subagent_id,
                &all_records,
                projections.as_ref(),
            ))
        })
    }

    fn rename_session(&self, external_chat_id: ExternalChatId, title: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let trimmed = normalize_chat_title(&title);

            if trimmed.is_empty() {
                return;
            }

            let session_id = {
                let guard = self.state.lock();

                if guard.closed || !guard.initialized {
                    return;
                }

                guard
                    .active_session_id
                    .clone()
                    .unwrap_or_else(|| external_chat_id.as_str().to_string())
            };

            if let Err(error) = self
                .server
                .call(
                    "session/rename",
                    json!({
                        "request": {
                            "sessionId": session_id,
                            "title": trimmed,
                        }
                    }),
                )
                .await
            {
                tracing::debug!(
                    error = %error.message,
                    session_id = %session_id,
                    "DSH session/rename failed"
                );
            }
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let (child_entries, discovery_task) = {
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

                let entries: Vec<ChildFollowEntry> = guard
                    .child_follows
                    .drain()
                    .map(|(_, entry)| entry)
                    .collect();

                (entries, guard.discovery_task.take())
            };

            if let Some(handle) = discovery_task {
                handle.abort();
            }

            for entry in child_entries {
                if let Some(stream) = entry.stream {
                    stream.cancel();
                }

                if let Some(task) = entry.task {
                    task.abort();
                }
            }

            self.server.unregister_child_sessions(self.subscriber_id);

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
    subscriber_id: u64,
    state: Arc<Mutex<DshClientState>>,
    mut server_rx: mpsc::UnboundedReceiver<DshServerMessage>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(message) = server_rx.recv().await {
            match message {
                DshServerMessage::ProjectionUpdated {
                    session_id,
                    key,
                    value,
                    ..
                } => {
                    let is_child = {
                        let guard = state.lock();

                        if guard.closed {
                            continue;
                        }

                        guard.active_session_id.as_deref() != Some(session_id.as_str())
                    };

                    if is_child {
                        handle_child_projection_update(
                            &state,
                            &events_tx,
                            &session_id,
                            &key,
                            &value,
                        );

                        continue;
                    }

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
                    } else if matches!(key.as_str(), "sessionTitle" | "title") {
                        let mut map = Map::new();

                        map.insert(key, value);

                        if let Some(title) = extract_dsh_session_title(&Value::Object(map)) {
                            let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                                title: Some(title),
                                updated_at_ms: None,
                            });
                        }
                    }
                }
                DshServerMessage::SessionStatusUpdated { session_id, status } => {
                    let (is_main, is_known_child, parent_subagent_id) = {
                        let guard = state.lock();

                        let is_main =
                            guard.active_session_id.as_deref() == Some(session_id.as_str());

                        let is_known_child = guard.known_child_sessions.contains(&session_id);
                        let parent = resolve_dsh_parent_subagent(&guard, &session_id);

                        (is_main, is_known_child, parent)
                    };

                    if is_main {
                        continue;
                    }

                    if is_known_child {
                        if let Some(mapped) = map_dsh_session_status(&status) {
                            let is_terminal = mapped.is_terminal();

                            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                                subagent_id: SubagentId::from(session_id.as_str()),
                                parent_subagent_id,
                                status: Some(mapped),
                                settled_at_ms: is_terminal.then(now_ms),
                                current_operation: is_terminal.then_some(None),
                                can_stop: Some(mapped.is_active()),
                                has_transcript: Some(true),
                                ..SubagentDelta::default()
                            }));
                        }
                    } else if status.eq_ignore_ascii_case("running") {
                        schedule_subagent_discovery(&server, subscriber_id, &state, &events_tx);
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
                DshServerMessage::SessionError {
                    session_id,
                    message,
                } => {
                    let child_parent = {
                        let guard = state.lock();

                        (guard.active_session_id.as_deref() != Some(session_id.as_str())
                            && guard.known_child_sessions.contains(&session_id))
                        .then(|| resolve_dsh_parent_subagent(&guard, &session_id))
                    };

                    if let Some(parent_subagent_id) = child_parent {
                        let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                            subagent_id: SubagentId::from(session_id.as_str()),
                            parent_subagent_id,
                            status: Some(SubagentStatus::Failed),
                            settled_at_ms: Some(now_ms()),
                            current_operation: Some(None),
                            error: Some(message),
                            can_stop: Some(false),
                            has_transcript: Some(true),
                            ..SubagentDelta::default()
                        }));
                    } else {
                        tracing::warn!(message, "DSH session reported error event");
                    }
                }
                DshServerMessage::WaterfallRequest {
                    agent_id,
                    event,
                    event_id,
                    request,
                } => {
                    handle_waterfall_request(
                        &server, &state, &events_tx, &agent_id, &event, event_id, &request,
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
    agent_id: &str,
    event: &str,
    event_id: String,
    request: &Value,
) {
    let (cached_tool, attributed_subagent) = {
        let guard = state.lock();

        let cached = request
            .get("callId")
            .and_then(Value::as_str)
            .and_then(|cid| guard.tool_calls_by_id.get(cid).cloned());

        let subagent = (!agent_id.is_empty()
            && guard.active_session_id.as_deref() != Some(agent_id))
        .then(|| SubagentId::from(agent_id));

        (cached, subagent)
    };

    match normalize_dsh_waterfall_request(event, &event_id, request, cached_tool.as_ref()) {
        DshNormalizedWaterfall::Approval(mut prompt) => {
            prompt.subagent_id = attributed_subagent;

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
        DshNormalizedWaterfall::UserQuestions { mut prompt, specs } => {
            prompt.subagent_id = attributed_subagent;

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

    let (title, usage, plan) = {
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
        let title = extract_dsh_session_title(&Value::Object(merged));

        if let Some(u) = usage {
            guard.last_turn_usage = Some(u);
        }

        (title, usage, plan)
    };

    if let Some(title) = title {
        let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
            title: Some(title),
            updated_at_ms: None,
        });
    }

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
    server: &Arc<DshSharedServer>,
    subscriber_id: u64,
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
                let trigger_discovery = handle_session_event(state, events_tx, event);

                if trigger_discovery {
                    schedule_subagent_discovery(server, subscriber_id, state, events_tx);
                }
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
) -> bool {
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
                    return false;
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
                let is_subagent_tool = is_dsh_subagent_tool_name(name);

                state.lock().cache_tool_call(parsed.clone());

                let _ = events_tx.send(ClientEvent::ToolCallStarted {
                    tool_call_id: ToolCallId::from(parsed.call_id),
                    name: parsed.name,
                    title: parsed.title,
                    tool_kind: parsed.tool_kind,
                    status: ToolCallStatus::InProgress,
                    locations: parsed.locations,
                    input_text: parsed.input_text,
                });

                return is_subagent_tool;
            }
        }
        "tool/result" => {
            let is_replace = event
                .get("surfaceOp")
                .and_then(|op| op.get("op"))
                .and_then(Value::as_str)
                == Some("replace");

            if is_replace {
                return false;
            }

            let Some(data_val) = data else {
                return false;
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
                    input_text: None,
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
        "context/compacted"
        | "context/compact"
        | "session/compacted"
        | "compaction/completed"
        | "compaction" => {
            let status_completed = data
                .and_then(|d| d.get("status"))
                .and_then(Value::as_str)
                .map(str::trim)
                .is_none_or(|status| {
                    matches!(
                        status.to_ascii_lowercase().as_str(),
                        "completed" | "done" | "finished" | "succeeded" | "ok"
                    )
                });

            if status_completed {
                let message = data
                    .and_then(|d| {
                        d.get("message")
                            .or_else(|| d.get("summary"))
                            .or_else(|| d.get("text"))
                    })
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .map(str::to_string);

                let _ = events_tx.send(ClientEvent::ContextCompacted { message });
            }
        }
        _ => {}
    }

    false
}

fn is_dsh_subagent_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();

    matches!(
        lower.as_str(),
        "subagent" | "subagent_fork" | "spawn_subagent"
    )
}

fn map_dsh_session_status(raw: &str) -> Option<SubagentStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" | "active" | "in_progress" | "streaming" => Some(SubagentStatus::Running),
        "pending" | "queued" => Some(SubagentStatus::Pending),
        "idle" | "waiting" | "paused" => Some(SubagentStatus::Idle),
        "completed" | "done" | "finished" => Some(SubagentStatus::Completed),
        "failed" | "error" => Some(SubagentStatus::Failed),
        "stopped" | "cancelled" | "canceled" | "aborted" | "interrupted" => {
            Some(SubagentStatus::Stopped)
        }
        _ => None,
    }
}

fn resolve_dsh_parent_subagent(guard: &DshClientState, child_sid: &str) -> Option<SubagentId> {
    let parent_sid = guard.child_parent_sessions.get(child_sid)?;

    if guard.active_session_id.as_deref() == Some(parent_sid.as_str()) {
        None
    } else {
        Some(SubagentId::from(parent_sid.as_str()))
    }
}

fn schedule_subagent_discovery(
    server: &Arc<DshSharedServer>,
    subscriber_id: u64,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let mut guard = state.lock();

    if guard.closed || guard.active_session_id.is_none() {
        return;
    }

    if let Some(existing) = guard.discovery_task.take() {
        existing.abort();
    }

    let srv = Arc::clone(server);
    let st = Arc::clone(state);
    let tx = events_tx.clone();

    let handle = tokio::spawn(async move {
        sleep(DSH_SUBAGENT_DISCOVERY_DEBOUNCE).await;

        let root_session_id = {
            let guard = st.lock();

            if guard.closed {
                return;
            }

            guard.active_session_id.clone()
        };

        let Some(root_sid) = root_session_id else {
            return;
        };

        let Ok(response) = srv.call("session/list", json!({ "request": {} })).await else {
            return;
        };

        let items = response
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let discovered = discover_dsh_subagent_tree(&root_sid, &items);

        for entry in discovered {
            let child_id = entry.delta.subagent_id.as_str().to_string();
            let is_active = entry.delta.status.is_some_and(SubagentStatus::is_active);

            let should_follow = {
                let mut guard = st.lock();

                if guard.closed {
                    return;
                }

                guard
                    .child_parent_sessions
                    .insert(child_id.clone(), entry.parent_session_id.clone());

                guard.known_child_sessions.insert(child_id.clone());

                is_active
                    && !guard.child_follows.contains_key(&child_id)
                    && guard.child_follows.len() < MAX_CONCURRENT_CHILD_FOLLOWS
            };

            srv.register_child_session(child_id.clone(), subscriber_id);

            let _ = tx.send(ClientEvent::SubagentUpserted(entry.delta));

            if should_follow {
                spawn_child_follow_stream(
                    Arc::clone(&srv),
                    subscriber_id,
                    Arc::clone(&st),
                    tx.clone(),
                    child_id,
                );
            }
        }
    });

    guard.discovery_task = Some(handle);
}

struct DiscoveredDshSubagent {
    parent_session_id: String,
    delta: SubagentDelta,
}

fn discover_dsh_subagent_tree(
    root_session_id: &str,
    items: &[Value],
) -> Vec<DiscoveredDshSubagent> {
    let mut children_by_parent: HashMap<String, Vec<&Map<String, Value>>> = HashMap::new();

    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };

        if obj.get("origin").and_then(Value::as_str) != Some("subagent") {
            continue;
        }

        let Some(parent_id) = obj
            .get("parentSessionId")
            .or_else(|| obj.get("parentId"))
            .or_else(|| obj.get("parent").and_then(|p| p.get("sessionId")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        children_by_parent
            .entry(parent_id.to_string())
            .or_default()
            .push(obj);
    }

    let mut out = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();

    visited.insert(root_session_id.to_string());
    queue.push_back((root_session_id.to_string(), 0));

    while let Some((current_parent, depth)) = queue.pop_front() {
        if depth >= MAX_DSH_SUBAGENT_DEPTH || out.len() >= MAX_DSH_SUBAGENTS {
            break;
        }

        let Some(children) = children_by_parent.get(&current_parent) else {
            continue;
        };

        for obj in children {
            if out.len() >= MAX_DSH_SUBAGENTS {
                break;
            }

            let Some(sid) = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            if !visited.insert(sid.to_string()) {
                continue;
            }

            let proj_values = obj
                .get("projections")
                .and_then(|p| p.get("values"))
                .and_then(Value::as_object);

            let label = proj_values
                .and_then(|vals| extract_dsh_session_title(&Value::Object(vals.clone())))
                .or_else(|| {
                    obj.get("title")
                        .or_else(|| obj.get("label"))
                        .or_else(|| obj.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string)
                });

            let model_sel = proj_values
                .and_then(|vals| vals.get("modelSelection"))
                .and_then(parse_dsh_model_selection);

            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .and_then(map_dsh_session_status)
                .or(Some(SubagentStatus::Completed));

            let is_terminal = status.is_some_and(SubagentStatus::is_terminal);
            let started_at_ms = obj.get("createdAt").and_then(Value::as_u64);

            let settled_at_ms = is_terminal.then(|| {
                obj.get("updatedAt")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(now_ms)
            });

            let parent_subagent_id = (current_parent != root_session_id)
                .then(|| SubagentId::from(current_parent.as_str()));

            out.push(DiscoveredDshSubagent {
                parent_session_id: current_parent.clone(),
                delta: SubagentDelta {
                    subagent_id: SubagentId::from(sid),
                    parent_subagent_id,
                    label,
                    agent_type: obj
                        .get("agentType")
                        .or_else(|| obj.get("role"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    model: model_sel.as_ref().map(|sel| sel.model.clone()),
                    effort: model_sel.and_then(|sel| sel.reasoning_effort),
                    status,
                    started_at_ms,
                    settled_at_ms,
                    current_operation: is_terminal.then_some(None),
                    can_stop: Some(status.is_some_and(SubagentStatus::is_active)),
                    has_transcript: Some(true),
                    ..SubagentDelta::default()
                },
            });

            queue.push_back((sid.to_string(), depth + 1));
        }
    }

    out
}

fn spawn_child_follow_stream(
    server: Arc<DshSharedServer>,
    subscriber_id: u64,
    state: Arc<Mutex<DshClientState>>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    child_session_id: String,
) {
    {
        let mut guard = state.lock();

        if guard.closed
            || guard.child_follows.contains_key(&child_session_id)
            || guard.child_follows.len() >= MAX_CONCURRENT_CHILD_FOLLOWS
        {
            return;
        }

        guard.child_follows.insert(
            child_session_id.clone(),
            ChildFollowEntry {
                stream: None,
                task: None,
            },
        );
    }

    let sid_clone = child_session_id.clone();
    let srv = Arc::clone(&server);
    let st = Arc::clone(&state);

    let task = tokio::spawn(async move {
        struct ChildFollowCleanupGuard {
            state: Arc<Mutex<DshClientState>>,
            session_id: String,
        }

        impl Drop for ChildFollowCleanupGuard {
            fn drop(&mut self) {
                self.state.lock().child_follows.remove(&self.session_id);
            }
        }

        let _cleanup_guard = ChildFollowCleanupGuard {
            state: Arc::clone(&st),
            session_id: sid_clone.clone(),
        };

        let Ok((stream_handle, mut stream_rx)) = srv
            .open_stream(
                "session/follow",
                json!({
                    "request": {
                        "address": { "kind": "session", "sessionId": sid_clone },
                        "activate": false,
                        "assistantStream": true,
                        "maxMessages": 100,
                    }
                }),
            )
            .await
        else {
            return;
        };

        {
            let mut guard = st.lock();

            if guard.closed {
                stream_handle.cancel();

                return;
            }

            if let Some(entry) = guard.child_follows.get_mut(&sid_clone) {
                entry.stream = Some(stream_handle);
            } else {
                stream_handle.cancel();

                return;
            }
        }

        let mut streamed_seqs: VecDeque<i64> = VecDeque::new();
        let mut child_tool_names: HashMap<String, String> = HashMap::new();

        let subagent_id = SubagentId::from(sid_clone.as_str());

        while let Some(ev) = stream_rx.recv().await {
            let parent_subagent_id = resolve_dsh_parent_subagent(&st.lock(), &sid_clone);

            match ev {
                DshStreamEvent::Item(frame) => match frame.get("type").and_then(Value::as_str) {
                    Some("snapshot") => {
                        if let Some(records) = frame.get("records").and_then(Value::as_array) {
                            for entry in records {
                                if let Some(event) = entry.get("event").and_then(Value::as_object) {
                                    handle_child_session_event(
                                        &srv,
                                        subscriber_id,
                                        &st,
                                        &events_tx,
                                        &subagent_id,
                                        parent_subagent_id.clone(),
                                        event,
                                        &streamed_seqs,
                                        &mut child_tool_names,
                                    );
                                }
                            }
                        }
                    }
                    Some("assistant-stream") => {
                        if let Some(inner) = frame.get("frame").and_then(Value::as_object) {
                            match inner.get("type").and_then(Value::as_str) {
                                Some("chunk") => {
                                    if let Some(chunk) =
                                        inner.get("chunk").and_then(Value::as_object)
                                        && let Some(delta) = chunk
                                            .get("text")
                                            .and_then(Value::as_str)
                                            .filter(|val| !val.is_empty())
                                    {
                                        let transcript_ev =
                                            match chunk.get("type").and_then(Value::as_str) {
                                                Some("text-delta") => {
                                                    Some(TranscriptEvent::AssistantTextDelta(
                                                        delta.to_string(),
                                                    ))
                                                }
                                                Some("reasoning-delta") => {
                                                    Some(TranscriptEvent::ThoughtTextDelta(
                                                        delta.to_string(),
                                                    ))
                                                }
                                                _ => None,
                                            };

                                        if let Some(event) = transcript_ev {
                                            let _ =
                                                events_tx.send(ClientEvent::SubagentTranscript {
                                                    subagent_id: subagent_id.clone(),
                                                    parent_subagent_id: parent_subagent_id.clone(),
                                                    event,
                                                });
                                        }
                                    }
                                }
                                Some("end") => {
                                    if let Some(outcome) =
                                        inner.get("outcome").and_then(Value::as_object)
                                        && outcome.get("kind").and_then(Value::as_str)
                                            == Some("committed")
                                        && outcome.get("eventType").and_then(Value::as_str)
                                            == Some("assistant/message")
                                        && let Some(seq) =
                                            outcome.get("seq").and_then(Value::as_i64)
                                        && !streamed_seqs.contains(&seq)
                                    {
                                        streamed_seqs.push_back(seq);

                                        while streamed_seqs.len() > MAX_STREAMED_MESSAGE_SEQS {
                                            streamed_seqs.pop_front();
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some("event") => {
                        if let Some(event) = frame.get("event").and_then(Value::as_object) {
                            handle_child_session_event(
                                &srv,
                                subscriber_id,
                                &st,
                                &events_tx,
                                &subagent_id,
                                parent_subagent_id,
                                event,
                                &streamed_seqs,
                                &mut child_tool_names,
                            );
                        }
                    }
                    _ => {}
                },
                DshStreamEvent::Error(_) | DshStreamEvent::End => break,
            }
        }
    });

    let should_abort = {
        let mut guard = state.lock();

        if guard.closed {
            true
        } else if let Some(entry) = guard.child_follows.get_mut(&child_session_id) {
            entry.task = Some(task);

            return;
        } else {
            false
        }
    };

    if should_abort {
        task.abort();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_child_session_event(
    server: &Arc<DshSharedServer>,
    subscriber_id: u64,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    subagent_id: &SubagentId,
    parent_subagent_id: Option<SubagentId>,
    event: &Map<String, Value>,
    streamed_seqs: &VecDeque<i64>,
    tool_names: &mut HashMap<String, String>,
) {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let seq = event.get("seq").and_then(Value::as_i64).unwrap_or(0);
    let data = event.get("data");

    match event_type {
        "turn/start" => {
            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id: subagent_id.clone(),
                parent_subagent_id,
                status: Some(SubagentStatus::Running),
                can_stop: Some(true),
                has_transcript: Some(true),
                reopen: true,
                ..SubagentDelta::default()
            }));
        }
        "turn/end" => {
            let reason = data.and_then(|d| d.get("reason"));

            let kind = reason
                .and_then(|r| r.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("completed");

            let (status, error) = match kind {
                "aborted" | "interrupted" => (SubagentStatus::Stopped, None),
                "error" => {
                    let msg = reason
                        .and_then(|r| r.get("error"))
                        .and_then(|e| {
                            e.get("message")
                                .and_then(Value::as_str)
                                .or_else(|| e.as_str())
                        })
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string)
                        .or_else(|| Some("DSH subagent failed".to_string()));

                    (SubagentStatus::Failed, msg)
                }
                _ => (SubagentStatus::Completed, None),
            };

            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id: subagent_id.clone(),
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
        "user/message" => {
            if let Some((text, images)) = extract_dsh_user_message(data) {
                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                    subagent_id: subagent_id.clone(),
                    parent_subagent_id,
                    event: TranscriptEvent::UserMessage {
                        text,
                        images,
                        created_at_ms: event.get("ts").and_then(Value::as_u64),
                    },
                });
            }
        }
        "assistant/message" => {
            let already_streamed = streamed_seqs.contains(&seq);

            let mut text_parts = Vec::new();

            if let Some(content) = data
                .and_then(|d| d.get("message"))
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for block in content {
                    let Some(obj) = block.as_object() else {
                        continue;
                    };

                    let block_type = obj.get("type").and_then(Value::as_str);

                    if !already_streamed
                        && let Some(image) = extract_inline_image_from_block(Some(block))
                    {
                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id: subagent_id.clone(),
                            parent_subagent_id: parent_subagent_id.clone(),
                            event: TranscriptEvent::AssistantImage(image),
                        });
                    } else if let Some(text) = obj
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty())
                    {
                        if block_type == Some("text") {
                            text_parts.push(text.to_string());
                        }

                        if !already_streamed {
                            if block_type == Some("reasoning") {
                                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                                    subagent_id: subagent_id.clone(),
                                    parent_subagent_id: parent_subagent_id.clone(),
                                    event: TranscriptEvent::ThoughtTextDelta(text.to_string()),
                                });
                            } else if block_type == Some("text") {
                                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                                    subagent_id: subagent_id.clone(),
                                    parent_subagent_id: parent_subagent_id.clone(),
                                    event: TranscriptEvent::AssistantTextDelta(text.to_string()),
                                });
                            }
                        }
                    }
                }
            }

            let tokens = data
                .and_then(extract_dsh_assistant_usage_metrics)
                .and_then(|sample| {
                    let total = sample
                        .total_input_tokens
                        .unwrap_or(0)
                        .saturating_add(sample.output_tokens.unwrap_or(0));

                    (total > 0).then_some(total)
                });

            let last_message = (!text_parts.is_empty())
                .then(|| truncate_dsh_chars(&text_parts.join("\n"), MAX_DSH_SUMMARY_CHARS));

            if tokens.is_some() || last_message.is_some() {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id: subagent_id.clone(),
                    parent_subagent_id,
                    tokens,
                    last_message,
                    ..SubagentDelta::default()
                }));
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

                tool_names.insert(parsed.call_id.clone(), parsed.name.clone());
                state.lock().cache_tool_call(parsed.clone());

                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                    subagent_id: subagent_id.clone(),
                    parent_subagent_id,
                    event: TranscriptEvent::ToolCallStarted {
                        tool_call_id: ToolCallId::from(parsed.call_id),
                        name: parsed.name,
                        title: parsed.title,
                        tool_kind: parsed.tool_kind,
                        status: ToolCallStatus::InProgress,
                        locations: parsed.locations,
                        input_text: parsed.input_text,
                    },
                });

                if is_dsh_subagent_tool_name(name) {
                    schedule_subagent_discovery(server, subscriber_id, state, events_tx);
                }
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

            let cached_name = extract_dsh_tool_result_call_id(data_val)
                .and_then(|cid| tool_names.get(&cid).cloned());

            if let Some(patch) = extract_dsh_tool_result_patch(data_val, cached_name.as_deref()) {
                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                    subagent_id: subagent_id.clone(),
                    parent_subagent_id,
                    event: TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from(patch.tool_call_id),
                        name: cached_name,
                        title: None,
                        tool_kind: None,
                        status: Some(patch.status),
                        locations: Vec::new(),
                        diffs: patch.diffs,
                        images: patch.images,
                        input_text: None,
                        output_text: patch.output_text,
                        exit_code: patch.exit_code,
                    }),
                });
            }
        }
        _ => {}
    }
}

fn handle_child_projection_update(
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    session_id: &str,
    key: &str,
    value: &Value,
) {
    let parent_subagent_id = resolve_dsh_parent_subagent(&state.lock(), session_id);
    let subagent_id = SubagentId::from(session_id);

    match key {
        "modelSelection" => {
            if let Some(sel) = parse_dsh_model_selection(value) {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    model: Some(sel.model),
                    effort: sel.reasoning_effort,
                    ..SubagentDelta::default()
                }));
            }
        }
        "title" | "sessionTitle" | "summary" => {
            let mut map = Map::new();

            map.insert(key.to_string(), value.clone());

            if let Some(title) = extract_dsh_session_title(&Value::Object(map)) {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    label: Some(title),
                    ..SubagentDelta::default()
                }));
            }
        }
        _ => {}
    }
}

fn normalize_dsh_subagent_history(
    subagent_id: &SubagentId,
    records: &[Value],
    projections: Option<&Map<String, Value>>,
) -> Option<LoadedSubagentHistory> {
    let mut events = Vec::new();
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut last_assistant_text: Option<String> = None;

    for record in records {
        let event = record
            .get("event")
            .and_then(Value::as_object)
            .or_else(|| record.as_object());

        let Some(event) = event else {
            continue;
        };

        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        let data = event.get("data");

        match event_type {
            "user/message" => {
                if let Some((text, images)) = extract_dsh_user_message(data) {
                    events.push(TranscriptEvent::UserMessage {
                        text,
                        images,
                        created_at_ms: event.get("ts").and_then(Value::as_u64),
                    });
                }
            }
            "assistant/message" => {
                if let Some(content) = data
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
                            events.push(TranscriptEvent::AssistantImage(image));
                        } else if let Some(text) = obj
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|v| !v.is_empty())
                        {
                            if block_type == Some("reasoning") {
                                events.push(TranscriptEvent::ThoughtTextDelta(text.to_string()));
                            } else if block_type == Some("text") {
                                last_assistant_text = Some(text.to_string());

                                events.push(TranscriptEvent::AssistantTextDelta(text.to_string()));
                            }
                        }
                    }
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

                    tool_names.insert(parsed.call_id.clone(), parsed.name.clone());

                    events.push(TranscriptEvent::ToolCallStarted {
                        tool_call_id: ToolCallId::from(parsed.call_id),
                        name: parsed.name,
                        title: parsed.title,
                        tool_kind: parsed.tool_kind,
                        status: ToolCallStatus::InProgress,
                        locations: parsed.locations,
                        input_text: parsed.input_text,
                    });
                }
            }
            "tool/result" => {
                let Some(data_val) = data else {
                    continue;
                };

                let cached_name = extract_dsh_tool_result_call_id(data_val)
                    .and_then(|cid| tool_names.get(&cid).cloned());

                if let Some(patch) = extract_dsh_tool_result_patch(data_val, cached_name.as_deref())
                {
                    events.push(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from(patch.tool_call_id),
                        name: cached_name,
                        title: None,
                        tool_kind: None,
                        status: Some(patch.status),
                        locations: Vec::new(),
                        diffs: patch.diffs,
                        images: patch.images,
                        input_text: None,
                        output_text: patch.output_text,
                        exit_code: patch.exit_code,
                    }));
                }
            }
            _ => {}
        }
    }

    let label =
        projections.and_then(|vals| extract_dsh_session_title(&Value::Object(vals.clone())));

    let model_sel = projections
        .and_then(|vals| vals.get("modelSelection"))
        .and_then(parse_dsh_model_selection);

    if events.is_empty() && label.is_none() && model_sel.is_none() {
        return None;
    }

    let summary_patch = Some(SubagentDelta {
        subagent_id: subagent_id.clone(),
        label,
        model: model_sel.as_ref().map(|sel| sel.model.clone()),
        effort: model_sel.and_then(|sel| sel.reasoning_effort),
        last_message: last_assistant_text
            .map(|text| truncate_dsh_chars(text.trim(), MAX_DSH_SUMMARY_CHARS)),
        has_transcript: Some(true),
        ..SubagentDelta::default()
    });

    Some(LoadedSubagentHistory {
        events,
        summary_patch,
        refresh_on_reopen: false,
    })
}

fn extract_dsh_user_message(data: Option<&Value>) -> Option<(String, Vec<InlineImageSource>)> {
    let content = data?
        .get("message")
        .and_then(|m| m.get("content"))
        .or_else(|| data?.get("content"))?;

    match content {
        Value::String(text) => {
            let trimmed = text.trim();

            (!trimmed.is_empty()).then(|| (trimmed.to_string(), Vec::new()))
        }
        Value::Array(blocks) => {
            let mut texts = Vec::new();
            let mut images = Vec::new();

            for block in blocks {
                if let Some(img) = extract_inline_image_from_block(Some(block)) {
                    images.push(img);
                } else if let Some(text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                {
                    texts.push(text.to_string());
                }
            }

            (!texts.is_empty() || !images.is_empty()).then(|| (texts.join("\n"), images))
        }
        _ => None,
    }
}

fn truncate_dsh_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    text.chars().take(max_chars).collect()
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

#[cfg(test)]
mod subagent_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn dsh_subagent_bfs_discovers_nested_descendants_and_normalizes_history() {
        let items = vec![
            json!({
                "sessionId": "root-1",
                "origin": "user"
            }),
            json!({
                "sessionId": "sub-1",
                "origin": "subagent",
                "parentSessionId": "root-1",
                "status": "running",
                "createdAt": 1000,
                "projections": {
                    "values": {
                        "title": "Code Searcher",
                        "modelSelection": { "provider": "deepseek", "model": "deepseek-reasoner" }
                    }
                }
            }),
            json!({
                "sessionId": "grandchild-1",
                "origin": "subagent",
                "parentSessionId": "sub-1",
                "status": "completed",
                "createdAt": 1200,
                "updatedAt": 2000,
                "title": "Leaf Reader"
            }),
            json!({
                "sessionId": "unrelated-sub",
                "origin": "subagent",
                "parentSessionId": "other-root",
                "status": "running"
            }),
        ];

        let discovered = discover_dsh_subagent_tree("root-1", &items);

        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].delta.subagent_id.as_str(), "sub-1");
        assert_eq!(discovered[0].delta.parent_subagent_id, None);
        assert_eq!(discovered[0].delta.label.as_deref(), Some("Code Searcher"));
        assert_eq!(
            discovered[0].delta.model.as_deref(),
            Some("deepseek-reasoner")
        );
        assert_eq!(discovered[0].delta.status, Some(SubagentStatus::Running));
        assert_eq!(discovered[0].delta.can_stop, Some(true));

        assert_eq!(discovered[1].delta.subagent_id.as_str(), "grandchild-1");
        assert_eq!(
            discovered[1]
                .delta
                .parent_subagent_id
                .as_ref()
                .map(SubagentId::as_str),
            Some("sub-1")
        );
        assert_eq!(discovered[1].delta.status, Some(SubagentStatus::Completed));

        let records = vec![
            json!({
                "type": "user/message",
                "ts": 1001,
                "data": { "message": { "content": "Search for handlers" } }
            }),
            json!({
                "type": "assistant/message",
                "data": {
                    "message": {
                        "content": [
                            { "type": "reasoning", "text": "Checking routes" },
                            { "type": "text", "text": "Found 3 handlers." }
                        ]
                    }
                }
            }),
        ];

        let mut projections = Map::new();

        projections.insert("title".to_string(), json!("Code Searcher"));

        let history = normalize_dsh_subagent_history(
            &SubagentId::from("sub-1"),
            &records,
            Some(&projections),
        )
        .expect("history normalized");

        assert_eq!(history.events.len(), 3);
        assert!(matches!(
            history.events[0],
            TranscriptEvent::UserMessage { .. }
        ));
        assert!(matches!(
            history.events[1],
            TranscriptEvent::ThoughtTextDelta(_)
        ));
        assert!(matches!(
            history.events[2],
            TranscriptEvent::AssistantTextDelta(_)
        ));
        assert_eq!(
            history
                .summary_patch
                .as_ref()
                .and_then(|p| p.last_message.as_deref()),
            Some("Found 3 handlers.")
        );
    }

    #[test]
    fn session_event_context_compacted_emits_only_for_completed_status() {
        let state = Arc::new(Mutex::new(DshClientState {
            initialized: true,
            closed: false,
            active_session_id: Some("sess-1".to_string()),
            config: DshConfigSnapshot {
                catalog: None,
                permission_catalog: None,
                permissions: None,
                plan: DshPlanProjection::default(),
                fallback_mode_id: DSH_DEFAULT_MODE_ID.to_string(),
                current_model_slug: None,
                current_effort: None,
                allow_bypass_permissions: false,
            },
            registered_commands: HashSet::new(),
            active_turn: None,
            last_turn_usage: None,
            streamed_message_seqs: VecDeque::new(),
            tool_calls_by_id: HashMap::new(),
            pending_waterfalls: HashMap::new(),
            child_parent_sessions: HashMap::new(),
            known_child_sessions: HashSet::new(),
            child_follows: HashMap::new(),
            discovery_task: None,
        }));

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        let in_progress = json!({
            "type": "context/compacted",
            "seq": 1,
            "data": { "status": "in_progress" }
        });

        handle_session_event(
            &state,
            &events_tx,
            in_progress.as_object().expect("event obj"),
        );

        assert!(events_rx.try_recv().is_err());

        let completed = json!({
            "type": "context/compacted",
            "seq": 2,
            "data": { "status": "completed", "summary": "Context trimmed" }
        });

        handle_session_event(
            &state,
            &events_tx,
            completed.as_object().expect("event obj"),
        );

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompacted { message: Some(ref msg) }) if msg == "Context trimmed"
        ));
    }
}
