use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::{ConnectionTo, schema as acp};
use agent_client_protocol::{
    Agent, ByteStreams, Client, Error as AcpError, UntypedMessage, on_receive_notification,
    on_receive_request,
};
use nmd_protocol::chat::{ChatConfigOption, SteeringMode, SubagentStatus};
use nmd_protocol::id::{ExternalChatId, SubagentId, ToolCallId};
use nmd_protocol::mcp::{
    McpKeyValueEntry, McpPermissionTarget, McpServerConfig, McpTransportConfig,
};
use nmd_protocol::path::local_path_to_file_uri;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::sleep;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::acp::background_tasks::{
    AntigravityBackgroundTaskObserver, normalize_summary_only_acp_background_task,
    read_antigravity_session_notification_texts,
};
use crate::acp::normalize::{
    NormalizedElicitation, build_permission_response, build_question_elicitation_response,
    build_url_elicitation_response, extract_acp_prompt_usage_metrics,
    extract_mcp_target_from_session_update, normalize_config_options_json,
    normalize_elicitation_request, normalize_permission_request, normalize_session_setup_config,
    normalize_session_update_params,
};
use crate::acp::subagent_dialects::normalize_opencode_child_update;
use crate::acp::subagent_loader::{
    AntigravitySubagentObserver, discover_antigravity_brain_subagent_ids,
    discover_antigravity_brain_subagents, load_antigravity_subagent_history,
    read_antigravity_cached_session_title, resolve_antigravity_roots,
};
use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, LoadedSubagentHistory, PermissionDecision, PromptOutcome, PromptStopReason,
    PromptSubmission, QuestionDecision, SubagentDelta, UrlDecision, sanitize_additional_dirs,
};
use crate::builtin_mcp::{MCP_BRIDGE_TOKEN_ENV, is_loopback_http_url};
use crate::error::RuntimeError;
use crate::login_env::LoginShellEnv;
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};

const ACP_AUTH_REQUIRED_CODE: i32 = -32000;
const CLIENT_NAME: &str = "NiuMaDev";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const ANTIGRAVITY_TITLE_POLL_DELAYS_MS: &[u64] = &[2_000, 3_000];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcpDialect {
    Antigravity,
    OpenCode,
    Generic,
}

#[derive(Clone, Debug)]
pub struct AcpLaunchConfig {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub dialect: AcpDialect,
    pub mcp_bridge_binary: Option<String>,
    pub debug_log_path: Option<PathBuf>,
}

#[derive(Default)]
struct NegotiatedState {
    capabilities: ClientCapabilities,
    mcp_http: bool,
    mcp_sse: bool,
}

type BrainSubagentFingerprint = (Option<SubagentStatus>, Option<u64>, Option<String>);

/// ACP provider client powered by the official `agent-client-protocol` Rust SDK.
/// Covers Antigravity and all generic ACP CLI presets over stdio or in-memory streams.
pub struct AcpClient {
    connection: ConnectionTo<Agent>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    dialect: AcpDialect,
    mcp_bridge_binary: Option<String>,
    env_overrides: BTreeMap<String, String>,
    negotiated: Mutex<NegotiatedState>,
    replaying: Arc<AtomicBool>,
    active_session_id: Arc<Mutex<Option<String>>>,
    background_observer: Arc<Mutex<AntigravityBackgroundTaskObserver>>,
    subagent_observer: Arc<Mutex<AntigravitySubagentObserver>>,
    baseline_brain_subagents: Arc<Mutex<HashSet<String>>>,
    last_brain_subagent_snapshots: Arc<Mutex<HashMap<String, BrainSubagentFingerprint>>>,
    had_live_subagent_activity: Arc<AtomicBool>,
    last_emitted_title: Arc<Mutex<Option<String>>>,
    tool_call_mcp_targets: Arc<Mutex<HashMap<ToolCallId, McpPermissionTarget>>>,
    antigravity_title_task: Mutex<Option<JoinHandle<()>>>,
    process: Mutex<Option<ManagedProcess>>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    driver_task: Mutex<Option<JoinHandle<()>>>,
}

impl AcpClient {
    pub async fn spawn(
        config: AcpLaunchConfig,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError> {
        let mut env = LoginShellEnv::resolve();

        for key in &config.unset_env {
            env.remove(key);
        }

        for (key, value) in &config.env_overrides {
            env.insert(key.clone(), value.clone());
        }

        let resolved = LoginShellEnv::resolve_executable(&config.command, &env)
            .unwrap_or_else(|| PathBuf::from(&config.command));

        let (program, args) = if let Some((node_bin, script_path)) =
            LoginShellEnv::unwrap_windows_npm_shim_with_env(&resolved, &env)
        {
            let mut wrapped = vec![script_path.to_string_lossy().to_string()];

            wrapped.extend(config.args);

            (node_bin, wrapped)
        } else {
            (resolved, config.args)
        };

        let env_overrides = config.env_overrides.clone();

        let spec = ProcessLaunchSpec {
            program,
            args,
            cwd: Some(config.cwd),
            env,
            unset_env: config.unset_env,
            debug_log_path: config.debug_log_path,
        };

        let (process, stdin, stdout) = ManagedProcess::spawn(&spec)?;

        let (client, events_rx) = Self::connect_streams_inner(
            stdout,
            stdin,
            config.dialect,
            config.mcp_bridge_binary,
            env_overrides,
            Some(process),
        )
        .await?;

        Ok((client, events_rx))
    }

    /// Connects an `AcpClient` over arbitrary async byte streams (useful for tests or proxied transports).
    pub async fn connect_streams<R, W>(
        incoming: R,
        outgoing: W,
        dialect: AcpDialect,
        mcp_bridge_binary: Option<String>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_streams_inner(
            incoming,
            outgoing,
            dialect,
            mcp_bridge_binary,
            BTreeMap::new(),
            None,
        )
        .await
    }

    async fn connect_streams_inner<R, W>(
        incoming: R,
        outgoing: W,
        dialect: AcpDialect,
        mcp_bridge_binary: Option<String>,
        env_overrides: BTreeMap<String, String>,
        process: Option<ManagedProcess>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (events_tx, events_rx) = mpsc::unbounded_channel::<ClientEvent>();
        let (conn_tx, conn_rx) = oneshot::channel::<ConnectionTo<Agent>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let transport = ByteStreams::new(outgoing.compat_write(), incoming.compat());

        let perm_tx = events_tx.clone();
        let elicit_tx = events_tx.clone();
        let notif_tx = events_tx.clone();
        let client_events_tx = events_tx.clone();
        let close_tx = events_tx;

        let replaying = Arc::new(AtomicBool::new(false));
        let active_session_id = Arc::new(Mutex::new(None::<String>));

        let background_observer =
            Arc::new(Mutex::new(AntigravityBackgroundTaskObserver::default()));

        let subagent_observer = Arc::new(Mutex::new(AntigravitySubagentObserver::default()));
        let baseline_brain_subagents = Arc::new(Mutex::new(HashSet::<String>::new()));

        let last_brain_subagent_snapshots = Arc::new(Mutex::new(HashMap::<
            String,
            BrainSubagentFingerprint,
        >::new()));

        let had_live_subagent_activity = Arc::new(AtomicBool::new(false));
        let last_emitted_title = Arc::new(Mutex::new(None::<String>));

        let tool_call_mcp_targets =
            Arc::new(Mutex::new(HashMap::<ToolCallId, McpPermissionTarget>::new()));

        let notif_scan_guard = Arc::new(AtomicBool::new(false));

        let perm_mcp_targets = Arc::clone(&tool_call_mcp_targets);
        let notif_mcp_targets = Arc::clone(&tool_call_mcp_targets);
        let notif_replaying = Arc::clone(&replaying);
        let notif_session = Arc::clone(&active_session_id);
        let notif_observer = Arc::clone(&background_observer);
        let notif_subagent_observer = Arc::clone(&subagent_observer);
        let notif_baseline_subagents = Arc::clone(&baseline_brain_subagents);
        let notif_brain_snapshots = Arc::clone(&last_brain_subagent_snapshots);
        let notif_live_activity = Arc::clone(&had_live_subagent_activity);
        let notif_last_title = Arc::clone(&last_emitted_title);
        let notif_ag_roots = Arc::new(resolve_antigravity_roots(&env_overrides));

        let driver_task = tokio::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            let mut shutdown_rx = Some(shutdown_rx);

            let result = Client
                .v1()
                .name(CLIENT_NAME)
                .on_receive_request(
                    async move |request: acp::RequestPermissionRequest, responder, connection| {
                        let mut prompt = normalize_permission_request(&request);

                        if prompt.mcp_target.is_none()
                            && let Some(cached) =
                                perm_mcp_targets.lock().get(&prompt.tool_call_id).cloned()
                        {
                            prompt.mcp_target = Some(cached);
                        }

                        let (tx, rx) = oneshot::channel::<PermissionDecision>();

                        if perm_tx
                            .send(ClientEvent::PermissionRequested {
                                prompt,
                                responder: tx,
                            })
                            .is_err()
                        {
                            return responder
                                .respond(build_permission_response(PermissionDecision::Cancelled));
                        }

                        connection.spawn(async move {
                            let decision = rx.await.unwrap_or(PermissionDecision::Cancelled);

                            responder.respond(build_permission_response(decision))
                        })
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: acp::CreateElicitationRequest, responder, connection| {
                        match normalize_elicitation_request(&request) {
                            NormalizedElicitation::Form(prompt) => {
                                let (tx, rx) = oneshot::channel::<QuestionDecision>();

                                if elicit_tx
                                    .send(ClientEvent::QuestionRequested {
                                        prompt,
                                        responder: tx,
                                    })
                                    .is_err()
                                {
                                    return responder.respond(build_question_elicitation_response(
                                        QuestionDecision::Cancelled,
                                    ));
                                }

                                connection.spawn(async move {
                                    let decision = rx.await.unwrap_or(QuestionDecision::Cancelled);

                                    responder.respond(build_question_elicitation_response(decision))
                                })
                            }
                            NormalizedElicitation::Url(prompt) => {
                                let (tx, rx) = oneshot::channel::<UrlDecision>();

                                if elicit_tx
                                    .send(ClientEvent::UrlRequested {
                                        prompt,
                                        responder: tx,
                                    })
                                    .is_err()
                                {
                                    return responder.respond(build_url_elicitation_response(
                                        UrlDecision::Cancelled,
                                    ));
                                }

                                connection.spawn(async move {
                                    let decision = rx.await.unwrap_or(UrlDecision::Cancelled);

                                    responder.respond(build_url_elicitation_response(decision))
                                })
                            }
                            NormalizedElicitation::Unsupported => {
                                responder.respond(acp::CreateElicitationResponse::new(
                                    acp::ElicitationAction::Decline,
                                ))
                            }
                        }
                    },
                    on_receive_request!(),
                )
                .on_receive_notification(
                    async move |notification: UntypedMessage, _connection| {
                        let should_scan = handle_untyped_notification(
                            &notification.method,
                            &notification.params,
                            dialect,
                            notif_replaying.load(Ordering::Relaxed),
                            &notif_observer,
                            &notif_subagent_observer,
                            &notif_baseline_subagents,
                            &notif_live_activity,
                            &notif_last_title,
                            &notif_mcp_targets,
                            &notif_tx,
                        );

                        if should_scan && dialect == AcpDialect::Antigravity {
                            let session_id = notif_session.lock().clone();

                            if let Some(sid) = session_id {
                                trigger_antigravity_brain_scan(
                                    Arc::clone(&notif_ag_roots),
                                    sid,
                                    Arc::clone(&notif_baseline_subagents),
                                    Arc::clone(&notif_brain_snapshots),
                                    Arc::clone(&notif_scan_guard),
                                    notif_tx.clone(),
                                );
                            }
                        }

                        Ok(())
                    },
                    on_receive_notification!(),
                )
                .on_close(async move |_connection| {
                    let _ = close_tx.send(ClientEvent::Disconnected {
                        reason: "ACP agent connection closed".to_string(),
                    });

                    Ok(())
                })
                .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
                    if let Some(tx) = conn_tx.take() {
                        let _ = tx.send(connection);
                    }

                    if let Some(rx) = shutdown_rx.take() {
                        let _ = rx.await;
                    }

                    Ok(())
                })
                .await;

            if let Err(error) = result {
                tracing::debug!(error = %error, "ACP client driver exited with error");
            }
        });

        let connection = conn_rx.await.map_err(|_| {
            RuntimeError::internal("ACP client failed to establish JSON-RPC connection")
        })?;

        Ok((
            Arc::new(Self {
                connection,
                events_tx: client_events_tx,
                dialect,
                mcp_bridge_binary,
                env_overrides,
                negotiated: Mutex::new(NegotiatedState::default()),
                replaying,
                active_session_id,
                background_observer,
                subagent_observer,
                baseline_brain_subagents,
                last_brain_subagent_snapshots,
                had_live_subagent_activity,
                last_emitted_title,
                tool_call_mcp_targets,
                antigravity_title_task: Mutex::new(None),
                process: Mutex::new(process),
                shutdown_tx: Mutex::new(Some(shutdown_tx)),
                driver_task: Mutex::new(Some(driver_task)),
            }),
            events_rx,
        ))
    }

    pub fn dialect(&self) -> AcpDialect {
        self.dialect
    }

    async fn record_session_and_capture_baseline(&self, session_id: &str, capture_baseline: bool) {
        *self.active_session_id.lock() = Some(session_id.to_string());

        self.last_brain_subagent_snapshots.lock().clear();
        self.tool_call_mcp_targets.lock().clear();

        *self.last_emitted_title.lock() = None;

        if let Some(task) = self.antigravity_title_task.lock().take() {
            task.abort();
        }

        self.had_live_subagent_activity
            .store(false, Ordering::Release);

        if !capture_baseline || self.dialect != AcpDialect::Antigravity {
            self.baseline_brain_subagents.lock().clear();

            return;
        }

        let roots = resolve_antigravity_roots(&self.env_overrides);
        let parent_id = session_id.to_string();

        let existing =
            spawn_blocking(move || discover_antigravity_brain_subagent_ids(&roots, &parent_id))
                .await
                .unwrap_or_default();

        *self.baseline_brain_subagents.lock() = existing;
    }

    async fn reconcile_antigravity_background_work(&self, external_chat_id: &ExternalChatId) {
        if self.dialect != AcpDialect::Antigravity {
            return;
        }

        let check_subagents = self.had_live_subagent_activity.load(Ordering::Acquire);
        let check_bg_tasks = self.background_observer.lock().has_active_awaited_tasks();

        if !check_subagents && !check_bg_tasks {
            return;
        }

        let roots = resolve_antigravity_roots(&self.env_overrides);

        let sid = self
            .active_session_id
            .lock()
            .clone()
            .unwrap_or_else(|| external_chat_id.as_str().to_string());

        let (discovered_subagents, session_notifications) = spawn_blocking(move || {
            let subagents = if check_subagents {
                discover_antigravity_brain_subagents(&roots, &sid)
            } else {
                Vec::new()
            };

            let notifications = if check_bg_tasks {
                read_antigravity_session_notification_texts(&roots, &sid)
            } else {
                Vec::new()
            };

            (subagents, notifications)
        })
        .await
        .unwrap_or_default();

        if check_subagents {
            emit_changed_brain_subagents(
                discovered_subagents,
                &self.baseline_brain_subagents,
                &self.last_brain_subagent_snapshots,
                &self.events_tx,
            );
        }

        if check_bg_tasks && !session_notifications.is_empty() {
            let mut settled_tasks = Vec::new();

            {
                let mut observer = self.background_observer.lock();

                for text in &session_notifications {
                    settled_tasks.extend(observer.observe_notification_text(text));
                }
            }

            for task in settled_tasks {
                let _ = self
                    .events_tx
                    .send(ClientEvent::BackgroundTaskUpserted(task));
            }
        }
    }

    async fn reconcile_antigravity_session_title(&self, external_chat_id: &ExternalChatId) {
        if self.dialect != AcpDialect::Antigravity || self.last_emitted_title.lock().is_some() {
            return;
        }

        let roots = resolve_antigravity_roots(&self.env_overrides);

        let sid = self
            .active_session_id
            .lock()
            .clone()
            .unwrap_or_else(|| external_chat_id.as_str().to_string());

        let immediate = {
            let roots_clone = roots.clone();
            let sid_clone = sid.clone();

            spawn_blocking(move || read_antigravity_cached_session_title(&roots_clone, &sid_clone))
                .await
                .ok()
                .flatten()
        };

        if let Some(title) = immediate {
            emit_antigravity_fallback_title(&self.last_emitted_title, &self.events_tx, title);

            return;
        }

        // Antigravity may persist generated titles to conversation_metadata.json slightly after
        // prompt completion; schedule a short bounded follow-up that yields to live ACP updates.
        let last_title = Arc::clone(&self.last_emitted_title);
        let events_tx = self.events_tx.clone();

        let task = tokio::spawn(async move {
            for delay_ms in ANTIGRAVITY_TITLE_POLL_DELAYS_MS {
                sleep(Duration::from_millis(*delay_ms)).await;

                if last_title.lock().is_some() {
                    return;
                }

                let roots_clone = roots.clone();
                let sid_clone = sid.clone();

                let found = spawn_blocking(move || {
                    read_antigravity_cached_session_title(&roots_clone, &sid_clone)
                })
                .await
                .ok()
                .flatten();

                if let Some(title) = found {
                    emit_antigravity_fallback_title(&last_title, &events_tx, title);

                    return;
                }
            }
        });

        if let Some(prev) = self.antigravity_title_task.lock().replace(task) {
            prev.abort();
        }
    }

    fn map_additional_directories(&self, cwd: &str, additional_dirs: &[String]) -> Vec<PathBuf> {
        if !self.negotiated.lock().capabilities.supports_additional_dirs {
            return Vec::new();
        }

        sanitize_additional_dirs(cwd, additional_dirs)
            .into_iter()
            .map(PathBuf::from)
            .collect()
    }

    fn map_mcp_servers(&self, servers: &[McpServerConfig]) -> Vec<acp::McpServer> {
        let (supports_http, supports_sse) = {
            let state = self.negotiated.lock();

            (state.mcp_http, state.mcp_sse)
        };

        let mut mapped = Vec::new();

        for server in servers {
            if !server.enabled {
                continue;
            }

            match &server.transport {
                McpTransportConfig::Stdio { command, args, env } => {
                    let env_vars = env
                        .iter()
                        .map(|entry| acp::EnvVariable::new(entry.name.clone(), entry.value.clone()))
                        .collect();

                    mapped.push(acp::McpServer::Stdio(
                        acp::McpServerStdio::new(server.name.clone(), PathBuf::from(command))
                            .args(args.clone())
                            .env(env_vars),
                    ));
                }
                McpTransportConfig::Http { url, headers } => {
                    if supports_http {
                        let acp_headers = headers
                            .iter()
                            .map(|entry| {
                                acp::HttpHeader::new(entry.name.clone(), entry.value.clone())
                            })
                            .collect();

                        mapped.push(acp::McpServer::Http(
                            acp::McpServerHttp::new(server.name.clone(), url.clone())
                                .headers(acp_headers),
                        ));
                    } else if let Some(bridge) = &self.mcp_bridge_binary
                        && is_loopback_http_url(url)
                        && let Some(token) = extract_bearer_token(headers)
                    {
                        mapped.push(acp::McpServer::Stdio(
                            acp::McpServerStdio::new(server.name.clone(), PathBuf::from(bridge))
                                .args(vec!["--url".to_string(), url.clone()])
                                .env(vec![acp::EnvVariable::new(MCP_BRIDGE_TOKEN_ENV, token)]),
                        ));
                    }
                }
                McpTransportConfig::Sse { url, headers } => {
                    if supports_sse {
                        let acp_headers = headers
                            .iter()
                            .map(|entry| {
                                acp::HttpHeader::new(entry.name.clone(), entry.value.clone())
                            })
                            .collect();

                        mapped.push(acp::McpServer::Sse(
                            acp::McpServerSse::new(server.name.clone(), url.clone())
                                .headers(acp_headers),
                        ));
                    }
                }
            }
        }

        mapped
    }
}

impl AgentClient for AcpClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
        Box::pin(async move {
            let client_caps = acp::ClientCapabilities::new()
                .elicitation(
                    acp::ElicitationCapabilities::new()
                        .form(acp::ElicitationFormCapabilities::new())
                        .url(acp::ElicitationUrlCapabilities::new()),
                )
                .plan(acp::PlanCapabilities::new());

            let mut request = acp::InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(client_caps)
                .client_info(acp::Implementation::new(CLIENT_NAME, CLIENT_VERSION));

            if self.dialect == AcpDialect::OpenCode {
                let mut meta = Map::new();

                meta.insert(
                    "opencode/child-session-updates".to_string(),
                    Value::Bool(true),
                );

                request = request.meta(meta);
            }

            let response = self
                .connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error)?;

            let agent_caps = &response.agent_capabilities;

            let capabilities = ClientCapabilities {
                supports_images: agent_caps.prompt_capabilities.image,
                supports_load: agent_caps.load_session,
                supports_resume: agent_caps.session_capabilities.resume.is_some(),
                supports_fork: agent_caps.session_capabilities.fork.is_some(),
                supports_list: agent_caps.session_capabilities.list.is_some(),
                supports_additional_dirs: agent_caps
                    .session_capabilities
                    .additional_directories
                    .is_some(),
                supports_rewind_conversation: false,
                supports_rewind_files: false,
                steering_mode: Some(SteeringMode::CancelRestart),
            };

            {
                let mut state = self.negotiated.lock();

                state.capabilities = capabilities.clone();
                state.mcp_http = agent_caps.mcp_capabilities.http;
                state.mcp_sse = agent_caps.mcp_capabilities.sse;
            }

            let agent_name = response.agent_info.as_ref().map(|info| info.name.clone());

            let agent_version = response
                .agent_info
                .as_ref()
                .map(|info| info.version.clone());

            Ok(InitializeOutcome {
                agent_name,
                agent_version,
                capabilities,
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
            let request = acp::NewSessionRequest::new(PathBuf::from(&cwd))
                .additional_directories(self.map_additional_directories(&cwd, &additional_dirs))
                .mcp_servers(self.map_mcp_servers(&mcp_servers));

            let response = self
                .connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error)?;

            let config_options = normalize_session_setup_config(
                response.modes.as_ref(),
                response.config_options.as_deref(),
            );

            let session_id = response.session_id.to_string();

            self.record_session_and_capture_baseline(&session_id, false)
                .await;

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(session_id),
                config_options,
                commands: Vec::new(),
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
        Box::pin(async move {
            self.replaying.store(true, Ordering::Relaxed);

            let request = acp::LoadSessionRequest::new(
                acp::SessionId::new(external_chat_id.as_str()),
                PathBuf::from(&cwd),
            )
            .additional_directories(self.map_additional_directories(&cwd, &additional_dirs))
            .mcp_servers(self.map_mcp_servers(&mcp_servers));

            let result = self
                .connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error);

            self.replaying.store(false, Ordering::Relaxed);
            self.background_observer.lock().clear();
            self.subagent_observer.lock().clear();

            let response = result?;

            self.record_session_and_capture_baseline(external_chat_id.as_str(), true)
                .await;

            let config_options = normalize_session_setup_config(
                response.modes.as_ref(),
                response.config_options.as_deref(),
            );

            Ok(ChatSessionStart {
                external_chat_id,
                config_options,
                commands: Vec::new(),
            })
        })
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            let request = acp::ResumeSessionRequest::new(
                acp::SessionId::new(external_chat_id.as_str()),
                PathBuf::from(&cwd),
            )
            .additional_directories(self.map_additional_directories(&cwd, &additional_dirs))
            .mcp_servers(self.map_mcp_servers(&mcp_servers));

            let response = self
                .connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error)?;

            let config_options = normalize_session_setup_config(
                response.modes.as_ref(),
                response.config_options.as_deref(),
            );

            self.record_session_and_capture_baseline(external_chat_id.as_str(), true)
                .await;

            Ok(ChatSessionStart {
                external_chat_id,
                config_options,
                commands: Vec::new(),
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
            let request = acp::ForkSessionRequest::new(
                acp::SessionId::new(source_external_chat_id.as_str()),
                PathBuf::from(&cwd),
            )
            .additional_directories(self.map_additional_directories(&cwd, &additional_dirs))
            .mcp_servers(self.map_mcp_servers(&mcp_servers));

            let response = self
                .connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error)?;

            let config_options = normalize_session_setup_config(
                response.modes.as_ref(),
                response.config_options.as_deref(),
            );

            let session_id = response.session_id.to_string();

            self.record_session_and_capture_baseline(&session_id, false)
                .await;

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(session_id),
                config_options,
                commands: Vec::new(),
            })
        })
    }

    fn list_chats(
        &self,
        cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
        Box::pin(async move {
            let mut request = acp::ListSessionsRequest::new();

            if let Some(dir) = cwd {
                request = request.cwd(PathBuf::from(dir));
            }

            let response = self
                .connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error)?;

            let listed = response
                .sessions
                .into_iter()
                .map(|info| ListedExternalChat {
                    external_chat_id: ExternalChatId::from(info.session_id.to_string()),
                    cwd: Some(info.cwd.to_string_lossy().to_string()),
                    title: info.title,
                    updated_at_ms: None,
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
            let mut blocks = Vec::new();

            for reference in &submission.references {
                let uri = local_path_to_file_uri(&reference.absolute_path);

                blocks.push(acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
                    reference.relative_path.clone(),
                    uri,
                )));
            }

            if !submission.text.is_empty() {
                blocks.push(acp::ContentBlock::Text(acp::TextContent::new(
                    submission.text,
                )));
            }

            for image in submission.images {
                blocks.push(acp::ContentBlock::Image(acp::ImageContent::new(
                    image.base64_data,
                    image.media_type,
                )));
            }

            let request =
                acp::PromptRequest::new(acp::SessionId::new(external_chat_id.as_str()), blocks);

            let response = self
                .connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error)?;

            let stop_reason = match response.stop_reason {
                acp::StopReason::EndTurn => PromptStopReason::EndTurn,
                acp::StopReason::MaxTokens => PromptStopReason::MaxTokens,
                acp::StopReason::Cancelled => PromptStopReason::Cancelled,
                acp::StopReason::Refusal => PromptStopReason::Refusal,
                _ => PromptStopReason::Other,
            };

            if let Ok(raw_response) = serde_json::to_value(&response)
                && let Some(sample) = raw_response
                    .get("usage")
                    .and_then(extract_acp_prompt_usage_metrics)
            {
                let _ = self.events_tx.send(ClientEvent::TurnUsageMetrics(sample));
            }

            self.reconcile_antigravity_background_work(&external_chat_id)
                .await;

            self.reconcile_antigravity_session_title(&external_chat_id)
                .await;

            // ACP `PromptResponse.usage` reports per-turn token totals without a context window
            // size; session context usage comes solely from `usage_update` notifications.
            Ok(PromptOutcome {
                stop_reason,
                usage: None,
            })
        })
    }

    fn cancel_turn(
        &self,
        external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.connection
                .send_notification(acp::CancelNotification::new(acp::SessionId::new(
                    external_chat_id.as_str(),
                )))
                .map_err(map_acp_error)
        })
    }

    fn set_mode(
        &self,
        external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async move {
            let request = acp::SetSessionModeRequest::new(
                acp::SessionId::new(external_chat_id.as_str()),
                acp::SessionModeId::new(mode_id),
            );

            self.connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error)?;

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
            let option_value = match value.as_str() {
                "true" => acp::SessionConfigOptionValue::boolean(true),
                "false" => acp::SessionConfigOptionValue::boolean(false),
                _ => acp::SessionConfigOptionValue::value_id(acp::SessionConfigValueId::new(value)),
            };

            let request = acp::SetSessionConfigOptionRequest::new(
                acp::SessionId::new(external_chat_id.as_str()),
                acp::SessionConfigId::new(config_id),
                option_value,
            );

            let response = self
                .connection
                .send_request(request)
                .block_task()
                .await
                .map_err(map_acp_error)?;

            let raw_options = serde_json::to_value(&response.config_options).unwrap_or(Value::Null);

            Ok(normalize_config_options_json(Some(&raw_options)))
        })
    }

    fn load_subagent_history(
        &self,
        external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
        _cwd: String,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, RuntimeError>> {
        let dialect = self.dialect;
        let env_overrides = self.env_overrides.clone();

        let parent_session_id = self
            .active_session_id
            .lock()
            .clone()
            .unwrap_or_else(|| external_chat_id.as_str().to_string());

        Box::pin(async move {
            if dialect != AcpDialect::Antigravity {
                return Ok(None);
            }

            let loaded = spawn_blocking(move || {
                let roots = resolve_antigravity_roots(&env_overrides);

                load_antigravity_subagent_history(&roots, &parent_session_id, &subagent_id)
            })
            .await
            .map_err(|err| {
                RuntimeError::internal(format!(
                    "Failed to load Antigravity subagent history: {err}"
                ))
            })?;

            Ok(loaded)
        })
    }

    fn poll_background_work(&self, external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.reconcile_antigravity_background_work(&external_chat_id)
                .await;
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.background_observer.lock().clear();
            self.subagent_observer.lock().clear();
            self.last_brain_subagent_snapshots.lock().clear();
            self.tool_call_mcp_targets.lock().clear();

            *self.last_emitted_title.lock() = None;

            if let Some(task) = self.antigravity_title_task.lock().take() {
                task.abort();
            }

            if let Some(tx) = self.shutdown_tx.lock().take() {
                let _ = tx.send(());
            }

            if let Some(task) = self.driver_task.lock().take() {
                task.abort();
            }

            let process = self.process.lock().take();

            if let Some(child) = process {
                child.terminate(DEFAULT_TERMINATE_GRACE).await;
            }
        })
    }
}

fn emit_changed_brain_subagents(
    discovered: Vec<SubagentDelta>,
    baseline_subagents: &Mutex<HashSet<String>>,
    last_snapshots: &Mutex<HashMap<String, BrainSubagentFingerprint>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let skipped = baseline_subagents.lock().clone();

    let mut snapshots = last_snapshots.lock();

    for delta in discovered {
        let id = delta.subagent_id.as_str();

        if skipped.contains(id) {
            continue;
        }

        let fingerprint = (delta.status, delta.tokens, delta.last_message.clone());

        if snapshots.get(id) == Some(&fingerprint) {
            continue;
        }

        snapshots.insert(id.to_string(), fingerprint);

        let _ = events_tx.send(ClientEvent::SubagentUpserted(delta));
    }
}

fn trigger_antigravity_brain_scan(
    roots: Arc<Vec<PathBuf>>,
    parent_session_id: String,
    baseline_subagents: Arc<Mutex<HashSet<String>>>,
    last_snapshots: Arc<Mutex<HashMap<String, BrainSubagentFingerprint>>>,
    in_flight: Arc<AtomicBool>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
) {
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    tokio::spawn(async move {
        let discovered = spawn_blocking(move || {
            discover_antigravity_brain_subagents(&roots, &parent_session_id)
        })
        .await
        .unwrap_or_default();

        in_flight.store(false, Ordering::Release);

        emit_changed_brain_subagents(discovered, &baseline_subagents, &last_snapshots, &events_tx);
    });
}

fn emit_antigravity_fallback_title(
    last_emitted_title: &Mutex<Option<String>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    title: String,
) {
    let mut guard = last_emitted_title.lock();

    if guard.is_some() {
        return;
    }

    *guard = Some(title.clone());

    drop(guard);

    let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
        title: Some(title),
        updated_at_ms: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_untyped_notification(
    method: &str,
    params: &Value,
    dialect: AcpDialect,
    is_replay: bool,
    background_observer: &Mutex<AntigravityBackgroundTaskObserver>,
    subagent_observer: &Mutex<AntigravitySubagentObserver>,
    baseline_subagents: &Mutex<HashSet<String>>,
    had_live_subagent_activity: &AtomicBool,
    last_emitted_title: &Mutex<Option<String>>,
    tool_call_mcp_targets: &Mutex<HashMap<ToolCallId, McpPermissionTarget>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) -> bool {
    match method {
        "session/update" => {
            if let Some((tool_call_id, target)) = extract_mcp_target_from_session_update(params) {
                let mut cache = tool_call_mcp_targets.lock();

                if cache.len() >= 512 {
                    cache.clear();
                }

                cache.insert(tool_call_id, target);
            }

            if let Some(update) = params.get("update").and_then(Value::as_object)
                && let Some(bg_task) = normalize_summary_only_acp_background_task(update)
            {
                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(bg_task));

                return false;
            }

            let normalized = normalize_session_update_params(params);

            let (before, after, subagent_observed, should_scan_brain) = if dialect
                == AcpDialect::Antigravity
                && let Some(update) = params.get("update").and_then(Value::as_object)
            {
                let (before, after) = background_observer.lock().observe_session_update(
                    update,
                    &normalized,
                    is_replay,
                );

                let observed = subagent_observer.lock().observe_session_update(update);

                (before, after, observed.events, observed.should_scan_brain)
            } else {
                (Vec::new(), Vec::new(), Vec::new(), false)
            };

            for event in before {
                let _ = events_tx.send(event);
            }

            for event in normalized {
                if let ClientEvent::SessionInfoUpdated {
                    title: Some(ref title),
                    ..
                } = event
                {
                    *last_emitted_title.lock() = Some(title.clone());
                }

                let _ = events_tx.send(event);
            }

            for event in after {
                let _ = events_tx.send(event);
            }

            for event in subagent_observed {
                if let ClientEvent::SubagentUpserted(ref delta) = event {
                    baseline_subagents.lock().remove(delta.subagent_id.as_str());
                }

                had_live_subagent_activity.store(true, Ordering::Release);

                let _ = events_tx.send(event);
            }

            if should_scan_brain {
                had_live_subagent_activity.store(true, Ordering::Release);
            }

            should_scan_brain
        }
        "opencode/session/child_update" | "session/child_update" => {
            let inner_events = if params.get("update").is_some() {
                normalize_session_update_params(params)
            } else {
                Vec::new()
            };

            for event in normalize_opencode_child_update(params, inner_events) {
                let _ = events_tx.send(event);
            }

            false
        }
        "elicitation/complete" => {
            if let Some(elicitation_id) = params
                .get("elicitationId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let _ = events_tx.send(ClientEvent::UrlCompleted {
                    elicitation_id: elicitation_id.to_string(),
                });
            }

            false
        }
        _ => false,
    }
}

fn extract_bearer_token(headers: &[McpKeyValueEntry]) -> Option<String> {
    for header in headers {
        if !header.name.eq_ignore_ascii_case("authorization") {
            continue;
        }

        if let Some((scheme, token)) = header.value.trim().split_once(' ')
            && scheme.eq_ignore_ascii_case("bearer")
            && !token.trim().is_empty()
        {
            return Some(token.trim().to_string());
        }
    }

    None
}

fn map_acp_error(error: AcpError) -> RuntimeError {
    if i32::from(error.code) == ACP_AUTH_REQUIRED_CODE {
        return RuntimeError::auth_required(error.message);
    }

    RuntimeError::internal(format!("ACP error ({}): {}", error.code, error.message))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn untyped_notification_handles_elicitation_complete_and_opencode_child_updates() {
        use crate::agent_client::TranscriptEvent;

        let (tx, mut rx) = mpsc::unbounded_channel();

        let observer = Mutex::new(AntigravityBackgroundTaskObserver::default());
        let sub_observer = Mutex::new(AntigravitySubagentObserver::default());
        let baseline = Mutex::new(HashSet::new());
        let live_activity = AtomicBool::new(false);
        let last_title = Mutex::new(None);
        let mcp_targets = Mutex::new(HashMap::new());

        handle_untyped_notification(
            "elicitation/complete",
            &json!({ "elicitationId": "elicit-42" }),
            AcpDialect::Generic,
            false,
            &observer,
            &sub_observer,
            &baseline,
            &live_activity,
            &last_title,
            &mcp_targets,
            &tx,
        );

        let received = rx.try_recv().expect("UrlCompleted event");

        assert!(matches!(
            received,
            ClientEvent::UrlCompleted { elicitation_id } if elicitation_id == "elicit-42"
        ));

        handle_untyped_notification(
            "session/complete_elicitation",
            &json!({ "elicitationId": "legacy-ignored" }),
            AcpDialect::Generic,
            false,
            &observer,
            &sub_observer,
            &baseline,
            &live_activity,
            &last_title,
            &mcp_targets,
            &tx,
        );

        assert!(rx.try_recv().is_err());

        handle_untyped_notification(
            "opencode/session/child_update",
            &json!({
                "childSessionId": "oc-child-1",
                "title": "OpenCode Helper",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Checking files" }
                }
            }),
            AcpDialect::OpenCode,
            false,
            &observer,
            &sub_observer,
            &baseline,
            &live_activity,
            &last_title,
            &mcp_targets,
            &tx,
        );

        assert!(matches!(
            rx.try_recv().expect("opencode subagent upsert"),
            ClientEvent::SubagentUpserted(delta) if delta.subagent_id.as_str() == "oc-child-1"
        ));

        assert!(matches!(
            rx.try_recv().expect("opencode subagent transcript"),
            ClientEvent::SubagentTranscript {
                subagent_id,
                event: TranscriptEvent::AssistantTextDelta(text),
                ..
            } if subagent_id.as_str() == "oc-child-1" && text == "Checking files"
        ));
    }
}
