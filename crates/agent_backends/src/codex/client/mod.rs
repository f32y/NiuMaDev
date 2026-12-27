//! Codex app-server agent client coordinating pooled JSON-RPC threads, turns, and subagents.

mod notifications;
mod settings;

use std::collections::{HashMap, HashSet};
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, LoadedSubagentHistory, OpenSessionMode, OpenSessionRequest,
    OwnedProcessTree, PromptOutcome, PromptStopReason, PromptSubmission, ProviderTelemetryHandle,
    RewindChatOutcome, RewindChatRequest, SteerOutcome, TurnCheckpointType, build_workspace_roots,
    normalize_chat_title,
};
use nmd_agent_core::client_lifecycle::ClientSessionCore;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::json_rpc::JsonRpcId;
use nmd_agent_core::stdio_transport::{WriteCancelOutcome, WriteCancelToken};
use nmd_base::id::{ExternalChatId, SubagentId};
use nmd_protocol::chat::{
    ChatConfigOption, ContextUsage, SlashCommand, SteeringMode, SubagentStatus,
    SubagentStopOutcome, is_thought_level_option_id,
};
use nmd_storage::mcp::McpServerConfig;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use self::notifications::{
    ReconcileChildOutcome, extract_response_thread_id, is_codex_method_unavailable,
    is_codex_thread_read_unavailable, map_codex_error, map_codex_resume_error,
    reconcile_child_thread, settle_turn_from_status, spawn_message_pump,
};
use crate::codex::descriptor::codex_capabilities;
use crate::codex::normalize::{
    CODEX_DEFAULT_MODE_ID, CODEX_FULL_ACCESS_UI_MODE, CodexConfigSnapshot,
    build_codex_config_options, build_codex_sandbox_policy, extract_codex_thread_read_info,
    get_codex_mode_preset, infer_codex_mode_id, map_mcp_servers_to_codex_config,
    map_prompt_to_codex_inputs, normalize_codex_skills, normalize_codex_thread_read_history,
};
use crate::codex::pool::CodexSharedServer;
use crate::codex::title::CodexTitleGenerator;

const MAX_COMMAND_OUTPUT_TAIL_BYTES: usize = 65_536;
const STEER_TURN_ID_WAIT_TIMEOUT: Duration = Duration::from_secs(3);
const POST_TURN_RECONCILE_TIMEOUT: Duration = Duration::from_secs(2);
const POST_TURN_CHILD_POLL_INTERVAL: Duration = Duration::from_millis(1500);

struct CodexTurnMeta {
    local_seq: u64,
    thread_id: String,
    turn_id: Option<String>,
    turn_id_tx: watch::Sender<Option<String>>,
    cancel_token: Option<WriteCancelToken>,
    interrupt_sent: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexCompactionSource {
    ItemCompleted,
    ThreadCompacted,
}

#[derive(Default)]
struct ChildThreadState {
    parent_thread_id: Option<String>,
    active_turn_id: Option<String>,
    is_active: bool,
    saw_running: bool,
    streamed_agent_items: HashSet<String>,
    streamed_reasoning_items: HashSet<String>,
    command_output_tails: HashMap<String, String>,
}

struct CodexClientState {
    session: ClientSessionCore<CodexTurnMeta, JsonRpcId>,
    active_cwd: String,
    active_workspace_roots: Vec<String>,
    config: CodexConfigSnapshot,
    next_turn_seq: u64,
    last_turn_usage: Option<ContextUsage>,
    last_compaction: Option<(Option<String>, CodexCompactionSource)>,
    streamed_agent_items: HashSet<String>,
    streamed_reasoning_items: HashSet<String>,
    seen_async_question_items: HashSet<String>,
    command_output_tails: HashMap<String, String>,
    skills_by_name: Arc<HashMap<String, SlashCommand>>,
    child_threads: HashMap<String, ChildThreadState>,
    telemetry: Option<ProviderTelemetryHandle>,
}

impl CodexClientState {
    fn effective_workspace_roots(&self) -> Vec<String> {
        if !self.active_workspace_roots.is_empty() {
            self.active_workspace_roots.clone()
        } else if !self.active_cwd.is_empty() {
            vec![self.active_cwd.clone()]
        } else {
            Vec::new()
        }
    }

    fn bind_turn_id_and_take_interrupt(
        &mut self,
        turn_id: Option<&str>,
        clear_cancel_token: bool,
    ) -> Option<(String, String)> {
        let turn = self.session.active_turn.as_mut()?;

        if clear_cancel_token {
            turn.meta.cancel_token = None;
        }

        if turn.meta.turn_id.is_none()
            && let Some(tid) = turn_id
        {
            turn.meta.turn_id = Some(tid.to_string());
            let _ = turn.meta.turn_id_tx.send(Some(tid.to_string()));
        }

        if turn.cancel_requested()
            && !turn.meta.interrupt_sent
            && let Some(tid) = turn.meta.turn_id.clone()
        {
            turn.meta.interrupt_sent = true;
            Some((turn.meta.thread_id.clone(), tid))
        } else {
            None
        }
    }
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
    child_poll_handle: Mutex<Option<JoinHandle<()>>>,
}

impl CodexClient {
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        server: Arc<CodexSharedServer>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        Self::new_with_telemetry(server, None)
    }

    pub fn new_with_telemetry(
        server: Arc<CodexSharedServer>,
        telemetry: Option<ProviderTelemetryHandle>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        let (subscriber_id, server_rx) = server.attach_subscriber();
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let state = Arc::new(Mutex::new(CodexClientState {
            session: ClientSessionCore::new("Codex"),
            active_cwd: String::new(),
            active_workspace_roots: Vec::new(),
            config: CodexConfigSnapshot {
                mode_id: CODEX_DEFAULT_MODE_ID.to_string(),
                models: Vec::new(),
                current_model: None,
                current_effort: None,
                allow_bypass_permissions: server.allow_bypass_permissions(),
            },
            next_turn_seq: 0,
            last_turn_usage: None,
            last_compaction: None,
            streamed_agent_items: HashSet::new(),
            streamed_reasoning_items: HashSet::new(),
            seen_async_question_items: HashSet::new(),
            command_output_tails: HashMap::new(),
            skills_by_name: Arc::new(HashMap::new()),
            child_threads: HashMap::new(),
            telemetry,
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
            child_poll_handle: Mutex::new(None),
        });

        (client, events_rx)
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

        if let Some(prev) = guard.session.active_session_id.take()
            && prev != thread_id
        {
            self.server.unregister_thread(&prev, self.subscriber_id);
            guard.seen_async_question_items.clear();
            guard.child_threads.clear();
            if let Some(handle) = self.child_poll_handle.lock().take() {
                handle.abort();
            }
        }

        guard.session.active_session_id = Some(thread_id.to_string());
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

    async fn open_thread_session(
        &self,
        method: &str,
        source_thread: Option<(ExternalChatId, bool)>,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<ChatSessionStart, ChatError> {
        self.state.lock().session.require_initialized()?;
        let (workspace_roots, mut params) =
            self.build_base_thread_params(&cwd, &additional_dirs, &mcp_servers);
        let is_resume = method == "thread/resume";

        if let Some((ref ext_id, exclude_turns)) = source_thread {
            params.insert(
                "threadId".to_string(),
                Value::String(ext_id.as_str().to_string()),
            );
            params.insert("excludeTurns".to_string(), Value::Bool(exclude_turns));
        } else if let Some(model) = self.state.lock().config.current_model.clone() {
            params.insert("model".to_string(), Value::String(model));
        }

        let response = self
            .server
            .request(method, Value::Object(params))
            .await
            .map_err(|error| match &source_thread {
                Some((ext_id, _)) if is_resume => map_codex_resume_error(ext_id.as_str(), error),
                _ => map_codex_error(error),
            })?;

        let thread_id = match extract_response_thread_id(&response) {
            Ok(id) => id,
            Err(_) if is_resume => source_thread
                .as_ref()
                .map(|(id, _)| id.as_str().to_string())
                .unwrap_or_default(),
            Err(err) => return Err(err),
        };

        let skills_cwd = cwd.clone();
        let (config_options, downgraded_bypass) =
            self.bind_thread(&thread_id, cwd, workspace_roots, &response, is_resume);

        if is_resume {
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
        }

        let commands = self.fetch_workspace_skills(&skills_cwd).await;

        Ok(ChatSessionStart {
            external_chat_id: ExternalChatId::from(thread_id),
            config_options,
            commands,
        })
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
        let mut skills_map = HashMap::with_capacity(skills.len());

        for skill in &skills {
            skills_map.insert(skill.name.to_ascii_lowercase(), skill.clone());
        }

        let next_skills = Arc::new(skills_map);
        let prev_skills = mem::replace(&mut self.state.lock().skills_by_name, next_skills);
        drop(prev_skills);

        skills
    }

    async fn reconcile_active_child_threads(&self, fallback_terminal: Option<SubagentStatus>) {
        let active_ids: Vec<String> = self
            .state
            .lock()
            .child_threads
            .iter()
            .filter(|(_, child)| child.is_active)
            .map(|(id, _)| id.clone())
            .collect();

        for child_tid in active_ids {
            if self.state.lock().session.closed {
                break;
            }

            let _ = reconcile_child_thread(
                &self.server,
                &self.state,
                &self.events_tx,
                &child_tid,
                fallback_terminal,
            )
            .await;
        }
    }

    fn ensure_post_turn_child_watcher(&self) {
        let mut slot = self.child_poll_handle.lock();

        if slot.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }

        let server = Arc::clone(&self.server);
        let state = Arc::clone(&self.state);
        let events_tx = self.events_tx.clone();

        *slot = Some(tokio::spawn(async move {
            loop {
                sleep(POST_TURN_CHILD_POLL_INTERVAL).await;

                let (closed, turn_active, active_ids) = {
                    let guard = state.lock();

                    let active_ids: Vec<String> = guard
                        .child_threads
                        .iter()
                        .filter(|(_, child)| child.is_active)
                        .map(|(id, _)| id.clone())
                        .collect();

                    (
                        guard.session.closed,
                        guard.session.active_turn.is_active(),
                        active_ids,
                    )
                };

                if closed || active_ids.is_empty() {
                    break;
                }

                if turn_active {
                    continue;
                }

                for child_tid in active_ids {
                    if state.lock().session.closed {
                        return;
                    }

                    let _ = reconcile_child_thread(
                        &server,
                        &state,
                        &events_tx,
                        &child_tid,
                        Some(SubagentStatus::Completed),
                    )
                    .await;
                }
            }
        }));
    }
}

impl AgentClient for CodexClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        Box::pin(async move {
            let catalog = self.server.ensure_ready().await?;

            if catalog.requires_auth {
                return Err(ChatError::auth_required("Codex account is not signed in."));
            }

            {
                let mut guard = self.state.lock();
                guard.session.mark_initialized()?;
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
                    session_policy: Some(codex_capabilities().default_session_policy),
                },
            })
        })
    }

    fn open_session(
        &self,
        request: OpenSessionRequest,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async move {
            let (method, target) = match request.mode {
                OpenSessionMode::Start => ("thread/start", None),
                OpenSessionMode::Load(external_chat_id)
                | OpenSessionMode::Resume(external_chat_id) => {
                    ("thread/resume", Some((external_chat_id, false)))
                }
                OpenSessionMode::Fork(source_external_chat_id) => {
                    ("thread/fork", Some((source_external_chat_id, true)))
                }
            };

            self.open_thread_session(
                method,
                target,
                request.cwd,
                request.additional_dirs,
                request.mcp_servers,
            )
            .await
        })
    }

    fn list_chats(
        &self,
        cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>> {
        Box::pin(async move {
            self.state.lock().session.require_initialized()?;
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
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        Box::pin(async move {
            let thread_id = external_chat_id.as_str().to_string();
            let title_prompt = submission.title_prompt.clone();

            let (mode_id, roots, current_model, current_effort, skills) = {
                let guard = self.state.lock();
                guard.session.require_initialized()?;

                if guard.session.active_turn.is_active() {
                    return Err(ChatError::busy("Codex turn is already in progress"));
                }

                (
                    guard.config.mode_id.clone(),
                    guard.effective_workspace_roots(),
                    guard.config.current_model.clone(),
                    guard.config.current_effort.clone(),
                    Arc::clone(&guard.skills_by_name),
                )
            };

            let preset = get_codex_mode_preset(&mode_id)
                .or_else(|| get_codex_mode_preset(CODEX_DEFAULT_MODE_ID))
                .expect("default Codex mode preset exists");

            let mut params = Map::new();
            params.insert("threadId".to_string(), Value::String(thread_id.clone()));
            params.insert(
                "input".to_string(),
                Value::Array(map_prompt_to_codex_inputs(&submission, &skills)),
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

            if let Some(ref model) = current_model {
                params.insert("model".to_string(), Value::String(model.clone()));
            }
            if let Some(ref effort) = current_effort {
                params.insert("effort".to_string(), Value::String(effort.clone()));
            }

            if preset.collaboration_mode == "plan"
                && let Some(ref model) = current_model
            {
                params.insert(
                    "collaborationMode".to_string(),
                    json!({
                        "mode": "plan",
                        "settings": {
                            "model": model,
                            "reasoning_effort": current_effort,
                            "developer_instructions": Value::Null,
                        }
                    }),
                );
            }

            let turn_params = Value::Object(params);

            {
                let guard = self.state.lock();
                guard.session.require_open()?;

                if guard.session.active_turn.is_active() {
                    return Err(ChatError::busy("Codex turn is already in progress"));
                }
            }

            let pending_call = self
                .server
                .enqueue_request("turn/start", turn_params)
                .await?;

            let mut done_rx = {
                let mut guard = self.state.lock();

                if let Err(err) = guard.session.require_open() {
                    let _ = pending_call.cancel_token.cancel();
                    return Err(err);
                }

                guard.next_turn_seq = guard.next_turn_seq.wrapping_add(1);
                let local_seq = guard.next_turn_seq;
                let (turn_id_tx, _turn_id_rx) = watch::channel(None);

                let waiter = match guard.session.active_turn.try_begin(
                    CodexTurnMeta {
                        local_seq,
                        thread_id: thread_id.clone(),
                        turn_id: None,
                        turn_id_tx,
                        cancel_token: Some(pending_call.cancel_token.clone()),
                        interrupt_sent: false,
                    },
                    "Codex turn is already in progress",
                ) {
                    Ok(waiter) => waiter,
                    Err(error) => {
                        let _ = pending_call.cancel_token.cancel();
                        return Err(error);
                    }
                };

                guard.streamed_agent_items.clear();
                guard.streamed_reasoning_items.clear();
                guard.command_output_tails.clear();
                guard.last_turn_usage = None;

                waiter
            };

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
                            ty: TurnCheckpointType::RemoteTurn,
                            id: tid.clone(),
                        });
                    }

                    let immediate_interrupt = self
                        .state
                        .lock()
                        .bind_turn_id_and_take_interrupt(resp_turn_id.as_deref(), true);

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
                            (guard.session.is_ready()
                                && guard.session.active_session_id.as_deref()
                                    == Some(thread_id.as_str()))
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
                    if let Some(settled) = done_rx.try_recv() {
                        return settled;
                    }

                    self.state.lock().session.active_turn.clear();

                    return Err(map_codex_error(error));
                }
            }

            let outcome = done_rx
                .await_outcome("Codex turn terminated unexpectedly before completion")
                .await;

            let is_cancelled = matches!(
                outcome,
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::Cancelled,
                    ..
                })
            );

            if is_cancelled {
                for child in self.state.lock().child_threads.values_mut() {
                    child.is_active = false;
                    child.active_turn_id = None;
                }
            } else {
                let has_active_children = self
                    .state
                    .lock()
                    .child_threads
                    .values()
                    .any(|child| child.is_active);

                if has_active_children {
                    let _ = timeout(
                        POST_TURN_RECONCILE_TIMEOUT,
                        self.reconcile_active_child_threads(Some(SubagentStatus::Completed)),
                    )
                    .await;

                    if self
                        .state
                        .lock()
                        .child_threads
                        .values()
                        .any(|child| child.is_active)
                    {
                        self.ensure_post_turn_child_watcher();
                    }
                }
            }

            outcome
        })
    }

    fn steer_turn(
        &self,
        external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<SteerOutcome, ChatError>> {
        Box::pin(async move {
            let (thread_id, local_seq, initial_turn_id, mut turn_id_rx, skills) = {
                let guard = self.state.lock();
                guard.session.require_initialized()?;

                let Some(turn) = guard.session.active_turn.as_ref() else {
                    return Ok(SteerOutcome::NoActiveTurn);
                };
                if turn.cancel_requested() {
                    return Ok(SteerOutcome::NoActiveTurn);
                }

                let thread_id = if turn.meta.thread_id.is_empty() {
                    external_chat_id.as_str().to_string()
                } else {
                    turn.meta.thread_id.clone()
                };

                (
                    thread_id,
                    turn.meta.local_seq,
                    turn.meta.turn_id.clone(),
                    turn.meta.turn_id_tx.subscribe(),
                    Arc::clone(&guard.skills_by_name),
                )
            };

            let input_items = map_prompt_to_codex_inputs(&submission, &skills);

            if input_items.is_empty() {
                return Err(ChatError::invalid_request("Prompt cannot be empty"));
            }

            let mut expected_turn_id = match initial_turn_id {
                Some(tid) if !tid.is_empty() => tid,
                _ => {
                    let wait_res = timeout(STEER_TURN_ID_WAIT_TIMEOUT, async {
                        loop {
                            if let Some(tid) = turn_id_rx.borrow().clone()
                                && !tid.is_empty()
                            {
                                return Some(tid);
                            }
                            if turn_id_rx.changed().await.is_err() {
                                return None;
                            }
                        }
                    })
                    .await;

                    match wait_res {
                        Ok(Some(tid)) => tid,
                        Ok(None) => return Ok(SteerOutcome::NoActiveTurn),
                        Err(_) => return Ok(SteerOutcome::Unsupported),
                    }
                }
            };

            {
                let guard = self.state.lock();
                guard.session.require_open()?;

                let Some(turn) =
                    guard.session.active_turn.as_ref().filter(|turn| {
                        turn.meta.local_seq == local_seq && !turn.cancel_requested()
                    })
                else {
                    return Ok(SteerOutcome::NoActiveTurn);
                };

                if let Some(tid) = turn.meta.turn_id.as_ref()
                    && !tid.is_empty()
                {
                    expected_turn_id = tid.clone();
                }
            }

            for attempt in 0..2 {
                let params = json!({
                    "threadId": thread_id,
                    "expectedTurnId": expected_turn_id,
                    "input": input_items,
                });

                match self.server.request("turn/steer", params).await {
                    Ok(_) => return Ok(SteerOutcome::Steered),
                    Err(error) if is_codex_method_unavailable(&error) => {
                        return Ok(SteerOutcome::Unsupported);
                    }
                    Err(error) => {
                        let lower = error.user_message().to_ascii_lowercase();

                        if lower.contains("no active turn") {
                            return Ok(SteerOutcome::NoActiveTurn);
                        }
                        if lower.contains("expected active turn id") {
                            if attempt == 0 {
                                let latest = self
                                    .state
                                    .lock()
                                    .session
                                    .active_turn
                                    .as_ref()
                                    .filter(|turn| {
                                        turn.meta.local_seq == local_seq && !turn.cancel_requested()
                                    })
                                    .and_then(|turn| turn.meta.turn_id.clone())
                                    .filter(|tid| !tid.is_empty() && tid != &expected_turn_id);

                                if let Some(updated_tid) = latest {
                                    expected_turn_id = updated_tid;
                                    continue;
                                }
                            }

                            return Ok(SteerOutcome::NoActiveTurn);
                        }
                        if lower.contains("cannot steer")
                            || lower.contains("not steerable")
                            || lower.contains("different output schema")
                        {
                            return Ok(SteerOutcome::Unsupported);
                        }

                        return Err(map_codex_error(error));
                    }
                }
            }

            Ok(SteerOutcome::NoActiveTurn)
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        Box::pin(async move {
            let cancel_token = {
                let mut guard = self.state.lock();
                guard.session.pending_interactions.cancel_all();
                let Some(turn) = guard.session.active_turn.request_cancel() else {
                    return Ok(());
                };
                turn.meta.cancel_token.take()
            };

            if let Some(token) = cancel_token
                && token.cancel() == WriteCancelOutcome::RemovedFromQueue
            {
                if let Some(finished) = self.state.lock().session.active_turn.take() {
                    finished.finish_cancelled(None);
                }

                return Ok(());
            }

            let interrupt_target = {
                let mut guard = self.state.lock();

                if let Some(meta) = guard.session.active_turn.meta_mut()
                    && !meta.interrupt_sent
                    && let Some(turn_id) = meta.turn_id.clone()
                {
                    meta.interrupt_sent = true;
                    Some((meta.thread_id.clone(), turn_id))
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
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        Box::pin(async move {
            self.state.lock().session.require_initialized()?;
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
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
        Box::pin(async move {
            self.state.lock().session.require_initialized()?;
            let _mutation_guard = self.config_mutation_lock.lock().await;
            let thread_id = external_chat_id.as_str();

            match config_id.as_str() {
                "mode" => self.apply_mode_change(thread_id, &value).await,
                "model" => self.apply_model_change(thread_id, &value).await,
                id if is_thought_level_option_id(id) => {
                    self.apply_effort_change(thread_id, &value).await
                }
                other => Err(ChatError::unsupported(format!(
                    "Unsupported Codex config option '{other}'"
                ))),
            }
        })
    }

    fn rewind_chat(
        &self,
        request: RewindChatRequest,
    ) -> BoxFuture<'_, Result<RewindChatOutcome, ChatError>> {
        Box::pin(async move {
            self.state.lock().session.require_initialized()?;

            if request.scope.includes_files() {
                return Err(ChatError::invalid_request(
                    "Codex does not support native file rewind",
                ));
            }
            if self.state.lock().session.active_turn.is_active() {
                return Err(ChatError::busy("Cannot rewind while a turn is running"));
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
                return Err(ChatError::invalid_request("No Codex turns to roll back"));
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
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        Box::pin(async move {
            let mut turn_id = self
                .state
                .lock()
                .child_threads
                .get(subagent_id.as_str())
                .and_then(|child| child.active_turn_id.clone());

            if turn_id.is_none() {
                match reconcile_child_thread(
                    &self.server,
                    &self.state,
                    &self.events_tx,
                    subagent_id.as_str(),
                    Some(SubagentStatus::Stopped),
                )
                .await
                {
                    ReconcileChildOutcome::Running {
                        active_turn_id: Some(tid),
                    } => {
                        turn_id = Some(tid);
                    }
                    ReconcileChildOutcome::Running {
                        active_turn_id: None,
                    }
                    | ReconcileChildOutcome::Settled(_)
                    | ReconcileChildOutcome::Pending => {
                        return Ok(SubagentStopOutcome::NotRunning);
                    }
                }
            }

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
                Ok(_) => {
                    if let Some(child) = self
                        .state
                        .lock()
                        .child_threads
                        .get_mut(subagent_id.as_str())
                    {
                        child.active_turn_id = None;
                        child.is_active = false;
                    }

                    Ok(SubagentStopOutcome::Stopped)
                }
                Err(err) => {
                    let lower = err.user_message().to_ascii_lowercase();

                    if lower.contains("not found")
                        || lower.contains("not running")
                        || lower.contains("not active")
                        || lower.contains("not loaded")
                        || lower.contains("already")
                        || lower.contains("no active turn")
                    {
                        let _ = reconcile_child_thread(
                            &self.server,
                            &self.state,
                            &self.events_tx,
                            subagent_id.as_str(),
                            Some(SubagentStatus::Stopped),
                        )
                        .await;

                        Ok(SubagentStopOutcome::NotRunning)
                    } else {
                        Err(map_codex_error(err))
                    }
                }
            }
        })
    }

    fn poll_background_work(&self, _external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.reconcile_active_child_threads(None).await;
        })
    }

    fn load_subagent_history(
        &self,
        _external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        Box::pin(async move {
            self.state.lock().session.require_initialized()?;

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
                    if is_codex_thread_read_unavailable(&err) {
                        return Ok(None);
                    }

                    return Err(map_codex_error(err));
                }
            };

            if let Some(info) = extract_codex_thread_read_info(&response) {
                let mut guard = self.state.lock();
                let entry = guard
                    .child_threads
                    .entry(subagent_id.as_str().to_string())
                    .or_default();

                match info.subagent_status {
                    Some(status) if status.is_terminal() => {
                        entry.is_active = false;
                        entry.active_turn_id = None;
                    }
                    Some(status) if status.is_active() => {
                        entry.is_active = true;
                        entry.saw_running = true;
                        if let Some(tid) = info.active_turn_id {
                            entry.active_turn_id = Some(tid);
                        }
                    }
                    _ => {}
                }
            }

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

                if !guard.session.is_ready() {
                    return;
                }

                guard.session.resolve_session_id(&external_chat_id)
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

    fn process_trees(&self) -> Vec<OwnedProcessTree> {
        self.server
            .process_tracker()
            .map(|t| OwnedProcessTree::shared_pool(t, "codex", &self.server, "Codex"))
            .into_iter()
            .collect()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let Some(active_turn) = self.state.lock().session.begin_close() else {
                return;
            };

            if let Some(mut turn) = active_turn {
                if let Some(token) = turn.meta.cancel_token.take() {
                    let _ = token.cancel();
                }

                turn.finish_cancelled(None);
            }

            self.title_gen.close();

            if let Some(handle) = self.child_poll_handle.lock().take() {
                handle.abort();
            }

            if let Some(handle) = self.pump_handle.lock().take() {
                handle.abort();
            }

            self.server.detach_subscriber(self.subscriber_id);
        })
    }
}
