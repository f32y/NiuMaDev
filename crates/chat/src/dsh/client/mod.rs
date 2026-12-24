//! DeepSeek Harness (`dsh`) agent client coordinating pooled HTTP/WS sessions, follow streams, and turns.

mod events;
mod subagent;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{ExternalChatId, SubagentId};
use nmd_protocol::chat::{
    ChatConfigOption, ContextUsage, SlashCommand, SlashCommandType, SteeringMode,
    SubagentStopOutcome, TokenUsageBreakdown,
};
use nmd_protocol::provider::ProviderType;
use nmd_storage::mcp::McpServerConfig;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use self::events::{
    DshAssistantStreamTracker, apply_follow_snapshot, extract_dsh_session_id, fail_active_turn,
    handle_live_follow_frame, map_prompt_rpc_error, spawn_server_message_pump,
};
use self::subagent::{normalize_dsh_subagent_history, schedule_subagent_discovery};
use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, LoadedSubagentHistory, OwnedProcessTree, ProcessOwnership, PromptOutcome,
    PromptStopReason, PromptSubmission, normalize_chat_title,
};
use crate::drivers::driver_for_kind;
use crate::dsh::normalize::{
    DSH_BYPASS_MODE_ID, DSH_CUSTOM_MODE_ID, DSH_DEFAULT_MODE_ID, DSH_DEFAULT_PROVIDER_ID,
    DSH_PLAN_MODE_ID, DshConfigSnapshot, DshPlanProjection, ParsedDshToolCall,
    build_dsh_config_options, decode_dsh_model_slug, encode_dsh_model_slug,
    extract_dsh_session_title, map_prompt_to_dsh_content, normalize_dsh_commands_and_skills,
    parse_dsh_model_selection, parse_dsh_permission_select, parse_dsh_plan_projection,
    resolve_effective_dsh_mode_id,
};
use crate::dsh::pool::DshSharedServer;
use crate::dsh::transport::{DshStreamEvent, DshStreamHandle};
use crate::error::ChatError;
use crate::interaction_bridge::PendingInteractionMap;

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
    done_tx: Option<oneshot::Sender<Result<PromptOutcome, ChatError>>>,
}

#[derive(Default)]
struct ChildSessionState {
    parent_session_id: Option<String>,
    follow: Option<ChildFollowEntry>,
}

struct DshClientState {
    initialized: bool,
    closed: bool,
    active_session_id: Option<String>,
    config: DshConfigSnapshot,
    registered_commands: HashSet<String>,
    active_turn: Option<ActiveDshTurn>,
    last_turn_usage: Option<ContextUsage>,
    context_used_tokens: Option<u64>,
    context_window_tokens: Option<u64>,
    cumulative_usage: Option<TokenUsageBreakdown>,
    stream_tracker: DshAssistantStreamTracker,
    tool_calls_by_id: HashMap<String, ParsedDshToolCall>,
    pending_waterfalls: PendingInteractionMap<String>,
    child_sessions: HashMap<String, ChildSessionState>,
    discovery_task: Option<JoinHandle<()>>,
}

impl DshClientState {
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

                    self.config.fallback_mode_id = perms.current_value.clone();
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

        let state = Arc::new(Mutex::new(DshClientState {
            initialized: false,
            closed: false,
            active_session_id: None,
            config: DshConfigSnapshot {
                catalog: None,
                permission_catalog: None,
                permissions: None,
                plan: DshPlanProjection::default(),
                fallback_mode_id: DSH_DEFAULT_MODE_ID.to_string(),
                current_model_slug: None,
                current_effort: None,
                allow_bypass_permissions: allow_bypass,
            },
            registered_commands: HashSet::new(),
            active_turn: None,
            last_turn_usage: None,
            context_used_tokens: None,
            context_window_tokens: None,
            cumulative_usage: None,
            stream_tracker: DshAssistantStreamTracker::default(),
            tool_calls_by_id: HashMap::new(),
            pending_waterfalls: PendingInteractionMap::new(),
            child_sessions: HashMap::new(),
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

    fn require_initialized(&self) -> Result<(), ChatError> {
        let guard = self.state.lock();

        if guard.closed {
            return Err(ChatError::not_ready("DeepSeek Harness client is closed"));
        }

        if !guard.initialized {
            return Err(ChatError::not_ready(
                "DeepSeek Harness client is not initialized",
            ));
        }

        Ok(())
    }

    fn bind_session_route(&self, session_id: &str) {
        let prev = {
            let mut guard = self.state.lock();

            let changed = guard.active_session_id.as_deref() != Some(session_id);

            if changed {
                guard.last_turn_usage = None;
                guard.context_used_tokens = None;
                guard.context_window_tokens = None;
                guard.cumulative_usage = None;
            }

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

    async fn finish_attach_session(
        &self,
        session_id: String,
        discover_subagents: bool,
    ) -> Result<ChatSessionStart, ChatError> {
        self.bind_session_route(&session_id);

        if let Err(error) = self.attach_follow_stream(&session_id).await {
            self.server
                .unregister_session(&session_id, self.subscriber_id);

            self.state.lock().active_session_id = None;

            return Err(error);
        }

        let commands = self.fetch_commands_and_skills(&session_id).await;
        let config_options = build_dsh_config_options(&self.state.lock().config);

        if discover_subagents {
            schedule_subagent_discovery(
                &self.server,
                self.subscriber_id,
                &self.state,
                &self.events_tx,
            );
        }

        Ok(ChatSessionStart {
            external_chat_id: ExternalChatId::from(session_id),
            config_options,
            commands,
        })
    }

    async fn attach_follow_stream(&self, session_id: &str) -> Result<(), ChatError> {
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

        let (snapshot_tx, snapshot_rx) = oneshot::channel::<Result<(), ChatError>>();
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
                        let runtime_err = err.to_chat_error();

                        if let Some(tx) = snapshot_tx.take() {
                            let _ = tx.send(Err(runtime_err));
                        } else {
                            fail_active_turn(&state_ref, runtime_err);
                        }

                        break;
                    }
                    DshStreamEvent::End => {
                        if let Some(tx) = snapshot_tx.take() {
                            let _ = tx.send(Err(ChatError::internal(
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

        timeout(FOLLOW_SNAPSHOT_TIMEOUT, snapshot_rx)
            .await
            .map_err(|_| ChatError::internal("Timed out waiting for DSH session/follow snapshot"))?
            .map_err(|_| {
                ChatError::internal("DSH session/follow task terminated before snapshot")
            })?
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
                if cmd.command_type == SlashCommandType::Command {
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
    ) -> Result<Option<String>, ChatError> {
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
            .map_err(|err| err.to_chat_error())?;

        if response.is_null() {
            return Err(ChatError::unsupported(format!(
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

            return Err(ChatError::invalid_request(text));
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

    async fn apply_mode_change(
        &self,
        session_id: &str,
        mode_id: &str,
    ) -> Result<Vec<ChatConfigOption>, ChatError> {
        let normalized = mode_id.trim();

        if normalized.is_empty() {
            return Err(ChatError::invalid_request(
                "Mode identifier cannot be empty",
            ));
        }

        if normalized == DSH_CUSTOM_MODE_ID {
            return Err(ChatError::invalid_request(
                "Custom permission mode cannot be selected directly",
            ));
        }

        let (allow_bypass, currently_in_plan, current_perm_value) = {
            let guard = self.state.lock();

            (
                guard.config.allow_bypass_permissions,
                guard.config.plan.active != guard.config.plan.pending,
                guard
                    .config
                    .permissions
                    .as_ref()
                    .map(|p| p.current_value.clone()),
            )
        };

        if !allow_bypass && normalized == DSH_BYPASS_MODE_ID {
            return Err(ChatError::invalid_request(
                "Full Access mode is disabled for this DeepSeek Harness provider",
            ));
        }

        if normalized == DSH_PLAN_MODE_ID {
            let _ = self.execute_slash_command(session_id, "/plan").await?;

            let mut guard = self.state.lock();

            guard.config.plan = DshPlanProjection {
                active: true,
                pending: false,
            };

            return Ok(build_dsh_config_options(&guard.config));
        }

        if currently_in_plan {
            let _ = self.execute_slash_command(session_id, "/plan off").await?;
        }

        if current_perm_value.as_deref() != Some(normalized) {
            let _ = self
                .execute_slash_command(session_id, &format!("/permission {normalized}"))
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
    ) -> Result<Vec<ChatConfigOption>, ChatError> {
        let trimmed = model_slug.trim();

        if trimmed.is_empty() {
            return Err(ChatError::invalid_request("Model id cannot be empty"));
        }

        let (provider, model) = {
            let guard = self.state.lock();

            let fallback_provider = guard
                .config
                .catalog
                .as_ref()
                .map(|c| c.default.provider.clone())
                .unwrap_or_else(|| DSH_DEFAULT_PROVIDER_ID.to_string());

            if let Some(catalog) = guard.config.catalog.as_ref() {
                if let Some((prefix, rest)) = trimmed.split_once('/')
                    && !rest.is_empty()
                    && catalog.groups.iter().any(|group| group.id == prefix)
                {
                    (prefix.to_string(), rest.to_string())
                } else if catalog.groups.iter().any(|group| {
                    group.id == fallback_provider
                        && group.models.iter().any(|entry| entry.id == trimmed)
                }) {
                    (fallback_provider, trimmed.to_string())
                } else if let Some(group) = catalog
                    .groups
                    .iter()
                    .find(|group| group.models.iter().any(|entry| entry.id == trimmed))
                {
                    (group.id.clone(), trimmed.to_string())
                } else {
                    decode_dsh_model_slug(trimmed, &fallback_provider)
                }
            } else {
                decode_dsh_model_slug(trimmed, &fallback_provider)
            }
        };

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
            .map_err(|err| err.to_chat_error())?;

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
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        Box::pin(async move {
            let catalog = self.server.ensure_ready().await?;

            {
                let mut guard = self.state.lock();

                if guard.closed {
                    return Err(ChatError::not_ready("DeepSeek Harness client is closed"));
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
                    session_policy: Some(
                        driver_for_kind(ProviderType::Dsh).default_session_policy(),
                    ),
                },
            })
        })
    }

    fn start_chat(
        &self,
        cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let created = self
                .server
                .call("session/create", json!({ "request": { "cwd": cwd } }))
                .await
                .map_err(|err| err.to_chat_error())?;

            let session_id = extract_dsh_session_id(&created, "session/create")?;

            self.finish_attach_session(session_id, false).await
        })
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        self.resume_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async move {
            self.require_initialized()?;

            self.finish_attach_session(external_chat_id.as_str().to_string(), true)
                .await
        })
    }

    fn fork_chat(
        &self,
        source_external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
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
                .map_err(|err| err.to_chat_error())?;

            let session_id = extract_dsh_session_id(&forked, "session/fork")?;

            self.finish_attach_session(session_id, false).await
        })
    }

    fn list_chats(
        &self,
        cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>> {
        Box::pin(async move {
            self.require_initialized()?;

            let response = self
                .server
                .call("session/list", json!({ "request": {} }))
                .await
                .map_err(|err| err.to_chat_error())?;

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
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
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
                    return Err(ChatError::not_ready("DeepSeek Harness client is closed"));
                }

                if guard.active_turn.is_some() {
                    return Err(ChatError::busy(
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

            done_rx.await.unwrap_or(Ok(PromptOutcome {
                stop_reason: PromptStopReason::Cancelled,
                usage: None,
            }))
        })
    }

    fn cancel_turn(
        &self,
        external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        Box::pin(async move {
            let should_call_remote = {
                let mut guard = self.state.lock();

                guard.pending_waterfalls.cancel_all();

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
    ) -> BoxFuture<'_, Result<(), ChatError>> {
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
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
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
                        return Err(ChatError::invalid_request(
                            "Cannot set reasoning effort before a model is selected",
                        ));
                    };

                    self.select_model_remote(session_id, &model_slug, Some(value.trim()))
                        .await?
                }
                other => {
                    return Err(ChatError::unsupported(format!(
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
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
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
                        Err(err.to_chat_error())
                    }
                }
            }
        })
    }

    fn load_subagent_history(
        &self,
        _external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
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

    fn process_trees(&self) -> Vec<OwnedProcessTree> {
        self.server
            .process_tracker()
            .map(|tracker| OwnedProcessTree {
                tracker,
                ownership: ProcessOwnership::SharedPool {
                    pool_key: format!("dsh:{:p}", Arc::as_ptr(&self.server)),
                    label: "DSH".to_string(),
                },
            })
            .into_iter()
            .collect()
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

                guard.pending_waterfalls.cancel_all();

                let entries: Vec<ChildFollowEntry> = guard
                    .child_sessions
                    .values_mut()
                    .filter_map(|child| child.follow.take())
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
