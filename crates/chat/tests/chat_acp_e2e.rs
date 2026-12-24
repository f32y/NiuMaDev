mod common;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::{ConnectionTo, Responder, schema as acp};
use agent_client_protocol::{
    Agent, ByteStreams, Client, Error as AcpError, UntypedMessage, on_receive_notification,
    on_receive_request,
};
use nmd_base::id::{ChatId, HtmlRenderId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_chat::acp::{AcpClient, AcpDialect};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{
    BoxFuture, ClientEvent, PermissionDecision, QuestionDecision, SharedAgentClient,
};
use nmd_chat::error::ChatError;
use nmd_chat::handoff::{FORK_HANDOFF_CLOSE_TAG, FORK_HANDOFF_OPEN_TAG};
use nmd_chat::managed_process::{
    DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec, StderrRingBuffer,
};
use nmd_chat::mcp::{
    BuiltinMcpGrant, BuiltinMcpServer, HTML_RENDER_MCP_SERVER_NAME, HTML_RENDER_TOOL_NAME,
    MCP_BRIDGE_TOKEN_ENV, post_mcp_loopback_request,
};
use nmd_chat::prompt_queue::{MAX_QUEUED_PROMPTS, PromptQueue};
use nmd_chat::runtime::{
    AgentClientFactory, ChatRuntime, ClientSpawnRequest, CreateChatRequest, ForkChatRequest,
    ResumeChatRequest,
};
use nmd_chat::view_publisher::{ViewPublisher, ViewPublisherConfig};
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::chat::{
    AssistantMessageItem, ChatPhase, ContextUsage, PermissionOptionType, QueuePauseReason,
    TranscriptItem, TurnOutcome, ViewOp, ViewSlotPatch, ViewSlots,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::provider::{AntigravityProviderOptions, ProviderConfig, ProviderOptions};
use nmd_storage::records::WorkspaceConfig;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, duplex, split,
};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

#[derive(Default)]
struct FakeAgentState {
    next_session_num: u32,
    mcp_endpoints: HashMap<String, (String, String)>,
    cancel_waiters: HashMap<String, oneshot::Sender<()>>,
    last_mode: Option<String>,
    last_config: Option<(String, String)>,
    supports_fork: bool,
    supports_additional_dirs: bool,
    fail_fork: bool,
    fork_requests: Vec<String>,
    new_session_additional_dirs: Vec<Vec<PathBuf>>,
    resume_session_additional_dirs: Vec<Vec<PathBuf>>,
    fork_session_additional_dirs: Vec<Vec<PathBuf>>,
}

impl FakeAgentState {
    fn new() -> Self {
        Self {
            next_session_num: 1,
            supports_fork: true,
            supports_additional_dirs: true,
            ..Self::default()
        }
    }
}

struct InMemoryAcpFactory {
    agent_state: Arc<Mutex<FakeAgentState>>,
}

impl InMemoryAcpFactory {
    fn new() -> (Arc<Self>, Arc<Mutex<FakeAgentState>>) {
        let state = Arc::new(Mutex::new(FakeAgentState::new()));

        (
            Arc::new(Self {
                agent_state: Arc::clone(&state),
            }),
            state,
        )
    }
}

impl AgentClientFactory for InMemoryAcpFactory {
    fn spawn_client(
        &self,
        _request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        let state = Arc::clone(&self.agent_state);

        Box::pin(async move {
            let (client_stream, agent_stream) = duplex(128 * 1024);
            let (client_read, client_write) = split(client_stream);
            let (agent_read, agent_write) = split(agent_stream);

            spawn_fake_acp_agent(agent_read, agent_write, state);

            let (client, events_rx) = AcpClient::connect_streams(
                client_read,
                client_write,
                AcpDialect::Antigravity,
                None,
            )
            .await?;

            Ok((client as SharedAgentClient, events_rx))
        })
    }
}

fn spawn_fake_acp_agent<R, W>(incoming: R, outgoing: W, state: Arc<Mutex<FakeAgentState>>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let transport = ByteStreams::new(outgoing.compat_write(), incoming.compat());

    let init_state = Arc::clone(&state);
    let new_state = Arc::clone(&state);
    let resume_state = Arc::clone(&state);
    let fork_state = Arc::clone(&state);
    let prompt_state = Arc::clone(&state);
    let cancel_state = Arc::clone(&state);
    let mode_state = Arc::clone(&state);
    let config_state = Arc::clone(&state);

    tokio::spawn(async move {
        let _ = Agent
            .v1()
            .name("FakeAcpAgent")
            .on_receive_request(
                async move |init: acp::InitializeRequest, responder, _conn| {
                    let mut caps = acp::AgentCapabilities::new()
                        .load_session(true)
                        .prompt_capabilities(acp::PromptCapabilities::new().image(true))
                        .mcp_capabilities(acp::McpCapabilities::new().http(true));

                    let mut session_caps = acp::SessionCapabilities::new()
                        .resume(acp::SessionResumeCapabilities::new())
                        .list(acp::SessionListCapabilities::new());

                    if init_state.lock().supports_fork {
                        session_caps = session_caps.fork(acp::SessionForkCapabilities::new());
                    }

                    if init_state.lock().supports_additional_dirs {
                        session_caps = session_caps.additional_directories(
                            acp::SessionAdditionalDirectoriesCapabilities::new(),
                        );
                    }

                    caps.session_capabilities = session_caps;

                    responder.respond(
                        acp::InitializeResponse::new(init.protocol_version)
                            .agent_capabilities(caps)
                            .agent_info(acp::Implementation::new("FakeAcpAgent", "1.0.0")),
                    )
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |req: acp::NewSessionRequest, responder, _conn| {
                    let session_id = {
                        let mut guard = new_state.lock();

                        let id = format!("ext-session-{}", guard.next_session_num);

                        guard.next_session_num += 1;

                        guard
                            .new_session_additional_dirs
                            .push(req.additional_directories.clone());

                        capture_builtin_mcp_endpoint(&mut guard, &id, &req.mcp_servers);

                        id
                    };

                    let modes = acp::SessionModeState::new(
                        acp::SessionModeId::new("default"),
                        vec![
                            acp::SessionMode::new(acp::SessionModeId::new("default"), "Default"),
                            acp::SessionMode::new(acp::SessionModeId::new("plan"), "Plan"),
                        ],
                    );

                    responder.respond(acp::NewSessionResponse::new(session_id).modes(modes))
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |req: acp::ResumeSessionRequest, responder, _conn| {
                    {
                        let mut guard = resume_state.lock();

                        guard
                            .resume_session_additional_dirs
                            .push(req.additional_directories.clone());

                        capture_builtin_mcp_endpoint(
                            &mut guard,
                            req.session_id.0.as_ref(),
                            &req.mcp_servers,
                        );
                    }

                    responder.respond(acp::ResumeSessionResponse::new())
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |req: acp::ForkSessionRequest, responder, _conn| {
                    let result = {
                        let mut guard = fork_state.lock();

                        guard.fork_requests.push(req.session_id.0.to_string());

                        guard
                            .fork_session_additional_dirs
                            .push(req.additional_directories.clone());

                        if guard.fail_fork {
                            Err(AcpError::new(-32001, "Simulated native fork failure"))
                        } else {
                            let id = format!("ext-fork-{}", guard.next_session_num);

                            guard.next_session_num += 1;

                            capture_builtin_mcp_endpoint(&mut guard, &id, &req.mcp_servers);

                            Ok(id)
                        }
                    };

                    match result {
                        Ok(forked_id) => {
                            responder.respond(acp::ForkSessionResponse::new(forked_id))
                        }
                        Err(error) => responder.respond_with_error(error),
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |req: acp::SetSessionModeRequest, responder, _conn| {
                    mode_state.lock().last_mode = Some(req.mode_id.to_string());

                    responder.respond(acp::SetSessionModeResponse::new())
                },
                on_receive_request!(),
            )
            .on_receive_request(
                async move |req: acp::SetSessionConfigOptionRequest, responder, _conn| {
                    let val_str = req
                        .value
                        .as_value_id()
                        .map(|id| id.to_string())
                        .or_else(|| req.value.as_bool().map(|b| b.to_string()))
                        .unwrap_or_default();

                    config_state.lock().last_config = Some((req.config_id.to_string(), val_str));

                    responder.respond(acp::SetSessionConfigOptionResponse::new(Vec::new()))
                },
                on_receive_request!(),
            )
            .on_receive_notification(
                async move |cancel: acp::CancelNotification, _conn| {
                    let waiter = cancel_state
                        .lock()
                        .cancel_waiters
                        .remove(cancel.session_id.0.as_ref());

                    if let Some(tx) = waiter {
                        let _ = tx.send(());
                    }

                    Ok(())
                },
                on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: acp::PromptRequest,
                            responder,
                            connection: ConnectionTo<Client>| {
                    let scenario = req
                        .prompt
                        .iter()
                        .find_map(|block| match block {
                            acp::ContentBlock::Text(t) => Some(t.text.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();

                    let session_id = req.session_id.clone();
                    let state_ref = Arc::clone(&prompt_state);
                    let conn = connection.clone();

                    let cancel_rx = if scenario == "slow_cancel" {
                        let (tx, rx) = oneshot::channel::<()>();

                        state_ref
                            .lock()
                            .cancel_waiters
                            .insert(session_id.to_string(), tx);

                        Some(rx)
                    } else {
                        None
                    };

                    connection.spawn(async move {
                        handle_fake_prompt(
                            &scenario, session_id, state_ref, conn, responder, cancel_rx,
                        )
                        .await
                    })
                },
                on_receive_request!(),
            )
            .connect_to(transport)
            .await;
    });
}

fn capture_builtin_mcp_endpoint(
    state: &mut FakeAgentState,
    session_id: &str,
    servers: &[acp::McpServer],
) {
    for server in servers {
        if let acp::McpServer::Http(http) = server
            && http.name == HTML_RENDER_MCP_SERVER_NAME
            && let Some(auth) = http
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("authorization"))
            && let Some(token) = auth.value.strip_prefix("Bearer ")
        {
            state.mcp_endpoints.insert(
                session_id.to_string(),
                (http.url.clone(), token.to_string()),
            );
        }
    }
}

async fn handle_fake_prompt(
    scenario: &str,
    session_id: acp::SessionId,
    state: Arc<Mutex<FakeAgentState>>,
    connection: ConnectionTo<Client>,
    responder: Responder<acp::PromptResponse>,
    cancel_rx: Option<oneshot::Receiver<()>>,
) -> Result<(), AcpError> {
    let sid = session_id.to_string();

    if scenario == "auth_error" {
        return responder.respond_with_error(AcpError::new(-32000, "Sign in required"));
    }

    if scenario == "stream_and_tools" {
        for chunk in ["Plan ", "step ", "1."] {
            send_raw_update(
                &connection,
                &sid,
                json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": chunk }
                }),
            )?;
        }

        // Send an unknown future sessionUpdate to prove tolerant handling never fails the stream.
        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "future_unknown_variant_v99",
                "payload": { "x": 42 }
            }),
        )?;

        for i in 0..25 {
            send_raw_update(
                &connection,
                &sid,
                json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": format!("tok{i} ") }
                }),
            )?;
        }

        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "plan",
                "entries": [
                    { "content": "Inspect workspace", "status": "completed", "priority": "high" },
                    { "content": "Run tests", "status": "in_progress", "priority": "medium" }
                ]
            }),
        )?;

        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "usage_update",
                "used": 1200,
                "size": 200000
            }),
        )?;

        let end_resp: acp::PromptResponse = serde_json::from_value(json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 400,
                "outputTokens": 100,
                "totalTokens": 500
            }
        }))
        .expect("serialize end_turn PromptResponse with usage");

        return responder.respond(end_resp);
    }

    if scenario == "mcp_roundtrip" {
        let endpoint = state.lock().mcp_endpoints.get(&sid).cloned();

        let Some((url, token)) = endpoint else {
            return responder.respond_with_internal_error("Missing built-in MCP endpoint");
        };

        let call_payload = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": HTML_RENDER_TOOL_NAME,
                "arguments": {
                    "title": "Sales Chart",
                    "html": "<html><body><h1>Sales</h1></body></html>",
                    "height": 420
                }
            }
        });

        let mcp_reply = post_mcp_loopback_request(&url, &token, &call_payload)
            .await
            .map_err(|err| AcpError::internal_error().data(err.to_string()))?;

        let text_out = mcp_reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();

        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-html-1",
                "name": "niumadev_ui__html_render",
                "title": "Render HTML",
                "kind": "other",
                "status": "in_progress"
            }),
        )?;

        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-html-1",
                "status": "completed",
                "content": [{ "type": "text", "text": text_out }]
            }),
        )?;

        return responder.respond(acp::PromptResponse::new(acp::StopReason::EndTurn));
    }

    if scenario == "permission_only" {
        let perm_req = acp::RequestPermissionRequest::new(
            session_id.clone(),
            acp::ToolCallUpdate::new(
                acp::ToolCallId::new("tc-exec-full"),
                acp::ToolCallUpdateFields::new()
                    .title("Run cargo check")
                    .kind(acp::ToolKind::Execute),
            ),
            vec![
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("allow_always"),
                    "Always allow",
                    acp::PermissionOptionKind::AllowAlways,
                ),
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("allow_once"),
                    "Allow once",
                    acp::PermissionOptionKind::AllowOnce,
                ),
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("reject_once"),
                    "Reject",
                    acp::PermissionOptionKind::RejectOnce,
                ),
            ],
        );

        let perm_resp = connection.send_request(perm_req).block_task().await?;

        let chosen = match perm_resp.outcome {
            acp::RequestPermissionOutcome::Selected(sel) => sel.option_id.to_string(),
            _ => "cancelled".to_string(),
        };

        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": format!("perm={chosen}")
                }
            }),
        )?;

        return responder.respond(acp::PromptResponse::new(acp::StopReason::EndTurn));
    }

    if scenario == "permission_and_question" {
        let perm_req = acp::RequestPermissionRequest::new(
            session_id.clone(),
            acp::ToolCallUpdate::new(
                acp::ToolCallId::new("tc-exec-1"),
                acp::ToolCallUpdateFields::new()
                    .title("Run cargo test")
                    .kind(acp::ToolKind::Execute),
            ),
            vec![
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("allow_once"),
                    "Allow once",
                    acp::PermissionOptionKind::AllowOnce,
                ),
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("reject_once"),
                    "Reject",
                    acp::PermissionOptionKind::RejectOnce,
                ),
            ],
        );

        let perm_resp = connection.send_request(perm_req).block_task().await?;

        let chosen = match perm_resp.outcome {
            acp::RequestPermissionOutcome::Selected(sel) => sel.option_id.to_string(),
            _ => "cancelled".to_string(),
        };

        let schema: acp::ElicitationSchema = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "env": {
                    "type": "string",
                    "title": "Environment",
                    "description": "Target environment",
                    "enum": ["staging", "prod"]
                }
            },
            "required": ["env"]
        }))
        .map_err(|err| AcpError::internal_error().data(err.to_string()))?;

        let elicit_req = acp::CreateElicitationRequest::new(
            acp::ElicitationFormMode::new(
                acp::ElicitationSessionScope::new(session_id.clone()),
                schema,
            ),
            "Choose deployment target",
        );

        let elicit_resp = connection.send_request(elicit_req).block_task().await?;

        let env_answer = match elicit_resp.action {
            acp::ElicitationAction::Accept(accepted) => accepted
                .content
                .and_then(|map| map.get("env").cloned())
                .and_then(|val| match val {
                    acp::ElicitationContentValue::String(s) => Some(s),
                    _ => None,
                })
                .unwrap_or_default(),
            _ => "declined".to_string(),
        };

        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": format!("perm={chosen};env={env_answer}")
                }
            }),
        )?;

        return responder.respond(acp::PromptResponse::new(acp::StopReason::EndTurn));
    }

    if scenario == "slow_cancel" {
        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "usage_update",
                "used": 42000,
                "size": 1000000
            }),
        )?;

        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "working..." }
            }),
        )?;

        if let Some(rx) = cancel_rx {
            let _ = timeout(Duration::from_secs(5), rx).await;
        }

        let cancelled_resp: acp::PromptResponse = serde_json::from_value(json!({
            "stopReason": "cancelled",
            "usage": {
                "inputTokens": 12000,
                "outputTokens": 3500,
                "totalTokens": 15500
            }
        }))
        .expect("serialize cancelled PromptResponse with usage");

        return responder.respond(cancelled_resp);
    }

    if let Some(next_title) = scenario.strip_prefix("title_update:") {
        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": format!("reply for {next_title}") }
            }),
        )?;

        send_raw_update(
            &connection,
            &sid,
            json!({
                "sessionUpdate": "session_info_update",
                "title": next_title,
                "updatedAt": "2026-12-09T07:00:00Z"
            }),
        )?;

        return responder.respond(acp::PromptResponse::new(acp::StopReason::EndTurn));
    }

    send_raw_update(
        &connection,
        &sid,
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": format!("echo:{scenario}") }
        }),
    )?;

    responder.respond(acp::PromptResponse::new(acp::StopReason::EndTurn))
}

fn send_raw_update(
    connection: &ConnectionTo<Client>,
    session_id: &str,
    update: Value,
) -> Result<(), AcpError> {
    let notif = UntypedMessage::new(
        "session/update",
        json!({
            "sessionId": session_id,
            "update": update
        }),
    )?;

    connection.send_notification(notif)
}

struct TestHarness {
    _temp: TempDir,
    runtime: Arc<ChatRuntime>,
    html_renders: Arc<HtmlRenderStore>,
    workspace_id: WorkspaceId,
    workspace_dir: PathBuf,
    provider: ProviderConfig,
    agent_state: Arc<Mutex<FakeAgentState>>,
}

async fn setup_test_harness(coalesce_ms: u64) -> TestHarness {
    let (factory, agent_state) = InMemoryAcpFactory::new();

    let provider = ProviderConfig {
        id: ProviderId::from("antigravity"),
        name: "Antigravity".to_string(),
        icon: "antigravity".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Antigravity(AntigravityProviderOptions {
            binary_path: "agy".to_string(),
            ..AntigravityProviderOptions::default()
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 0,
    };

    let env = common::start_runtime_env(
        "ws-1",
        "Test Workspace",
        None,
        Some(&provider),
        factory,
        coalesce_ms,
    )
    .await;

    TestHarness {
        _temp: env.temp,
        runtime: env.runtime,
        html_renders: env.html_renders,
        workspace_id: env.workspace_id,
        workspace_dir: env.workspace_dir,
        provider,
        agent_state,
    }
}

async fn wait_until_phase(chat: &Arc<ActiveChat>, target: ChatPhase) {
    common::wait_for_phase(chat, target, common::DEFAULT_WAIT).await;
}

async fn wait_for_turn_count(chat: &Arc<ActiveChat>, expected_turn_statuses: usize) {
    common::wait_for_turns(chat, expected_turn_statuses, common::DEFAULT_WAIT).await;
}

#[tokio::test]
async fn end_to_end_acp_streaming_mcp_hibernate_resume_and_fork() {
    let harness = setup_test_harness(16).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("E2E Chat".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    let (initial_snap, mut patches_rx) = harness
        .runtime
        .attach_chat(&chat_id, None)
        .await
        .expect("attach chat");

    assert_eq!(initial_snap.slots.phase, ChatPhase::Ready);
    assert_eq!(initial_snap.slots.supports_images, Some(true));
    assert_eq!(initial_snap.slots.config_options.len(), 1);
    assert_eq!(initial_snap.slots.config_options[0].id, "mode");

    // 1. Streaming + unknown sessionUpdate tolerance + plan + usage.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "stream_and_tools".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit stream prompt");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap1, _) = chat.attach(None);

    let assistant_text: String = snap1
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert!(assistant_text.contains("tok0 "));
    assert!(assistant_text.contains("tok24 "));
    assert_eq!(snap1.slots.plan.len(), 2);
    assert_eq!(
        snap1.slots.usage,
        Some(ContextUsage::new(1200, 200_000)),
        "PromptResponse.usage must not overwrite session usage_update window"
    );

    // Verify patches were published to live subscriber.
    let mut received_patches = 0usize;

    while patches_rx.try_recv().is_ok() {
        received_patches += 1;
    }

    assert!(received_patches > 0);

    // 2. Built-in MCP html_render roundtrip triggered by the ACP agent during a prompt turn.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "mcp_roundtrip".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit mcp roundtrip prompt");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap2, _) = chat.attach(None);

    let html_ref = snap2
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::ToolCall(tc) => tc.html_render.clone(),
            _ => None,
        })
        .expect("tool call should carry parsed HtmlRenderRef");

    assert_eq!(html_ref.title, "Sales Chart");
    assert_eq!(html_ref.height, 420);

    let stored_html = harness
        .html_renders
        .get(&html_ref.render_id)
        .expect("html render stored in HtmlRenderStore");

    assert!(stored_html.html.contains("<h1>Sales</h1>"));

    // 3. Mode and config option updates forward cleanly to ACP agent.
    harness
        .runtime
        .set_mode(&chat_id, "plan".to_string())
        .await
        .expect("set_mode");

    harness
        .runtime
        .set_config_option(&chat_id, "thinking".to_string(), "high".to_string())
        .await
        .expect("set_config_option");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("plan")
    );
    assert_eq!(
        harness.agent_state.lock().last_config,
        Some(("thinking".to_string(), "high".to_string()))
    );

    // 4. Hibernate -> verify process released & MCP token revoked -> Resume restores transcript.
    let old_endpoint = harness
        .agent_state
        .lock()
        .mcp_endpoints
        .get(chat.external_chat_id().as_str())
        .cloned()
        .expect("captured mcp endpoint");

    harness.runtime.hibernate_chat(&chat_id).await;

    assert_eq!(chat.phase(), ChatPhase::Idle);
    assert!(!chat.is_live());
    assert!(
        harness.runtime.get_active_chat(&chat_id).is_none(),
        "hibernate_chat must evict ActiveChat from memory"
    );
    assert!(
        harness
            .runtime
            .get_chat(&chat_id)
            .await
            .expect("load hibernated record")
            .expect("record exists")
            .hibernated,
        "hibernate_chat must persist hibernated flag in SQLite"
    );

    let revoked_call = post_mcp_loopback_request(
        &old_endpoint.0,
        &old_endpoint.1,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
    )
    .await;

    assert!(
        revoked_call.is_err(),
        "revoked chat token must fail with 401"
    );

    let resumed = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_context: None,
        })
        .await
        .expect("resume chat");

    assert!(resumed.is_live());
    assert_eq!(resumed.phase(), ChatPhase::Ready);
    assert_eq!(resumed.attach(None).0.items.len(), snap2.items.len());
    assert!(
        !harness
            .runtime
            .get_chat(&chat_id)
            .await
            .expect("load resumed record")
            .expect("record exists")
            .hibernated,
        "resume_chat must clear hibernated flag in SQLite"
    );

    // 5. Fork chat copies transcript prefix into a new persisted chat.
    let forked = harness
        .runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat_id.clone(),
            provider: harness.provider.clone(),
            max_seq_inclusive: Some(2),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("fork chat");

    assert_ne!(forked.chat_id(), chat_id);
    assert_eq!(forked.attach(None).0.items.len(), 3);

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn permission_and_form_elicitation_roundtrip() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_and_question".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit");

    // Wait for pending permission prompt.
    let perm_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(perm) = snap.slots.pending_permissions.first() {
                assert_eq!(snap.slots.phase, ChatPhase::AwaitingPermission);
                assert_eq!(perm.options[0].option_type, PermissionOptionType::AllowOnce);

                break perm.permission_request_id.clone();
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for permission"
            );

            sleep(Duration::from_millis(10)).await;
        }
    };

    harness
        .runtime
        .respond_permission(
            &chat_id,
            &perm_id,
            PermissionDecision::Selected {
                option_id: "allow_once".to_string(),
            },
        )
        .expect("respond permission");

    // Wait for pending form question prompt.
    let question_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(q) = snap
                .slots
                .pending_questions
                .as_ref()
                .and_then(|list| list.first())
            {
                assert_eq!(q.questions.len(), 1);
                assert_eq!(q.questions[0].id, "env");

                break q.question_request_id.clone();
            }

            assert!(Instant::now() < deadline, "timed out waiting for question");

            sleep(Duration::from_millis(10)).await;
        }
    };

    let mut answers = BTreeMap::new();

    answers.insert("env".to_string(), Value::String("prod".to_string()));

    harness
        .runtime
        .respond_question(
            &chat_id,
            &question_id,
            QuestionDecision::Accepted { answers },
        )
        .await
        .expect("respond question");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap, _) = chat.attach(None);

    let has_receipt = snap
        .items
        .iter()
        .any(|item| matches!(item, TranscriptItem::QuestionAnswer(_)));

    let assistant_reply: String = snap
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert!(has_receipt);
    assert_eq!(assistant_reply, "perm=allow_once;env=prod");

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn prompt_queue_auto_drain_cancel_pause_and_resume() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    // Start a slow turn, wait until fake agent starts streaming, then queue a follow-up.
    harness
        .runtime
        .submit_prompt(&chat_id, "slow_cancel".to_string(), Vec::new(), Vec::new())
        .expect("start slow turn");

    wait_until_phase(&chat, ChatPhase::Prompting).await;

    let stream_deadline = Instant::now() + Duration::from_secs(5);

    loop {
        let (snap, _) = chat.attach(None);

        let started = snap.items.iter().any(|item| {
            matches!(item, TranscriptItem::AssistantMessage(msg) if msg.text.contains("working..."))
        });

        if started {
            break;
        }

        assert!(
            Instant::now() < stream_deadline,
            "timed out waiting for slow_cancel stream"
        );

        sleep(Duration::from_millis(10)).await;
    }

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "queued_after_cancel".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("enqueue follow-up");

    let (snap_busy, _) = chat.attach(None);

    assert_eq!(
        snap_busy.slots.queued_prompts.as_ref().map(Vec::len),
        Some(1)
    );

    // Cancel the active turn -> queue pauses with QueuePauseReason::Cancelled.
    harness
        .runtime
        .cancel_turn(&chat_id)
        .await
        .expect("cancel turn");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap_paused, _) = chat.attach(None);

    assert_eq!(
        snap_paused.slots.queue_paused_reason,
        Some(QueuePauseReason::Cancelled)
    );
    assert_eq!(
        snap_paused.slots.queued_prompts.as_ref().map(Vec::len),
        Some(1)
    );

    let cancelled_status = snap_paused.items.iter().any(|item| {
        matches!(item, TranscriptItem::TurnStatus(status) if status.status == TurnOutcome::Cancelled)
    });

    assert!(cancelled_status);
    assert_eq!(
        snap_paused.slots.usage,
        Some(ContextUsage::new(42_000, 1_000_000)),
        "cancelling a turn must preserve session context usage instead of resetting to 100%"
    );

    // Resuming the queue runs the queued follow-up turn to completion.
    chat.resume_queue().expect("resume queue");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap_done, _) = chat.attach(None);

    assert_eq!(snap_done.slots.queue_paused_reason, None);
    assert_eq!(
        snap_done.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );

    let reply: String = snap_done
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert!(reply.contains("echo:queued_after_cancel"));

    // Auth errors must move the chat into AuthRequired.
    harness
        .runtime
        .submit_prompt(&chat_id, "auth_error".to_string(), Vec::new(), Vec::new())
        .expect("submit auth error");

    wait_for_turn_count(&chat, 3).await;
    wait_until_phase(&chat, ChatPhase::AuthRequired).await;

    harness.runtime.shutdown().await;
}

#[test]
fn view_publisher_coalescing_and_byte_budget_bounds() {
    let mut publisher = ViewPublisher::new(
        ChatId::from("chat-vp"),
        Vec::new(),
        ViewSlots::default(),
        ViewPublisherConfig {
            coalesce_ms: 16,
            max_patch_log: 50,
            max_patch_log_bytes: 256,
            default_page_size: 40,
        },
    );

    let item_id = TranscriptItemId::from("msg-1");

    publisher.push_item(TranscriptItem::AssistantMessage(Box::new(
        AssistantMessageItem {
            id: item_id.clone(),
            turn: 1,
            text: "a".to_string(),
            images: None,
            async_questions: None,
            streaming: true,
            created_at_ms: 1,
        },
    )));

    publisher.append_text(0, &item_id, "b");
    publisher.append_text(0, &item_id, "c");
    publisher.replace_slot(ViewSlotPatch::Title("Draft 1".to_string()));
    publisher.replace_slot(ViewSlotPatch::Title("Draft 2".to_string()));

    let patch1 = publisher.flush().expect("first coalesced patch");

    // Two AppendText deltas must coalesce into one "bc", and two Title slots into "Draft 2".
    let append_deltas: Vec<&str> = patch1
        .ops
        .iter()
        .filter_map(|op| match op {
            ViewOp::AppendText { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();

    let titles: Vec<&str> = patch1
        .ops
        .iter()
        .filter_map(|op| match op {
            ViewOp::ReplaceSlot {
                slot: ViewSlotPatch::Title(title),
            } => Some(title.as_str()),
            _ => None,
        })
        .collect();

    assert_eq!(append_deltas, vec!["bc"]);
    assert_eq!(titles, vec!["Draft 2"]);

    // Lightweight SetStreaming op.
    publisher.set_streaming(0, &item_id, false);

    let patch2 = publisher.flush().expect("set_streaming patch");

    assert!(matches!(
        patch2.ops.as_slice(),
        [ViewOp::SetStreaming {
            streaming: false,
            ..
        }]
    ));

    // Push large patches exceeding max_patch_log_bytes = 256 so old revisions are evicted.
    for i in 0..8 {
        publisher.append_text(0, &item_id, &format!("payload-{i}-{}", "x".repeat(60)));
        publisher.flush();
    }

    assert!(
        publisher.patch_log_bytes() <= 256,
        "patch log bytes must stay within budget"
    );
    assert!(
        publisher.patches_since(1).is_none(),
        "evicted revision must return None to trigger snapshot resync"
    );
}

#[tokio::test]
async fn builtin_mcp_security_checks_and_stdio_bridge_binary() {
    let temp = TempDir::new().expect("temp dir");
    let workspace_dir = temp.path().join("ws");

    fs::create_dir_all(&workspace_dir).expect("create ws");

    let allowed_html = workspace_dir.join("chart.html");

    fs::write(&allowed_html, "<html><body>Allowed Chart</body></html>").expect("write allowed");

    let html_renders =
        Arc::new(HtmlRenderStore::open(temp.path().join("renders")).expect("open html renders"));

    let server = BuiltinMcpServer::start(Arc::clone(&html_renders))
        .await
        .expect("start builtin mcp");

    let chat_id = ChatId::from("chat-mcp-sec");

    let endpoint = server
        .issue_grant(BuiltinMcpGrant {
            chat_id: chat_id.clone(),
            workspace_roots: vec![workspace_dir.clone()],
            allow_file_read: true,
            bot_context: None,
        })
        .expect("issue grant");

    let ro_endpoint = server
        .issue_grant(BuiltinMcpGrant {
            chat_id: ChatId::from("chat-mcp-ro"),
            workspace_roots: vec![workspace_dir.clone()],
            allow_file_read: false,
            bot_context: None,
        })
        .expect("issue read-only grant");

    // 1. Missing Authorization -> 401.
    let status_no_auth = send_raw_http(
        endpoint.port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            endpoint.port
        ),
    )
    .await;

    assert_eq!(status_no_auth, 401);

    // 2. Cross-origin Origin header -> 403.
    let status_origin = send_raw_http(
        endpoint.port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            endpoint.port, endpoint.token
        ),
    )
    .await;

    assert_eq!(status_origin, 403);

    // 3. Non-loopback Host header -> 403.
    let status_host = send_raw_http(
        endpoint.port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            endpoint.token
        ),
    )
    .await;

    assert_eq!(status_host, 403);

    // 4. Oversized Content-Length (> 1 MiB) -> 413.
    let status_too_large = send_raw_http(
        endpoint.port,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Length: 2000000\r\nConnection: close\r\n\r\n",
            endpoint.port, endpoint.token
        ),
    )
    .await;

    assert_eq!(status_too_large, 413);

    // 5. Read-only grant rejects local file read, non-html/relative paths rejected, workspace .html allowed.
    let ro_reply = post_mcp_loopback_request(
        &ro_endpoint.url,
        &ro_endpoint.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": HTML_RENDER_TOOL_NAME,
                "arguments": {
                    "title": "Blocked ReadOnly",
                    "path": allowed_html.to_string_lossy()
                }
            }
        }),
    )
    .await
    .expect("read-only tool result");

    assert_eq!(ro_reply["result"]["isError"], Value::Bool(true));

    let relative_reply = post_mcp_loopback_request(
        &endpoint.url,
        &endpoint.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": HTML_RENDER_TOOL_NAME,
                "arguments": {
                    "title": "Relative",
                    "path": "chart.html"
                }
            }
        }),
    )
    .await
    .expect("relative path tool result");

    assert_eq!(relative_reply["result"]["isError"], Value::Bool(true));

    let inside_reply = post_mcp_loopback_request(
        &endpoint.url,
        &endpoint.token,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": HTML_RENDER_TOOL_NAME,
                "arguments": {
                    "title": "Inside Chart",
                    "path": allowed_html.to_string_lossy()
                }
            }
        }),
    )
    .await
    .expect("allowed file call");

    assert_eq!(inside_reply["result"]["isError"], Value::Bool(false));

    // 6. Real `nmd-mcp-bridge` binary test over stdio powered by `rmcp` ServerHandler.
    let bridge_bin = PathBuf::from(env!("CARGO_BIN_EXE_nmd-mcp-bridge"));

    let mut env = BTreeMap::new();

    env.insert(MCP_BRIDGE_TOKEN_ENV.to_string(), endpoint.token.clone());

    let (process, mut stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
        program: bridge_bin,
        args: vec!["--url".to_string(), endpoint.url.clone()],
        cwd: None,
        env,
        unset_env: Vec::new(),
        debug_log_path: None,
    })
    .expect("spawn nmd-mcp-bridge");

    let mut lines = BufReader::new(stdout).lines();

    let init_line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }
    })
    .to_string();

    stdin
        .write_all(format!("{init_line}\n").as_bytes())
        .await
        .expect("write initialize");

    stdin.flush().await.expect("flush initialize");

    let init_resp_str = timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("init timeout")
        .expect("read init")
        .expect("init eof");

    let init_resp: Value = serde_json::from_str(&init_resp_str).expect("parse init resp");

    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        Value::String(HTML_RENDER_MCP_SERVER_NAME.to_string())
    );

    let initialized_notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    })
    .to_string();

    stdin
        .write_all(format!("{initialized_notif}\n").as_bytes())
        .await
        .expect("write initialized");

    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    })
    .to_string();

    stdin
        .write_all(format!("{list_req}\n").as_bytes())
        .await
        .expect("write tools/list");

    stdin.flush().await.expect("flush tools/list");

    let list_resp_str = timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("list timeout")
        .expect("read list")
        .expect("list eof");

    let list_resp: Value = serde_json::from_str(&list_resp_str).expect("parse list resp");

    assert_eq!(
        list_resp["result"]["tools"][0]["name"],
        Value::String(HTML_RENDER_TOOL_NAME.to_string())
    );

    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": HTML_RENDER_TOOL_NAME,
            "arguments": {
                "title": "Bridge Visual",
                "html": "<html><body>Via Bridge</body></html>",
                "height": 300
            }
        }
    })
    .to_string();

    stdin
        .write_all(format!("{call_req}\n").as_bytes())
        .await
        .expect("write tools/call");

    stdin.flush().await.expect("flush tools/call");

    let call_resp_str = timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("call timeout")
        .expect("read call")
        .expect("call eof");

    let call_resp: Value = serde_json::from_str(&call_resp_str).expect("parse call resp");

    assert_eq!(call_resp["result"]["isError"], Value::Bool(false));

    let render_id = call_resp["result"]["structuredContent"]["htmlRender"]["renderId"]
        .as_str()
        .expect("renderId from bridge");

    let stored = html_renders
        .get(&HtmlRenderId::from(render_id))
        .expect("stored render from bridge");

    assert!(stored.html.contains("Via Bridge"));

    drop(stdin);

    process.terminate(DEFAULT_TERMINATE_GRACE).await;
    server.shutdown().await;
}

#[test]
fn prompt_queue_and_stderr_ring_buffer_enforce_bounds() {
    let mut queue = PromptQueue::new();

    for i in 0..MAX_QUEUED_PROMPTS {
        queue
            .enqueue(
                format!("id-{i}"),
                format!("prompt {i}"),
                Vec::new(),
                None,
                i as u64,
            )
            .expect("enqueue within cap");
    }

    assert!(
        queue
            .enqueue(
                "overflow".to_string(),
                "extra".to_string(),
                Vec::new(),
                None,
                999
            )
            .is_err(),
        "queue must reject items above MAX_QUEUED_PROMPTS"
    );

    let mut ring = StderrRingBuffer::new(4, 1024);

    for i in 0..10 {
        ring.push_line(format!("err-line-{i}"));
    }

    assert_eq!(ring.recent_lines().len(), 4);
    assert_eq!(ring.recent_lines()[0], "err-line-6");
}

#[tokio::test]
async fn acp_client_side_full_access_auto_approves_and_survives_mode_roundtrip() {
    let harness = setup_test_harness(16).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("ACP Full Access".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    // First toggle into client-side full-access must not send unknown "full-access" to ACP.
    harness
        .runtime
        .set_mode(&chat_id, "full-access".to_string())
        .await
        .expect("enable full-access");

    assert_eq!(harness.agent_state.lock().last_mode.as_deref(), None);

    assert!(
        chat.config_options()
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "full-access")
    );

    // Switch to plan, then back to full-access: must leave plan via "default" without sending
    // "full-access" to ACP.
    harness
        .runtime
        .set_mode(&chat_id, "plan".to_string())
        .await
        .expect("switch to plan");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("plan")
    );

    harness
        .runtime
        .set_mode(&chat_id, "full-access".to_string())
        .await
        .expect("re-enable full-access after plan");

    assert_eq!(
        harness.agent_state.lock().last_mode.as_deref(),
        Some("default")
    );

    assert!(
        chat.config_options()
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "full-access")
    );

    // Permission prompt completes automatically with AllowAlways while full-access is active.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit permission_only");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap, _) = chat.attach(None);

    let reply: String = snap
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert!(reply.contains("perm=allow_always"), "got reply: {reply}");
    assert!(snap.slots.pending_permissions.is_empty());

    // Switching back to default restores interactive permission prompts.
    harness
        .runtime
        .set_mode(&chat_id, "default".to_string())
        .await
        .expect("return to default mode");

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit second permission_only");

    wait_until_phase(&chat, ChatPhase::AwaitingPermission).await;

    let (awaiting_snap, _) = chat.attach(None);

    let req_id = awaiting_snap
        .slots
        .pending_permissions
        .first()
        .expect("pending permission in default mode")
        .permission_request_id
        .clone();

    harness
        .runtime
        .respond_permission(
            &chat_id,
            &req_id,
            PermissionDecision::Selected {
                option_id: "allow_once".to_string(),
            },
        )
        .expect("approve permission");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    harness.runtime.shutdown().await;
}

#[test]
fn login_shell_env_resolves_executables_and_windows_cmd_shims() {
    let temp = TempDir::new().expect("temp dir");
    let bin_dir = temp.path().join("bin");
    let pkg_dir = bin_dir.join("node_modules").join("demo");

    fs::create_dir_all(&pkg_dir).expect("create dirs");

    let script = pkg_dir.join("cli.js");
    let shim = bin_dir.join("demo.cmd");

    fs::write(&script, "console.log('ok');").expect("write script");

    fs::write(
        &shim,
        "@ECHO off\r\n\"%~dp0\\node.exe\" \"%dp0%\\node_modules\\demo\\cli.js\" %*\r\n",
    )
    .expect("write cmd shim");

    let unwrapped = LoginShellEnv::unwrap_windows_npm_shim(&shim).expect("unwrap cmd shim");

    assert_eq!(unwrapped.1, script);

    let env_map = LoginShellEnv::resolve();

    assert!(!env_map.is_empty());
}

#[tokio::test]
async fn fork_local_chat_truncates_by_turn_and_delivers_handoff_once() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Design Spec".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let source_id = chat.chat_id();

    for (expected_turns, prompt) in [
        (1, "turn_one_goal"),
        (2, "turn_two_branch_point"),
        (3, "turn_three_should_be_excluded"),
    ] {
        harness
            .runtime
            .submit_prompt(&source_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit source prompt");

        wait_for_turn_count(&chat, expected_turns).await;
        wait_until_phase(&chat, ChatPhase::Ready).await;
    }

    // Fork at Turn 2 (middle of 3-turn conversation).
    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, Some(2))
        .await
        .expect("fork at turn 2");

    assert_ne!(forked_record.chat_id, source_id);
    assert_eq!(forked_record.title, "Design Spec (Fork #2)");
    assert_eq!(forked_record.parent_chat_id.as_ref(), Some(&source_id));
    assert_eq!(forked_record.forked_from_turn, Some(2));
    assert_eq!(forked_record.usage, None);

    let handoff = forked_record
        .pending_handoff_text
        .as_deref()
        .expect("turn fork must generate pending handoff digest");

    assert!(handoff.starts_with(FORK_HANDOFF_OPEN_TAG));
    assert!(handoff.ends_with(FORK_HANDOFF_CLOSE_TAG));
    assert!(handoff.contains("turn_one_goal"));
    assert!(handoff.contains("turn_two_branch_point"));
    assert!(
        !handoff.contains("turn_three_should_be_excluded"),
        "handoff must not leak truncated later turns"
    );

    // Resuming the forked local chat must keep only Turn 1-2 items.
    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume forked chat");

    let (forked_snap, _) = forked_active.attach(None);

    assert!(
        forked_snap.items.iter().all(|item| item.turn() <= 2),
        "forked transcript must contain no items beyond turn 2"
    );
    assert!(
        forked_snap.items.iter().any(|item| item.turn() == 2),
        "forked transcript must preserve turn 2"
    );

    // First prompt in forked chat delivers <niuma_fork_context> to the agent while keeping
    // the displayed UserMessage text clean.
    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "explore_option_b".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit first prompt in forked chat");

    wait_for_turn_count(&forked_active, 3).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;

    let (after_first, _) = forked_active.attach(None);

    let first_fork_user = after_first
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::UserMessage(msg) if msg.turn == 3 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 3 user message");

    assert_eq!(
        first_fork_user, "explore_option_b",
        "displayed user bubble must not contain raw handoff tags"
    );

    let first_fork_reply = after_first
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 3 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 3 assistant reply");

    assert!(first_fork_reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(first_fork_reply.contains("turn_two_branch_point"));
    assert!(first_fork_reply.contains("explore_option_b"));
    assert!(!first_fork_reply.contains("turn_three_should_be_excluded"));
    assert!(forked_active.pending_handoff_text().is_none());

    // Persisted pending_handoff_text must be cleared in SQLite after turn completion.
    let reloaded = harness
        .runtime
        .get_chat(&forked_record.chat_id)
        .await
        .expect("load forked chat")
        .expect("forked chat exists");

    assert!(reloaded.pending_handoff_text.is_none());

    // Second prompt in forked chat must NOT resend <niuma_fork_context>.
    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "second_follow_up".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit second prompt in forked chat");

    wait_for_turn_count(&forked_active, 4).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;

    let (after_second, _) = forked_active.attach(None);

    let second_fork_reply = after_second
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 4 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 4 assistant reply");

    assert_eq!(second_fork_reply, "echo:second_follow_up");

    assert!(
        harness.agent_state.lock().fork_requests.is_empty(),
        "truncated historical fork must not invoke native fork"
    );

    // Requesting a fork at a non-existent turn 0 fails cleanly instead of producing an empty fork.
    assert!(
        harness
            .runtime
            .fork_local_chat(&source_id, None, Some(0))
            .await
            .is_err()
    );

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_prefers_native_fork_for_latest_turn_and_clears_handoff() {
    let harness = setup_test_harness(0).await;

    let source = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Native Fork Source".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create source chat");

    let source_id = source.chat_id();
    let source_external_id = source.external_chat_id();

    for (prompt, expected_turns) in [("turn_one_goal", 1), ("turn_two_latest", 2)] {
        harness
            .runtime
            .submit_prompt(&source_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit source prompt");

        wait_for_turn_count(&source, expected_turns).await;
        wait_until_phase(&source, ChatPhase::Ready).await;
    }

    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, Some(2))
        .await
        .expect("fork at latest turn");

    assert_eq!(forked_record.title, "Native Fork Source (Fork)");
    assert!(
        forked_record.pending_handoff_text.is_some(),
        "local fork should store handoff digest as fallback before attach"
    );

    // Hydrate dormant ActiveChat first, matching real UI switching to the forked tab.
    let (_dormant_snap, _rx) = harness
        .runtime
        .attach_chat(&forked_record.chat_id, None)
        .await
        .expect("attach dormant forked chat");

    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume forked chat via native fork");

    assert_eq!(
        harness.agent_state.lock().fork_requests,
        vec![source_external_id.as_str().to_string()]
    );
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-fork-"),
        "native fork must bind forked remote session id"
    );
    assert!(
        forked_active.pending_handoff_text().is_none(),
        "dormant ActiveChat must drop fallback handoff after native fork succeeds"
    );

    let reloaded = harness
        .runtime
        .get_chat(&forked_record.chat_id)
        .await
        .expect("load forked chat")
        .expect("forked chat exists");

    assert!(reloaded.pending_handoff_text.is_none());
    assert!(reloaded.backend_meta.pending_native_fork.is_none());

    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "continue_natively".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit prompt on natively forked chat");

    wait_for_turn_count(&forked_active, 3).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;

    let (snap, _) = forked_active.attach(None);

    let reply = snap
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 3 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 3 assistant reply");

    assert_eq!(
        reply, "echo:continue_natively",
        "native fork must not prepend fallback handoff digest"
    );

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_falls_back_to_handoff_when_harness_lacks_fork() {
    let harness = setup_test_harness(0).await;

    harness.agent_state.lock().supports_fork = false;

    let source = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("No Fork Harness".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create source chat");

    let source_id = source.chat_id();

    harness
        .runtime
        .submit_prompt(
            &source_id,
            "initial_context_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit source prompt");

    wait_for_turn_count(&source, 1).await;
    wait_until_phase(&source, ChatPhase::Ready).await;

    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, None)
        .await
        .expect("fork full chat");

    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume forked chat without native fork support");

    assert!(harness.agent_state.lock().fork_requests.is_empty());
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-session-")
    );
    assert!(forked_active.pending_handoff_text().is_some());

    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "follow_up_without_native_fork".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit fallback prompt");

    wait_for_turn_count(&forked_active, 2).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;

    let (snap, _) = forked_active.attach(None);

    let reply = snap
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 2 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 2 assistant reply");

    assert!(reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(reply.contains("initial_context_turn"));
    assert!(reply.contains("follow_up_without_native_fork"));
    assert!(forked_active.pending_handoff_text().is_none());

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_falls_back_to_handoff_when_native_fork_fails() {
    let harness = setup_test_harness(0).await;

    harness.agent_state.lock().fail_fork = true;

    let source = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Failing Native Fork".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create source chat");

    let source_id = source.chat_id();
    let source_external_id = source.external_chat_id();

    harness
        .runtime
        .submit_prompt(
            &source_id,
            "context_before_failure".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit source prompt");

    wait_for_turn_count(&source, 1).await;
    wait_until_phase(&source, ChatPhase::Ready).await;

    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, None)
        .await
        .expect("fork full chat");

    let _ = harness
        .runtime
        .attach_chat(&forked_record.chat_id, None)
        .await
        .expect("attach dormant forked chat");

    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume falls back after native fork error");

    assert_eq!(
        harness.agent_state.lock().fork_requests,
        vec![source_external_id.as_str().to_string()]
    );
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-session-")
    );
    assert!(forked_active.pending_handoff_text().is_some());

    let reloaded = harness
        .runtime
        .get_chat(&forked_record.chat_id)
        .await
        .expect("load forked chat")
        .expect("forked chat exists");

    assert!(reloaded.backend_meta.pending_native_fork.is_none());
    assert!(reloaded.pending_handoff_text.is_some());

    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "recover_via_handoff".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit recovery prompt");

    wait_for_turn_count(&forked_active, 2).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;

    let (snap, _) = forked_active.attach(None);

    let reply = snap
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 2 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 2 assistant reply");

    assert!(reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(reply.contains("context_before_failure"));
    assert!(reply.contains("recover_via_handoff"));

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_skips_native_fork_when_parent_chat_diverges() {
    let harness = setup_test_harness(0).await;

    let source = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Diverging Parent".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create source chat");

    let source_id = source.chat_id();

    for (prompt, expected_turns) in [("turn_one_base", 1), ("turn_two_fork_point", 2)] {
        harness
            .runtime
            .submit_prompt(&source_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit source prompt");

        wait_for_turn_count(&source, expected_turns).await;
        wait_until_phase(&source, ChatPhase::Ready).await;
    }

    // Fork at Turn 2 while Turn 2 is the latest turn.
    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, Some(2))
        .await
        .expect("fork at turn 2");

    // Advance the parent chat to Turn 3 before the forked chat sends its first prompt.
    harness
        .runtime
        .submit_prompt(
            &source_id,
            "turn_three_parent_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit parent turn 3");

    wait_for_turn_count(&source, 3).await;
    wait_until_phase(&source, ChatPhase::Ready).await;

    // Resuming the forked chat must detect parent divergence and fall back to fresh session + handoff.
    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume forked chat after parent diverged");

    assert!(
        harness.agent_state.lock().fork_requests.is_empty(),
        "diverged parent must not be natively forked"
    );
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-session-")
    );

    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "branch_without_turn_three".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit forked prompt");

    wait_for_turn_count(&forked_active, 3).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;

    let (snap, _) = forked_active.attach(None);

    let reply = snap
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 3 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 3 assistant reply");

    assert!(reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(reply.contains("turn_two_fork_point"));
    assert!(
        !reply.contains("turn_three_parent_only"),
        "handoff must not include turns added to parent after forking"
    );

    harness.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_prompts_pause_reorder_edit_lock_and_steer_e2e() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Queued Controls".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(&chat_id, "slow_cancel".to_string(), Vec::new(), Vec::new())
        .expect("submit slow_cancel");

    let stream_deadline = Instant::now() + Duration::from_secs(5);

    loop {
        let (snap, _) = chat.attach(None);

        let started = snap.items.iter().any(|item| {
            matches!(item, TranscriptItem::AssistantMessage(msg) if msg.text.contains("working..."))
        });

        if started {
            break;
        }

        assert!(
            Instant::now() < stream_deadline,
            "timed out waiting for slow_cancel stream"
        );

        sleep(Duration::from_millis(10)).await;
    }

    for text in ["first_queued", "second_queued", "third_queued"] {
        harness
            .runtime
            .submit_prompt(&chat_id, text.to_string(), Vec::new(), Vec::new())
            .expect("enqueue item");
    }

    let (snap_queued, _) = chat.attach(None);
    let queued = snap_queued.slots.queued_prompts.expect("queued prompts");

    assert_eq!(queued.len(), 3);

    let id_first = queued[0].id.clone();
    let id_second = queued[1].id.clone();
    let id_third = queued[2].id.clone();

    chat.pause_queue();

    let (snap_paused, _) = chat.attach(None);

    assert_eq!(
        snap_paused.slots.queue_paused_reason,
        Some(QueuePauseReason::Manual)
    );

    assert!(chat.move_queued_prompt(&id_third, -1));

    let (snap_reordered, _) = chat.attach(None);

    let texts: Vec<String> = snap_reordered
        .slots
        .queued_prompts
        .expect("reordered queue")
        .into_iter()
        .map(|item| item.text)
        .collect();

    assert_eq!(texts, vec!["first_queued", "third_queued", "second_queued"]);

    assert!(
        chat.set_queued_prompt_editing(&id_first, true)
            .expect("lock edit")
    );
    assert!(
        chat.steer_queued_prompt(&id_first).await.is_err(),
        "steering an item while editing must be rejected"
    );

    assert!(
        chat.update_queued_prompt(
            &id_first,
            "first_edited".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("save edit")
    );

    chat.resume_queue().expect("clear manual pause while busy");

    let (snap_unpaused, _) = chat.attach(None);

    assert_eq!(snap_unpaused.slots.queue_paused_reason, None);

    // Steer "second_queued": cancels Turn 1 and immediately runs Turn 2 without pausing.
    chat.steer_queued_prompt(&id_second)
        .await
        .expect("steer queued prompt");

    wait_for_turn_count(&chat, 4).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap_done, _) = chat.attach(None);

    assert_eq!(snap_done.slots.queue_paused_reason, None);
    assert_eq!(
        snap_done.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );

    let user_turns: Vec<(u32, String)> = snap_done
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::UserMessage(msg) => Some((msg.turn, msg.text.clone())),
            _ => None,
        })
        .collect();

    assert_eq!(
        user_turns,
        vec![
            (1, "slow_cancel".to_string()),
            (2, "second_queued".to_string()),
            (3, "first_edited".to_string()),
            (4, "third_queued".to_string()),
        ]
    );

    // Verify clear_queue clears both items and paused state.
    harness
        .runtime
        .submit_prompt(&chat_id, "slow_cancel".to_string(), Vec::new(), Vec::new())
        .expect("submit second slow_cancel");

    let clear_deadline = Instant::now() + Duration::from_secs(5);

    loop {
        let (snap, _) = chat.attach(None);

        let started = snap.items.iter().any(|item| {
            matches!(
                item,
                TranscriptItem::AssistantMessage(msg)
                    if msg.turn == 5 && msg.text.contains("working...")
            )
        });

        if started {
            break;
        }

        assert!(Instant::now() < clear_deadline);

        sleep(Duration::from_millis(10)).await;
    }

    harness
        .runtime
        .submit_prompt(&chat_id, "drop_me".to_string(), Vec::new(), Vec::new())
        .expect("enqueue drop_me");

    chat.pause_queue();
    chat.clear_queue();

    let (snap_cleared, _) = chat.attach(None);

    assert_eq!(snap_cleared.slots.queue_paused_reason, None);
    assert_eq!(
        snap_cleared.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );

    harness.runtime.cancel_turn(&chat_id).await.expect("cancel");

    wait_for_turn_count(&chat, 5).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    harness.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_prompt_editing_blocks_auto_drain_until_unlocked() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Edit Lock Auto Drain".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit permission_only");

    let perm_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(perm) = snap.slots.pending_permissions.first() {
                break perm.permission_request_id.clone();
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for permission"
            );

            sleep(Duration::from_millis(10)).await;
        }
    };

    harness
        .runtime
        .submit_prompt(&chat_id, "edit_me".to_string(), Vec::new(), Vec::new())
        .expect("enqueue edit_me");

    let item_id = {
        let (snap, _) = chat.attach(None);

        snap.slots
            .queued_prompts
            .expect("queued")
            .into_iter()
            .next()
            .expect("first queued item")
            .id
    };

    assert!(
        chat.set_queued_prompt_editing(&item_id, true)
            .expect("lock edit")
    );

    harness
        .runtime
        .respond_permission(
            &chat_id,
            &perm_id,
            PermissionDecision::Selected {
                option_id: "allow_once".to_string(),
            },
        )
        .expect("allow permission");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    // Front item is being edited, so Turn 1 completing must leave it queued in Ready phase.
    let (snap_held, _) = chat.attach(None);
    let held_items = snap_held.slots.queued_prompts.expect("held queue");

    assert_eq!(held_items.len(), 1);
    assert_eq!(held_items[0].text, "edit_me");
    assert_eq!(held_items[0].editing, Some(true));
    assert_eq!(snap_held.slots.queue_paused_reason, None);

    // Saving the edit unlocks and immediately auto-drains Turn 2.
    assert!(
        chat.update_queued_prompt(
            &item_id,
            "edited_and_sent".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("save and auto-drain")
    );

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap_after, _) = chat.attach(None);

    assert_eq!(
        snap_after.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );

    let reply = snap_after
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 2 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 2 reply");

    assert!(reply.contains("echo:edited_and_sent"));

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_forwards_workspace_additional_dirs_when_advertised_and_omits_otherwise() {
    let harness = setup_test_harness(10).await;
    let workspace_root = harness.workspace_dir.to_string_lossy().to_string();
    let extra_a = harness.workspace_dir.join("extra-a");
    let extra_b = harness.workspace_dir.join("extra-b");

    fs::create_dir_all(&extra_a).expect("create extra-a");
    fs::create_dir_all(&extra_b).expect("create extra-b");

    let extra_a_str = extra_a.to_string_lossy().to_string();
    let extra_b_str = extra_b.to_string_lossy().to_string();

    harness
        .runtime
        .upsert_workspace(
            &WorkspaceConfig {
                id: harness.workspace_id.clone(),
                name: "Test Workspace".to_string(),
                root_path: workspace_root.clone(),
                additional_dirs: vec![
                    extra_a_str.clone(),
                    "   ".to_string(),
                    workspace_root.clone(),
                    extra_a_str.clone(),
                    extra_b_str.clone(),
                ],
                trust_policy: None,
                default_provider_id: None,
                workspace_type: WorkspaceType::Standard,
                bot_id: None,
                temporary: false,
                pinned: false,
                created_at_ms: 1,
                updated_at_ms: 2,
            },
            None,
        )
        .await
        .expect("update workspace with additional_dirs");

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: workspace_root.clone(),
            title: Some("Additional Dirs ACP".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_session: None,
        })
        .await
        .expect("create acp chat");

    chat.submit_prompt("hello".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 1");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let _forked = harness
        .runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat.chat_id(),
            provider: harness.provider.clone(),
            max_seq_inclusive: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("fork acp chat");

    let chat_id = chat.chat_id();

    harness.runtime.hibernate_chat(&chat_id).await;

    let _resumed = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id,
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_context: None,
        })
        .await
        .expect("resume acp chat");

    let expected = vec![extra_a.clone(), extra_b.clone()];

    {
        let guard = harness.agent_state.lock();

        assert_eq!(guard.new_session_additional_dirs, vec![expected.clone()]);
        assert_eq!(guard.fork_session_additional_dirs, vec![expected.clone()]);
        assert_eq!(guard.resume_session_additional_dirs, vec![expected]);
    }

    // When the ACP agent does NOT advertise sessionCapabilities.additionalDirectories, omit them.
    harness.agent_state.lock().supports_additional_dirs = false;

    let _chat_without_cap = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: WorkspaceId::from("ws-1"),
            provider: harness.provider.clone(),
            cwd: workspace_root,
            title: Some("No Cap ACP".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat without additionalDirectories cap");

    assert_eq!(
        harness
            .agent_state
            .lock()
            .new_session_additional_dirs
            .last()
            .cloned(),
        Some(Vec::new())
    );

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn acp_session_info_update_updates_and_locks_title_across_manual_rename() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create untitled ACP chat");

    let chat_id = chat.chat_id();

    assert_eq!(chat.attach(None).0.slots.title, "");

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "title_update:Fix login timeout".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit turn 1");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap1, _) = chat.attach(None);

    assert_eq!(snap1.slots.title, "Fix login timeout");

    let stored1 = harness
        .runtime
        .get_chat(&chat_id)
        .await
        .expect("read chat")
        .expect("stored chat");

    assert_eq!(stored1.title, "Fix login timeout");
    assert_eq!(stored1.custom_title, None);
    assert_eq!(stored1.effective_title(), "Fix login timeout");

    // Manual user rename writes custom_title while preserving the harness title column.
    let renamed = harness
        .runtime
        .rename_chat(&chat_id, Some("Pinned Manual Title"))
        .await
        .expect("manual rename")
        .expect("updated record");

    assert_eq!(renamed.title, "Fix login timeout");
    assert_eq!(renamed.custom_title.as_deref(), Some("Pinned Manual Title"));
    assert_eq!(renamed.effective_title(), "Pinned Manual Title");
    assert_eq!(chat.attach(None).0.slots.title, "Pinned Manual Title");

    // Subsequent ACP session_info_update updates `title` without overwriting `custom_title`.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "title_update:Later Harness Title".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit turn 2");

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert_eq!(chat.attach(None).0.slots.title, "Pinned Manual Title");

    let stored2 = harness
        .runtime
        .get_chat(&chat_id)
        .await
        .expect("read chat after turn 2")
        .expect("stored chat");

    assert_eq!(stored2.title, "Later Harness Title");
    assert_eq!(stored2.custom_title.as_deref(), Some("Pinned Manual Title"));
    assert_eq!(stored2.effective_title(), "Pinned Manual Title");

    // Clearing custom_title restores the latest harness title immediately.
    let unlocked = harness
        .runtime
        .rename_chat(&chat_id, None)
        .await
        .expect("clear custom title")
        .expect("unlocked record");

    assert_eq!(unlocked.title, "Later Harness Title");
    assert_eq!(unlocked.custom_title, None);
    assert_eq!(unlocked.effective_title(), "Later Harness Title");
    assert_eq!(chat.attach(None).0.slots.title, "Later Harness Title");

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn create_side_chat_branches_clean_transcript_with_side_handoff_and_promotes_to_main() {
    use nmd_protocol::workspace::ChatType;

    let harness = setup_test_harness(0).await;

    let main_chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Main Design".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create main chat");

    let main_id = main_chat.chat_id();

    harness
        .runtime
        .submit_prompt(
            &main_id,
            "explain side chat handoff".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit main prompt");

    wait_for_turn_count(&main_chat, 1).await;
    wait_until_phase(&main_chat, ChatPhase::Ready).await;

    let side_record = harness
        .runtime
        .create_side_chat(&main_id, None)
        .await
        .expect("create side chat");

    assert_ne!(side_record.chat_id, main_id);
    assert_eq!(side_record.chat_type, ChatType::Side);
    assert_eq!(side_record.parent_chat_id.as_ref(), Some(&main_id));
    assert_eq!(side_record.forked_from_turn, Some(1));
    assert!(
        side_record.title.is_empty(),
        "untitled side chat should auto-title from first prompt"
    );

    let handoff = side_record
        .pending_handoff_text
        .as_deref()
        .expect("side chat should include read-only handoff fallback");

    assert!(handoff.starts_with(FORK_HANDOFF_OPEN_TAG));
    assert!(handoff.contains("side question branched from"));
    assert!(handoff.contains("explain side chat handoff"));

    // Side chat must NOT copy parent transcript items into its own SQLite transcript.
    let (side_snapshot, _) = harness
        .runtime
        .attach_chat(&side_record.chat_id, None)
        .await
        .expect("attach side chat");

    assert!(
        side_snapshot.items.is_empty(),
        "side chat starts with a clean transcript"
    );

    // Promoting converts chat_kind to Main while keeping parent_chat_id linkage.
    let promoted = harness
        .runtime
        .promote_side_chat(&side_record.chat_id)
        .await
        .expect("promote side chat")
        .expect("promoted record");

    assert_eq!(promoted.chat_type, ChatType::Main);
    assert_eq!(promoted.parent_chat_id.as_ref(), Some(&main_id));

    harness.runtime.shutdown().await;
}

async fn send_raw_http(port: u16, request: &str) -> u16 {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect loopback");

    stream
        .write_all(request.as_bytes())
        .await
        .expect("write raw request");

    let mut response = Vec::new();

    let _ = stream.read_to_end(&mut response).await;
    let text = String::from_utf8_lossy(&response);

    text.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0)
}
