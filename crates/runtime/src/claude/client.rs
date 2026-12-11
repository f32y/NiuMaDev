use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ChatConfigOption, SlashCommand,
    SlashCommandKind, SteeringMode, SubagentStopOutcome, ToolCallStatus,
};
use nmd_protocol::id::{BackgroundTaskId, ExternalChatId, SubagentId, ToolCallId};
use nmd_protocol::mcp::McpServerConfig;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::timeout;
use uuid::Uuid;

use crate::active_chat::now_ms;
use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, LoadedSubagentHistory, PermissionDecision, PromptOutcome, PromptStopReason,
    PromptSubmission, QuestionDecision, RewindChatOutcome, RewindChatRequest, ToolCallUpdateData,
    TranscriptEvent, TurnCheckpointKind, TurnUsageMetricsScope, UrlDecision,
    extract_inline_image_from_block, normalize_chat_title, provisional_title_from_prompt,
    sanitize_additional_dirs,
};
use crate::claude::normalize::{
    CLAUDE_DEFAULT_PERMISSION_MODE, ClaudeConfigSnapshot, ClaudeElicitation, ClaudeStartMode,
    DEFAULT_CLAUDE_CONTEXT_WINDOW_TOKENS, apply_env_overrides,
    build_ask_user_question_response_payload, build_claude_cli_args, build_claude_config_options,
    build_claude_mcp_config_json, build_claude_permission_prompt,
    build_claude_permission_response_payload, build_claude_question_elicitation_response,
    build_claude_url_elicitation_response, build_claude_user_message, build_control_response_error,
    build_control_response_success, classify_claude_tool_kind, extract_claude_context_usage,
    extract_claude_plan_steps, extract_claude_tool_input_text, extract_claude_tool_locations,
    extract_claude_tool_output, extract_claude_turn_usage_metrics, format_claude_tool_title,
    is_claude_auth_error, is_claude_subagent_tool_name, is_valid_effort_level,
    map_claude_mode_to_ui, map_ui_mode_to_claude, merge_claude_commands,
    parse_ask_user_question_prompt, parse_claude_elicitation_request, parse_commands_list,
    parse_commands_list_with_kind, parse_discovered_models, replace_claude_commands,
};
use crate::claude::subagent_tracker::{
    ClaudeSubagentTracker, ParentRoute, TaskSystemDecision, is_provisional_subagent_id,
    load_claude_subagent_history,
};
use crate::error::RuntimeError;
use crate::login_env::LoginShellEnv;
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use crate::provider_ops::{
    contains_env_key, env_key_eq, get_env_value, sanitize_endpoint_for_log, set_env_key,
};
use crate::stdio_transport::{
    StdioIncoming, StdioLineTransport, StdioTransportConfig, WriteCancelOutcome, WriteCancelToken,
};

const CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CLAUDE_FILE_CHECKPOINTING_ENV: &str = "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING";
const CLAUDE_TITLE_DESCRIPTION_CHARS: usize = 2_000;

#[derive(Clone, Debug)]
pub struct ClaudeLaunchConfig {
    pub binary_path: String,
    pub config_dir: Option<String>,
    pub allow_bypass_permissions: bool,
    pub extra_args: Vec<String>,
    pub cwd: PathBuf,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub transport_config: StdioTransportConfig,
    pub debug_log_path: Option<PathBuf>,
}

impl Default for ClaudeLaunchConfig {
    fn default() -> Self {
        Self {
            binary_path: "claude".to_string(),
            config_dir: None,
            allow_bypass_permissions: true,
            extra_args: Vec::new(),
            cwd: PathBuf::from("."),
            env_overrides: BTreeMap::new(),
            unset_env: Vec::new(),
            transport_config: StdioTransportConfig::default(),
            debug_log_path: None,
        }
    }
}

pub struct ConnectedClaudeStreams {
    pub transport: Arc<StdioLineTransport>,
    pub incoming_rx: mpsc::Receiver<StdioIncoming>,
    pub process: Option<ManagedProcess>,
}

/// Strategy creating the underlying `StdioLineTransport` for each Claude Code chat session.
pub trait ClaudeStreamConnector: Send + Sync {
    fn connect(
        &self,
        args: Vec<String>,
        cwd: PathBuf,
    ) -> BoxFuture<'_, Result<ConnectedClaudeStreams, RuntimeError>>;
}

struct ProcessClaudeConnector {
    launch: ClaudeLaunchConfig,
}

impl ClaudeStreamConnector for ProcessClaudeConnector {
    fn connect(
        &self,
        args: Vec<String>,
        cwd: PathBuf,
    ) -> BoxFuture<'_, Result<ConnectedClaudeStreams, RuntimeError>> {
        let launch = self.launch.clone();

        Box::pin(async move {
            let mut env = LoginShellEnv::resolve();

            apply_env_overrides(
                &mut env,
                &launch.env_overrides,
                &launch.unset_env,
                launch.config_dir.as_deref(),
            );

            if !contains_env_key(&env, CLAUDE_FILE_CHECKPOINTING_ENV)
                && !launch
                    .unset_env
                    .iter()
                    .any(|key| env_key_eq(key, CLAUDE_FILE_CHECKPOINTING_ENV))
            {
                set_env_key(&mut env, CLAUDE_FILE_CHECKPOINTING_ENV, "1");
            }

            let command_name = if launch.binary_path.trim().is_empty() {
                "claude"
            } else {
                launch.binary_path.trim()
            };

            let resolved = LoginShellEnv::resolve_executable(command_name, &env)
                .unwrap_or_else(|| PathBuf::from(command_name));

            let mut cli_args = args;

            if let Some(debug_path) = &launch.debug_log_path
                && !cli_args
                    .iter()
                    .any(|arg| arg == "--debug-file" || arg.starts_with("--debug-file="))
            {
                cli_args.push("--debug-file".to_string());
                cli_args.push(debug_path.to_string_lossy().into_owned());
            }

            let (program, final_args) = if let Some((node_bin, script_path)) =
                LoginShellEnv::unwrap_windows_npm_shim_with_env(&resolved, &env)
            {
                let mut wrapped = vec![script_path.to_string_lossy().to_string()];

                wrapped.extend(cli_args);

                (node_bin, wrapped)
            } else {
                (resolved, cli_args)
            };

            log_claude_process_launch(
                &program,
                &final_args,
                &cwd,
                &env,
                &launch.env_overrides,
                &launch.unset_env,
                launch.config_dir.as_deref(),
            );

            let (process, stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
                program,
                args: final_args,
                cwd: Some(cwd),
                env,
                unset_env: launch.unset_env,
                debug_log_path: launch.debug_log_path,
            })?;

            let (transport, incoming_rx) =
                StdioLineTransport::start(stdout, stdin, launch.transport_config);

            Ok(ConnectedClaudeStreams {
                transport,
                incoming_rx,
                process: Some(process),
            })
        })
    }
}

struct ActiveTurnState {
    write_cancel: Option<WriteCancelToken>,
    cancel_requested: bool,
    responder: Option<oneshot::Sender<Result<PromptOutcome, RuntimeError>>>,
}

struct StreamTrackerState {
    current_message_id: Option<String>,
    streamed_text_by_msg: HashMap<String, usize>,
    streamed_thinking_by_msg: HashMap<String, usize>,
    tool_names_by_id: HashMap<String, String>,
    announced_tool_ids: HashSet<String>,
    known_window_tokens: u64,
    last_auth_error: Option<String>,
    last_assistant_error: Option<String>,
}

impl StreamTrackerState {
    fn new() -> Self {
        Self {
            current_message_id: None,
            streamed_text_by_msg: HashMap::new(),
            streamed_thinking_by_msg: HashMap::new(),
            tool_names_by_id: HashMap::new(),
            announced_tool_ids: HashSet::new(),
            known_window_tokens: DEFAULT_CLAUDE_CONTEXT_WINDOW_TOKENS,
            last_auth_error: None,
            last_assistant_error: None,
        }
    }

    fn reset_turn(&mut self) {
        self.current_message_id = None;

        self.streamed_text_by_msg.clear();
        self.streamed_thinking_by_msg.clear();
        self.tool_names_by_id.clear();
        self.announced_tool_ids.clear();

        self.last_auth_error = None;
        self.last_assistant_error = None;
    }
}

struct ClaudeClientCore {
    session_id: String,
    transport: Option<Arc<StdioLineTransport>>,
    process: Option<ManagedProcess>,
    config: ClaudeConfigSnapshot,
    known_commands: Vec<SlashCommand>,
    pending_control_requests: HashMap<String, oneshot::Sender<Result<Value, RuntimeError>>>,
    incoming_control_cancels: HashMap<String, oneshot::Sender<()>>,
    active_turn: Option<ActiveTurnState>,
    stream_tracker: StreamTrackerState,
    subagents: ClaudeSubagentTracker,
    title_generation_in_flight: bool,
    title_generation_epoch: u64,
    closed: bool,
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
        )
    }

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
        )
    }

    fn with_connector_and_env(
        connector: Arc<dyn ClaudeStreamConnector>,
        allow_bypass_permissions: bool,
        extra_args: Vec<String>,
        config_dir: Option<String>,
        env_overrides: BTreeMap<String, String>,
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
            known_commands: Vec::new(),
            pending_control_requests: HashMap::new(),
            incoming_control_cancels: HashMap::new(),
            active_turn: None,
            stream_tracker: StreamTrackerState::new(),
            subagents: ClaudeSubagentTracker::new(),
            title_generation_in_flight: false,
            title_generation_epoch: 0,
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

    /// Convenience connector for in-memory duplex stream tests.
    pub fn from_single_stream<R, W>(
        incoming: R,
        outgoing: W,
        allow_bypass_permissions: bool,
        transport_config: StdioTransportConfig,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        struct OneShotConnector<R, W> {
            streams: Mutex<Option<(R, W)>>,
            config: StdioTransportConfig,
        }

        impl<R, W> ClaudeStreamConnector for OneShotConnector<R, W>
        where
            R: AsyncRead + Unpin + Send + 'static,
            W: AsyncWrite + Unpin + Send + 'static,
        {
            fn connect(
                &self,
                _args: Vec<String>,
                _cwd: PathBuf,
            ) -> BoxFuture<'_, Result<ConnectedClaudeStreams, RuntimeError>> {
                let pair = self.streams.lock().take();
                let config = self.config;

                Box::pin(async move {
                    let Some((reader, writer)) = pair else {
                        return Err(RuntimeError::not_ready(
                            "One-shot Claude test stream already consumed",
                        ));
                    };

                    let (transport, incoming_rx) =
                        StdioLineTransport::start(reader, writer, config);

                    Ok(ConnectedClaudeStreams {
                        transport,
                        incoming_rx,
                        process: None,
                    })
                })
            }
        }

        let connector: Arc<dyn ClaudeStreamConnector> = Arc::new(OneShotConnector {
            streams: Mutex::new(Some((incoming, outgoing))),
            config: transport_config,
        });

        Self::with_connector(connector, allow_bypass_permissions, Vec::new())
    }

    async fn start_session_process(
        &self,
        mode: ClaudeStartMode<'_>,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<ChatSessionStart, RuntimeError> {
        let (permission_mode, allow_bypass) = {
            let core = self.core.lock();

            if core.closed {
                return Err(RuntimeError::not_ready("Claude client is closed"));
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

            core.title_generation_in_flight = false;
            core.title_generation_epoch = core.title_generation_epoch.wrapping_add(1);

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

        let account_summary = summarize_claude_account_for_log(init_response.get("account"));

        let (session_id, config_options, commands, selected_current_model) = {
            let mut core = self.core.lock();

            let init_commands = parse_commands_list(init_response.get("commands"));

            let init_skills =
                parse_commands_list_with_kind(init_response.get("skills"), SlashCommandKind::Skill);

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

        Ok(ChatSessionStart {
            external_chat_id: ExternalChatId::from(session_id),
            config_options,
            commands,
        })
    }

    async fn send_control_request(&self, request_body: Value) -> Result<Value, RuntimeError> {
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

        let provisional_title = provisional_title_from_prompt(&raw_prompt);

        let (epoch, session_id, current_model) = {
            let mut core = self.core.lock();

            if core.closed || core.transport.is_none() || core.title_generation_in_flight {
                tracing::debug!(
                    closed = core.closed,
                    has_transport = core.transport.is_some(),
                    in_flight = core.title_generation_in_flight,
                    "skipping Claude generate_session_title"
                );

                return;
            }

            core.title_generation_in_flight = true;

            (
                core.title_generation_epoch,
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

                guard.title_generation_in_flight = false;

                !guard.closed && guard.title_generation_epoch == epoch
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

                !guard.closed && guard.transport.is_some() && guard.title_generation_epoch == epoch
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
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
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
            let session_id = Uuid::new_v4().to_string();

            self.core.lock().session_id = session_id.clone();

            self.start_session_process(
                ClaudeStartMode::New {
                    session_id: &session_id,
                },
                cwd,
                additional_dirs,
                mcp_servers,
            )
            .await
        })
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            let sid = external_chat_id.as_str().to_string();

            self.core.lock().session_id = sid.clone();

            self.start_session_process(
                ClaudeStartMode::Resume { session_id: &sid },
                cwd,
                additional_dirs,
                mcp_servers,
            )
            .await
        })
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
    }

    fn fork_chat(
        &self,
        source_external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            self.core.lock().session_id.clear();

            self.start_session_process(
                ClaudeStartMode::Fork {
                    source_session_id: source_external_chat_id.as_str(),
                },
                cwd,
                additional_dirs,
                mcp_servers,
            )
            .await
        })
    }

    fn list_chats(
        &self,
        _cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn send_prompt(
        &self,
        external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
        Box::pin(async move {
            let (transport, session_id, current_model, permission_mode, current_effort) = {
                let core = self.core.lock();

                if core.closed {
                    return Err(RuntimeError::not_ready("Claude client is closed"));
                }

                if core.active_turn.is_some() {
                    return Err(RuntimeError::busy("A Claude prompt turn is already active"));
                }

                let Some(transport) = core.transport.clone() else {
                    return Err(RuntimeError::not_ready("Claude process is not running"));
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
            let (turn_tx, turn_rx) = oneshot::channel();

            {
                let mut core = self.core.lock();

                core.stream_tracker.reset_turn();

                core.active_turn = Some(ActiveTurnState {
                    write_cancel: Some(ticket.cancel_token.clone()),
                    cancel_requested: false,
                    responder: Some(turn_tx),
                });
            }

            let write_result = ticket.completion.await;

            if let Err(error) = match write_result {
                Ok(inner) => inner,
                Err(_) => Err(RuntimeError::not_ready("Stdio writer closed during prompt")),
            } {
                let was_cancelled = {
                    let mut core = self.core.lock();

                    let cancelled = core
                        .active_turn
                        .as_ref()
                        .is_some_and(|turn| turn.cancel_requested)
                        || ticket.cancel_token.is_cancelled();

                    core.active_turn = None;

                    cancelled
                };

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

                if let Some(turn) = core.active_turn.as_mut() {
                    turn.write_cancel = None;
                }
            }

            // Enqueue title generation only after the opening user message has reached Claude's
            // stdin so `persist: true` attaches the generated name to the live session file.
            if let Some(prompt) = title_prompt {
                self.spawn_generate_session_title(prompt);
            }

            match turn_rx.await {
                Ok(result) => result,
                Err(_) => Err(RuntimeError::not_ready(
                    "Claude turn terminated unexpectedly before result",
                )),
            }
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async move {
            let removed_from_queue = {
                let mut core = self.core.lock();

                let Some(turn) = core.active_turn.as_mut() else {
                    return Ok(());
                };

                turn.cancel_requested = true;

                if let Some(token) = turn.write_cancel.take() {
                    token.cancel() == WriteCancelOutcome::RemovedFromQueue
                } else {
                    false
                }
            };

            if removed_from_queue {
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
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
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
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
        Box::pin(async move {
            let _guard = self.config_mutation_lock.lock().await;

            match config_id.as_str() {
                "mode" => self.apply_permission_mode_locked(&value).await,
                "model" => {
                    let trimmed = value.trim();

                    if trimmed.is_empty() {
                        return Err(RuntimeError::invalid_request("Model slug cannot be empty"));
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
                "thought_level" | "effort" => {
                    let trimmed = value.trim();

                    if !is_valid_effort_level(trimmed) {
                        return Err(RuntimeError::invalid_request(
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
                other => Err(RuntimeError::invalid_request(format!(
                    "Unsupported Claude config option: {other}"
                ))),
            }
        })
    }

    fn rewind_chat(
        &self,
        request: RewindChatRequest,
    ) -> BoxFuture<'_, Result<RewindChatOutcome, RuntimeError>> {
        Box::pin(async move {
            let _guard = self.config_mutation_lock.lock().await;

            {
                let core = self.core.lock();

                if core.closed {
                    return Err(RuntimeError::not_ready("Claude client is closed"));
                }

                if core.active_turn.is_some() {
                    return Err(RuntimeError::busy("Cannot rewind while a turn is running"));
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
                        RuntimeError::invalid_request(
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

                    return Err(RuntimeError::internal(reason));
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
                            RuntimeError::invalid_request(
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
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, RuntimeError>> {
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
        _cwd: String,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, RuntimeError>> {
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
            .map_err(|err| {
                RuntimeError::internal(format!("Failed to load Claude history: {err}"))
            })?;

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

                core.title_generation_epoch = core.title_generation_epoch.wrapping_add(1);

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

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let (transport, process) = {
                let mut core = self.core.lock();

                core.closed = true;
                core.title_generation_in_flight = false;
                core.title_generation_epoch = core.title_generation_epoch.wrapping_add(1);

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
    ) -> Result<Vec<ChatConfigOption>, RuntimeError> {
        let Some(claude_mode) = map_ui_mode_to_claude(mode_id) else {
            return Err(RuntimeError::invalid_request(format!(
                "Unsupported Claude mode: {mode_id}"
            )));
        };

        let allow_bypass = self.core.lock().config.allow_bypass_permissions;

        if claude_mode == "bypassPermissions" && !allow_bypass {
            return Err(RuntimeError::invalid_request(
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

fn handle_incoming_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: Value,
) {
    let Some(msg_type) = message.get("type").and_then(Value::as_str) else {
        return;
    };

    match msg_type {
        "control_response" => handle_control_response(core, &message),
        "control_request" => handle_incoming_control_request(core, events_tx, &message),
        "control_cancel_request" => handle_control_cancel_request(core, &message),
        "system" => handle_system_message(core, events_tx, &message),
        "stream_event" => handle_stream_event(core, events_tx, &message),
        "assistant" => handle_assistant_message(core, events_tx, &message),
        "user" => handle_user_message(core, events_tx, &message),
        "result" => handle_result_message(core, events_tx, &message),
        "custom-title" => {
            if let Some(title) = message
                .get("customTitle")
                .or_else(|| message.get("title"))
                .and_then(Value::as_str)
                .map(normalize_chat_title)
                .filter(|val| !val.is_empty())
            {
                let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                    title: Some(title),
                    updated_at_ms: None,
                });
            }
        }
        "ai-title" => {
            if let Some(title) = message
                .get("aiTitle")
                .or_else(|| message.get("title"))
                .and_then(Value::as_str)
                .map(normalize_chat_title)
                .filter(|val| !val.is_empty())
            {
                let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                    title: Some(title),
                    updated_at_ms: None,
                });
            }
        }
        _ => {}
    }
}

async fn send_claude_control_request(
    core: &Arc<Mutex<ClaudeClientCore>>,
    request_body: Value,
) -> Result<Value, RuntimeError> {
    let request_id = format!("ctrl_{}", Uuid::new_v4().simple());
    let (tx, rx) = oneshot::channel();

    let transport = {
        let mut guard = core.lock();

        let Some(transport) = guard.transport.clone() else {
            return Err(RuntimeError::not_ready("Claude process is not running"));
        };

        guard
            .pending_control_requests
            .insert(request_id.clone(), tx);

        transport
    };

    let payload = json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request_body,
    });

    let encoded = serde_json::to_string(&payload)?;

    if let Err(error) = transport.write_line(&encoded).await {
        core.lock().pending_control_requests.remove(&request_id);

        return Err(error);
    }

    match timeout(CONTROL_REQUEST_TIMEOUT, rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(RuntimeError::not_ready(
            "Claude process exited before answering control request",
        )),
        Err(_) => {
            core.lock().pending_control_requests.remove(&request_id);

            Err(RuntimeError::internal(
                "Timed out waiting for Claude control response",
            ))
        }
    }
}

fn handle_control_response(core: &Arc<Mutex<ClaudeClientCore>>, message: &Value) {
    let Some(resp) = message.get("response").and_then(Value::as_object) else {
        return;
    };

    let Some(request_id) = resp.get("request_id").and_then(Value::as_str) else {
        return;
    };

    let Some(waiter) = core.lock().pending_control_requests.remove(request_id) else {
        return;
    };

    let subtype = resp.get("subtype").and_then(Value::as_str).unwrap_or("");

    if subtype == "error" {
        let err_msg = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Claude control request failed");

        let error_code = resp.get("error_code").and_then(Value::as_str);
        let resp_model = resp.get("model").and_then(Value::as_str);

        tracing::warn!(
            request_id,
            error = err_msg,
            error_code = ?error_code,
            model = ?resp_model,
            "Claude control_response returned error"
        );

        let _ = waiter.send(Err(RuntimeError::internal(err_msg)));
    } else {
        let body = resp.get("response").cloned().unwrap_or(Value::Null);

        let init_commands = parse_commands_list(body.get("commands"));

        let init_skills =
            parse_commands_list_with_kind(body.get("skills"), SlashCommandKind::Skill);

        // Cache initialize command metadata in the pump loop before reading the next stdout
        // line so a back-to-back `system/init` frame cannot race ahead with name-only entries.
        if !init_commands.is_empty() || !init_skills.is_empty() {
            let mut guard = core.lock();

            let with_cmds = merge_claude_commands(&guard.known_commands, &init_commands);

            guard.known_commands = merge_claude_commands(&with_cmds, &init_skills);
        }

        let _ = waiter.send(Ok(body));
    }
}

fn handle_control_cancel_request(core: &Arc<Mutex<ClaudeClientCore>>, message: &Value) {
    let Some(request_id) = message.get("request_id").and_then(Value::as_str) else {
        return;
    };

    if let Some(cancel_tx) = core.lock().incoming_control_cancels.remove(request_id) {
        let _ = cancel_tx.send(());
    }
}

fn handle_incoming_control_request(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let Some(request_id) = message
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
    else {
        return;
    };

    let Some(request_obj) = message.get("request").and_then(Value::as_object) else {
        send_control_reply_async(
            core,
            build_control_response_error(&request_id, "Malformed control_request payload"),
        );

        return;
    };

    let subtype = request_obj
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or("");

    match subtype {
        "can_use_tool" => {
            handle_can_use_tool_request(core, events_tx, request_id, request_obj);
        }
        "elicitation" => {
            handle_elicitation_control_request(core, events_tx, request_id, request_obj);
        }
        other => {
            send_control_reply_async(
                core,
                build_control_response_error(
                    &request_id,
                    &format!("Unsupported control request subtype: {other}"),
                ),
            );
        }
    }
}

fn handle_can_use_tool_request(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    request_id: String,
    request_obj: &Map<String, Value>,
) {
    let tool_name = request_obj
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("tool");

    let input = request_obj
        .get("input")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    let tool_use_id = request_obj
        .get("tool_use_id")
        .or_else(|| request_obj.get("toolUseID"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let attributed_subagent = core
        .lock()
        .subagents
        .resolve_control_request_subagent(request_obj, &tool_use_id);

    if tool_name == "AskUserQuestion" {
        let Some((mut prompt, specs)) = parse_ask_user_question_prompt(&input, &tool_use_id) else {
            let deny = json!({
                "behavior": "deny",
                "message": "Invalid AskUserQuestion payload.",
                "toolUseID": tool_use_id,
            });

            send_control_reply_async(core, build_control_response_success(&request_id, deny));

            return;
        };

        prompt.subagent_id = attributed_subagent;

        let (resp_tx, resp_rx) = oneshot::channel::<QuestionDecision>();
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

        core.lock()
            .incoming_control_cancels
            .insert(request_id.clone(), cancel_tx);

        if events_tx
            .send(ClientEvent::QuestionRequested {
                prompt,
                responder: resp_tx,
            })
            .is_err()
        {
            core.lock().incoming_control_cancels.remove(&request_id);

            let deny = build_ask_user_question_response_payload(
                QuestionDecision::Cancelled,
                &input,
                &specs,
                &tool_use_id,
            );

            send_control_reply_async(core, build_control_response_success(&request_id, deny));

            return;
        }

        let core_ref = Arc::clone(core);

        tokio::spawn(async move {
            let decision = tokio::select! {
                res = resp_rx => res.unwrap_or(QuestionDecision::Cancelled),
                _ = cancel_rx => {
                    core_ref.lock().incoming_control_cancels.remove(&request_id);

                    return;
                }
            };

            core_ref.lock().incoming_control_cancels.remove(&request_id);

            let payload =
                build_ask_user_question_response_payload(decision, &input, &specs, &tool_use_id);

            send_control_reply_async(
                &core_ref,
                build_control_response_success(&request_id, payload),
            );
        });

        return;
    }

    let mut prompt = build_claude_permission_prompt(tool_name, &input, request_obj, &tool_use_id);

    prompt.subagent_id = attributed_subagent;

    let suggestions = request_obj.get("permission_suggestions").cloned();
    let (resp_tx, resp_rx) = oneshot::channel::<PermissionDecision>();
    let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

    core.lock()
        .incoming_control_cancels
        .insert(request_id.clone(), cancel_tx);

    if events_tx
        .send(ClientEvent::PermissionRequested {
            prompt,
            responder: resp_tx,
        })
        .is_err()
    {
        core.lock().incoming_control_cancels.remove(&request_id);

        let deny = build_claude_permission_response_payload(
            PermissionDecision::Cancelled,
            &input,
            suggestions.as_ref(),
            &tool_use_id,
        );

        send_control_reply_async(core, build_control_response_success(&request_id, deny));

        return;
    }

    let core_ref = Arc::clone(core);

    tokio::spawn(async move {
        let decision = tokio::select! {
            res = resp_rx => res.unwrap_or(PermissionDecision::Cancelled),
            _ = cancel_rx => {
                core_ref.lock().incoming_control_cancels.remove(&request_id);

                return;
            }
        };

        core_ref.lock().incoming_control_cancels.remove(&request_id);

        let payload = build_claude_permission_response_payload(
            decision,
            &input,
            suggestions.as_ref(),
            &tool_use_id,
        );

        send_control_reply_async(
            &core_ref,
            build_control_response_success(&request_id, payload),
        );
    });
}

fn handle_elicitation_control_request(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    request_id: String,
    request_obj: &Map<String, Value>,
) {
    let attributed_subagent = core
        .lock()
        .subagents
        .resolve_control_request_subagent(request_obj, "");

    match parse_claude_elicitation_request(request_obj) {
        ClaudeElicitation::Form(mut prompt) => {
            prompt.subagent_id = attributed_subagent;

            let (resp_tx, resp_rx) = oneshot::channel::<QuestionDecision>();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            core.lock()
                .incoming_control_cancels
                .insert(request_id.clone(), cancel_tx);

            if events_tx
                .send(ClientEvent::QuestionRequested {
                    prompt,
                    responder: resp_tx,
                })
                .is_err()
            {
                core.lock().incoming_control_cancels.remove(&request_id);

                send_control_reply_async(
                    core,
                    build_control_response_success(
                        &request_id,
                        build_claude_question_elicitation_response(QuestionDecision::Cancelled),
                    ),
                );

                return;
            }

            let core_ref = Arc::clone(core);

            tokio::spawn(async move {
                let decision = tokio::select! {
                    res = resp_rx => res.unwrap_or(QuestionDecision::Cancelled),
                    _ = cancel_rx => {
                        core_ref.lock().incoming_control_cancels.remove(&request_id);

                        return;
                    }
                };

                core_ref.lock().incoming_control_cancels.remove(&request_id);

                let payload = build_claude_question_elicitation_response(decision);

                send_control_reply_async(
                    &core_ref,
                    build_control_response_success(&request_id, payload),
                );
            });
        }
        ClaudeElicitation::Url(mut prompt) => {
            prompt.subagent_id = attributed_subagent;

            let (resp_tx, resp_rx) = oneshot::channel::<UrlDecision>();
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            core.lock()
                .incoming_control_cancels
                .insert(request_id.clone(), cancel_tx);

            if events_tx
                .send(ClientEvent::UrlRequested {
                    prompt,
                    responder: resp_tx,
                })
                .is_err()
            {
                core.lock().incoming_control_cancels.remove(&request_id);

                send_control_reply_async(
                    core,
                    build_control_response_success(
                        &request_id,
                        build_claude_url_elicitation_response(UrlDecision::Cancelled),
                    ),
                );

                return;
            }

            let core_ref = Arc::clone(core);

            tokio::spawn(async move {
                let decision = tokio::select! {
                    res = resp_rx => res.unwrap_or(UrlDecision::Cancelled),
                    _ = cancel_rx => {
                        core_ref.lock().incoming_control_cancels.remove(&request_id);

                        return;
                    }
                };

                core_ref.lock().incoming_control_cancels.remove(&request_id);

                let payload = build_claude_url_elicitation_response(decision);

                send_control_reply_async(
                    &core_ref,
                    build_control_response_success(&request_id, payload),
                );
            });
        }
        ClaudeElicitation::Unsupported => {
            send_control_reply_async(
                core,
                build_control_response_success(&request_id, json!({ "action": "decline" })),
            );
        }
    }
}

fn handle_system_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let subtype = message.get("subtype").and_then(Value::as_str).unwrap_or("");

    match subtype {
        "init" => {
            let mut config_changed = false;

            let slash_commands = parse_commands_list(message.get("slash_commands"));

            let skills =
                parse_commands_list_with_kind(message.get("skills"), SlashCommandKind::Skill);

            let has_command_update = !slash_commands.is_empty() || !skills.is_empty();

            let (updated_options, merged_commands, prev_model, sid_for_log) = {
                let mut guard = core.lock();

                let prev_model = guard.config.current_model.clone();

                if let Some(sid) = message
                    .get("session_id")
                    .and_then(Value::as_str)
                    .filter(|val| !val.trim().is_empty())
                {
                    guard.session_id = sid.to_string();
                }

                if let Some(model) = message
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|val| !val.trim().is_empty())
                    && guard.config.current_model.as_deref() != Some(model)
                {
                    guard.config.current_model = Some(model.to_string());
                    config_changed = true;
                }

                if let Some(mode) = message
                    .get("permissionMode")
                    .and_then(Value::as_str)
                    .filter(|val| !val.trim().is_empty())
                    && guard.config.permission_mode != mode
                {
                    guard.config.permission_mode = mode.to_string();
                    config_changed = true;
                }

                if let Some(effort) = message
                    .get("effort")
                    .and_then(Value::as_str)
                    .filter(|val| is_valid_effort_level(val))
                    && guard.config.current_effort.as_deref() != Some(effort)
                {
                    guard.config.current_effort = Some(effort.to_string());
                    config_changed = true;
                }

                let merged = if has_command_update {
                    let with_cmds = merge_claude_commands(&guard.known_commands, &slash_commands);
                    let with_skills = merge_claude_commands(&with_cmds, &skills);

                    guard.known_commands = with_skills.clone();

                    Some(with_skills)
                } else {
                    None
                };

                (
                    config_changed.then(|| build_claude_config_options(&guard.config)),
                    merged,
                    prev_model,
                    guard.session_id.clone(),
                )
            };

            let init_model = message.get("model").and_then(Value::as_str);
            let api_key_source = message.get("apiKeySource").and_then(Value::as_str);
            let permission_mode = message.get("permissionMode").and_then(Value::as_str);
            let effort = message.get("effort").and_then(Value::as_str);

            tracing::debug!(
                session_id = sid_for_log.as_str(),
                init_model = ?init_model,
                api_key_source = ?api_key_source,
                permission_mode = ?permission_mode,
                effort = ?effort,
                prev_current_model = ?prev_model,
                config_changed,
                "received Claude system/init frame"
            );

            if let Some(options) = updated_options {
                let _ = events_tx.send(ClientEvent::ConfigOptionsUpdated(options));
            }

            if let Some(commands) = merged_commands
                && !commands.is_empty()
            {
                let _ = events_tx.send(ClientEvent::CommandsUpdated(commands));
            }
        }
        "status" => {
            if let Some(mode) = message
                .get("permissionMode")
                .and_then(Value::as_str)
                .filter(|val| !val.trim().is_empty())
            {
                let changed = {
                    let mut guard = core.lock();

                    if guard.config.permission_mode != mode {
                        guard.config.permission_mode = mode.to_string();

                        true
                    } else {
                        false
                    }
                };

                if changed {
                    let _ = events_tx.send(ClientEvent::ModeChanged {
                        mode_id: map_claude_mode_to_ui(mode),
                    });
                }
            }
        }
        "commands_changed" => {
            let incoming_cmds = parse_commands_list(message.get("commands"));

            let incoming_skills =
                parse_commands_list_with_kind(message.get("skills"), SlashCommandKind::Skill);

            let combined = merge_claude_commands(&incoming_cmds, &incoming_skills);

            let updated = {
                let mut guard = core.lock();

                let next = replace_claude_commands(&guard.known_commands, &combined);

                guard.known_commands = next.clone();

                next
            };

            let _ = events_tx.send(ClientEvent::CommandsUpdated(updated));
        }
        "permission_denied" => {
            if let Some(tool_id) = message
                .get("tool_use_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let _ = events_tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                    tool_call_id: ToolCallId::from(tool_id),
                    name: None,
                    title: None,
                    tool_kind: None,
                    status: Some(ToolCallStatus::Failed),
                    locations: Vec::new(),
                    diffs: Vec::new(),
                    images: Vec::new(),
                    input_text: None,
                    output_text: message
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    exit_code: None,
                }));
            }
        }
        "elicitation_complete" => {
            if let Some(elicitation_id) = message
                .get("elicitation_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let _ = events_tx.send(ClientEvent::UrlCompleted {
                    elicitation_id: elicitation_id.to_string(),
                });
            }
        }
        "compact_boundary" => {
            let summary = message
                .get("content")
                .or_else(|| message.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let _ = events_tx.send(ClientEvent::ContextCompacted { message: summary });
        }
        "task_started" | "task_progress" | "task_updated" | "task_notification" => {
            handle_task_system_event(core, events_tx, subtype, message);
        }
        _ => {}
    }
}

fn handle_task_system_event(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    subtype: &str,
    message: &Value,
) {
    let now = now_ms();

    let decision = core
        .lock()
        .subagents
        .on_task_system_event(subtype, message, now);

    match decision {
        TaskSystemDecision::Ignore => return,
        TaskSystemDecision::Subagent(events) => {
            for event in events {
                let _ = events_tx.send(event);
            }

            return;
        }
        TaskSystemDecision::BackgroundTask => {}
    }

    let Some(task_id) = message
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return;
    };

    let raw_status = message
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let status = match raw_status.as_str() {
        "completed" | "done" | "succeeded" => BackgroundTaskStatus::Completed,
        "failed" | "error" => BackgroundTaskStatus::Failed,
        "stopped" | "killed" | "cancelled" | "canceled" | "aborted" => {
            BackgroundTaskStatus::Stopped
        }
        "pending" => BackgroundTaskStatus::Pending,
        "stopping" => BackgroundTaskStatus::Stopping,
        "running" | "in_progress" => BackgroundTaskStatus::Running,
        _ if subtype == "task_notification" => BackgroundTaskStatus::Completed,
        _ => BackgroundTaskStatus::Running,
    };

    let label = message
        .get("description")
        .or_else(|| message.get("summary"))
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
        .unwrap_or("Background task")
        .to_string();

    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
        task_id: BackgroundTaskId::from(task_id),
        group_id: "default".to_string(),
        turn: 0,
        task_kind: BackgroundTaskKind::Command,
        label,
        command: None,
        cwd: None,
        status,
        started_at_ms: now,
        settled_at_ms: matches!(
            status,
            BackgroundTaskStatus::Completed
                | BackgroundTaskStatus::Failed
                | BackgroundTaskStatus::Stopped
        )
        .then_some(now),
        duration_ms: None,
        exit_code: None,
        progress: message
            .get("summary")
            .and_then(Value::as_str)
            .map(str::to_string),
        summary: message
            .get("summary")
            .and_then(Value::as_str)
            .map(str::to_string),
        error: None,
        output_preview: None,
        output_file: message
            .get("output_file")
            .and_then(Value::as_str)
            .map(str::to_string),
        resource_links: None,
        parent_tool_call_id: message
            .get("tool_use_id")
            .and_then(Value::as_str)
            .map(ToolCallId::from),
        parent_subagent_id: None,
        can_stop: Some(status == BackgroundTaskStatus::Running),
        has_output: Some(message.get("output_file").is_some()),
        is_daemon: None,
    }));
}

fn handle_stream_event(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let parent_tool_use_id = message.get("parent_tool_use_id").and_then(Value::as_str);

    let route = core
        .lock()
        .subagents
        .resolve_parent_route(parent_tool_use_id);

    if matches!(route, ParentRoute::Excluded) {
        return;
    }

    let Some(event) = message.get("event").and_then(Value::as_object) else {
        return;
    };

    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");

    match route {
        ParentRoute::Excluded => {}
        ParentRoute::Subagent {
            subagent_id,
            parent_subagent_id,
        } => {
            handle_subagent_stream_event(
                core,
                events_tx,
                &subagent_id,
                parent_subagent_id,
                event_type,
                event,
            );
        }
        ParentRoute::Main => match event_type {
            "message_start" => {
                let msg_obj = event.get("message").and_then(Value::as_object);

                let msg_id = msg_obj
                    .and_then(|obj| obj.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);

                let msg_usage = msg_obj.and_then(|obj| obj.get("usage"));

                let metrics_sample = extract_claude_turn_usage_metrics(
                    TurnUsageMetricsScope::Step,
                    msg_id.as_deref(),
                    msg_usage,
                    None,
                );

                let usage = {
                    let mut guard = core.lock();

                    guard.stream_tracker.current_message_id = msg_id;

                    let fallback = guard.stream_tracker.known_window_tokens;

                    extract_claude_context_usage(
                        msg_usage,
                        None,
                        guard.config.current_model.as_deref(),
                        fallback,
                    )
                };

                if let Some(usage) = usage {
                    let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
                }

                if let Some(sample) = metrics_sample {
                    let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
                }
            }
            "content_block_start" => {
                let Some(block) = event.get("content_block").and_then(Value::as_object) else {
                    return;
                };

                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            record_streamed_text(core);

                            let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                                delta: text.to_string(),
                            });
                        }
                    }
                    Some("thinking") => {
                        if let Some(thinking) = block.get("thinking").and_then(Value::as_str)
                            && !thinking.is_empty()
                        {
                            record_streamed_thinking(core);

                            let _ = events_tx.send(ClientEvent::ThoughtTextDelta {
                                delta: thinking.to_string(),
                            });
                        }
                    }
                    Some("image") => {
                        if let Some(image) =
                            extract_inline_image_from_block(event.get("content_block"))
                        {
                            let _ = events_tx.send(ClientEvent::AssistantImage(image));
                        }
                    }
                    Some("tool_use") => {
                        let Some(tool_id) = block.get("id").and_then(Value::as_str) else {
                            return;
                        };

                        let tool_name = block.get("name").and_then(Value::as_str).unwrap_or("tool");

                        {
                            let mut guard = core.lock();

                            guard
                                .stream_tracker
                                .tool_names_by_id
                                .insert(tool_id.to_string(), tool_name.to_string());

                            if is_claude_subagent_tool_name(tool_name) {
                                guard.subagents.on_subagent_tool_use_started(tool_id, None);

                                return;
                            }

                            guard
                                .stream_tracker
                                .announced_tool_ids
                                .insert(tool_id.to_string());
                        }

                        let _ = events_tx.send(ClientEvent::ToolCallStarted {
                            tool_call_id: ToolCallId::from(tool_id),
                            name: tool_name.to_string(),
                            title: tool_name.to_string(),
                            tool_kind: classify_claude_tool_kind(tool_name),
                            status: ToolCallStatus::InProgress,
                            locations: Vec::new(),
                            input_text: None,
                        });
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let Some(delta) = event.get("delta").and_then(Value::as_object) else {
                    return;
                };

                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            record_streamed_text(core);

                            let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                                delta: text.to_string(),
                            });
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(thinking) = delta.get("thinking").and_then(Value::as_str)
                            && !thinking.is_empty()
                        {
                            record_streamed_thinking(core);

                            let _ = events_tx.send(ClientEvent::ThoughtTextDelta {
                                delta: thinking.to_string(),
                            });
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial_json) =
                            delta.get("partial_json").and_then(Value::as_str)
                            && !partial_json.is_empty()
                        {
                            let _ = events_tx.send(ClientEvent::ToolInputDelta {
                                delta: partial_json.to_string(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        },
    }
}

fn handle_subagent_stream_event(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    subagent_id: &SubagentId,
    parent_subagent_id: Option<SubagentId>,
    event_type: &str,
    event: &Map<String, Value>,
) {
    match event_type {
        "message_start" => {
            let msg_obj = event.get("message").and_then(Value::as_object);

            let msg_id = msg_obj
                .and_then(|obj| obj.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);

            let raw_model = msg_obj
                .and_then(|obj| obj.get("model"))
                .and_then(Value::as_str);

            let model_event = {
                let mut guard = core.lock();

                guard
                    .subagents
                    .child_stream_mut(subagent_id)
                    .current_message_id = msg_id;

                guard
                    .subagents
                    .observe_subagent_model(subagent_id, raw_model)
            };

            if let Some(ev) = model_event {
                let _ = events_tx.send(ev);
            }
        }
        "content_block_start" => {
            let Some(block) = event.get("content_block").and_then(Value::as_object) else {
                return;
            };

            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        core.lock()
                            .subagents
                            .child_stream_mut(subagent_id)
                            .record_streamed_text();

                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id: subagent_id.clone(),
                            parent_subagent_id,
                            event: TranscriptEvent::AssistantTextDelta(text.to_string()),
                        });
                    }
                }
                Some("thinking") => {
                    if let Some(thinking) = block.get("thinking").and_then(Value::as_str)
                        && !thinking.is_empty()
                    {
                        core.lock()
                            .subagents
                            .child_stream_mut(subagent_id)
                            .record_streamed_thinking();

                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id: subagent_id.clone(),
                            parent_subagent_id,
                            event: TranscriptEvent::ThoughtTextDelta(thinking.to_string()),
                        });
                    }
                }
                Some("image") => {
                    if let Some(image) = extract_inline_image_from_block(event.get("content_block"))
                    {
                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id: subagent_id.clone(),
                            parent_subagent_id,
                            event: TranscriptEvent::AssistantImage(image),
                        });
                    }
                }
                Some("tool_use") => {
                    let Some(tool_id) = block.get("id").and_then(Value::as_str) else {
                        return;
                    };

                    let tool_name = block.get("name").and_then(Value::as_str).unwrap_or("tool");

                    {
                        let mut guard = core.lock();

                        guard
                            .subagents
                            .record_child_tool_owner(tool_id, subagent_id);

                        guard
                            .subagents
                            .child_stream_mut(subagent_id)
                            .tool_names_by_id
                            .insert(tool_id.to_string(), tool_name.to_string());

                        if is_claude_subagent_tool_name(tool_name) {
                            guard
                                .subagents
                                .on_subagent_tool_use_started(tool_id, Some(subagent_id.clone()));

                            return;
                        }

                        guard
                            .subagents
                            .child_stream_mut(subagent_id)
                            .announced_tool_ids
                            .insert(tool_id.to_string());
                    }

                    let _ = events_tx.send(ClientEvent::SubagentTranscript {
                        subagent_id: subagent_id.clone(),
                        parent_subagent_id,
                        event: TranscriptEvent::ToolCallStarted {
                            tool_call_id: ToolCallId::from(tool_id),
                            name: tool_name.to_string(),
                            title: tool_name.to_string(),
                            tool_kind: classify_claude_tool_kind(tool_name),
                            status: ToolCallStatus::InProgress,
                            locations: Vec::new(),
                            input_text: None,
                        },
                    });
                }
                _ => {}
            }
        }
        "content_block_delta" => {
            let Some(delta) = event.get("delta").and_then(Value::as_object) else {
                return;
            };

            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        core.lock()
                            .subagents
                            .child_stream_mut(subagent_id)
                            .record_streamed_text();

                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id: subagent_id.clone(),
                            parent_subagent_id,
                            event: TranscriptEvent::AssistantTextDelta(text.to_string()),
                        });
                    }
                }
                Some("thinking_delta") => {
                    if let Some(thinking) = delta.get("thinking").and_then(Value::as_str)
                        && !thinking.is_empty()
                    {
                        core.lock()
                            .subagents
                            .child_stream_mut(subagent_id)
                            .record_streamed_thinking();

                        let _ = events_tx.send(ClientEvent::SubagentTranscript {
                            subagent_id: subagent_id.clone(),
                            parent_subagent_id,
                            event: TranscriptEvent::ThoughtTextDelta(thinking.to_string()),
                        });
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn handle_assistant_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let parent_tool_use_id = message.get("parent_tool_use_id").and_then(Value::as_str);

    let route = core
        .lock()
        .subagents
        .resolve_parent_route(parent_tool_use_id);

    match route {
        ParentRoute::Excluded => return,
        ParentRoute::Subagent {
            subagent_id,
            parent_subagent_id,
        } => {
            handle_subagent_assistant_message(
                core,
                events_tx,
                &subagent_id,
                parent_subagent_id,
                message,
            );

            return;
        }
        ParentRoute::Main => {}
    }

    if let Some(uuid) = message
        .get("uuid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
            kind: TurnCheckpointKind::AssistantMessage,
            id: uuid.to_string(),
        });
    }

    if let Some(err_str) = message
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        let content_text = extract_assistant_text_blocks(message);
        let detail = content_text.unwrap_or_else(|| err_str.to_string());

        let message_model = message
            .get("message")
            .and_then(|inner| inner.get("model"))
            .and_then(Value::as_str);

        let mut guard = core.lock();

        tracing::warn!(
            session_id = guard.session_id.as_str(),
            current_model = ?guard.config.current_model,
            message_model = ?message_model,
            error_code = err_str,
            detail = detail.as_str(),
            "received Claude assistant error message"
        );

        if is_claude_auth_error(err_str) || is_claude_auth_error(&detail) {
            guard.stream_tracker.last_auth_error = Some(detail.clone());
        }

        guard.stream_tracker.last_assistant_error = Some(detail);

        return;
    }

    let Some(inner) = message.get("message").and_then(Value::as_object) else {
        return;
    };

    let msg_id = inner.get("id").and_then(Value::as_str).unwrap_or("");

    let (streamed_text_count, streamed_thinking_count, usage) = {
        let guard = core.lock();

        let text_cnt = guard
            .stream_tracker
            .streamed_text_by_msg
            .get(msg_id)
            .copied()
            .unwrap_or(0);

        let think_cnt = guard
            .stream_tracker
            .streamed_thinking_by_msg
            .get(msg_id)
            .copied()
            .unwrap_or(0);

        let usage = extract_claude_context_usage(
            inner.get("usage"),
            None,
            guard.config.current_model.as_deref(),
            guard.stream_tracker.known_window_tokens,
        );

        (text_cnt, think_cnt, usage)
    };

    if let Some(usage) = usage {
        let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
    }

    if let Some(sample) = extract_claude_turn_usage_metrics(
        TurnUsageMetricsScope::Step,
        Some(msg_id),
        inner.get("usage"),
        None,
    ) {
        let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
    }

    let Some(content) = inner.get("content").and_then(Value::as_array) else {
        return;
    };

    for block in content {
        let Some(obj) = block.as_object() else {
            continue;
        };

        match obj.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                if streamed_thinking_count == 0
                    && let Some(thinking) = obj.get("thinking").and_then(Value::as_str)
                    && !thinking.is_empty()
                {
                    let _ = events_tx.send(ClientEvent::ThoughtTextDelta {
                        delta: thinking.to_string(),
                    });
                }
            }
            Some("text") => {
                if streamed_text_count == 0
                    && let Some(text) = obj.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                        delta: text.to_string(),
                    });
                }
            }
            Some("image") => {
                if let Some(image) = extract_inline_image_from_block(Some(block)) {
                    let _ = events_tx.send(ClientEvent::AssistantImage(image));
                }
            }
            Some("tool_use") => {
                let Some(tool_id) = obj.get("id").and_then(Value::as_str) else {
                    continue;
                };

                let tool_name = obj.get("name").and_then(Value::as_str).unwrap_or("tool");
                let input = obj.get("input");

                if is_claude_subagent_tool_name(tool_name) {
                    let sub_events = {
                        let mut guard = core.lock();

                        guard
                            .stream_tracker
                            .tool_names_by_id
                            .insert(tool_id.to_string(), tool_name.to_string());

                        guard.subagents.on_subagent_tool_use_complete(
                            tool_id,
                            input,
                            None,
                            now_ms(),
                        )
                    };

                    for ev in sub_events {
                        let _ = events_tx.send(ev);
                    }

                    continue;
                }

                if let Some(steps) = extract_claude_plan_steps(tool_name, input) {
                    let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
                }

                let title = format_claude_tool_title(tool_name, input);
                let input_text = extract_claude_tool_input_text(tool_name, input);
                let locations = extract_claude_tool_locations(input);
                let tool_kind = classify_claude_tool_kind(tool_name);

                let already_announced = {
                    let mut guard = core.lock();

                    guard
                        .stream_tracker
                        .tool_names_by_id
                        .insert(tool_id.to_string(), tool_name.to_string());

                    !guard
                        .stream_tracker
                        .announced_tool_ids
                        .insert(tool_id.to_string())
                };

                if already_announced {
                    let _ = events_tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from(tool_id),
                        name: Some(tool_name.to_string()),
                        title: Some(title),
                        tool_kind: Some(tool_kind),
                        status: None,
                        locations,
                        diffs: Vec::new(),
                        images: Vec::new(),
                        input_text,
                        output_text: None,
                        exit_code: None,
                    }));
                } else {
                    let _ = events_tx.send(ClientEvent::ToolCallStarted {
                        tool_call_id: ToolCallId::from(tool_id),
                        name: tool_name.to_string(),
                        title,
                        tool_kind,
                        status: ToolCallStatus::InProgress,
                        locations,
                        input_text,
                    });
                }
            }
            _ => {}
        }
    }
}

fn handle_subagent_assistant_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    subagent_id: &SubagentId,
    parent_subagent_id: Option<SubagentId>,
    message: &Value,
) {
    let Some(inner) = message.get("message").and_then(Value::as_object) else {
        return;
    };

    let msg_id = inner.get("id").and_then(Value::as_str).unwrap_or("");
    let raw_model = inner.get("model").and_then(Value::as_str);

    let (streamed_text_count, streamed_thinking_count, model_event) = {
        let mut guard = core.lock();

        let model_ev = guard
            .subagents
            .observe_subagent_model(subagent_id, raw_model);

        let child = guard.subagents.child_stream_mut(subagent_id);
        let text_cnt = child.streamed_text_by_msg.get(msg_id).copied().unwrap_or(0);

        let think_cnt = child
            .streamed_thinking_by_msg
            .get(msg_id)
            .copied()
            .unwrap_or(0);

        (text_cnt, think_cnt, model_ev)
    };

    if let Some(ev) = model_event {
        let _ = events_tx.send(ev);
    }

    let Some(content) = inner.get("content").and_then(Value::as_array) else {
        return;
    };

    for block in content {
        let Some(obj) = block.as_object() else {
            continue;
        };

        match obj.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                if streamed_thinking_count == 0
                    && let Some(thinking) = obj.get("thinking").and_then(Value::as_str)
                    && !thinking.is_empty()
                {
                    let _ = events_tx.send(ClientEvent::SubagentTranscript {
                        subagent_id: subagent_id.clone(),
                        parent_subagent_id: parent_subagent_id.clone(),
                        event: TranscriptEvent::ThoughtTextDelta(thinking.to_string()),
                    });
                }
            }
            Some("text") => {
                if streamed_text_count == 0
                    && let Some(text) = obj.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    let _ = events_tx.send(ClientEvent::SubagentTranscript {
                        subagent_id: subagent_id.clone(),
                        parent_subagent_id: parent_subagent_id.clone(),
                        event: TranscriptEvent::AssistantTextDelta(text.to_string()),
                    });
                }
            }
            Some("image") => {
                if let Some(image) = extract_inline_image_from_block(Some(block)) {
                    let _ = events_tx.send(ClientEvent::SubagentTranscript {
                        subagent_id: subagent_id.clone(),
                        parent_subagent_id: parent_subagent_id.clone(),
                        event: TranscriptEvent::AssistantImage(image),
                    });
                }
            }
            Some("tool_use") => {
                let Some(tool_id) = obj.get("id").and_then(Value::as_str) else {
                    continue;
                };

                let tool_name = obj.get("name").and_then(Value::as_str).unwrap_or("tool");
                let input = obj.get("input");

                if is_claude_subagent_tool_name(tool_name) {
                    let sub_events = {
                        let mut guard = core.lock();

                        guard
                            .subagents
                            .child_stream_mut(subagent_id)
                            .tool_names_by_id
                            .insert(tool_id.to_string(), tool_name.to_string());

                        guard.subagents.on_subagent_tool_use_complete(
                            tool_id,
                            input,
                            Some(subagent_id.clone()),
                            now_ms(),
                        )
                    };

                    for ev in sub_events {
                        let _ = events_tx.send(ev);
                    }

                    continue;
                }

                let title = format_claude_tool_title(tool_name, input);
                let input_text = extract_claude_tool_input_text(tool_name, input);
                let locations = extract_claude_tool_locations(input);
                let tool_kind = classify_claude_tool_kind(tool_name);

                let already_announced = {
                    let mut guard = core.lock();

                    guard
                        .subagents
                        .record_child_tool_owner(tool_id, subagent_id);

                    let child = guard.subagents.child_stream_mut(subagent_id);

                    child
                        .tool_names_by_id
                        .insert(tool_id.to_string(), tool_name.to_string());

                    !child.announced_tool_ids.insert(tool_id.to_string())
                };

                if already_announced {
                    let _ = events_tx.send(ClientEvent::SubagentTranscript {
                        subagent_id: subagent_id.clone(),
                        parent_subagent_id: parent_subagent_id.clone(),
                        event: TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                            tool_call_id: ToolCallId::from(tool_id),
                            name: Some(tool_name.to_string()),
                            title: Some(title),
                            tool_kind: Some(tool_kind),
                            status: None,
                            locations,
                            diffs: Vec::new(),
                            images: Vec::new(),
                            input_text,
                            output_text: None,
                            exit_code: None,
                        }),
                    });
                } else {
                    let _ = events_tx.send(ClientEvent::SubagentTranscript {
                        subagent_id: subagent_id.clone(),
                        parent_subagent_id: parent_subagent_id.clone(),
                        event: TranscriptEvent::ToolCallStarted {
                            tool_call_id: ToolCallId::from(tool_id),
                            name: tool_name.to_string(),
                            title,
                            tool_kind,
                            status: ToolCallStatus::InProgress,
                            locations,
                            input_text,
                        },
                    });
                }
            }
            _ => {}
        }
    }
}

fn handle_user_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let parent_tool_use_id = message.get("parent_tool_use_id").and_then(Value::as_str);

    let route = core
        .lock()
        .subagents
        .resolve_parent_route(parent_tool_use_id);

    match route {
        ParentRoute::Excluded => return,
        ParentRoute::Subagent {
            subagent_id,
            parent_subagent_id,
        } => {
            handle_subagent_user_message(
                core,
                events_tx,
                &subagent_id,
                parent_subagent_id,
                message,
            );

            return;
        }
        ParentRoute::Main => {}
    }

    let tool_use_result = message.get("tool_use_result");
    let content_val = message.get("message").and_then(|msg| msg.get("content"));

    let has_tool_result = content_val.and_then(Value::as_array).is_some_and(|blocks| {
        blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
    });

    if !has_tool_result
        && tool_use_result.is_none_or(Value::is_null)
        && let Some(uuid) = message
            .get("uuid")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
    {
        let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
            kind: TurnCheckpointKind::UserMessage,
            id: uuid.to_string(),
        });
    }

    let Some(content) = content_val.and_then(Value::as_array) else {
        return;
    };

    for block in content {
        let Some(obj) = block.as_object() else {
            continue;
        };

        if obj.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }

        let Some(tool_id) = obj.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };

        let tool_name = core
            .lock()
            .stream_tracker
            .tool_names_by_id
            .remove(tool_id)
            .unwrap_or_else(|| "tool".to_string());

        let is_error = obj
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if is_claude_subagent_tool_name(&tool_name) {
            let sub_events = core.lock().subagents.on_subagent_tool_result(
                tool_id,
                is_error,
                obj.get("content"),
                tool_use_result,
                now_ms(),
            );

            for ev in sub_events {
                let _ = events_tx.send(ev);
            }

            continue;
        }

        if let Some(steps) = extract_claude_plan_steps(&tool_name, tool_use_result) {
            let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
        }

        let extracted = extract_claude_tool_output(&tool_name, obj.get("content"), tool_use_result);

        let _ = events_tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
            tool_call_id: ToolCallId::from(tool_id),
            name: Some(tool_name),
            title: None,
            tool_kind: None,
            status: Some(if is_error {
                ToolCallStatus::Failed
            } else {
                ToolCallStatus::Completed
            }),
            locations: Vec::new(),
            diffs: extracted.diffs,
            images: extracted.images,
            input_text: None,
            output_text: extracted.output_text,
            exit_code: extracted.exit_code,
        }));
    }
}

fn handle_subagent_user_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    subagent_id: &SubagentId,
    parent_subagent_id: Option<SubagentId>,
    message: &Value,
) {
    let tool_use_result = message.get("tool_use_result");

    let Some(content) = message
        .get("message")
        .and_then(|msg| msg.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };

    for block in content {
        let Some(obj) = block.as_object() else {
            continue;
        };

        if obj.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }

        let Some(tool_id) = obj.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };

        let tool_name = core
            .lock()
            .subagents
            .child_stream_mut(subagent_id)
            .tool_names_by_id
            .remove(tool_id)
            .unwrap_or_else(|| "tool".to_string());

        let is_error = obj
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if is_claude_subagent_tool_name(&tool_name) {
            let sub_events = core.lock().subagents.on_subagent_tool_result(
                tool_id,
                is_error,
                obj.get("content"),
                tool_use_result,
                now_ms(),
            );

            for ev in sub_events {
                let _ = events_tx.send(ev);
            }

            continue;
        }

        let extracted = extract_claude_tool_output(&tool_name, obj.get("content"), tool_use_result);

        let _ = events_tx.send(ClientEvent::SubagentTranscript {
            subagent_id: subagent_id.clone(),
            parent_subagent_id: parent_subagent_id.clone(),
            event: TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from(tool_id),
                name: Some(tool_name),
                title: None,
                tool_kind: None,
                status: Some(if is_error {
                    ToolCallStatus::Failed
                } else {
                    ToolCallStatus::Completed
                }),
                locations: Vec::new(),
                diffs: extracted.diffs,
                images: extracted.images,
                input_text: None,
                output_text: extracted.output_text,
                exit_code: extracted.exit_code,
            }),
        });
    }
}

fn handle_result_message(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let subtype = message
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or("success");

    let is_error = message
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (
        usage,
        active_turn,
        auth_error,
        assistant_error,
        sid_for_log,
        current_model_for_log,
        recent_stderr,
    ) = {
        let mut guard = core.lock();

        let usage = extract_claude_context_usage(
            message.get("usage"),
            message.get("modelUsage"),
            guard.config.current_model.as_deref(),
            guard.stream_tracker.known_window_tokens,
        );

        if let Some(u) = usage {
            guard.stream_tracker.known_window_tokens = u.window_tokens;
        }

        let auth_err = guard.stream_tracker.last_auth_error.clone();
        let assistant_err = guard.stream_tracker.last_assistant_error.clone();
        let sid = guard.session_id.clone();
        let current_model = guard.config.current_model.clone();

        let stderr_tail = if is_error || subtype.starts_with("error") {
            guard.process.as_ref().map(|proc| {
                let lines = proc.recent_stderr();
                let start = lines.len().saturating_sub(5);

                lines[start..].to_vec()
            })
        } else {
            None
        };

        guard.stream_tracker.reset_turn();
        guard.subagents.reset_turn_streams();

        (
            usage,
            guard.active_turn.take(),
            auth_err,
            assistant_err,
            sid,
            current_model,
            stderr_tail,
        )
    };

    if let Some(usage) = usage {
        let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
    }

    let api_ttft_ms = (subtype == "success").then(|| {
        message
            .get("ttft_ms")
            .or_else(|| message.get("ttft_stream_ms"))
            .and_then(|raw| {
                raw.as_u64().or_else(|| {
                    raw.as_f64()
                        .filter(|val| val.is_finite() && *val >= 0.0)
                        .map(|val| val.round() as u64)
                })
            })
    });

    if let Some(sample) = extract_claude_turn_usage_metrics(
        TurnUsageMetricsScope::Turn,
        None,
        message.get("usage"),
        api_ttft_ms.flatten(),
    ) {
        let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
    }

    let Some(mut turn) = active_turn else {
        return;
    };

    let Some(responder) = turn.responder.take() else {
        return;
    };

    if turn.cancel_requested {
        let _ = responder.send(Ok(PromptOutcome {
            stop_reason: PromptStopReason::Cancelled,
            usage,
        }));

        return;
    }

    if is_error || subtype.starts_with("error") {
        let had_auth_error = auth_error.is_some();

        let error_text = extract_result_error_text(message)
            .or(auth_error)
            .or(assistant_error)
            .unwrap_or_else(|| format!("Claude turn failed ({subtype})"));

        let model_usage_keys: Vec<&str> = message
            .get("modelUsage")
            .and_then(Value::as_object)
            .map(|obj| obj.keys().map(String::as_str).collect())
            .unwrap_or_default();

        tracing::warn!(
            session_id = sid_for_log.as_str(),
            current_model = ?current_model_for_log,
            subtype,
            is_error,
            error = error_text.as_str(),
            model_usage_keys = ?model_usage_keys,
            recent_stderr = ?recent_stderr,
            "Claude turn ended with error result"
        );

        let err = if had_auth_error || is_claude_auth_error(&error_text) {
            RuntimeError::auth_required(error_text)
        } else {
            RuntimeError::internal(error_text)
        };

        let _ = responder.send(Err(err));

        return;
    }

    let _ = responder.send(Ok(PromptOutcome {
        stop_reason: PromptStopReason::EndTurn,
        usage,
    }));
}

fn extract_assistant_text_blocks(message: &Value) -> Option<String> {
    let blocks = message
        .get("message")
        .and_then(|inner| inner.get("content"))
        .and_then(Value::as_array)?;

    let parts: Vec<&str> = blocks
        .iter()
        .filter_map(|block| {
            let obj = block.as_object()?;

            if obj.get("type").and_then(Value::as_str) != Some("text") {
                return None;
            }

            obj.get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
        })
        .collect();

    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn extract_result_error_text(message: &Value) -> Option<String> {
    if let Some(errors) = message.get("errors").and_then(Value::as_array) {
        let joined: Vec<&str> = errors
            .iter()
            .filter_map(Value::as_str)
            .filter(|val| !val.trim().is_empty())
            .collect();

        if !joined.is_empty() {
            return Some(joined.join("; "));
        }
    }

    message
        .get("result")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

fn record_streamed_text(core: &Arc<Mutex<ClaudeClientCore>>) {
    let mut guard = core.lock();

    if let Some(msg_id) = guard.stream_tracker.current_message_id.clone() {
        *guard
            .stream_tracker
            .streamed_text_by_msg
            .entry(msg_id)
            .or_insert(0) += 1;
    }
}

fn record_streamed_thinking(core: &Arc<Mutex<ClaudeClientCore>>) {
    let mut guard = core.lock();

    if let Some(msg_id) = guard.stream_tracker.current_message_id.clone() {
        *guard
            .stream_tracker
            .streamed_thinking_by_msg
            .entry(msg_id)
            .or_insert(0) += 1;
    }
}

fn send_control_reply_async(core: &Arc<Mutex<ClaudeClientCore>>, payload: Value) {
    let transport = core.lock().transport.clone();

    let Some(transport) = transport else {
        return;
    };

    let Ok(encoded) = serde_json::to_string(&payload) else {
        return;
    };

    let _ = transport.enqueue_line(&encoded);
}

fn fail_pending_state(core: &Arc<Mutex<ClaudeClientCore>>, reason: &str) {
    let mut guard = core.lock();

    for (_, waiter) in guard.pending_control_requests.drain() {
        let _ = waiter.send(Err(RuntimeError::not_ready(reason)));
    }

    for (_, cancel_tx) in guard.incoming_control_cancels.drain() {
        let _ = cancel_tx.send(());
    }

    if let Some(mut turn) = guard.active_turn.take() {
        if let Some(token) = turn.write_cancel.take() {
            let _ = token.cancel();
        }

        if let Some(responder) = turn.responder.take() {
            let _ = responder.send(Err(RuntimeError::not_ready(reason)));
        }
    }
}

fn sanitize_claude_cli_args_for_log(args: &[String]) -> Vec<String> {
    let mut sanitized = Vec::with_capacity(args.len());
    let mut redact_next = false;

    for arg in args {
        if redact_next {
            sanitized.push("<redacted>".to_string());

            redact_next = false;

            continue;
        }

        if arg == "--mcp-config" {
            sanitized.push(arg.clone());

            redact_next = true;
        } else if arg.starts_with("--mcp-config=") {
            sanitized.push("--mcp-config=<redacted>".to_string());
        } else {
            sanitized.push(arg.clone());
        }
    }

    sanitized
}

fn secret_env_summary(env: &BTreeMap<String, String>, key: &str) -> String {
    match get_env_value(env, key) {
        Some(val) if !val.is_empty() => format!("<set len={}>", val.len()),
        Some(_) => "<empty>".to_string(),
        None => "<unset>".to_string(),
    }
}

fn inspect_claude_settings_json_for_log(env: &BTreeMap<String, String>) -> String {
    let config_dir = get_env_value(env, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            get_env_value(env, "HOME")
                .or_else(|| get_env_value(env, "USERPROFILE"))
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(|home| PathBuf::from(home).join(".claude"))
        });

    let Some(dir) = config_dir else {
        return "<unknown-config-dir>".to_string();
    };

    let settings_path = dir.join("settings.json");

    let Ok(raw) = fs::read_to_string(&settings_path) else {
        return format!("missing ({})", settings_path.display());
    };

    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return format!("invalid-json ({})", settings_path.display());
    };

    let model = parsed
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    let env_keys: Vec<&str> = parsed
        .get("env")
        .and_then(Value::as_object)
        .map(|obj| obj.keys().map(String::as_str).collect())
        .unwrap_or_default();

    let api_key_helper = parsed
        .get("apiKeyHelper")
        .and_then(Value::as_str)
        .is_some_and(|val| !val.trim().is_empty());

    format!(
        "present ({}) model={} apiKeyHelper={} env_keys={:?}",
        settings_path.display(),
        model,
        api_key_helper,
        env_keys
    )
}

fn summarize_claude_account_for_log(raw: Option<&Value>) -> String {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return "<none>".to_string();
    };

    let api_key_source = obj
        .get("apiKeySource")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    let billing_type = obj
        .get("billingType")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    let subscription_type = obj
        .get("subscriptionType")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    let token_source = obj
        .get("tokenSource")
        .and_then(Value::as_str)
        .unwrap_or("<none>");

    format!(
        "apiKeySource={api_key_source} tokenSource={token_source} billingType={billing_type} subscriptionType={subscription_type}"
    )
}

fn log_claude_process_launch(
    program: &Path,
    final_args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    launch_overrides: &BTreeMap<String, String>,
    launch_unset_env: &[String],
    config_dir: Option<&str>,
) {
    let sanitized_args = sanitize_claude_cli_args_for_log(final_args);

    let anthropic_base_url = get_env_value(env, "ANTHROPIC_BASE_URL")
        .map(sanitize_endpoint_for_log)
        .unwrap_or_else(|| "<unset>".to_string());

    let anthropic_api_key = secret_env_summary(env, "ANTHROPIC_API_KEY");
    let anthropic_auth_token = secret_env_summary(env, "ANTHROPIC_AUTH_TOKEN");
    let anthropic_model = get_env_value(env, "ANTHROPIC_MODEL").unwrap_or("<unset>");
    let default_opus = get_env_value(env, "ANTHROPIC_DEFAULT_OPUS_MODEL").unwrap_or("<unset>");
    let default_sonnet = get_env_value(env, "ANTHROPIC_DEFAULT_SONNET_MODEL").unwrap_or("<unset>");
    let default_haiku = get_env_value(env, "ANTHROPIC_DEFAULT_HAIKU_MODEL").unwrap_or("<unset>");
    let claude_config_dir = get_env_value(env, "CLAUDE_CONFIG_DIR").unwrap_or("<unset>");
    let use_bedrock = get_env_value(env, "CLAUDE_CODE_USE_BEDROCK").unwrap_or("<unset>");
    let use_vertex = get_env_value(env, "CLAUDE_CODE_USE_VERTEX").unwrap_or("<unset>");
    let use_foundry = get_env_value(env, "CLAUDE_CODE_USE_FOUNDRY").unwrap_or("<unset>");

    let override_keys: Vec<&str> = launch_overrides.keys().map(String::as_str).collect();
    let settings_summary = inspect_claude_settings_json_for_log(env);

    tracing::debug!(
        program = %program.display(),
        args = ?sanitized_args,
        cwd = %cwd.display(),
        config_dir_option = ?config_dir,
        claude_config_dir,
        anthropic_base_url = anthropic_base_url.as_str(),
        anthropic_api_key = anthropic_api_key.as_str(),
        anthropic_auth_token = anthropic_auth_token.as_str(),
        anthropic_model,
        anthropic_default_opus_model = default_opus,
        anthropic_default_sonnet_model = default_sonnet,
        anthropic_default_haiku_model = default_haiku,
        use_bedrock,
        use_vertex,
        use_foundry,
        launch_override_keys = ?override_keys,
        launch_unset_env = ?launch_unset_env,
        settings_json = settings_summary.as_str(),
        "spawning Claude CLI process"
    );
}

#[cfg(test)]
mod error_dedup_tests {
    use nmd_protocol::chat::SubagentStatus;
    use nmd_protocol::error::DomainErrorCode;
    use serde_json::json;

    use super::*;

    fn test_core(session_id: &str) -> Arc<Mutex<ClaudeClientCore>> {
        Arc::new(Mutex::new(ClaudeClientCore {
            session_id: session_id.to_string(),
            transport: None,
            process: None,
            config: ClaudeConfigSnapshot {
                permission_mode: CLAUDE_DEFAULT_PERMISSION_MODE.to_string(),
                models: Vec::new(),
                current_model: None,
                current_effort: Some("high".to_string()),
                fast_mode: false,
                thinking_enabled: true,
                allow_bypass_permissions: false,
            },
            known_commands: Vec::new(),
            pending_control_requests: HashMap::new(),
            incoming_control_cancels: HashMap::new(),
            active_turn: None,
            stream_tracker: StreamTrackerState::new(),
            subagents: ClaudeSubagentTracker::new(),
            title_generation_in_flight: false,
            title_generation_epoch: 0,
            closed: false,
        }))
    }

    #[test]
    fn claude_assistant_error_frame_skips_text_delta_and_classifies_account_on_hold_as_auth() {
        let core = test_core("sess-1");

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let (done_tx, mut done_rx) = oneshot::channel();

        core.lock().active_turn = Some(ActiveTurnState {
            responder: Some(done_tx),
            write_cancel: None,
            cancel_requested: false,
        });

        let error_text = "Your account is on hold and can't use Claude Code. View details or appeal: https://claude.ai/restricted";

        let assistant_frame = json!({
            "type": "assistant",
            "error": "account_on_hold",
            "message": {
                "id": "msg-err-1",
                "model": "<synthetic>",
                "content": [
                    { "type": "text", "text": error_text }
                ]
            }
        });

        handle_assistant_message(&core, &events_tx, &assistant_frame);

        let mut emitted_text = Vec::new();

        while let Ok(event) = events_rx.try_recv() {
            if let ClientEvent::AssistantTextDelta { delta } = event {
                emitted_text.push(delta);
            }
        }

        assert!(
            emitted_text.is_empty(),
            "assistant frame with an error field must not emit black AssistantTextDelta"
        );

        let result_frame = json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "result": error_text
        });

        handle_result_message(&core, &events_tx, &result_frame);

        let outcome = done_rx.try_recv().expect("turn responder settled");
        let err = outcome.expect_err("error result must resolve to Err");

        assert_eq!(err.code(), DomainErrorCode::AuthRequired);
        assert_eq!(err.user_message(), error_text);
    }

    #[test]
    fn task_system_events_settle_subagents_without_task_type_and_task_updated_terminals() {
        let core = test_core("claude-task-test");

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        // 1. Subagent starts with task_type, then settles via task_notification omitting task_type.
        handle_task_system_event(
            &core,
            &events_tx,
            "task_started",
            &json!({
                "task_id": "sub-1",
                "task_type": "local_agent",
                "description": "Research agent"
            }),
        );

        handle_task_system_event(
            &core,
            &events_tx,
            "task_notification",
            &json!({
                "task_id": "sub-1",
                "status": "completed",
                "summary": "Finished research"
            }),
        );

        match events_rx.try_recv().expect("started event") {
            ClientEvent::SubagentUpserted(sub) => {
                assert_eq!(sub.subagent_id.as_str(), "sub-1");
                assert_eq!(sub.status, Some(SubagentStatus::Running));
            }
            _ => panic!("expected SubagentUpserted start"),
        }

        match events_rx.try_recv().expect("settled event") {
            ClientEvent::SubagentUpserted(sub) => {
                assert_eq!(sub.subagent_id.as_str(), "sub-1");
                assert_eq!(sub.status, Some(SubagentStatus::Completed));
                assert_eq!(sub.last_message.as_deref(), Some("Finished research"));
            }
            _ => panic!("expected SubagentUpserted settlement even when task_type is omitted"),
        }

        // 2. Background command task settles via task_updated with status = "killed".
        handle_task_system_event(
            &core,
            &events_tx,
            "task_started",
            &json!({
                "task_id": "bash-1",
                "task_type": "local_bash",
                "description": "cargo test"
            }),
        );

        handle_task_system_event(
            &core,
            &events_tx,
            "task_updated",
            &json!({
                "task_id": "bash-1",
                "status": "killed"
            }),
        );

        match events_rx.try_recv().expect("bg start") {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "bash-1");
                assert_eq!(task.status, BackgroundTaskStatus::Running);
            }
            _ => panic!("expected BackgroundTaskUpserted start"),
        }

        match events_rx.try_recv().expect("bg killed") {
            ClientEvent::BackgroundTaskUpserted(task) => {
                assert_eq!(task.task_id.as_str(), "bash-1");
                assert_eq!(task.status, BackgroundTaskStatus::Stopped);
            }
            _ => panic!("expected BackgroundTaskUpserted Stopped from task_updated"),
        }
    }

    #[tokio::test]
    async fn claude_subagent_rebinds_streams_child_events_and_protects_async_background_runs() {
        let core = test_core("claude-subagent-flow");

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        // 1. Main assistant starts Agent tool_use -> emits provisional subagent delta.
        handle_assistant_message(
            &core,
            &events_tx,
            &json!({
                "type": "assistant",
                "message": {
                    "id": "msg-main-1",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_agent_1",
                        "name": "Agent",
                        "input": {
                            "description": "Audit codebase",
                            "subagent_type": "Explore",
                            "prompt": "Find all callers",
                            "run_in_background": true
                        }
                    }]
                }
            }),
        );

        match events_rx.try_recv().expect("provisional upsert") {
            ClientEvent::SubagentUpserted(delta) => {
                assert_eq!(delta.subagent_id.as_str(), "provisional:toolu_agent_1");
                assert_eq!(delta.label.as_deref(), Some("Audit codebase"));
                assert_eq!(delta.agent_type.as_deref(), Some("Explore"));
                assert_eq!(delta.initial_prompt.as_deref(), Some("Find all callers"));
                assert_eq!(delta.is_background, Some(true));
                assert_eq!(delta.can_stop, Some(false));
            }
            _ => panic!("expected provisional SubagentUpserted"),
        }

        // 2. task_started rebinds provisional -> canonical task_id.
        handle_task_system_event(
            &core,
            &events_tx,
            "task_started",
            &json!({
                "task_id": "agent-real-1",
                "task_type": "local_agent",
                "tool_use_id": "toolu_agent_1",
                "description": "Audit codebase"
            }),
        );

        match events_rx.try_recv().expect("rebind") {
            ClientEvent::SubagentRebound {
                from_subagent_id,
                to_subagent_id,
            } => {
                assert_eq!(from_subagent_id.as_str(), "provisional:toolu_agent_1");
                assert_eq!(to_subagent_id.as_str(), "agent-real-1");
            }
            _ => panic!("expected SubagentRebound"),
        }

        match events_rx.try_recv().expect("canonical upsert") {
            ClientEvent::SubagentUpserted(delta) => {
                assert_eq!(delta.subagent_id.as_str(), "agent-real-1");
                assert_eq!(delta.can_stop, Some(true));
            }
            _ => panic!("expected canonical SubagentUpserted"),
        }

        // 3. Child stream_event with parent_tool_use_id routes to agent-real-1.
        handle_stream_event(
            &core,
            &events_tx,
            &json!({
                "type": "stream_event",
                "parent_tool_use_id": "toolu_agent_1",
                "event": {
                    "type": "message_start",
                    "message": { "id": "child-msg-1", "model": "claude-sonnet-4-5" }
                }
            }),
        );

        match events_rx.try_recv().expect("observed model") {
            ClientEvent::SubagentUpserted(delta) => {
                assert_eq!(delta.subagent_id.as_str(), "agent-real-1");
                assert_eq!(delta.model.as_deref(), Some("claude-sonnet-4-5"));
            }
            _ => panic!("expected observed model update"),
        }

        handle_stream_event(
            &core,
            &events_tx,
            &json!({
                "type": "stream_event",
                "parent_tool_use_id": "toolu_agent_1",
                "event": {
                    "type": "content_block_delta",
                    "delta": { "type": "text_delta", "text": "Scanning files..." }
                }
            }),
        );

        match events_rx.try_recv().expect("child text delta") {
            ClientEvent::SubagentTranscript {
                subagent_id,
                event: TranscriptEvent::AssistantTextDelta(text),
                ..
            } => {
                assert_eq!(subagent_id.as_str(), "agent-real-1");
                assert_eq!(text, "Scanning files...");
            }
            _ => panic!("expected SubagentTranscript text delta"),
        }

        // 4. Async tool_result must NOT settle the background subagent early.
        handle_user_message(
            &core,
            &events_tx,
            &json!({
                "type": "user",
                "tool_use_result": { "isAsync": true, "agentId": "agent-real-1" },
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_agent_1",
                        "content": "Launched in background"
                    }]
                }
            }),
        );

        match events_rx.try_recv().expect("async bg keep-running") {
            ClientEvent::SubagentUpserted(delta) => {
                assert_eq!(delta.subagent_id.as_str(), "agent-real-1");
                assert_eq!(delta.status, None);
                assert_eq!(delta.is_background, Some(true));
            }
            _ => panic!("expected non-settling SubagentUpserted"),
        }

        // 5. Permission control_request with agentID attributes to agent-real-1.
        handle_incoming_control_request(
            &core,
            &events_tx,
            &json!({
                "type": "control_request",
                "request_id": "req-perm-1",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "Bash",
                    "tool_use_id": "toolu_child_bash",
                    "agentID": "agent-real-1",
                    "input": { "command": "rg foo" }
                }
            }),
        );

        match events_rx.try_recv().expect("permission prompt") {
            ClientEvent::PermissionRequested { prompt, .. } => {
                assert_eq!(
                    prompt.subagent_id.as_ref().map(SubagentId::as_str),
                    Some("agent-real-1")
                );
            }
            _ => panic!("expected PermissionRequested"),
        }
    }

    #[test]
    fn stream_input_json_delta_emits_tool_input_delta_event() {
        let core = test_core("claude-input-json-delta");

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        handle_stream_event(
            &core,
            &events_tx,
            &json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": "{\"path\":\"Cargo.toml\"}"
                    }
                }
            }),
        );

        match events_rx.try_recv().expect("tool input delta") {
            ClientEvent::ToolInputDelta { delta } => {
                assert_eq!(delta, "{\"path\":\"Cargo.toml\"}");
            }
            _ => panic!("expected ToolInputDelta"),
        }
    }

    #[test]
    fn compact_boundary_system_message_emits_context_compacted() {
        let core = test_core("claude-compact-boundary");

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        handle_system_message(
            &core,
            &events_tx,
            &json!({
                "type": "system",
                "subtype": "compact_boundary",
                "compact_metadata": {
                    "trigger": "auto",
                    "pre_tokens": 120000
                }
            }),
        );

        match events_rx.try_recv().expect("context compacted event") {
            ClientEvent::ContextCompacted { message } => {
                assert_eq!(message, None);
            }
            _ => panic!("expected ContextCompacted"),
        }
    }
}
