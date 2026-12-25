use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::{ConnectionTo, Responder, schema as acp};
use agent_client_protocol::{
    Agent, ByteStreams, Client, Error as AcpError, UntypedMessage, on_receive_notification,
    on_receive_request,
};
use nmd_chat::acp::{AcpClient, AcpDialect};
use nmd_chat::agent_client::{BoxFuture, ClientEvent, SharedAgentClient};
use nmd_chat::error::ChatError;
use nmd_chat::mcp::{
    HTML_RENDER_MCP_SERVER_NAME, HTML_RENDER_TOOL_NAME, post_mcp_loopback_request,
};
use nmd_chat::runtime::{AgentClientFactory, ClientSpawnRequest};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, duplex, split};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

#[derive(Default)]
pub(super) struct FakeAgentState {
    pub(super) next_session_num: u32,
    pub(super) mcp_endpoints: HashMap<String, (String, String)>,
    pub(super) cancel_waiters: HashMap<String, oneshot::Sender<()>>,
    pub(super) last_mode: Option<String>,
    pub(super) last_config: Option<(String, String)>,
    pub(super) supports_fork: bool,
    pub(super) supports_additional_dirs: bool,
    pub(super) fail_fork: bool,
    pub(super) fork_requests: Vec<String>,
    pub(super) new_session_additional_dirs: Vec<Vec<PathBuf>>,
    pub(super) resume_session_additional_dirs: Vec<Vec<PathBuf>>,
    pub(super) fork_session_additional_dirs: Vec<Vec<PathBuf>>,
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

pub(super) struct InMemoryAcpFactory {
    agent_state: Arc<Mutex<FakeAgentState>>,
}

impl InMemoryAcpFactory {
    pub(super) fn new() -> (Arc<Self>, Arc<Mutex<FakeAgentState>>) {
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
