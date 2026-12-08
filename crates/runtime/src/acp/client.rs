use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::{ConnectionTo, schema as acp};
use agent_client_protocol::{
    Agent, ByteStreams, Client, Error as AcpError, UntypedMessage, on_receive_notification,
    on_receive_request,
};
use nmt_protocol::chat::{ChatConfigOption, SteeringMode};
use nmt_protocol::id::ExternalChatId;
use nmt_protocol::mcp::{McpKeyValueEntry, McpServerConfig, McpTransportConfig};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::acp::background_tasks::{
    AntigravityBackgroundTaskObserver, normalize_summary_only_acp_background_task,
};
use crate::acp::normalize::{
    NormalizedElicitation, build_permission_response, build_question_elicitation_response,
    build_url_elicitation_response, extract_acp_prompt_usage_metrics,
    normalize_config_options_json, normalize_elicitation_request, normalize_permission_request,
    normalize_session_setup_config, normalize_session_update_params,
};
use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, PermissionDecision, PromptOutcome, PromptStopReason, PromptSubmission,
    QuestionDecision, UrlDecision, sanitize_additional_dirs,
};
use crate::builtin_mcp::{MCP_BRIDGE_TOKEN_ENV, is_loopback_http_url};
use crate::error::RuntimeError;
use crate::login_env::LoginShellEnv;
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};

const ACP_AUTH_REQUIRED_CODE: i32 = -32000;
const CLIENT_NAME: &str = "NiumaTerm";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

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

/// ACP provider client powered by the official `agent-client-protocol` Rust SDK.
/// Covers Antigravity and all generic ACP CLI presets over stdio or in-memory streams.
pub struct AcpClient {
    connection: ConnectionTo<Agent>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    dialect: AcpDialect,
    mcp_bridge_binary: Option<String>,
    negotiated: Mutex<NegotiatedState>,
    replaying: Arc<AtomicBool>,
    background_observer: Arc<Mutex<AntigravityBackgroundTaskObserver>>,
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

        let program = LoginShellEnv::resolve_executable(&config.command, &env)
            .unwrap_or_else(|| PathBuf::from(&config.command));

        let spec = ProcessLaunchSpec {
            program,
            args: config.args,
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
        Self::connect_streams_inner(incoming, outgoing, dialect, mcp_bridge_binary, None).await
    }

    async fn connect_streams_inner<R, W>(
        incoming: R,
        outgoing: W,
        dialect: AcpDialect,
        mcp_bridge_binary: Option<String>,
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

        let background_observer =
            Arc::new(Mutex::new(AntigravityBackgroundTaskObserver::default()));

        let notif_replaying = Arc::clone(&replaying);
        let notif_observer = Arc::clone(&background_observer);

        let driver_task = tokio::spawn(async move {
            let mut conn_tx = Some(conn_tx);
            let mut shutdown_rx = Some(shutdown_rx);

            let result = Client
                .v1()
                .name(CLIENT_NAME)
                .on_receive_request(
                    async move |request: acp::RequestPermissionRequest, responder, connection| {
                        let prompt = normalize_permission_request(&request);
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
                        handle_untyped_notification(
                            &notification.method,
                            &notification.params,
                            dialect,
                            notif_replaying.load(Ordering::Relaxed),
                            &notif_observer,
                            &notif_tx,
                        );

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
                negotiated: Mutex::new(NegotiatedState::default()),
                replaying,
                background_observer,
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

            let request = acp::InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(client_caps)
                .client_info(acp::Implementation::new(CLIENT_NAME, CLIENT_VERSION));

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

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(response.session_id.to_string()),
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

            let response = result?;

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

            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from(response.session_id.to_string()),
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
                let uri = format!("file://{}", reference.absolute_path);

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

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.background_observer.lock().clear();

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

fn handle_untyped_notification(
    method: &str,
    params: &Value,
    dialect: AcpDialect,
    is_replay: bool,
    background_observer: &Mutex<AntigravityBackgroundTaskObserver>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    match method {
        "session/update" => {
            if let Some(update) = params.get("update").and_then(Value::as_object)
                && let Some(bg_task) = normalize_summary_only_acp_background_task(update)
            {
                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(bg_task));

                return;
            }

            let normalized = normalize_session_update_params(params);

            let (before, after) = if dialect == AcpDialect::Antigravity
                && let Some(update) = params.get("update").and_then(Value::as_object)
            {
                background_observer
                    .lock()
                    .observe_session_update(update, &normalized, is_replay)
            } else {
                (Vec::new(), Vec::new())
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
        }
        _ => {}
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
    fn untyped_notification_handles_elicitation_complete() {
        let (tx, mut rx) = mpsc::unbounded_channel();

        let observer = Mutex::new(AntigravityBackgroundTaskObserver::default());

        handle_untyped_notification(
            "elicitation/complete",
            &json!({ "elicitationId": "elicit-42" }),
            AcpDialect::Generic,
            false,
            &observer,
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
            &tx,
        );

        assert!(rx.try_recv().is_err());
    }
}
