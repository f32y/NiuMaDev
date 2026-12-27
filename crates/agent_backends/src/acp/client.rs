#[cfg(any(test, feature = "test-support"))]
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::{ConnectionTo, schema as acp};
use agent_client_protocol::{
    Agent, ByteStreams, Client, Error as AcpError, UntypedMessage, on_receive_notification,
    on_receive_request,
};
use nmd_agent_core::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, ClientIdentity,
    InitializeOutcome, ListedExternalChat, LoadedSubagentHistory, OpenSessionMode,
    OpenSessionRequest, OwnedProcessTree, PermissionDecision, ProcessOwnership, PromptOutcome,
    PromptStopReason, PromptSubmission, QuestionDecision, UrlDecision, sanitize_additional_dirs,
};
use nmd_agent_core::auth_errors::is_common_auth_error;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::interaction_bridge::{PendingInteractionMap, bridge_cancellable_interaction};
use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use nmd_base::id::{ExternalChatId, SubagentId, ToolCallId};
use nmd_base::path::local_path_to_file_uri;
use nmd_mcp::{HTML_RENDER_MCP_SERVER_NAME, MCP_BRIDGE_TOKEN_ENV, is_loopback_http_url};
use nmd_protocol::chat::{ChatConfigOption, McpPermissionTarget, SteeringMode};
use nmd_storage::mcp::{McpKeyValueEntry, McpServerConfig, McpTransportConfig};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::acp::dialect::normalize_summary_only_acp_background_task;
#[cfg(any(test, feature = "test-support"))]
use crate::acp::dialect::{AcpDialect, create_dialect_hook};
use crate::acp::normalize::{
    NormalizedElicitation, build_permission_response, build_question_elicitation_response,
    build_url_elicitation_response, extract_acp_prompt_usage_metrics,
    extract_mcp_target_from_session_update, normalize_config_options_json,
    normalize_elicitation_request, normalize_permission_request, normalize_session_setup_config,
    normalize_session_update_params,
};
use crate::shared::acp_transport::{AcpDialectHook, AcpTransportLaunch};

const ACP_AUTH_REQUIRED_CODE: i32 = -32000;

#[cfg(any(test, feature = "test-support"))]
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

#[derive(Default)]
struct AcpSharedState {
    replaying: bool,
    active_session_id: Option<String>,
    tool_call_mcp_targets: HashMap<ToolCallId, McpPermissionTarget>,
    pending_interactions: PendingInteractionMap<String>,
}

impl AcpSharedState {
    fn reset_for_session(&mut self, session_id: &str) {
        self.active_session_id = Some(session_id.to_string());
        self.tool_call_mcp_targets.clear();
        self.pending_interactions.cancel_all();
    }

    fn clear_on_close(&mut self) {
        self.tool_call_mcp_targets.clear();
        self.pending_interactions.cancel_all();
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
    process: Option<ManagedProcess>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    driver_task: Option<JoinHandle<()>>,
}

struct ReplayResetGuard<'a> {
    shared: &'a Mutex<AcpSharedState>,
    hook: &'a dyn AcpDialectHook,
}

impl Drop for ReplayResetGuard<'_> {
    fn drop(&mut self) {
        self.shared.lock().replaying = false;
        self.hook.on_replay_finished();
    }
}

/// ACP provider client powered by the official `agent-client-protocol` Rust SDK.
/// Covers Antigravity and all generic ACP CLI presets over stdio or in-memory streams.
pub struct AcpClient {
    connection: ConnectionTo<Agent>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    hook: Arc<dyn AcpDialectHook>,
    client_identity: ClientIdentity,
    mcp_bridge_binary: Option<String>,
    shared: Arc<Mutex<AcpSharedState>>,
    runtime: Mutex<AcpRuntimeState>,
}

impl AcpClient {
    #[cfg(any(test, feature = "test-support"))]
    pub async fn spawn(
        config: AcpLaunchConfig,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), ChatError> {
        let hook = create_dialect_hook(config.dialect, &config.env_overrides);

        Self::spawn_with_hook(AcpTransportLaunch {
            command: config.command,
            args: config.args,
            cwd: config.cwd,
            env_overrides: config.env_overrides,
            unset_env: config.unset_env,
            client_identity: config.client_identity,
            mcp_bridge_binary: config.mcp_bridge_binary,
            debug_log_path: config.debug_log_path,
            hook,
        })
        .await
    }

    pub(crate) async fn spawn_with_hook(
        config: AcpTransportLaunch,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), ChatError> {
        let spec = ProcessLaunchSpec::resolve_cli(
            &config.command,
            config.args,
            &config.env_overrides,
            config.unset_env,
            Some(config.cwd),
            config.debug_log_path,
        )
        .await;
        let (process, stdin, stdout) = ManagedProcess::spawn(&spec)?;

        Self::connect_streams_inner(
            stdout,
            stdin,
            config.hook,
            config.client_identity,
            config.mcp_bridge_binary,
            Some(process),
        )
        .await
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
        let hook = create_dialect_hook(dialect, &BTreeMap::new());
        Self::connect_streams_with_hook(incoming, outgoing, hook, mcp_bridge_binary).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn connect_streams_with_hook<R, W>(
        incoming: R,
        outgoing: W,
        hook: Arc<dyn AcpDialectHook>,
        mcp_bridge_binary: Option<String>,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<ClientEvent>), ChatError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_streams_inner(
            incoming,
            outgoing,
            hook,
            ClientIdentity::default(),
            mcp_bridge_binary,
            None,
        )
        .await
    }

    async fn connect_streams_inner<R, W>(
        incoming: R,
        outgoing: W,
        hook: Arc<dyn AcpDialectHook>,
        client_identity: ClientIdentity,
        mcp_bridge_binary: Option<String>,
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
        let elicit_shared = Arc::clone(&shared);
        let notif_shared = Arc::clone(&shared);
        let close_shared = Arc::clone(&shared);
        let notif_hook = Arc::clone(&hook);
        let client_name = client_identity.name.clone();

        let driver_task = tokio::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            let mut shutdown_rx = Some(shutdown_rx);

            let result = Client
                .v1()
                .name(client_name)
                .on_receive_request(
                    async move |request: acp::RequestPermissionRequest, responder, _connection| {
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

                        let request_id = prompt.permission_request_id.clone();

                        bridge_cancellable_interaction(
                            &perm_shared,
                            |state| &mut state.pending_interactions,
                            request_id,
                            &perm_tx,
                            |responder| ClientEvent::PermissionRequested { prompt, responder },
                            PermissionDecision::Cancelled,
                            move |decision| {
                                let _ = responder.respond(build_permission_response(decision));
                            },
                        );

                        Ok(())
                    },
                    on_receive_request!(),
                )
                .on_receive_request(
                    async move |request: acp::CreateElicitationRequest, responder, _connection| {
                        match normalize_elicitation_request(&request) {
                            NormalizedElicitation::Form(prompt) => {
                                let request_id = prompt.question_request_id.clone();

                                bridge_cancellable_interaction(
                                    &elicit_shared,
                                    |state| &mut state.pending_interactions,
                                    request_id,
                                    &elicit_tx,
                                    |responder| ClientEvent::QuestionRequested {
                                        prompt,
                                        responder,
                                    },
                                    QuestionDecision::Cancelled,
                                    move |decision| {
                                        let _ = responder
                                            .respond(build_question_elicitation_response(decision));
                                    },
                                );

                                Ok(())
                            }
                            NormalizedElicitation::Url(prompt) => {
                                let request_id = prompt.elicitation_request_id.clone();

                                bridge_cancellable_interaction(
                                    &elicit_shared,
                                    |state| &mut state.pending_interactions,
                                    request_id,
                                    &elicit_tx,
                                    |responder| ClientEvent::UrlRequested { prompt, responder },
                                    UrlDecision::Cancelled,
                                    move |decision| {
                                        let _ = responder
                                            .respond(build_url_elicitation_response(decision));
                                    },
                                );

                                Ok(())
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
                            notif_hook.as_ref(),
                            &notif_shared,
                            &notif_tx,
                        );

                        if should_scan
                            && let Some(sid) = notif_shared.lock().active_session_id.clone()
                        {
                            notif_hook.trigger_background_scan(sid, notif_tx.clone());
                        }

                        Ok(())
                    },
                    on_receive_notification!(),
                )
                .on_close(async move |_connection| {
                    close_shared.lock().pending_interactions.cancel_all();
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
                hook,
                client_identity,
                mcp_bridge_binary,
                shared,
                runtime: Mutex::new(AcpRuntimeState {
                    negotiated: NegotiatedState::default(),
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
        self.hook.dialect()
    }

    async fn record_session_and_capture_baseline(&self, session_id: &str, capture_baseline: bool) {
        self.shared.lock().reset_for_session(session_id);
        self.hook
            .reset_for_session(session_id, capture_baseline)
            .await;
    }

    fn resolve_session_id(&self, external_chat_id: &ExternalChatId) -> String {
        self.shared
            .lock()
            .active_session_id
            .clone()
            .unwrap_or_else(|| external_chat_id.as_str().to_string())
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

            if let Some(meta) = self.hook.initialize_meta() {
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
                session_policy: Some(self.hook.session_policy()),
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

    fn open_session(
        &self,
        request: OpenSessionRequest,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async move {
            let additional =
                self.map_additional_directories(&request.cwd, &request.additional_dirs);
            let mcp_servers = self.map_mcp_servers(&request.mcp_servers);

            match request.mode {
                OpenSessionMode::Start => {
                    let req = acp::NewSessionRequest::new(PathBuf::from(&request.cwd))
                        .additional_directories(additional)
                        .mcp_servers(mcp_servers);

                    let response = self
                        .connection
                        .send_request(req)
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
                }
                OpenSessionMode::Load(external_chat_id) => {
                    self.shared.lock().replaying = true;
                    let replay_guard = ReplayResetGuard {
                        shared: &self.shared,
                        hook: self.hook.as_ref(),
                    };

                    let req = acp::LoadSessionRequest::new(
                        acp::SessionId::new(external_chat_id.as_str()),
                        PathBuf::from(&request.cwd),
                    )
                    .additional_directories(additional)
                    .mcp_servers(mcp_servers);

                    let result = self
                        .connection
                        .send_request(req)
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
                }
                OpenSessionMode::Resume(external_chat_id) => {
                    let req = acp::ResumeSessionRequest::new(
                        acp::SessionId::new(external_chat_id.as_str()),
                        PathBuf::from(&request.cwd),
                    )
                    .additional_directories(additional)
                    .mcp_servers(mcp_servers);

                    let response = self
                        .connection
                        .send_request(req)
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
                }
                OpenSessionMode::Fork(source_external_chat_id) => {
                    let req = acp::ForkSessionRequest::new(
                        acp::SessionId::new(source_external_chat_id.as_str()),
                        PathBuf::from(&request.cwd),
                    )
                    .additional_directories(additional)
                    .mcp_servers(mcp_servers);

                    let response = self
                        .connection
                        .send_request(req)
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
                }
            }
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

            let session_id = self.resolve_session_id(&external_chat_id);
            self.hook
                .on_prompt_finished(&session_id, &self.events_tx)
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
            self.shared.lock().pending_interactions.cancel_all();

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
        let parent_session_id = self.resolve_session_id(&external_chat_id);
        self.hook
            .load_subagent_history(parent_session_id, subagent_id)
    }

    fn poll_background_work(&self, external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let session_id = self.resolve_session_id(&external_chat_id);
            self.hook
                .poll_background_work(&session_id, &self.events_tx)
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
            self.hook.close();

            let process = {
                let mut runtime = self.runtime.lock();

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

fn handle_untyped_notification(
    method: &str,
    params: &Value,
    hook: &dyn AcpDialectHook,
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

            let mut normalized = normalize_session_update_params(params);

            let is_replay = {
                let mut state = shared.lock();

                if let Some((tool_call_id, target)) = mcp_target {
                    state.record_mcp_target(tool_call_id, target);
                }

                state.replaying
            };

            for event in &normalized {
                if let ClientEvent::SessionInfoUpdated {
                    title: Some(title), ..
                } = event
                {
                    hook.on_live_title_emitted(title);
                }
            }

            let outcome = if let Some(update) = params.get("update").and_then(Value::as_object) {
                hook.observe_session_update(update, &mut normalized, is_replay)
            } else {
                Default::default()
            };

            for event in outcome.before {
                let _ = events_tx.send(event);
            }

            for event in normalized {
                let _ = events_tx.send(event);
            }

            for event in outcome.after {
                let _ = events_tx.send(event);
            }

            for event in outcome.subagent_events {
                let _ = events_tx.send(event);
            }

            outcome.should_trigger_background_scan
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
        _ => {
            hook.handle_custom_notification(method, params, events_tx);
            false
        }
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
    if i32::from(error.code) == ACP_AUTH_REQUIRED_CODE || is_common_auth_error(&error.message) {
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
        use nmd_agent_core::agent_client::{TranscriptEvent, TranscriptTarget};

        let (tx, mut rx) = mpsc::unbounded_channel();
        let shared = Mutex::new(AcpSharedState::default());
        let generic_plugin = create_dialect_hook(AcpDialect::Generic, &BTreeMap::new());
        let opencode_plugin = create_dialect_hook(AcpDialect::OpenCode, &BTreeMap::new());

        handle_untyped_notification(
            "elicitation/complete",
            &json!({ "elicitationId": "elicit-42" }),
            generic_plugin.as_ref(),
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
            generic_plugin.as_ref(),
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
            opencode_plugin.as_ref(),
            &shared,
            &tx,
        );

        assert!(matches!(
            rx.try_recv().expect("opencode subagent upsert"),
            ClientEvent::SubagentUpserted(delta) if delta.subagent_id.as_str() == "oc-child-1"
        ));

        assert!(matches!(
            rx.try_recv().expect("opencode subagent transcript"),
            ClientEvent::Transcript {
                target: TranscriptTarget::Subagent { subagent_id, .. },
                event: TranscriptEvent::AssistantTextDelta(text),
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

    #[test]
    fn map_acp_error_classifies_auth_code_and_common_auth_text() {
        use nmd_base::error::DomainErrorCode;

        let by_code = map_acp_error(AcpError::new(ACP_AUTH_REQUIRED_CODE, "Session expired"));
        assert_eq!(by_code.code(), DomainErrorCode::AuthRequired);

        let by_text = map_acp_error(AcpError::new(-32603, "Unauthorized: invalid API key"));
        assert_eq!(by_text.code(), DomainErrorCode::AuthRequired);

        let generic = map_acp_error(AcpError::new(-32603, "Unexpected EOF while reading file"));
        assert_eq!(generic.code(), DomainErrorCode::Internal);
    }

    #[test]
    fn acp_shared_state_cancels_pending_interactions_on_reset_and_close() {
        let mut state = AcpSharedState::default();
        let (tx1, mut rx1) = oneshot::channel();
        state.pending_interactions.insert("req-1".to_string(), tx1);
        state.reset_for_session("sess-2");
        assert!(rx1.try_recv().is_ok());

        let (tx2, mut rx2) = oneshot::channel();
        state.pending_interactions.insert("req-2".to_string(), tx2);
        state.clear_on_close();
        assert!(rx2.try_recv().is_ok());
    }
}
