use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::{ConnectionTo, schema as acp};
use agent_client_protocol::{
    Agent, ByteStreams, Client, Error as AcpError, UntypedMessage, on_receive_notification,
    on_receive_request,
};
use nmd_base::id::{ExternalChatId, SubagentId, ToolCallId};
use nmd_base::path::local_path_to_file_uri;
use nmd_platform::blocking::spawn_blocking;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::chat::{ChatConfigOption, McpPermissionTarget, SteeringMode, SubagentStatus};
use nmd_protocol::provider::ProviderKind;
use nmd_storage::mcp::{McpKeyValueEntry, McpServerConfig, McpTransportConfig};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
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
    ListedExternalChat, LoadedSubagentHistory, OwnedProcessTree, PermissionDecision,
    ProcessOwnership, PromptOutcome, PromptStopReason, PromptSubmission, QuestionDecision,
    SubagentDelta, UrlDecision, sanitize_additional_dirs,
};
use crate::builtin_mcp::{HTML_RENDER_MCP_SERVER_NAME, MCP_BRIDGE_TOKEN_ENV, is_loopback_http_url};
use crate::client_factory::ClientIdentity;
use crate::drivers::driver_for_kind;
use crate::error::ChatError;
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use crate::provider_ops::apply_env_overrides_and_unsets;

const ACP_AUTH_REQUIRED_CODE: i32 = -32000;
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
    pub client_identity: ClientIdentity,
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

#[derive(Default)]
struct AcpSharedState {
    replaying: bool,
    active_session_id: Option<String>,
    background_observer: AntigravityBackgroundTaskObserver,
    subagent_observer: AntigravitySubagentObserver,
    baseline_brain_subagents: HashSet<String>,
    last_brain_subagent_snapshots: HashMap<String, BrainSubagentFingerprint>,
    had_live_subagent_activity: bool,
    brain_scan_in_flight: bool,
    last_emitted_title: Option<String>,
    tool_call_mcp_targets: HashMap<ToolCallId, McpPermissionTarget>,
}

impl AcpSharedState {
    fn reset_for_session(&mut self, session_id: &str, clear_baseline: bool) {
        self.active_session_id = Some(session_id.to_string());

        self.last_brain_subagent_snapshots.clear();
        self.tool_call_mcp_targets.clear();

        self.last_emitted_title = None;
        self.had_live_subagent_activity = false;

        if clear_baseline {
            self.baseline_brain_subagents.clear();
        }
    }

    fn clear_on_close(&mut self) {
        self.background_observer.clear();
        self.subagent_observer.clear();
        self.last_brain_subagent_snapshots.clear();
        self.tool_call_mcp_targets.clear();

        self.last_emitted_title = None;
    }

    fn record_mcp_target(&mut self, tool_call_id: ToolCallId, target: McpPermissionTarget) {
        if self.tool_call_mcp_targets.len() >= 512 {
            self.tool_call_mcp_targets.clear();
        }

        self.tool_call_mcp_targets.insert(tool_call_id, target);
    }
}

#[derive(Default)]
struct AcpRuntimeState {
    negotiated: NegotiatedState,
    antigravity_title_task: Option<JoinHandle<()>>,
    process: Option<ManagedProcess>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    driver_task: Option<JoinHandle<()>>,
}

struct ReplayResetGuard<'a> {
    shared: &'a Mutex<AcpSharedState>,
}

impl Drop for ReplayResetGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();

        state.replaying = false;

        state.background_observer.clear();
        state.subagent_observer.clear();
    }
}

struct BrainScanGuard {
    shared: Arc<Mutex<AcpSharedState>>,
}

impl Drop for BrainScanGuard {
    fn drop(&mut self) {
        self.shared.lock().brain_scan_in_flight = false;
    }
}

/// ACP provider client powered by the official `agent-client-protocol` Rust SDK.
/// Covers Antigravity and all generic ACP CLI presets over stdio or in-memory streams.
pub struct AcpClient {
    connection: ConnectionTo<Agent>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    dialect: AcpDialect,
    client_identity: ClientIdentity,
    mcp_bridge_binary: Option<String>,
    env_overrides: BTreeMap<String, String>,
    shared: Arc<Mutex<AcpSharedState>>,
    runtime: Mutex<AcpRuntimeState>,
}

impl AcpClient {
    pub async fn spawn(
        config: AcpLaunchConfig,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), ChatError> {
        let mut env = LoginShellEnv::resolve_async().await;

        apply_env_overrides_and_unsets(&mut env, &config.env_overrides, &config.unset_env);

        let resolved = LoginShellEnv::resolve_executable(&config.command, &env)
            .unwrap_or_else(|| PathBuf::from(config.command.trim()));

        let (program, args) =
            LoginShellEnv::prepare_command_with_windows_shim(resolved, config.args, &env);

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
            config.client_identity,
            config.mcp_bridge_binary,
            env_overrides,
            Some(process),
        )
        .await?;

        Ok((client, events_rx))
    }

    /// Connects an `AcpClient` over arbitrary async byte streams (useful for tests or proxied transports).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn connect_streams<R, W>(
        incoming: R,
        outgoing: W,
        dialect: AcpDialect,
        mcp_bridge_binary: Option<String>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), ChatError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_streams_inner(
            incoming,
            outgoing,
            dialect,
            ClientIdentity::default(),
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
        client_identity: ClientIdentity,
        mcp_bridge_binary: Option<String>,
        env_overrides: BTreeMap<String, String>,
        process: Option<ManagedProcess>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), ChatError>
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

        let shared = Arc::new(Mutex::new(AcpSharedState::default()));
        let perm_shared = Arc::clone(&shared);
        let notif_shared = Arc::clone(&shared);
        let notif_ag_roots: Arc<[PathBuf]> = Arc::from(resolve_antigravity_roots(&env_overrides));
        let client_name = client_identity.name.clone();

        let driver_task = tokio::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            let mut shutdown_rx = Some(shutdown_rx);

            let result = Client
                .v1()
                .name(client_name)
                .on_receive_request(
                    async move |request: acp::RequestPermissionRequest, responder, connection| {
                        let mut prompt = normalize_permission_request(&request);

                        if prompt.mcp_target.is_none()
                            && let Some(cached) = perm_shared
                                .lock()
                                .tool_call_mcp_targets
                                .get(&prompt.tool_call_id)
                                .cloned()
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
                            &notif_shared,
                            &notif_tx,
                        );

                        if should_scan && dialect == AcpDialect::Antigravity {
                            let session_id = notif_shared.lock().active_session_id.clone();

                            if let Some(sid) = session_id {
                                trigger_antigravity_brain_scan(
                                    Arc::clone(&notif_ag_roots),
                                    sid,
                                    Arc::clone(&notif_shared),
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
            ChatError::internal("ACP client failed to establish JSON-RPC connection")
        })?;

        Ok((
            Arc::new(Self {
                connection,
                events_tx: client_events_tx,
                dialect,
                client_identity,
                mcp_bridge_binary,
                env_overrides,
                shared,
                runtime: Mutex::new(AcpRuntimeState {
                    negotiated: NegotiatedState::default(),
                    antigravity_title_task: None,
                    process,
                    shutdown_tx: Some(shutdown_tx),
                    driver_task: Some(driver_task),
                }),
            }),
            events_rx,
        ))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn dialect(&self) -> AcpDialect {
        self.dialect
    }

    async fn record_session_and_capture_baseline(&self, session_id: &str, capture_baseline: bool) {
        let should_capture = capture_baseline && self.dialect == AcpDialect::Antigravity;

        self.shared
            .lock()
            .reset_for_session(session_id, !should_capture);

        if let Some(task) = self.runtime.lock().antigravity_title_task.take() {
            task.abort();
        }

        if !should_capture {
            return;
        }

        let roots = resolve_antigravity_roots(&self.env_overrides);
        let parent_id = session_id.to_string();

        let existing =
            spawn_blocking(move || discover_antigravity_brain_subagent_ids(&roots, &parent_id))
                .await
                .unwrap_or_default();

        self.shared.lock().baseline_brain_subagents = existing;
    }

    async fn reconcile_antigravity_background_work(&self, external_chat_id: &ExternalChatId) {
        if self.dialect != AcpDialect::Antigravity {
            return;
        }

        let (check_subagents, check_bg_tasks, sid) = {
            let state = self.shared.lock();

            let check_subagents = state.had_live_subagent_activity;
            let check_bg_tasks = state.background_observer.has_active_tasks();

            if !check_subagents && !check_bg_tasks {
                return;
            }

            let sid = state
                .active_session_id
                .clone()
                .unwrap_or_else(|| external_chat_id.as_str().to_string());

            (check_subagents, check_bg_tasks, sid)
        };

        let roots = resolve_antigravity_roots(&self.env_overrides);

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
            emit_changed_brain_subagents(discovered_subagents, &self.shared, &self.events_tx);
        }

        if check_bg_tasks && !session_notifications.is_empty() {
            let mut settled_tasks = Vec::new();

            {
                let mut state = self.shared.lock();

                for text in &session_notifications {
                    settled_tasks.extend(state.background_observer.observe_notification_text(text));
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
        if self.dialect != AcpDialect::Antigravity {
            return;
        }

        let sid = {
            let state = self.shared.lock();

            if state.last_emitted_title.is_some() {
                return;
            }

            state
                .active_session_id
                .clone()
                .unwrap_or_else(|| external_chat_id.as_str().to_string())
        };

        let roots = resolve_antigravity_roots(&self.env_overrides);

        let immediate = {
            let roots_clone = roots.clone();
            let sid_clone = sid.clone();

            spawn_blocking(move || read_antigravity_cached_session_title(&roots_clone, &sid_clone))
                .await
                .ok()
                .flatten()
        };

        if let Some(title) = immediate {
            emit_antigravity_fallback_title(&self.shared, &self.events_tx, title);

            return;
        }

        // Antigravity may persist generated titles to conversation_metadata.json slightly after
        // prompt completion; schedule a short bounded follow-up that yields to live ACP updates.
        let shared = Arc::clone(&self.shared);
        let events_tx = self.events_tx.clone();

        let task = tokio::spawn(async move {
            for delay_ms in ANTIGRAVITY_TITLE_POLL_DELAYS_MS {
                sleep(Duration::from_millis(*delay_ms)).await;

                if shared.lock().last_emitted_title.is_some() {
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
                    emit_antigravity_fallback_title(&shared, &events_tx, title);

                    return;
                }
            }
        });

        if let Some(prev) = self.runtime.lock().antigravity_title_task.replace(task) {
            prev.abort();
        }
    }

    fn map_additional_directories(&self, cwd: &str, additional_dirs: &[String]) -> Vec<PathBuf> {
        if !self
            .runtime
            .lock()
            .negotiated
            .capabilities
            .supports_additional_dirs
        {
            return Vec::new();
        }

        sanitize_additional_dirs(cwd, additional_dirs)
            .into_iter()
            .map(PathBuf::from)
            .collect()
    }

    fn map_mcp_servers(&self, servers: &[McpServerConfig]) -> Vec<acp::McpServer> {
        let (supports_http, supports_sse) = {
            let state = self.runtime.lock();

            (state.negotiated.mcp_http, state.negotiated.mcp_sse)
        };

        map_mcp_servers_with_caps(
            servers,
            supports_http,
            supports_sse,
            self.mcp_bridge_binary.as_deref(),
        )
    }
}

fn map_mcp_servers_with_caps(
    servers: &[McpServerConfig],
    supports_http: bool,
    supports_sse: bool,
    mcp_bridge_binary: Option<&str>,
) -> Vec<acp::McpServer> {
    let mut mapped = Vec::new();

    for server in servers {
        if !server.enabled {
            continue;
        }

        match &server.transport {
            McpTransportConfig::Stdio {
                command, args, env, ..
            } => {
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
            McpTransportConfig::Http { url, headers, .. } => {
                if supports_http {
                    let acp_headers = headers
                        .iter()
                        .map(|entry| acp::HttpHeader::new(entry.name.clone(), entry.value.clone()))
                        .collect();

                    mapped.push(acp::McpServer::Http(
                        acp::McpServerHttp::new(server.name.clone(), url.clone())
                            .headers(acp_headers),
                    ));
                } else if server.id.as_str() == HTML_RENDER_MCP_SERVER_NAME
                    && server.name == HTML_RENDER_MCP_SERVER_NAME
                    && let Some(bridge) = mcp_bridge_binary
                    && is_loopback_http_url(url)
                    && let Some(token) = extract_bearer_token(headers)
                {
                    // Only the built-in `niumadev_ui` server uses the stdio bridge fallback.
                    // User/shared HTTP MCP servers are omitted for agents lacking HTTP support.
                    mapped.push(acp::McpServer::Stdio(
                        acp::McpServerStdio::new(server.name.clone(), PathBuf::from(bridge))
                            .args(vec!["--url".to_string(), url.clone()])
                            .env(vec![acp::EnvVariable::new(MCP_BRIDGE_TOKEN_ENV, token)]),
                    ));
                }
            }
            McpTransportConfig::Sse { url, headers, .. } => {
                if supports_sse {
                    let acp_headers = headers
                        .iter()
                        .map(|entry| acp::HttpHeader::new(entry.name.clone(), entry.value.clone()))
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

impl AgentClient for AcpClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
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
                .client_info(acp::Implementation::new(
                    self.client_identity.name.clone(),
                    self.client_identity.version.clone(),
                ));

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
                session_policy: Some(
                    driver_for_kind(match self.dialect {
                        AcpDialect::Antigravity => ProviderKind::Antigravity,
                        AcpDialect::OpenCode | AcpDialect::Generic => ProviderKind::Acp,
                    })
                    .default_session_policy(),
                ),
            };

            {
                let mut state = self.runtime.lock();

                state.negotiated.capabilities = capabilities.clone();
                state.negotiated.mcp_http = agent_caps.mcp_capabilities.http;
                state.negotiated.mcp_sse = agent_caps.mcp_capabilities.sse;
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
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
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
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async move {
            self.shared.lock().replaying = true;

            let replay_guard = ReplayResetGuard {
                shared: &self.shared,
            };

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

            drop(replay_guard);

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
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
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
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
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
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>> {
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
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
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
    ) -> BoxFuture<'_, Result<(), ChatError>> {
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
    ) -> BoxFuture<'_, Result<(), ChatError>> {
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
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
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
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        let dialect = self.dialect;
        let env_overrides = self.env_overrides.clone();

        let parent_session_id = self
            .shared
            .lock()
            .active_session_id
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
                ChatError::internal(format!(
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

    fn process_trees(&self) -> Vec<OwnedProcessTree> {
        self.runtime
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
            self.shared.lock().clear_on_close();

            let process = {
                let mut runtime = self.runtime.lock();

                if let Some(task) = runtime.antigravity_title_task.take() {
                    task.abort();
                }

                if let Some(tx) = runtime.shutdown_tx.take() {
                    let _ = tx.send(());
                }

                if let Some(task) = runtime.driver_task.take() {
                    task.abort();
                }

                runtime.process.take()
            };

            if let Some(child) = process {
                child.terminate(DEFAULT_TERMINATE_GRACE).await;
            }
        })
    }
}

fn emit_changed_brain_subagents(
    discovered: Vec<SubagentDelta>,
    shared: &Mutex<AcpSharedState>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let mut to_emit = Vec::new();

    {
        let mut state = shared.lock();

        for delta in discovered {
            let id = delta.subagent_id.as_str();

            if state.baseline_brain_subagents.contains(id) {
                continue;
            }

            let fingerprint = (delta.status, delta.tokens, delta.last_message.clone());

            if state.last_brain_subagent_snapshots.get(id) == Some(&fingerprint) {
                continue;
            }

            state
                .last_brain_subagent_snapshots
                .insert(id.to_string(), fingerprint);

            to_emit.push(delta);
        }
    }

    for delta in to_emit {
        let _ = events_tx.send(ClientEvent::SubagentUpserted(delta));
    }
}

fn trigger_antigravity_brain_scan(
    roots: Arc<[PathBuf]>,
    parent_session_id: String,
    shared: Arc<Mutex<AcpSharedState>>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
) {
    {
        let mut state = shared.lock();

        if state.brain_scan_in_flight {
            return;
        }

        state.brain_scan_in_flight = true;
    }

    tokio::spawn(async move {
        let _scan_guard = BrainScanGuard {
            shared: Arc::clone(&shared),
        };

        let discovered = spawn_blocking(move || {
            discover_antigravity_brain_subagents(&roots, &parent_session_id)
        })
        .await
        .unwrap_or_default();

        drop(_scan_guard);

        emit_changed_brain_subagents(discovered, &shared, &events_tx);
    });
}

fn emit_antigravity_fallback_title(
    shared: &Mutex<AcpSharedState>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    title: String,
) {
    {
        let mut state = shared.lock();

        if state.last_emitted_title.is_some() {
            return;
        }

        state.last_emitted_title = Some(title.clone());
    }

    let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
        title: Some(title),
        updated_at_ms: None,
    });
}

fn handle_untyped_notification(
    method: &str,
    params: &Value,
    dialect: AcpDialect,
    shared: &Mutex<AcpSharedState>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) -> bool {
    match method {
        "session/update" => {
            let mcp_target = extract_mcp_target_from_session_update(params);

            if let Some(update) = params.get("update").and_then(Value::as_object)
                && let Some(bg_task) = normalize_summary_only_acp_background_task(update)
            {
                if let Some((tool_call_id, target)) = mcp_target {
                    shared.lock().record_mcp_target(tool_call_id, target);
                }

                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(bg_task));

                return false;
            }

            let normalized = normalize_session_update_params(params);

            let (before, after, subagent_observed, should_scan_brain) = {
                let mut state = shared.lock();

                if let Some((tool_call_id, target)) = mcp_target {
                    state.record_mcp_target(tool_call_id, target);
                }

                let (before, after, subagent_observed, should_scan_brain) = if dialect
                    == AcpDialect::Antigravity
                    && let Some(update) = params.get("update").and_then(Value::as_object)
                {
                    let is_replay = state.replaying;

                    let (before, after) = state.background_observer.observe_session_update(
                        update,
                        &normalized,
                        is_replay,
                    );

                    let observed = state.subagent_observer.observe_session_update(update);

                    (before, after, observed.events, observed.should_scan_brain)
                } else {
                    (Vec::new(), Vec::new(), Vec::new(), false)
                };

                for event in &normalized {
                    if let ClientEvent::SessionInfoUpdated {
                        title: Some(title), ..
                    } = event
                    {
                        state.last_emitted_title = Some(title.clone());
                    }
                }

                for event in &subagent_observed {
                    if let ClientEvent::SubagentUpserted(delta) = event {
                        state
                            .baseline_brain_subagents
                            .remove(delta.subagent_id.as_str());
                    }

                    state.had_live_subagent_activity = true;
                }

                if should_scan_brain {
                    state.had_live_subagent_activity = true;
                }

                (before, after, subagent_observed, should_scan_brain)
            };

            for event in before {
                let _ = events_tx.send(event);
            }

            for event in normalized {
                let _ = events_tx.send(event);
            }

            for event in after {
                let _ = events_tx.send(event);
            }

            for event in subagent_observed {
                let _ = events_tx.send(event);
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

fn map_acp_error(error: AcpError) -> ChatError {
    if i32::from(error.code) == ACP_AUTH_REQUIRED_CODE {
        return ChatError::auth_required(error.message);
    }

    ChatError::internal(format!("ACP error ({}): {}", error.code, error.message))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn untyped_notification_handles_elicitation_complete_and_opencode_child_updates() {
        use crate::agent_client::TranscriptEvent;

        let (tx, mut rx) = mpsc::unbounded_channel();

        let shared = Mutex::new(AcpSharedState::default());

        handle_untyped_notification(
            "elicitation/complete",
            &json!({ "elicitationId": "elicit-42" }),
            AcpDialect::Generic,
            &shared,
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
            &shared,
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
            &shared,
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

    #[test]
    fn acp_omits_non_builtin_http_mcp_when_agent_lacks_http_support() {
        use nmd_base::id::McpServerId;
        use nmd_storage::mcp::McpServerScope;

        let servers = vec![
            McpServerConfig {
                id: McpServerId::from(HTML_RENDER_MCP_SERVER_NAME),
                name: HTML_RENDER_MCP_SERVER_NAME.to_string(),
                scope: McpServerScope::Global,
                workspace_id: None,
                enabled: true,
                updated_at_ms: 0,
                transport: McpTransportConfig::Http {
                    url: "http://127.0.0.1:4100/mcp".to_string(),
                    headers: vec![McpKeyValueEntry {
                        name: "Authorization".to_string(),
                        value: "Bearer builtin-token".to_string(),
                    }],
                    launch: None,
                },
            },
            McpServerConfig {
                id: McpServerId::from("shared-stdio-1"),
                name: "ida".to_string(),
                scope: McpServerScope::Global,
                workspace_id: None,
                enabled: true,
                updated_at_ms: 1,
                transport: McpTransportConfig::Http {
                    url: "http://127.0.0.1:8737/mcp/shared-stdio-1".to_string(),
                    headers: vec![McpKeyValueEntry {
                        name: "Authorization".to_string(),
                        value: "Bearer shared-token".to_string(),
                    }],
                    launch: None,
                },
            },
        ];

        // Agent without HTTP MCP support receives ONLY the bridged built-in `niumadev_ui`.
        let without_http = map_mcp_servers_with_caps(&servers, false, false, Some("/bin/bridge"));

        assert_eq!(without_http.len(), 1);
        assert!(matches!(
            &without_http[0],
            acp::McpServer::Stdio(stdio) if stdio.name == HTML_RENDER_MCP_SERVER_NAME
        ));

        // Agent with HTTP MCP support receives both as native HTTP MCP servers.
        let with_http = map_mcp_servers_with_caps(&servers, true, false, Some("/bin/bridge"));

        assert_eq!(with_http.len(), 2);
        assert!(
            matches!(&with_http[0], acp::McpServer::Http(h) if h.name == HTML_RENDER_MCP_SERVER_NAME)
        );
        assert!(matches!(&with_http[1], acp::McpServer::Http(h) if h.name == "ida"));
    }
}
