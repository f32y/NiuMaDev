//! Claude Code CLI agent client managing subprocess lifecycle, control requests, and streaming turns.

#[cfg(any(test, feature = "test-support"))]
pub use self::connector::ConnectedClaudeStreams;
pub use self::connector::{ClaudeLaunchConfig, ClaudeStreamConnector};
pub use self::control::send_ephemeral_control_request;

mod connector;
mod control;
mod incoming;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_tokio::spawn_blocking;
use nmd_agent_core::active_turn::ActiveTurnSlot;
use nmd_agent_core::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClaudeUsageProbeData, ClientCapabilities,
    ClientEvent, InitializeOutcome, ListedExternalChat, LoadedSubagentHistory, OpenSessionMode,
    OpenSessionRequest, OwnedProcessTree, ProcessOwnership, PromptOutcome, PromptStopReason,
    PromptSubmission, ProviderTelemetryHandle, RewindChatOutcome, RewindChatRequest,
    normalize_chat_title, sanitize_additional_dirs,
};
use nmd_agent_core::drivers::driver_for_kind;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::QuotaProbeOutcome;
use nmd_agent_core::interaction_bridge::PendingInteractionMap;
use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess};
use nmd_agent_core::stdio_transport::{
    StdioIncoming, StdioLineTransport, WriteCancelOutcome, WriteCancelToken,
};
use nmd_agent_core::time::now_ms;
use nmd_agent_core::title_coordinator::TitleGenerationCoordinator;
use nmd_base::id::{ExternalChatId, ProviderId, SubagentId};
use nmd_protocol::chat::{
    ChatConfigOption, ContextUsage, SlashCommand, SlashCommandType, SteeringMode,
    SubagentStopOutcome, TokenUsageBreakdown, is_thought_level_option_id,
};
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderType};
use nmd_protocol::quota::ProviderQuotaSource;
use nmd_storage::mcp::McpServerConfig;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use self::connector::{ProcessClaudeConnector, summarize_claude_account_for_log};
use self::control::{fail_pending_state, send_claude_control_request};
use self::incoming::handle_incoming_message;
use crate::claude::normalize::{
    CLAUDE_DEFAULT_PERMISSION_MODE, ClaudeConfigSnapshot, ClaudeStartMode,
    DEFAULT_CLAUDE_CONTEXT_WINDOW_TOKENS, build_claude_cli_args, build_claude_config_options,
    build_claude_context_usage, build_claude_mcp_config_json, build_claude_user_message,
    claude_models_to_discovered, is_valid_effort_level, map_ui_mode_to_claude,
    merge_claude_commands, parse_claude_context_composition, parse_commands_list,
    parse_commands_list_with_kind, parse_discovered_models,
};
use crate::claude::quota::{
    ScopedLimitNameCache, normalize_claude_usage_response, update_scoped_limit_name_cache,
};
use crate::claude::subagent_tracker::{
    ChildStreamState, ClaudeSubagentTracker, is_provisional_subagent_id,
    load_claude_subagent_history,
};

const CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CLAUDE_FILE_CHECKPOINTING_ENV: &str = "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING";
const CLAUDE_TITLE_DESCRIPTION_CHARS: usize = 2_000;

#[derive(Default)]
struct ClaudeTurnMeta {
    write_cancel: Option<WriteCancelToken>,
}

struct StreamTrackerState {
    stream: ChildStreamState,
    known_window_tokens: u64,
    current_context_usage: Option<TokenUsageBreakdown>,
    last_turn_usage: Option<TokenUsageBreakdown>,
    last_auth_error: Option<String>,
    last_assistant_error: Option<String>,
}

impl StreamTrackerState {
    fn new() -> Self {
        Self {
            stream: ChildStreamState::default(),
            known_window_tokens: DEFAULT_CLAUDE_CONTEXT_WINDOW_TOKENS,
            current_context_usage: None,
            last_turn_usage: None,
            last_auth_error: None,
            last_assistant_error: None,
        }
    }

    fn context_window_usage(&self) -> Option<ContextUsage> {
        build_claude_context_usage(
            self.current_context_usage,
            self.last_turn_usage,
            self.known_window_tokens,
        )
    }

    fn reset_turn(&mut self) {
        self.stream = ChildStreamState::default();
        self.last_auth_error = None;
        self.last_assistant_error = None;
    }
}

struct ClaudeClientCore {
    session_id: String,
    transport: Option<Arc<StdioLineTransport>>,
    process: Option<ManagedProcess>,
    config: ClaudeConfigSnapshot,
    effort_selected: bool,
    known_commands: Vec<SlashCommand>,
    account: Option<Value>,
    telemetry: Option<ProviderTelemetryHandle>,
    provider_id: Option<ProviderId>,
    scoped_limit_names: Option<ScopedLimitNameCache>,
    pending_control_requests: HashMap<String, oneshot::Sender<Result<Value, ChatError>>>,
    incoming_control_cancels: PendingInteractionMap<String>,
    active_turn: ActiveTurnSlot<ClaudeTurnMeta>,
    stream_tracker: StreamTrackerState,
    subagents: ClaudeSubagentTracker,
    title_coordinator: TitleGenerationCoordinator,
    context_composition_in_flight: bool,
    closed: bool,
}

fn spawn_refresh_context_composition(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let Ok(handle) = Handle::try_current() else {
        return;
    };

    {
        let mut guard = core.lock();
        if guard.closed || guard.transport.is_none() || guard.context_composition_in_flight {
            return;
        }
        guard.context_composition_in_flight = true;
    }

    let core = Arc::clone(core);
    let events_tx = events_tx.clone();

    handle.spawn(async move {
        let result = send_claude_control_request(
            &core,
            json!({
                "subtype": "get_context_usage",
            }),
        )
        .await;

        let Ok(body) = result else {
            core.lock().context_composition_in_flight = false;
            return;
        };

        let composition = parse_claude_context_composition(&body);

        let (seeded_usage, should_emit) = {
            let mut guard = core.lock();
            guard.context_composition_in_flight = false;

            if guard.closed {
                return;
            }

            let seeded = composition.as_ref().and_then(|comp| {
                if let Some(max_tokens) = comp.max_tokens {
                    guard.stream_tracker.known_window_tokens = max_tokens;
                }

                if guard.stream_tracker.current_context_usage.is_none() && comp.used_tokens > 0 {
                    guard.stream_tracker.current_context_usage =
                        Some(TokenUsageBreakdown::total_only(comp.used_tokens));
                    guard.stream_tracker.context_window_usage()
                } else {
                    None
                }
            });

            (seeded, composition.is_some())
        };

        if should_emit && let Some(composition) = composition {
            let _ = events_tx.send(ClientEvent::ContextCompositionUpdated(Some(composition)));
        }
        if let Some(usage) = seeded_usage {
            let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
        }
    });
}

/// Pure Rust Claude Code CLI provider client implementing the bidirectional `stream-json`
/// control protocol directly over `StdioLineTransport` without any Node.js or third-party SDK.
pub struct ClaudeClient {
    connector: Arc<dyn ClaudeStreamConnector>,
    extra_args: Vec<String>,
    config_dir: Option<String>,
    env_overrides: BTreeMap<String, String>,
    core: Arc<Mutex<ClaudeClientCore>>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    config_mutation_lock: AsyncMutex<()>,
    pump_task: Mutex<Option<JoinHandle<()>>>,
}

impl ClaudeClient {
    pub fn new(launch: ClaudeLaunchConfig) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        Self::new_with_telemetry(launch, None)
    }

    pub fn new_with_telemetry(
        launch: ClaudeLaunchConfig,
        telemetry: Option<ProviderTelemetryHandle>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        let allow_bypass = launch.allow_bypass_permissions;
        let extra_args = launch.extra_args.clone();
        let config_dir = launch.config_dir.clone();
        let env_overrides = launch.env_overrides.clone();
        let connector: Arc<dyn ClaudeStreamConnector> = Arc::new(ProcessClaudeConnector { launch });

        Self::with_connector_and_env(
            connector,
            allow_bypass,
            extra_args,
            config_dir,
            env_overrides,
            telemetry,
            None,
            None,
        )
    }

    pub(crate) fn new_with_quota_state(
        launch: ClaudeLaunchConfig,
        telemetry: Option<ProviderTelemetryHandle>,
        provider_id: ProviderId,
        scoped_limit_names: ScopedLimitNameCache,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        let allow_bypass = launch.allow_bypass_permissions;
        let extra_args = launch.extra_args.clone();
        let config_dir = launch.config_dir.clone();
        let env_overrides = launch.env_overrides.clone();
        let connector: Arc<dyn ClaudeStreamConnector> = Arc::new(ProcessClaudeConnector { launch });

        Self::with_connector_and_env(
            connector,
            allow_bypass,
            extra_args,
            config_dir,
            env_overrides,
            telemetry,
            Some(provider_id),
            Some(scoped_limit_names),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_connector(
        connector: Arc<dyn ClaudeStreamConnector>,
        allow_bypass_permissions: bool,
        extra_args: Vec<String>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        Self::with_connector_and_env(
            connector,
            allow_bypass_permissions,
            extra_args,
            None,
            BTreeMap::new(),
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_connector_and_env(
        connector: Arc<dyn ClaudeStreamConnector>,
        allow_bypass_permissions: bool,
        extra_args: Vec<String>,
        config_dir: Option<String>,
        env_overrides: BTreeMap<String, String>,
        telemetry: Option<ProviderTelemetryHandle>,
        provider_id: Option<ProviderId>,
        scoped_limit_names: Option<ScopedLimitNameCache>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let core = Arc::new(Mutex::new(ClaudeClientCore {
            session_id: String::new(),
            transport: None,
            process: None,
            config: ClaudeConfigSnapshot {
                permission_mode: CLAUDE_DEFAULT_PERMISSION_MODE.to_string(),
                models: Vec::new(),
                current_model: None,
                current_effort: None,
                fast_mode: false,
                thinking_enabled: true,
                allow_bypass_permissions,
            },
            effort_selected: false,
            known_commands: Vec::new(),
            account: None,
            telemetry,
            provider_id,
            scoped_limit_names,
            pending_control_requests: HashMap::new(),
            incoming_control_cancels: PendingInteractionMap::new(),
            active_turn: ActiveTurnSlot::new(),
            stream_tracker: StreamTrackerState::new(),
            subagents: ClaudeSubagentTracker::new(),
            title_coordinator: TitleGenerationCoordinator::new(),
            context_composition_in_flight: false,
            closed: false,
        }));

        let client = Arc::new(Self {
            connector,
            extra_args,
            config_dir,
            env_overrides,
            core,
            events_tx,
            config_mutation_lock: AsyncMutex::new(()),
            pump_task: Mutex::new(None),
        });

        (client, events_rx)
    }

    pub fn discovered_models(&self) -> Vec<DiscoveredProviderModel> {
        let core = self.core.lock();
        claude_models_to_discovered(&core.config.models, core.config.current_model.as_deref())
    }

    async fn start_session_process(
        &self,
        mode: ClaudeStartMode<'_>,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<ChatSessionStart, ChatError> {
        let (permission_mode, allow_bypass) = {
            let core = self.core.lock();

            if core.closed {
                return Err(ChatError::not_ready("Claude client is closed"));
            }

            (
                core.config.permission_mode.clone(),
                core.config.allow_bypass_permissions,
            )
        };

        let mcp_json = build_claude_mcp_config_json(&mcp_servers);
        let sanitized_dirs = sanitize_additional_dirs(&cwd, &additional_dirs);

        let args = build_claude_cli_args(
            mode,
            &permission_mode,
            allow_bypass,
            mcp_json.as_deref(),
            &sanitized_dirs,
            &self.extra_args,
        );
        let connected = self.connector.connect(args, PathBuf::from(&cwd)).await?;

        let (prev_transport, prev_process) = {
            let mut core = self.core.lock();
            let prev_t = core.transport.replace(Arc::clone(&connected.transport));
            let prev_p = core.process.take();
            core.process = connected.process;
            core.stream_tracker.reset_turn();
            core.subagents.clear_all();
            core.known_commands.clear();
            core.effort_selected = false;

            core.title_coordinator.reset_session();

            (prev_t, prev_p)
        };

        if let Some(old_pump) = self.pump_task.lock().take() {
            old_pump.abort();
        }
        if let Some(old_t) = prev_transport {
            old_t.close().await;
        }
        if let Some(old_p) = prev_process {
            old_p.terminate(DEFAULT_TERMINATE_GRACE).await;
        }

        self.spawn_incoming_pump(connected.incoming_rx);
        let init_response = self
            .send_control_request(json!({ "subtype": "initialize" }))
            .await?;
        let models = parse_discovered_models(init_response.get("models"));

        let raw_model_summaries: Vec<String> = init_response
            .get("models")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_object)
                    .map(|obj| {
                        let value = obj.get("value").and_then(Value::as_str).unwrap_or("");
                        let resolved = obj
                            .get("resolvedModel")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let display = obj.get("displayName").and_then(Value::as_str).unwrap_or("");

                        if resolved.is_empty() {
                            format!("{value} ({display})")
                        } else {
                            format!("{value} => {resolved} ({display})")
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        let claude_version = init_response
            .get("claude_code_version")
            .and_then(Value::as_str)
            .unwrap_or("");
        let account = init_response.get("account").cloned();
        let account_summary = summarize_claude_account_for_log(account.as_ref());

        let (session_id, config_options, commands, selected_current_model) = {
            let mut core = self.core.lock();
            core.account = account;
            let init_commands = parse_commands_list(init_response.get("commands"));
            let init_skills =
                parse_commands_list_with_kind(init_response.get("skills"), SlashCommandType::Skill);

            if !init_commands.is_empty() || !init_skills.is_empty() {
                let with_cmds = merge_claude_commands(&core.known_commands, &init_commands);
                core.known_commands = merge_claude_commands(&with_cmds, &init_skills);
            }

            if !models.is_empty() {
                if core.config.current_model.is_none() {
                    core.config.current_model = Some(models[0].value.clone());
                }
                core.config.models = models;
            }

            if !core.effort_selected
                && let Some(effort) = init_response
                    .get("effort")
                    .or_else(|| init_response.get("effortLevel"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| is_valid_effort_level(val))
            {
                core.config.current_effort = Some(effort.to_string());
            }

            if let Some(init_sid) = init_response
                .get("session_id")
                .or_else(|| init_response.get("sessionId"))
                .and_then(Value::as_str)
                .filter(|val| !val.trim().is_empty())
            {
                core.session_id = init_sid.to_string();
            }

            let resolved_sid = if core.session_id.is_empty() {
                let generated = Uuid::new_v4().to_string();
                core.session_id = generated.clone();
                generated
            } else {
                core.session_id.clone()
            };

            let options = build_claude_config_options(&core.config);
            let known_commands = core.known_commands.clone();
            let current_model = core.config.current_model.clone();
            (resolved_sid, options, known_commands, current_model)
        };

        tracing::debug!(
            session_id = session_id.as_str(),
            claude_code_version = claude_version,
            account = %account_summary,
            discovered_models = ?raw_model_summaries,
            current_model = ?selected_current_model,
            "Claude session initialized"
        );

        spawn_refresh_context_composition(&self.core, &self.events_tx);

        Ok(ChatSessionStart {
            external_chat_id: ExternalChatId::from(session_id),
            config_options,
            commands,
        })
    }

    async fn send_control_request(&self, request_body: Value) -> Result<Value, ChatError> {
        send_claude_control_request(&self.core, request_body).await
    }

    fn spawn_generate_session_title(&self, raw_prompt: String) {
        let description: String = raw_prompt
            .trim()
            .chars()
            .take(CLAUDE_TITLE_DESCRIPTION_CHARS)
            .collect();

        if description.is_empty() {
            return;
        }

        let provisional_title = TitleGenerationCoordinator::provisional_title(&raw_prompt);

        let (epoch, session_id, current_model) = {
            let mut core = self.core.lock();

            if core.closed || core.transport.is_none() {
                tracing::debug!(
                    closed = core.closed,
                    has_transport = core.transport.is_some(),
                    in_flight = core.title_coordinator.is_in_flight(),
                    "skipping Claude generate_session_title"
                );

                return;
            }

            let Some(ticket) = core.title_coordinator.try_begin() else {
                tracing::debug!(
                    closed = core.closed,
                    has_transport = core.transport.is_some(),
                    in_flight = core.title_coordinator.is_in_flight(),
                    "skipping Claude generate_session_title"
                );

                return;
            };

            (
                ticket.epoch,
                core.session_id.clone(),
                core.config.current_model.clone(),
            )
        };

        let core = Arc::clone(&self.core);
        let events_tx = self.events_tx.clone();

        tokio::spawn(async move {
            let result = send_claude_control_request(
                &core,
                json!({
                    "subtype": "generate_session_title",
                    "description": description,
                    "persist": true,
                }),
            )
            .await;

            let still_valid = {
                let mut guard = core.lock();
                !guard.closed && guard.title_coordinator.finish(epoch)
            };

            if !still_valid {
                tracing::debug!(
                    session_id = session_id.as_str(),
                    "discarding Claude generate_session_title result (session closed or renamed)"
                );
                return;
            }

            let fallback_title = match result {
                Ok(body) => {
                    let title = body
                        .get("title")
                        .and_then(Value::as_str)
                        .map(normalize_chat_title)
                        .filter(|val| !val.is_empty());

                    if let Some(title) = title {
                        let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                            title: Some(title),
                            updated_at_ms: None,
                        });
                        return;
                    }

                    tracing::debug!(
                        session_id = session_id.as_str(),
                        current_model = ?current_model,
                        response = %body,
                        fallback_title = ?provisional_title,
                        "Claude generate_session_title returned no title; falling back to provisional title"
                    );

                    provisional_title
                }
                Err(error) => {
                    tracing::debug!(
                        session_id = session_id.as_str(),
                        current_model = ?current_model,
                        error = %error,
                        fallback_title = ?provisional_title,
                        "Claude generate_session_title failed; falling back to provisional title"
                    );

                    provisional_title
                }
            };

            let Some(fallback_title) = fallback_title else {
                return;
            };

            let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                title: Some(fallback_title.clone()),
                updated_at_ms: None,
            });

            let can_persist = {
                let guard = core.lock();
                !guard.closed
                    && guard.transport.is_some()
                    && guard.title_coordinator.is_current(epoch)
            };

            if can_persist
                && let Err(error) = send_claude_control_request(
                    &core,
                    json!({
                        "subtype": "rename_session",
                        "title": fallback_title,
                    }),
                )
                .await
            {
                tracing::debug!(
                    session_id = session_id.as_str(),
                    error = %error,
                    "Claude rename_session failed after provisional title fallback"
                );
            }
        });
    }

    fn spawn_incoming_pump(&self, mut incoming_rx: mpsc::Receiver<StdioIncoming>) {
        let core = Arc::clone(&self.core);
        let events_tx = self.events_tx.clone();

        let handle = tokio::spawn(async move {
            while let Some(frame) = incoming_rx.recv().await {
                match frame {
                    StdioIncoming::Line(line) => {
                        let trimmed = line.trim();

                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
                            tracing::debug!("Ignoring non-JSON line from Claude CLI stdout");
                            continue;
                        };

                        handle_incoming_message(&core, &events_tx, parsed);
                    }
                    StdioIncoming::OversizedFrame { dropped_bytes } => {
                        tracing::warn!(
                            dropped_bytes,
                            "Dropped oversized NDJSON frame from Claude CLI stdout"
                        );
                    }
                    StdioIncoming::Closed { error } => {
                        let reason =
                            error.unwrap_or_else(|| "Claude CLI process exited".to_string());
                        fail_pending_state(&core, &reason);
                        let is_closed = core.lock().closed;

                        if !is_closed {
                            let _ = events_tx.send(ClientEvent::Disconnected { reason });
                        }

                        break;
                    }
                }
            }
        });
        *self.pump_task.lock() = Some(handle);
    }
}

impl AgentClient for ClaudeClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        Box::pin(async move {
            Ok(InitializeOutcome {
                agent_name: Some("Claude Code".to_string()),
                agent_version: None,
                capabilities: ClientCapabilities {
                    supports_images: true,
                    supports_load: true,
                    supports_resume: true,
                    supports_fork: true,
                    supports_list: false,
                    supports_additional_dirs: true,
                    supports_rewind_conversation: true,
                    supports_rewind_files: true,
                    steering_mode: Some(SteeringMode::PromptInject),
                    session_policy: Some(
                        driver_for_kind(ProviderType::Claude).default_session_policy(),
                    ),
                },
            })
        })
    }

    fn open_session(
        &self,
        request: OpenSessionRequest,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async move {
            match request.mode {
                OpenSessionMode::Start => {
                    let session_id = Uuid::new_v4().to_string();
                    self.core.lock().session_id = session_id.clone();

                    self.start_session_process(
                        ClaudeStartMode::New {
                            session_id: &session_id,
                        },
                        request.cwd,
                        request.additional_dirs,
                        request.mcp_servers,
                    )
                    .await
                }
                OpenSessionMode::Load(external_chat_id)
                | OpenSessionMode::Resume(external_chat_id) => {
                    let sid = external_chat_id.as_str().to_string();
                    self.core.lock().session_id = sid.clone();

                    self.start_session_process(
                        ClaudeStartMode::Resume { session_id: &sid },
                        request.cwd,
                        request.additional_dirs,
                        request.mcp_servers,
                    )
                    .await
                }
                OpenSessionMode::Fork(source_external_chat_id) => {
                    self.core.lock().session_id.clear();

                    self.start_session_process(
                        ClaudeStartMode::Fork {
                            source_session_id: source_external_chat_id.as_str(),
                        },
                        request.cwd,
                        request.additional_dirs,
                        request.mcp_servers,
                    )
                    .await
                }
            }
        })
    }

    fn list_chats(
        &self,
        _cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn send_prompt(
        &self,
        external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        Box::pin(async move {
            let (transport, session_id, current_model, permission_mode, current_effort) = {
                let core = self.core.lock();

                if core.closed {
                    return Err(ChatError::not_ready("Claude client is closed"));
                }
                if core.active_turn.is_active() {
                    return Err(ChatError::busy("A Claude prompt turn is already active"));
                }
                let Some(transport) = core.transport.clone() else {
                    return Err(ChatError::not_ready("Claude process is not running"));
                };

                let sid = if core.session_id.is_empty() {
                    external_chat_id.as_str().to_string()
                } else {
                    core.session_id.clone()
                };

                (
                    transport,
                    sid,
                    core.config.current_model.clone(),
                    core.config.permission_mode.clone(),
                    core.config.current_effort.clone(),
                )
            };

            tracing::debug!(
                session_id = session_id.as_str(),
                current_model = ?current_model,
                permission_mode = permission_mode.as_str(),
                current_effort = ?current_effort,
                "sending prompt to Claude CLI"
            );

            let title_prompt = submission.title_prompt.clone();
            let user_msg = build_claude_user_message(&session_id, &submission);
            let encoded = serde_json::to_string(&user_msg)?;
            let ticket = transport.enqueue_line(&encoded)?;

            let turn_waiter = {
                let mut core = self.core.lock();

                if core.closed {
                    let _ = ticket.cancel_token.cancel();
                    return Err(ChatError::not_ready("Claude client is closed"));
                }

                let waiter = match core.active_turn.try_begin(
                    ClaudeTurnMeta {
                        write_cancel: Some(ticket.cancel_token.clone()),
                    },
                    "A Claude prompt turn is already active",
                ) {
                    Ok(waiter) => waiter,
                    Err(err) => {
                        let _ = ticket.cancel_token.cancel();
                        return Err(err);
                    }
                };

                core.stream_tracker.reset_turn();

                waiter
            };

            let write_result = ticket.completion.await;

            if let Err(error) = match write_result {
                Ok(inner) => inner,
                Err(_) => Err(ChatError::not_ready("Stdio writer closed during prompt")),
            } {
                let was_cancelled = self
                    .core
                    .lock()
                    .active_turn
                    .take()
                    .is_some_and(|turn| turn.cancel_requested())
                    || ticket.cancel_token.is_cancelled();

                if was_cancelled {
                    return Ok(PromptOutcome {
                        stop_reason: PromptStopReason::Cancelled,
                        usage: None,
                    });
                }

                return Err(error);
            }

            {
                let mut core = self.core.lock();
                if let Some(meta) = core.active_turn.meta_mut() {
                    meta.write_cancel = None;
                }
            }

            // Enqueue title generation only after the opening user message has reached Claude's
            // stdin so `persist: true` attaches the generated name to the live session file.
            if let Some(prompt) = title_prompt {
                self.spawn_generate_session_title(prompt);
            }

            turn_waiter
                .await_outcome("Claude turn terminated unexpectedly before result")
                .await
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        Box::pin(async move {
            let write_cancel = {
                let mut core = self.core.lock();
                core.incoming_control_cancels.cancel_all();
                let Some(turn) = core.active_turn.request_cancel() else {
                    return Ok(());
                };
                turn.meta.write_cancel.take()
            };

            if let Some(token) = write_cancel
                && token.cancel() == WriteCancelOutcome::RemovedFromQueue
            {
                return Ok(());
            }

            let _ = self
                .send_control_request(json!({ "subtype": "interrupt" }))
                .await;

            Ok(())
        })
    }

    fn set_mode(
        &self,
        _external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        Box::pin(async move {
            let _guard = self.config_mutation_lock.lock().await;
            self.apply_permission_mode_locked(&mode_id).await?;
            Ok(())
        })
    }

    fn set_config_option(
        &self,
        _external_chat_id: ExternalChatId,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
        Box::pin(async move {
            let _guard = self.config_mutation_lock.lock().await;

            match config_id.as_str() {
                "mode" => self.apply_permission_mode_locked(&value).await,
                "model" => {
                    let trimmed = value.trim();

                    if trimmed.is_empty() {
                        return Err(ChatError::invalid_request("Model slug cannot be empty"));
                    }

                    let (session_id, previous_model) = {
                        let core = self.core.lock();
                        (core.session_id.clone(), core.config.current_model.clone())
                    };

                    tracing::debug!(
                        session_id = session_id.as_str(),
                        previous_model = ?previous_model,
                        requested_model = trimmed,
                        "sending Claude set_model control request"
                    );

                    let response = match self
                        .send_control_request(json!({
                            "subtype": "set_model",
                            "model": trimmed,
                        }))
                        .await
                    {
                        Ok(resp) => {
                            tracing::debug!(
                                session_id = session_id.as_str(),
                                requested_model = trimmed,
                                response = %resp,
                                "Claude set_model succeeded"
                            );

                            resp
                        }
                        Err(err) => {
                            tracing::warn!(
                                session_id = session_id.as_str(),
                                previous_model = ?previous_model,
                                requested_model = trimmed,
                                error = %err,
                                "Claude set_model failed"
                            );

                            return Err(err);
                        }
                    };

                    let _ = response;
                    let mut core = self.core.lock();
                    core.config.current_model = Some(trimmed.to_string());

                    Ok(build_claude_config_options(&core.config))
                }
                id if is_thought_level_option_id(id) => {
                    let trimmed = value.trim();

                    if !is_valid_effort_level(trimmed) {
                        return Err(ChatError::invalid_request(
                            "Claude effort level cannot be empty".to_string(),
                        ));
                    }

                    self.send_control_request(json!({
                        "subtype": "apply_flag_settings",
                        "settings": { "effortLevel": trimmed },
                    }))
                    .await?;

                    let mut core = self.core.lock();
                    core.config.current_effort = Some(trimmed.to_string());
                    core.effort_selected = true;

                    Ok(build_claude_config_options(&core.config))
                }
                "fast_mode" | "fastMode" => {
                    let enabled = value == "true";

                    self.send_control_request(json!({
                        "subtype": "apply_flag_settings",
                        "settings": { "fastMode": enabled },
                    }))
                    .await?;

                    let mut core = self.core.lock();
                    core.config.fast_mode = enabled;

                    Ok(build_claude_config_options(&core.config))
                }
                "thinking" => {
                    let enabled = value != "false";

                    self.send_control_request(json!({
                        "subtype": "apply_flag_settings",
                        "settings": { "alwaysThinkingEnabled": enabled },
                    }))
                    .await?;

                    let mut core = self.core.lock();
                    core.config.thinking_enabled = enabled;

                    Ok(build_claude_config_options(&core.config))
                }
                other => Err(ChatError::invalid_request(format!(
                    "Unsupported Claude config option: {other}"
                ))),
            }
        })
    }

    fn rewind_chat(
        &self,
        request: RewindChatRequest,
    ) -> BoxFuture<'_, Result<RewindChatOutcome, ChatError>> {
        Box::pin(async move {
            let _guard = self.config_mutation_lock.lock().await;

            {
                let core = self.core.lock();

                if core.closed {
                    return Err(ChatError::not_ready("Claude client is closed"));
                }
                if core.active_turn.is_active() {
                    return Err(ChatError::busy("Cannot rewind while a turn is running"));
                }
            }

            let mut outcome = RewindChatOutcome::default();

            if request.scope.includes_files() {
                let user_msg_id = request
                    .target_user_message_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .ok_or_else(|| {
                        ChatError::invalid_request(
                            "This turn does not have a Claude file checkpoint available",
                        )
                    })?;

                let response = self
                    .send_control_request(json!({
                        "subtype": "rewind_files",
                        "user_message_id": user_msg_id,
                        "dry_run": false,
                    }))
                    .await?;

                if response.get("canRewind").and_then(Value::as_bool) == Some(false) {
                    let reason = response
                        .get("error")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .unwrap_or("Claude cannot rewind files to this turn");

                    return Err(ChatError::internal(reason));
                }

                outcome.files_changed =
                    response
                        .get("filesChanged")
                        .and_then(Value::as_array)
                        .map(|list| {
                            list.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        });

                outcome.insertions = response.get("insertions").and_then(Value::as_u64);
                outcome.deletions = response.get("deletions").and_then(Value::as_u64);
            }

            if request.scope.includes_conversation() {
                let started = if request.target_turn <= 1 {
                    let session_id = Uuid::new_v4().to_string();
                    self.core.lock().session_id = session_id.clone();

                    self.start_session_process(
                        ClaudeStartMode::New {
                            session_id: &session_id,
                        },
                        request.cwd,
                        request.additional_dirs,
                        request.mcp_servers,
                    )
                    .await?
                } else {
                    let prev_assistant_id = request
                        .previous_assistant_message_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .ok_or_else(|| {
                            ChatError::invalid_request(
                                "This turn does not have a preceding Claude message checkpoint",
                            )
                        })?;

                    self.core.lock().session_id.clear();

                    self.start_session_process(
                        ClaudeStartMode::ResumeAt {
                            source_session_id: request.external_chat_id.as_str(),
                            resume_session_at: prev_assistant_id,
                        },
                        request.cwd,
                        request.additional_dirs,
                        request.mcp_servers,
                    )
                    .await?
                };

                outcome.new_external_chat_id = Some(started.external_chat_id);
                outcome.config_options = Some(started.config_options);
                outcome.commands = Some(started.commands);
            }

            Ok(outcome)
        })
    }

    fn stop_subagent(
        &self,
        _external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        Box::pin(async move {
            if is_provisional_subagent_id(subagent_id.as_str()) {
                return Ok(SubagentStopOutcome::NotRunning);
            }

            {
                let core = self.core.lock();
                if core.closed || core.transport.is_none() {
                    return Ok(SubagentStopOutcome::NotRunning);
                }
            }

            match self
                .send_control_request(json!({
                    "subtype": "stop_task",
                    "task_id": subagent_id.as_str(),
                }))
                .await
            {
                Ok(_) => Ok(SubagentStopOutcome::Stopped),
                Err(err) => {
                    let lower = err.user_message().to_ascii_lowercase();

                    if lower.contains("not found")
                        || lower.contains("not running")
                        || lower.contains("already")
                        || lower.contains("no task")
                    {
                        Ok(SubagentStopOutcome::NotRunning)
                    } else {
                        Err(err)
                    }
                }
            }
        })
    }

    fn load_subagent_history(
        &self,
        external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        let config_dir = self.config_dir.clone();
        let env_overrides = self.env_overrides.clone();

        let session_id = {
            let sid = self.core.lock().session_id.clone();

            if sid.is_empty() {
                external_chat_id.as_str().to_string()
            } else {
                sid
            }
        };

        Box::pin(async move {
            let loaded = spawn_blocking(move || {
                load_claude_subagent_history(
                    config_dir.as_deref(),
                    &env_overrides,
                    &session_id,
                    &subagent_id,
                )
            })
            .await
            .map_err(|err| ChatError::internal(format!("Failed to load Claude history: {err}")))?;

            Ok(loaded)
        })
    }

    fn rename_session(
        &self,
        _external_chat_id: ExternalChatId,
        title: String,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let trimmed = normalize_chat_title(&title);

            if trimmed.is_empty() {
                return;
            }

            {
                let mut core = self.core.lock();
                core.title_coordinator.cancel();
                if core.closed || core.transport.is_none() {
                    return;
                }
            }

            if let Err(error) = self
                .send_control_request(json!({
                    "subtype": "rename_session",
                    "title": trimmed,
                }))
                .await
            {
                tracing::debug!(
                    error = %error,
                    "Claude rename_session declined or unavailable"
                );
            }
        })
    }

    fn probe_live_quota(&self) -> BoxFuture<'_, Option<QuotaProbeOutcome>> {
        Box::pin(async move {
            let data = self.read_claude_usage().await.ok().flatten()?;

            let (provider_id, scoped_cache) = {
                let core = self.core.lock();

                (
                    core.provider_id
                        .clone()
                        .unwrap_or_else(|| ProviderId::from("claude")),
                    core.scoped_limit_names.clone(),
                )
            };

            let (snapshot, scoped) = normalize_claude_usage_response(
                provider_id.clone(),
                data.response.as_ref(),
                data.account.as_ref(),
                now_ms(),
                ProviderQuotaSource::Sdk,
            );

            if let Some(cache) = scoped_cache {
                update_scoped_limit_name_cache(
                    &cache,
                    &provider_id,
                    data.response.is_some(),
                    scoped,
                );
            }

            Some(QuotaProbeOutcome { snapshot })
        })
    }

    fn read_claude_usage(&self) -> BoxFuture<'_, Result<Option<ClaudeUsageProbeData>, ChatError>> {
        Box::pin(async move {
            let account = {
                let core = self.core.lock();
                if core.closed || core.transport.is_none() {
                    return Ok(None);
                }
                core.account.clone()
            };

            let response = self
                .send_control_request(json!({
                    "subtype": "get_usage",
                    "skip_behaviors": true,
                }))
                .await?;

            Ok(Some(ClaudeUsageProbeData {
                response: Some(response),
                account,
            }))
        })
    }

    fn process_trees(&self) -> Vec<OwnedProcessTree> {
        self.core
            .lock()
            .process
            .as_ref()
            .and_then(ManagedProcess::process_tracker)
            .map(|tracker| OwnedProcessTree {
                tracker,
                ownership: ProcessOwnership::Exclusive,
            })
            .into_iter()
            .collect()
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let (transport, process) = {
                let mut core = self.core.lock();
                core.closed = true;
                core.title_coordinator.close();
                (core.transport.take(), core.process.take())
            };

            fail_pending_state(&self.core, "Claude client closed");
            let pump = self.pump_task.lock().take();

            if let Some(handle) = pump {
                handle.abort();
            }
            if let Some(transport) = transport {
                transport.close().await;
            }
            if let Some(process) = process {
                process.terminate(DEFAULT_TERMINATE_GRACE).await;
            }
        })
    }
}

impl ClaudeClient {
    async fn apply_permission_mode_locked(
        &self,
        mode_id: &str,
    ) -> Result<Vec<ChatConfigOption>, ChatError> {
        let Some(claude_mode) = map_ui_mode_to_claude(mode_id) else {
            return Err(ChatError::invalid_request(format!(
                "Unsupported Claude mode: {mode_id}"
            )));
        };

        let allow_bypass = self.core.lock().config.allow_bypass_permissions;

        if claude_mode == "bypassPermissions" && !allow_bypass {
            return Err(ChatError::invalid_request(
                "Bypass permissions mode is disabled for this provider",
            ));
        }

        let response = self
            .send_control_request(json!({
                "subtype": "set_permission_mode",
                "mode": claude_mode,
            }))
            .await?;

        let applied_mode = response
            .get("mode")
            .and_then(Value::as_str)
            .filter(|val| !val.is_empty())
            .unwrap_or(claude_mode);

        let mut core = self.core.lock();
        core.config.permission_mode = applied_mode.to_string();

        Ok(build_claude_config_options(&core.config))
    }
}
