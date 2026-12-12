use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use std::{fs, io};

use nmd_protocol::chat::{
    BackgroundTaskStatus, ChatPhase, NoticeKind, QueuePauseReason, SlashCommandKind,
    ToolCallStatus, TranscriptItem, TurnOutcome,
};
use nmd_protocol::error::DomainErrorCode;
use nmd_protocol::id::{ExternalChatId, McpServerId, ProviderId, WorkspaceId};
use nmd_protocol::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_protocol::provider::{DshProviderOptions, ProviderConfig, ProviderEnvVar, ProviderOptions};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_runtime::active_chat::ActiveChat;
use nmd_runtime::agent_client::{AgentClient, BoxFuture, PermissionDecision, QuestionDecision};
use nmd_runtime::app_runtime::{
    AppRuntime, AppRuntimeConfig, CreateChatRequest, DefaultAgentClientFactory, ForkChatRequest,
    ResumeChatRequest,
};
use nmd_runtime::builtin_mcp::{HTML_RENDER_MCP_SERVER_NAME, post_mcp_loopback_request};
use nmd_runtime::dsh::normalize::{
    build_dsh_patch_spec, build_dsh_web_cli_args, compute_dsh_mcp_fingerprint,
    parse_dsh_launch_url_line,
};
use nmd_runtime::dsh::{
    DshBackendHandle, DshClient, DshProcessPool, DshServerConfig, DshServerConnector,
    parse_http_url,
};
use nmd_runtime::error::RuntimeError;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::database::SqliteDatabase;
use nmd_storage::html_render_store::HtmlRenderStore;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const TEST_COOKIE: &str = "dsh-auth-test=secret-token-42";

enum FakeWsOutbound {
    Text(String),
    FragmentedText(Vec<u8>, Vec<u8>),
    Ping(Vec<u8>),
    DropConnection,
}

struct FakeDshServerInstance {
    ws_tx: Mutex<Option<mpsc::UnboundedSender<FakeWsOutbound>>>,
    events_stream_id: Mutex<Option<String>>,
    control_stream_id: Mutex<Option<String>>,
    follow_streams: Mutex<HashMap<String, String>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl FakeDshServerInstance {
    fn send_mux_item(&self, stream_id: &str, value: Value) {
        if let Some(tx) = self.ws_tx.lock().as_ref() {
            let line = json!({
                "type": "item",
                "streamId": stream_id,
                "value": value,
            })
            .to_string();

            let _ = tx.send(FakeWsOutbound::Text(line));
        }
    }

    fn send_mux_fragmented_item(&self, stream_id: &str, value: Value) {
        if let Some(tx) = self.ws_tx.lock().as_ref() {
            let full = json!({
                "type": "item",
                "streamId": stream_id,
                "value": value,
            })
            .to_string();

            let bytes = full.into_bytes();
            let mid = bytes.len() / 2;
            let first = bytes[..mid].to_vec();
            let second = bytes[mid..].to_vec();

            let _ = tx.send(FakeWsOutbound::FragmentedText(first, second));
        }
    }

    fn send_mux_error(&self, stream_id: &str, code: &str, message: &str) {
        if let Some(tx) = self.ws_tx.lock().as_ref() {
            let line = json!({
                "type": "error",
                "streamId": stream_id,
                "error": { "code": code, "message": message },
            })
            .to_string();

            let _ = tx.send(FakeWsOutbound::Text(line));
        }
    }

    fn send_ping(&self, data: Vec<u8>) {
        if let Some(tx) = self.ws_tx.lock().as_ref() {
            let _ = tx.send(FakeWsOutbound::Ping(data));
        }
    }

    fn crash_ws(&self) {
        if let Some(tx) = self.ws_tx.lock().as_ref() {
            let _ = tx.send(FakeWsOutbound::DropConnection);
        }
    }
}

struct FakeDshState {
    connect_delay: Duration,
    spawn_count: AtomicUsize,
    auth_exchanges: AtomicUsize,
    ws_connections: AtomicUsize,
    pong_count: AtomicUsize,
    next_session_num: AtomicUsize,
    next_turn_num: AtomicUsize,
    cancelled_streams: Mutex<Vec<String>>,
    cancelled_sessions: Mutex<Vec<String>>,
    executed_commands: Mutex<Vec<String>>,
    rename_requests: Mutex<Vec<(String, String)>>,
    snapshot_titles: Mutex<HashMap<String, String>>,
    reject_next_model: Mutex<Option<String>>,
    waterfall_results: Mutex<HashMap<String, Value>>,
    waterfall_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    turn_cancel_waiters: Mutex<HashMap<String, oneshot::Sender<()>>>,
    sessions: Mutex<Vec<Value>>,
    instances: Mutex<Vec<Arc<FakeDshServerInstance>>>,
    captured_configs: Mutex<Vec<DshServerConfig>>,
}

impl FakeDshState {
    fn new(connect_delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            connect_delay,
            spawn_count: AtomicUsize::new(0),
            auth_exchanges: AtomicUsize::new(0),
            ws_connections: AtomicUsize::new(0),
            pong_count: AtomicUsize::new(0),
            next_session_num: AtomicUsize::new(1),
            next_turn_num: AtomicUsize::new(1),
            cancelled_streams: Mutex::new(Vec::new()),
            cancelled_sessions: Mutex::new(Vec::new()),
            executed_commands: Mutex::new(Vec::new()),
            rename_requests: Mutex::new(Vec::new()),
            snapshot_titles: Mutex::new(HashMap::new()),
            reject_next_model: Mutex::new(None),
            waterfall_results: Mutex::new(HashMap::new()),
            waterfall_waiters: Mutex::new(HashMap::new()),
            turn_cancel_waiters: Mutex::new(HashMap::new()),
            sessions: Mutex::new(Vec::new()),
            instances: Mutex::new(Vec::new()),
            captured_configs: Mutex::new(Vec::new()),
        })
    }

    fn trigger_latest_ws_crash(&self) {
        if let Some(inst) = self.instances.lock().last().cloned() {
            inst.crash_ws();
        }
    }
}

struct FakeDshConnector {
    state: Arc<FakeDshState>,
}

impl DshServerConnector for FakeDshConnector {
    fn connect(
        &self,
        config: &DshServerConfig,
    ) -> BoxFuture<'_, Result<DshBackendHandle, RuntimeError>> {
        let state = Arc::clone(&self.state);
        let captured = config.clone();

        Box::pin(async move {
            state.captured_configs.lock().push(captured);

            if !state.connect_delay.is_zero() {
                sleep(state.connect_delay).await;
            }

            state.spawn_count.fetch_add(1, Ordering::SeqCst);

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|err| RuntimeError::internal(format!("bind fake DSH server: {err}")))?;

            let addr = listener
                .local_addr()
                .map_err(|err| RuntimeError::internal(format!("local_addr: {err}")))?;

            let instance = Arc::new(FakeDshServerInstance {
                ws_tx: Mutex::new(None),
                events_stream_id: Mutex::new(None),
                control_stream_id: Mutex::new(None),
                follow_streams: Mutex::new(HashMap::new()),
                accept_task: Mutex::new(None),
            });

            state.instances.lock().push(Arc::clone(&instance));

            let accept_state = Arc::clone(&state);
            let accept_inst = Arc::clone(&instance);

            let accept_handle = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };

                    let st = Arc::clone(&accept_state);
                    let inst = Arc::clone(&accept_inst);

                    tokio::spawn(async move {
                        handle_fake_http_connection(stream, st, inst).await;
                    });
                }
            });

            *instance.accept_task.lock() = Some(accept_handle);

            Ok(DshBackendHandle {
                launch_url: format!("http://{addr}/?token=launch-secret"),
                agent_version: Some("0.2.2-test".to_string()),
                process: None,
                patch_file_path: None,
                stdout_drain_task: None,
            })
        })
    }
}

async fn handle_fake_http_connection(
    stream: TcpStream,
    state: Arc<FakeDshState>,
    instance: Arc<FakeDshServerInstance>,
) {
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();

    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
        return;
    }

    let parts: Vec<&str> = req_line.split_whitespace().collect();

    if parts.len() < 2 {
        return;
    }

    let method = parts[0].to_string();
    let path = parts[1].to_string();

    let mut headers = HashMap::<String, String>::new();

    loop {
        let mut line = String::new();

        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);

        if trimmed.is_empty() {
            break;
        }

        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if method == "GET" && path.starts_with("/?token=") {
        state.auth_exchanges.fetch_add(1, Ordering::SeqCst);

        let resp = format!(
            "HTTP/1.1 302 Found\r\n\
             Location: /\r\n\
             Set-Cookie: {TEST_COOKIE}; Path=/; HttpOnly\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );

        let _ = reader.get_mut().write_all(resp.as_bytes()).await;
        let _ = reader.get_mut().flush().await;

        return;
    }

    if method == "GET" && path == "/api/remote.mux" {
        if headers.get("cookie").map(String::as_str) != Some(TEST_COOKIE) {
            let resp =
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

            let _ = reader.get_mut().write_all(resp.as_bytes()).await;

            return;
        }

        let Some(ws_key) = headers.get("sec-websocket-key").cloned() else {
            return;
        };

        let accept =
            tokio_tungstenite::tungstenite::handshake::derive_accept_key(ws_key.as_bytes());

        let upgrade = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        );

        if reader
            .get_mut()
            .write_all(upgrade.as_bytes())
            .await
            .is_err()
        {
            return;
        }

        let _ = reader.get_mut().flush().await;

        state.ws_connections.fetch_add(1, Ordering::SeqCst);

        handle_fake_ws_mux(reader, state, instance).await;

        return;
    }

    if method == "POST"
        && let Some(endpoint) = path.strip_prefix("/api/")
    {
        if headers.get("cookie").map(String::as_str) != Some(TEST_COOKIE) {
            let resp =
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

            let _ = reader.get_mut().write_all(resp.as_bytes()).await;

            return;
        }

        let content_len = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);

        let mut body = vec![0_u8; content_len];

        if content_len > 0 && reader.read_exact(&mut body).await.is_err() {
            return;
        }

        let Ok(req_json) = serde_json::from_slice::<Value>(&body) else {
            return;
        };

        let rpc_id = req_json
            .get("rpcId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let payload = req_json.get("payload").cloned().unwrap_or(Value::Null);
        let args = payload.get("args").cloned().unwrap_or(Value::Null);

        let result_json = handle_fake_unary_rpc(endpoint, &payload, &args, &state, &instance).await;

        let response_body = json!({
            "type": "server-response",
            "rpcId": rpc_id,
            "result": result_json,
        })
        .to_string();

        // Use chunked transfer encoding on session/modelCatalog to verify chunked HTTP decoding.
        if endpoint == "session/modelCatalog" {
            let body_bytes = response_body.as_bytes();
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let chunk_header = format!("{:x}\r\n", body_bytes.len());
            let _ = reader.get_mut().write_all(head.as_bytes()).await;
            let _ = reader.get_mut().write_all(chunk_header.as_bytes()).await;
            let _ = reader.get_mut().write_all(body_bytes).await;
            let _ = reader.get_mut().write_all(b"\r\n0\r\n\r\n").await;
            let _ = reader.get_mut().flush().await;
        } else {
            let http = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );

            let _ = reader.get_mut().write_all(http.as_bytes()).await;
            let _ = reader.get_mut().flush().await;
        }
    }
}

async fn handle_fake_unary_rpc(
    endpoint: &str,
    payload: &Value,
    args: &Value,
    state: &Arc<FakeDshState>,
    instance: &Arc<FakeDshServerInstance>,
) -> Value {
    match endpoint {
        "session/modelCatalog" => json!({
            "ok": true,
            "value": {
                "default": {
                    "provider": "deepseek-official",
                    "model": "deepseek-reasoner",
                    "reasoningEffort": "medium"
                },
                "routableProviders": ["deepseek-official"],
                "groups": [{
                    "id": "deepseek-official",
                    "name": "DeepSeek",
                    "models": [
                        {
                            "id": "deepseek-reasoner",
                            "name": "DeepSeek Reasoner",
                            "description": "Primary reasoning model",
                            "reasoning": {
                                "defaultEffort": "medium",
                                "efforts": [
                                    { "id": "low", "name": "Low" },
                                    { "id": "medium", "name": "Medium" },
                                    { "id": "high", "name": "High" }
                                ]
                            }
                        },
                        {
                            "id": "deepseek-chat",
                            "name": "DeepSeek Chat",
                            "description": "Fast general model"
                        }
                    ]
                }],
                "failures": []
            }
        }),
        "permissionPresets/catalog" => json!({
            "ok": true,
            "value": {
                "defaultPreset": "workspace-write",
                "options": [
                    { "value": "workspace-write", "name": "Workspace Write" },
                    { "value": "read-only", "name": "Read Only" },
                    { "value": "danger-full-access", "name": "Full Access" }
                ],
                "defaultOptions": []
            }
        }),
        "session/create" => {
            let num = state.next_session_num.fetch_add(1, Ordering::SeqCst);
            let sid = format!("dsh-sess-{num}");

            let cwd = args
                .get("request")
                .and_then(|r| r.get("cwd"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            state.sessions.lock().push(json!({
                "sessionId": sid,
                "cwd": cwd,
                "updatedAt": 1_700_000_000_000_u64 + (num as u64),
                "running": false,
                "blank": false,
                "projections": {
                    "asOfSeq": 1,
                    "values": { "sessionTitle": format!("DSH Session {num}") }
                }
            }));

            json!({
                "ok": true,
                "value": { "sessionId": sid }
            })
        }
        "session/fork" => {
            let num = state.next_session_num.fetch_add(1, Ordering::SeqCst);
            let sid = format!("dsh-fork-{num}");

            json!({
                "ok": true,
                "value": { "sessionId": sid }
            })
        }
        "session/list" => {
            let mut items = state.sessions.lock().clone();

            // Include one subagent entry to verify list_chats filters it out.
            items.push(json!({
                "sessionId": "dsh-subagent-hidden",
                "origin": "subagent",
                "updatedAt": 1_700_000_000_999_u64,
                "running": false,
                "blank": false
            }));

            json!({
                "ok": true,
                "value": { "items": items }
            })
        }
        "commands/list" => json!({
            "ok": true,
            "value": [
                { "name": "compact", "description": "Compact conversation history" },
                { "name": "status", "description": "Show session status" }
            ]
        }),
        "skills/list" => {
            let has_nested_session = args
                .get("request")
                .and_then(|req| req.get("sessionId"))
                .and_then(Value::as_str)
                .is_some_and(|val| !val.is_empty());

            if has_nested_session {
                json!({
                    "ok": true,
                    "value": {
                        "items": [
                            {
                                "name": "review-skill",
                                "description": "Review workspace changes"
                            }
                        ]
                    }
                })
            } else {
                json!({
                    "ok": false,
                    "error": {
                        "code": "INVALID_REQUEST",
                        "message": "Missing request.sessionId"
                    }
                })
            }
        }
        "commands/execute" => {
            let line = args
                .get("line")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            state.executed_commands.lock().push(line);

            json!({
                "ok": true,
                "value": {
                    "result": { "kind": "info", "text": "ok" }
                }
            })
        }
        "session/selectModel" => {
            let req = args.get("request").cloned().unwrap_or(Value::Null);

            let provider = req
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("deepseek-official");

            let model = req
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("deepseek-reasoner");

            let effort = req.get("reasoningEffort").and_then(Value::as_str);

            let reject = state.reject_next_model.lock().clone();

            if reject.as_deref() == Some(model) {
                *state.reject_next_model.lock() = None;

                return json!({
                    "ok": false,
                    "error": {
                        "code": "gateway/invalid-request",
                        "message": format!("Rejected model '{model}'")
                    }
                });
            }

            json!({
                "ok": true,
                "value": {
                    "selected": {
                        "provider": provider,
                        "model": model,
                        "reasoningEffort": effort,
                    }
                }
            })
        }
        "session/rename" => {
            let req = args.get("request").cloned().unwrap_or(Value::Null);

            let sid = req
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            let title = req
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            state.rename_requests.lock().push((sid, title));

            json!({
                "ok": true,
                "value": { "accepted": true }
            })
        }
        "session/cancel" => {
            let sid = args
                .get("request")
                .and_then(|r| r.get("sessionId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            state.cancelled_sessions.lock().push(sid.clone());

            if let Some(waiter) = state.turn_cancel_waiters.lock().remove(&sid) {
                let _ = waiter.send(());
            }

            json!({
                "ok": true,
                "value": { "accepted": true }
            })
        }
        "session/prompt" => {
            let req = args.get("request").cloned().unwrap_or(Value::Null);

            let sid = req
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            let prompt_text = req
                .get("content")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|part| part.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            let (cancel_tx, cancel_rx) = oneshot::channel();

            state
                .turn_cancel_waiters
                .lock()
                .insert(sid.clone(), cancel_tx);

            let turn_num = state.next_turn_num.fetch_add(1, Ordering::SeqCst) as i64;
            let st = Arc::clone(state);
            let inst = Arc::clone(instance);

            tokio::spawn(async move {
                run_fake_dsh_turn(inst, st, sid, turn_num, prompt_text, cancel_rx).await;
            });

            json!({
                "ok": true,
                "value": { "accepted": true }
            })
        }
        "$events/result" => {
            let event_id = payload
                .get("eventId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            let outcome = payload.get("outcome").cloned().unwrap_or(Value::Null);

            state
                .waterfall_results
                .lock()
                .insert(event_id.clone(), outcome.clone());

            if let Some(tx) = state.waterfall_waiters.lock().remove(&event_id) {
                let _ = tx.send(outcome);
            }

            json!({
                "ok": true,
                "value": {}
            })
        }
        other => json!({
            "ok": false,
            "error": {
                "code": "gateway/not-found",
                "message": format!("Unknown endpoint '{other}'")
            }
        }),
    }
}

async fn run_fake_dsh_turn(
    instance: Arc<FakeDshServerInstance>,
    state: Arc<FakeDshState>,
    session_id: String,
    turn_num: i64,
    prompt_text: String,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let Some(follow_id) = instance.follow_streams.lock().get(&session_id).cloned() else {
        return;
    };

    instance.send_mux_item(
        &follow_id,
        json!({
            "type": "event",
            "event": {
                "type": "turn/start",
                "seq": turn_num * 100 + 1,
                "time": 1000,
                "data": { "turn": turn_num }
            }
        }),
    );

    match prompt_text.as_str() {
        "run_full_turn" => {
            // Exercise WS Ping -> Pong + fragmented text frame + delta deduplication.
            instance.send_ping(b"ping-dsh".to_vec());

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "assistant-stream",
                    "frame": {
                        "type": "chunk",
                        "attemptId": "att-1",
                        "revision": 1,
                        "index": 0,
                        "time": 1001,
                        "chunk": { "type": "reasoning-delta", "text": "Checking workspace files" }
                    }
                }),
            );

            instance.send_mux_fragmented_item(
                &follow_id,
                json!({
                    "type": "assistant-stream",
                    "frame": {
                        "type": "chunk",
                        "attemptId": "att-1",
                        "revision": 1,
                        "index": 1,
                        "time": 1002,
                        "chunk": { "type": "text-delta", "text": "Session A " }
                    }
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "assistant-stream",
                    "frame": {
                        "type": "chunk",
                        "attemptId": "att-1",
                        "revision": 1,
                        "index": 2,
                        "time": 1003,
                        "chunk": { "type": "text-delta", "text": "complete." }
                    }
                }),
            );

            let msg_seq = turn_num * 100 + 10;

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "assistant-stream",
                    "frame": {
                        "type": "end",
                        "attemptId": "att-1",
                        "revision": 1,
                        "index": 3,
                        "outcome": {
                            "kind": "committed",
                            "eventType": "assistant/message",
                            "seq": msg_seq
                        }
                    }
                }),
            );

            // Durable assistant/message with matching seq must NOT duplicate streamed text.
            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "assistant/message",
                        "seq": msg_seq,
                        "time": 1004,
                        "data": {
                            "message": {
                                "id": "msg-a",
                                "content": [
                                    { "type": "reasoning", "text": "Checking workspace files" },
                                    { "type": "text", "text": "Session A complete." }
                                ]
                            }
                        }
                    }
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "tool/call",
                        "seq": turn_num * 100 + 20,
                        "time": 1005,
                        "data": {
                            "callId": "call-bash-1",
                            "name": "bash",
                            "arguments": "{\"command\":\"cargo check\"}"
                        }
                    }
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "tool/result",
                        "seq": turn_num * 100 + 21,
                        "time": 1006,
                        "data": {
                            "message": {
                                "toolCallId": "call-bash-1",
                                "content": [{ "type": "text", "text": "Finished ok [exit code: 0]" }]
                            }
                        }
                    }
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "tool/call",
                        "seq": turn_num * 100 + 22,
                        "time": 1007,
                        "data": {
                            "callId": "call-edit-1",
                            "name": "edit",
                            "arguments": "{\"file_path\":\"src/lib.rs\"}"
                        }
                    }
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "tool/result",
                        "seq": turn_num * 100 + 23,
                        "time": 1008,
                        "data": {
                            "message": {
                                "toolCallId": "call-edit-1",
                                "content": [{ "type": "text", "text": "Edited src/lib.rs" }]
                            },
                            "meta": {
                                "diffs": [{
                                    "path": "src/lib.rs",
                                    "oldText": "fn old() {}",
                                    "newText": "fn updated() {}"
                                }]
                            }
                        }
                    }
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "todo/write",
                        "seq": turn_num * 100 + 24,
                        "time": 1009,
                        "data": {
                            "todos": [
                                { "content": "Inspect code", "status": "completed" },
                                { "content": "Ship feature", "status": "in_progress" }
                            ]
                        }
                    }
                }),
            );

            if let Some(ctrl_id) = instance.control_stream_id.lock().clone() {
                instance.send_mux_item(
                    &ctrl_id,
                    json!({
                        "type": "projection",
                        "sessionId": session_id,
                        "seq": 50,
                        "changes": [{
                            "key": "contextPressure",
                            "val": { "projectedTokens": 12_500, "contextWindow": 128_000 }
                        }]
                    }),
                );

                instance.send_mux_item(
                    &ctrl_id,
                    json!({
                        "type": "jobs",
                        "sessionId": session_id,
                        "jobs": [{
                            "id": "job-build-1",
                            "kind": "bash",
                            "label": "Background cargo build",
                            "status": "running",
                            "startedAt": 1000
                        }]
                    }),
                );
            }

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "turn/end",
                        "seq": turn_num * 100 + 30,
                        "time": 1010,
                        "data": { "turn": turn_num, "reason": { "kind": "completed" } }
                    }
                }),
            );
        }
        "interactive_turn" => {
            let events_id = instance
                .events_stream_id
                .lock()
                .clone()
                .expect("events stream id");

            // 1. Approval waterfall request
            let (tx1, rx1) = oneshot::channel();

            state
                .waterfall_waiters
                .lock()
                .insert("wf-approve-1".to_string(), tx1);

            instance.send_mux_item(
                &events_id,
                json!({
                    "type": "waterfall",
                    "event": "approval/request",
                    "eventId": "wf-approve-1",
                    "agentId": session_id,
                    "request": {
                        "toolName": "bash",
                        "callId": "call-wf-1",
                        "displayReason": { "en": "Run cleanup command" }
                    }
                }),
            );

            let outcome1 = timeout(Duration::from_secs(5), rx1)
                .await
                .expect("approval reply timeout")
                .expect("approval channel");

            assert_eq!(
                outcome1,
                json!({ "kind": "result", "value": "allowed-once" })
            );

            // 2. User question waterfall request (plan review)
            let (tx2, rx2) = oneshot::channel();

            state
                .waterfall_waiters
                .lock()
                .insert("wf-ask-1".to_string(), tx2);

            instance.send_mux_item(
                &events_id,
                json!({
                    "type": "waterfall",
                    "event": "user-questions/request",
                    "eventId": "wf-ask-1",
                    "agentId": session_id,
                    "request": {
                        "questions": [{
                            "id": "plan_choice",
                            "question": "Approve implementation plan?",
                            "detail": "Step 1: Add transport\nStep 2: Add tests",
                            "intent": { "kind": "plan-review", "approve": "Approve" },
                            "options": [
                                { "label": "Approve", "description": "Proceed" },
                                { "label": "Revise", "description": "Edit plan" }
                            ]
                        }]
                    }
                }),
            );

            let outcome2 = timeout(Duration::from_secs(5), rx2)
                .await
                .expect("question reply timeout")
                .expect("question channel");

            assert_eq!(
                outcome2,
                json!({
                    "kind": "result",
                    "value": {
                        "answers": [{
                            "id": "plan_choice",
                            "selected": ["Approve"]
                        }]
                    }
                })
            );

            // 3. Waterfall request cancelled by server before user replies.
            instance.send_mux_item(
                &events_id,
                json!({
                    "type": "waterfall",
                    "event": "approval/request",
                    "eventId": "wf-cancelled-1",
                    "agentId": session_id,
                    "request": { "toolName": "bash", "reason": "Auto cancelled" }
                }),
            );

            sleep(Duration::from_millis(15)).await;

            instance.send_mux_item(
                &events_id,
                json!({
                    "type": "cancel",
                    "eventId": "wf-cancelled-1"
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "assistant-stream",
                    "frame": {
                        "type": "chunk",
                        "attemptId": "att-int",
                        "revision": 1,
                        "index": 0,
                        "time": 1020,
                        "chunk": { "type": "text-delta", "text": "Interactive done." }
                    }
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "turn/end",
                        "seq": turn_num * 100 + 30,
                        "time": 1021,
                        "data": { "turn": turn_num, "reason": { "kind": "completed" } }
                    }
                }),
            );
        }
        "slow_turn" => {
            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "assistant-stream",
                    "frame": {
                        "type": "chunk",
                        "attemptId": "att-slow",
                        "revision": 1,
                        "index": 0,
                        "time": 1030,
                        "chunk": { "type": "text-delta", "text": "Running slow DSH task..." }
                    }
                }),
            );

            let cancelled = timeout(Duration::from_secs(5), &mut cancel_rx)
                .await
                .is_ok();

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "turn/end",
                        "seq": turn_num * 100 + 30,
                        "time": 1031,
                        "data": {
                            "turn": turn_num,
                            "reason": { "kind": if cancelled { "interrupted" } else { "completed" } }
                        }
                    }
                }),
            );
        }
        "auth_fail" => {
            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "turn/end",
                        "seq": turn_num * 100 + 30,
                        "time": 1040,
                        "data": {
                            "turn": turn_num,
                            "reason": {
                                "kind": "error",
                                "error": { "message": "Unauthorized: invalid DEEPSEEK_API_KEY" }
                            }
                        }
                    }
                }),
            );
        }
        other => {
            sleep(Duration::from_millis(10)).await;

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "assistant-stream",
                    "frame": {
                        "type": "chunk",
                        "attemptId": format!("att-{turn_num}"),
                        "revision": 1,
                        "index": 0,
                        "time": 1050,
                        "chunk": {
                            "type": "text-delta",
                            "text": format!("Echo({session_id}): {other}")
                        }
                    }
                }),
            );

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "turn/end",
                        "seq": turn_num * 100 + 30,
                        "time": 1051,
                        "data": { "turn": turn_num, "reason": { "kind": "completed" } }
                    }
                }),
            );
        }
    }
}

async fn handle_fake_ws_mux(
    reader: BufReader<TcpStream>,
    state: Arc<FakeDshState>,
    instance: Arc<FakeDshServerInstance>,
) {
    let stream = reader.into_inner();

    let (read_half, mut write_half) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<FakeWsOutbound>();

    *instance.ws_tx.lock() = Some(out_tx.clone());

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            match msg {
                FakeWsOutbound::Text(text) => {
                    if write_server_ws_frame(&mut write_half, true, 0x1, text.as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                FakeWsOutbound::FragmentedText(part1, part2) => {
                    if write_server_ws_frame(&mut write_half, false, 0x1, &part1)
                        .await
                        .is_err()
                    {
                        break;
                    }

                    if write_server_ws_frame(&mut write_half, true, 0x0, &part2)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                FakeWsOutbound::Ping(data) => {
                    if write_server_ws_frame(&mut write_half, true, 0x9, &data)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                FakeWsOutbound::DropConnection => {
                    let _ = write_half.shutdown().await;

                    break;
                }
            }
        }
    });

    let mut ws_reader = BufReader::new(read_half);

    while let Ok((opcode, payload)) = read_client_ws_frame(&mut ws_reader).await {
        match opcode {
            0x8 => break,
            0xA => {
                state.pong_count.fetch_add(1, Ordering::SeqCst);
            }
            0x1 => {
                let Ok(frame) = serde_json::from_slice::<Value>(&payload) else {
                    continue;
                };

                let frame_type = frame.get("type").and_then(Value::as_str).unwrap_or("");

                let stream_id = frame
                    .get("streamId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();

                if frame_type == "cancel" {
                    state.cancelled_streams.lock().push(stream_id.clone());

                    instance
                        .follow_streams
                        .lock()
                        .retain(|_, sid| sid != &stream_id);

                    continue;
                }

                if frame_type == "open" {
                    let endpoint = frame.get("endpoint").and_then(Value::as_str).unwrap_or("");

                    let args = frame
                        .get("payload")
                        .and_then(|p| p.get("args"))
                        .cloned()
                        .unwrap_or(Value::Null);

                    match endpoint {
                        "$events" => {
                            *instance.events_stream_id.lock() = Some(stream_id.clone());

                            instance.send_mux_item(
                                &stream_id,
                                json!({
                                    "type": "ready",
                                    "clientId": "dsh-client-1",
                                    "host": { "home": "/tmp/dsh-host" }
                                }),
                            );
                        }
                        "session/control" => {
                            *instance.control_stream_id.lock() = Some(stream_id.clone());

                            instance.send_mux_item(
                                &stream_id,
                                json!({
                                    "type": "baseline",
                                    "value": { "projections": {}, "jobs": {} }
                                }),
                            );
                        }
                        "session/follow" => {
                            let sid = args
                                .get("request")
                                .and_then(|r| r.get("address"))
                                .and_then(|a| a.get("sessionId"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();

                            if sid == "missing-session" {
                                instance.send_mux_error(
                                    &stream_id,
                                    "gateway/not-found",
                                    "Session does not exist",
                                );

                                continue;
                            }

                            instance
                                .follow_streams
                                .lock()
                                .insert(sid.clone(), stream_id.clone());

                            let mut proj_values = serde_json::Map::new();

                            proj_values.insert(
                                "permissions".to_string(),
                                json!({ "currentValue": "workspace-write" }),
                            );

                            if let Some(title) = state.snapshot_titles.lock().get(&sid).cloned() {
                                proj_values
                                    .insert("sessionTitle".to_string(), Value::String(title));
                            }

                            instance.send_mux_item(
                                &stream_id,
                                json!({
                                    "type": "snapshot",
                                    "header": {
                                        "version": 4,
                                        "id": sid,
                                        "createdAt": 1000,
                                        "isSeeded": false
                                    },
                                    "cursor": 0,
                                    "records": [],
                                    "hasMore": false,
                                    "projections": {
                                        "asOfSeq": 0,
                                        "values": Value::Object(proj_values)
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    writer_task.abort();
}

async fn read_client_ws_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<(u8, Vec<u8>), ()> {
    let mut header = [0_u8; 2];

    reader.read_exact(&mut header).await.map_err(|_| ())?;

    let opcode = header[0] & 0x0F;
    let masked = (header[1] & 0x80) != 0;
    let len_code = header[1] & 0x7F;

    let payload_len = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            let mut ext = [0_u8; 2];

            reader.read_exact(&mut ext).await.map_err(|_| ())?;

            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0_u8; 8];

            reader.read_exact(&mut ext).await.map_err(|_| ())?;

            u64::from_be_bytes(ext) as usize
        }
        _ => return Err(()),
    };

    let mask = if masked {
        let mut m = [0_u8; 4];

        reader.read_exact(&mut m).await.map_err(|_| ())?;

        Some(m)
    } else {
        None
    };

    let mut payload = vec![0_u8; payload_len];

    if payload_len > 0 {
        reader.read_exact(&mut payload).await.map_err(|_| ())?;
    }

    if let Some(m) = mask {
        for (idx, b) in payload.iter_mut().enumerate() {
            *b ^= m[idx & 3];
        }
    }

    Ok((opcode, payload))
}

async fn write_server_ws_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    fin: bool,
    opcode: u8,
    payload: &[u8],
) -> Result<(), io::Error> {
    let mut header = Vec::with_capacity(10);

    header.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0F));

    let len = payload.len();

    if len < 126 {
        header.push(len as u8);
    } else if len <= usize::from(u16::MAX) {
        header.push(126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }

    writer.write_all(&header).await?;
    writer.write_all(payload).await?;

    writer.flush().await
}

fn make_dsh_provider(
    id: &str,
    home_path: &str,
    allow_bypass_permissions: bool,
    env: Vec<ProviderEnvVar>,
) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: "DeepSeek Harness".to_string(),
        icon: "dsh".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Dsh(DshProviderOptions {
            binary_path: "dsh".to_string(),
            home_path: home_path.to_string(),
            allow_bypass_permissions,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env,
        models: None,
        prompt_cache_ttl: None,
        sort_order: 3,
    }
}

async fn setup_dsh_runtime(
    state: Arc<FakeDshState>,
    idle_shutdown: Duration,
) -> (
    TempDir,
    WorkspaceId,
    String,
    Arc<DshProcessPool>,
    Arc<AppRuntime>,
) {
    let dir = TempDir::new().expect("temp dir");
    let workspace_dir = dir.path().join("workspace");

    fs::create_dir_all(&workspace_dir).expect("create workspace");

    let db = Arc::new(Mutex::new(
        SqliteDatabase::open(dir.path().join("nmd.sqlite")).expect("open db"),
    ));

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("open blobs"));

    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("open html renders"));

    let workspace_id = WorkspaceId::from("ws-dsh");
    let cwd = workspace_dir.to_string_lossy().to_string();

    db.lock()
        .upsert_provider(&make_dsh_provider("dsh", "", true, Vec::new()), 1)
        .expect("seed dsh provider");

    db.lock()
        .upsert_workspace(
            &WorkspaceConfig {
                id: workspace_id.clone(),
                name: "DSH Workspace".to_string(),
                root_path: cwd.clone(),
                additional_dirs: Vec::new(),
                trust_policy: None,
                default_provider_id: Some(ProviderId::from("dsh")),
                temporary: false,
                created_at_ms: 1,
                updated_at_ms: 1,
            },
            None,
        )
        .expect("insert workspace");

    let connector = Arc::new(FakeDshConnector { state });
    let pool = DshProcessPool::with_options(connector, idle_shutdown, Duration::from_secs(10));
    let factory = Arc::new(DefaultAgentClientFactory::with_dsh_pool(Arc::clone(&pool)));

    let mut config = AppRuntimeConfig::new(db, blobs, html_renders);

    config.coalesce_ms = 5;
    config.client_factory = Some(factory);

    let runtime = AppRuntime::start(config).await.expect("start runtime");

    (dir, workspace_id, cwd, pool, runtime)
}

async fn wait_for_phase(chat: &Arc<ActiveChat>, target: ChatPhase, limit: Duration) {
    let deadline = Instant::now() + limit;

    while Instant::now() < deadline {
        if chat.phase() == target {
            return;
        }

        sleep(Duration::from_millis(10)).await;
    }

    panic!(
        "timed out waiting for phase {target:?}, last phase={:?}",
        chat.phase()
    );
}

async fn wait_for_turns(chat: &Arc<ActiveChat>, expected: usize, limit: Duration) {
    let deadline = Instant::now() + limit;

    while Instant::now() < deadline {
        let (snap, _) = chat.attach(None);

        let count = snap
            .items
            .iter()
            .filter(|item| matches!(item, TranscriptItem::TurnStatus(_)))
            .count();

        if count >= expected {
            return;
        }

        sleep(Duration::from_millis(10)).await;
    }

    panic!("timed out waiting for {expected} completed turns");
}

#[test]
fn dsh_patch_yaml_and_http_ws_primitives() {
    // Official RFC 6455 Section 1.3 Sec-WebSocket-Accept vector.
    assert_eq!(
        tokio_tungstenite::tungstenite::handshake::derive_accept_key(b"dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );

    assert_eq!(
        parse_dsh_launch_url_line("  dsh web: http://127.0.0.1:41234/?token=abc123  "),
        Some("http://127.0.0.1:41234/?token=abc123".to_string())
    );
    assert_eq!(parse_dsh_launch_url_line("starting dsh..."), None);

    let parsed = parse_http_url("http://127.0.0.1:41234/?token=abc").expect("parse url");

    assert_eq!(parsed.host_port, "127.0.0.1:41234");
    assert_eq!(parsed.base_url, "http://127.0.0.1:41234");
    assert_eq!(parsed.path_and_query, "/?token=abc");

    let cli_args = build_dsh_web_cli_args(None, &["--verbose".to_string()]);

    assert!(cli_args.windows(2).any(|w| w == ["--profile", "web"]));
    assert!(cli_args.contains(&"--no-open".to_string()));
    assert!(cli_args.contains(&"--verbose".to_string()));

    let servers = vec![
        McpServerConfig {
            id: McpServerId::from("srv-1"),
            name: "niumadev".to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            transport: McpTransportConfig::Http {
                url: "http://127.0.0.1:9000/mcp".to_string(),
                headers: vec![McpKeyValueEntry {
                    name: "Authorization".to_string(),
                    value: "Bearer super-secret-value".to_string(),
                }],
            },
            updated_at_ms: 1,
        },
        McpServerConfig {
            id: McpServerId::from("srv-2"),
            name: "local_tools".to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            transport: McpTransportConfig::Stdio {
                command: "node".to_string(),
                args: vec!["tool.js".to_string()],
                env: vec![McpKeyValueEntry {
                    name: "API_TOKEN".to_string(),
                    value: "raw-stdio-secret".to_string(),
                }],
            },
            updated_at_ms: 1,
        },
    ];

    let spec = build_dsh_patch_spec(&servers);

    assert!(spec.yaml.contains("surfaceContext: false"));
    assert!(spec.yaml.contains("transport: streamable-http"));
    assert!(spec.yaml.contains("transport: stdio"));
    assert!(!spec.yaml.contains("super-secret-value"));
    assert!(!spec.yaml.contains("raw-stdio-secret"));
    assert!(
        spec.extra_env
            .values()
            .any(|v| v == "Bearer super-secret-value")
    );
    assert!(spec.extra_env.values().any(|v| v == "raw-stdio-secret"));
    assert!(!spec.mcp_fingerprint.is_empty());
    assert_eq!(spec.mcp_fingerprint, compute_dsh_mcp_fingerprint(&servers));
}

#[tokio::test]
async fn dsh_pool_multiplexes_sessions_dedups_cold_start_and_isolates_streams() {
    let state = FakeDshState::new(Duration::from_millis(35));

    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider = make_dsh_provider("dsh", "/tmp/dsh-home", true, Vec::new());

    let (r1, r2, r3) = tokio::join!(
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("DSH A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        }),
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("DSH B".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        }),
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("DSH C".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        }),
    );

    let chat_a = r1.expect("chat A");
    let chat_b = r2.expect("chat B");
    let chat_c = r3.expect("chat C");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(state.auth_exchanges.load(Ordering::SeqCst), 1);
    assert_eq!(state.ws_connections.load(Ordering::SeqCst), 1);
    assert_eq!(pool.pool_size(), 1);

    let (snap_a, _) = chat_a.attach(None);

    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| opt.id == "mode")
    );
    assert!(snap_a.slots.config_options.iter().any(|opt| {
        opt.id == "model" && opt.current_value == "deepseek-official/deepseek-reasoner"
    }));
    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "thought_level" && opt.current_value == "medium" })
    );
    assert!(
        snap_a
            .slots
            .commands
            .iter()
            .any(|cmd| cmd.name == "compact" && cmd.kind == SlashCommandKind::Command)
    );
    assert!(
        snap_a
            .slots
            .commands
            .iter()
            .any(|cmd| cmd.name == "review-skill" && cmd.kind == SlashCommandKind::Skill)
    );

    runtime
        .submit_prompt(
            &chat_a.chat_id(),
            "run_full_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit A");

    runtime
        .submit_prompt(
            &chat_b.chat_id(),
            "only_for_b".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit B");

    wait_for_turns(&chat_a, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_a, ChatPhase::Ready, Duration::from_secs(5)).await;
    wait_for_turns(&chat_b, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_b, ChatPhase::Ready, Duration::from_secs(5)).await;

    // Auto-Pong replied to server Ping.
    assert!(state.pong_count.load(Ordering::SeqCst) >= 1);

    let (final_a, _) = chat_a.attach(None);
    let (final_b, _) = chat_b.attach(None);

    let assistant_a: String = final_a
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert_eq!(assistant_a, "Session A complete.");

    let thought_a: String = final_a
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Thought(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();

    assert_eq!(thought_a, "Checking workspace files");

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "bash" && tc.status == ToolCallStatus::Completed && tc.exit_code == Some(0)
        }
        _ => false,
    }));

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "edit"
                && tc.diffs.as_ref().is_some_and(|diffs| {
                    diffs.len() == 1
                        && diffs[0].path == "src/lib.rs"
                        && diffs[0].old_text.is_none()
                        && diffs[0].new_text.is_empty()
                        && diffs[0].precomputed.as_ref().is_some_and(|pre| {
                            pre.added == 1
                                && pre.deleted == 1
                                && pre
                                    .hunks
                                    .iter()
                                    .flat_map(|h| h.lines.iter())
                                    .any(|line| line == "+fn updated() {}")
                        })
                })
        }
        _ => false,
    }));

    assert_eq!(final_a.slots.plan.len(), 2);
    assert_eq!(
        final_a
            .slots
            .usage
            .map(|u| (u.used_tokens, u.window_tokens)),
        Some((12_500, 128_000))
    );
    assert!(
        final_a
            .slots
            .background_tasks
            .as_ref()
            .is_some_and(|tasks| tasks
                .iter()
                .any(|t| t.status == BackgroundTaskStatus::Running))
    );

    let assistant_b: String = final_b
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => Some(msg.text.as_str()),
            _ => None,
        })
        .collect();

    assert!(assistant_b.contains("only_for_b"));
    assert!(!assistant_b.contains("Session A"));

    // Verify list_chats filters out subagents, plus fork and hibernate/resume.
    let shared = pool
        .servers_for_provider(&provider.id)
        .into_iter()
        .next()
        .expect("pooled dsh server");

    let (probe, _probe_rx) = DshClient::new(shared);

    probe.initialize().await.expect("probe init");

    let listed = probe
        .list_chats(Some(cwd.clone()))
        .await
        .expect("list chats");

    assert_eq!(listed.len(), 3);
    assert!(
        listed
            .iter()
            .all(|c| c.external_chat_id.as_str() != "dsh-subagent-hidden")
    );

    probe.close().await;

    let forked = runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat_a.chat_id(),
            provider: provider.clone(),
            max_seq_inclusive: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("fork chat");

    assert_ne!(forked.chat_id(), chat_a.chat_id());

    runtime.hibernate_chat(&chat_c.chat_id()).await;

    let resumed = runtime
        .resume_chat(ResumeChatRequest {
            chat_id: chat_c.chat_id(),
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("resume chat");

    assert_eq!(resumed.chat_id(), chat_c.chat_id());
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    runtime.shutdown().await;
}

#[tokio::test]
async fn dsh_single_chat_close_isolation_idle_teardown_and_crash_reconnect() {
    let state = FakeDshState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_millis(90)).await;

    let provider = make_dsh_provider("dsh", "/tmp/dsh-idle", true, Vec::new());

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create A");

    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("B".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create B");

    let shared_server = pool
        .servers_for_provider(&provider.id)
        .into_iter()
        .next()
        .expect("pooled dsh server");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(shared_server.active_subscriber_count(), 2);

    // Closing Chat A cancels its follow stream without terminating shared server or Chat B.
    runtime.close_chat(&chat_a.chat_id()).await;

    assert_eq!(shared_server.active_subscriber_count(), 1);
    assert!(shared_server.is_running());

    runtime
        .submit_prompt(
            &chat_b.chat_id(),
            "still_alive".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit B");

    wait_for_turns(&chat_b, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_b, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    // Closing last subscriber triggers idle teardown.
    runtime.close_chat(&chat_b.chat_id()).await;

    let deadline = Instant::now() + Duration::from_secs(2);

    while shared_server.is_running() && Instant::now() < deadline {
        sleep(Duration::from_millis(15)).await;
    }

    assert!(
        !shared_server.is_running(),
        "expected shared DSH server to tear down after idle timeout"
    );

    // Opening Chat C transparently spawns a fresh DSH web server.
    let chat_c = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("C".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create C");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    assert!(shared_server.is_running());

    // Dropping the WebSocket broadcasts disconnect to Chat C and clears state for reconnect.
    state.trigger_latest_ws_crash();

    wait_for_phase(&chat_c, ChatPhase::Error, Duration::from_secs(5)).await;

    let chat_d = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("D".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create D");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 3);

    runtime
        .submit_prompt(
            &chat_d.chat_id(),
            "after_reconnect".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit D");

    wait_for_turns(&chat_d, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_d, ChatPhase::Ready, Duration::from_secs(5)).await;

    runtime.shutdown().await;

    assert!(!shared_server.is_running());
}

#[tokio::test]
async fn dsh_waterfall_approvals_questions_cancel_slash_cmd_and_auth_error() {
    let state = FakeDshState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider = make_dsh_provider("dsh", "/tmp/dsh-interactive", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("Interactive".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    // 1. Waterfall approval + user question + server-side waterfall cancellation.
    runtime
        .submit_prompt(
            &chat_id,
            "interactive_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit interactive");

    let perm_id = wait_for_permission(&chat).await;

    runtime
        .respond_permission(
            &chat_id,
            &perm_id,
            PermissionDecision::Selected {
                option_id: "allow-once".to_string(),
            },
        )
        .expect("respond approval");

    let q_id = wait_for_question(&chat).await;

    let mut answers = BTreeMap::new();

    answers.insert("plan_choice".to_string(), json!("opt_0"));

    runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .expect("respond question");

    wait_for_turns(&chat, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(
        !state
            .waterfall_results
            .lock()
            .contains_key("wf-cancelled-1")
    );

    // 2. Registered /compact slash command executes via commands/execute and emits ContextCompacted.
    runtime
        .submit_prompt(&chat_id, "/compact".to_string(), Vec::new(), Vec::new())
        .expect("submit slash command");

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(
        state
            .executed_commands
            .lock()
            .iter()
            .any(|cmd| cmd == "/compact")
    );

    let (after_cmd, _) = chat.attach(None);

    assert!(after_cmd.items.iter().any(|item| matches!(
        item,
        TranscriptItem::Notice(notice)
            if notice.turn == 2
                && notice.notice_kind == NoticeKind::ContextCompacted
                && notice.message == "ok"
    )));
    assert!(!after_cmd.items.iter().any(|item| matches!(
        item,
        TranscriptItem::AssistantMessage(msg) if msg.turn == 2
    )));

    // 2a. Non-compact registered slash commands still emit their output as assistant text.
    runtime
        .submit_prompt(&chat_id, "/status".to_string(), Vec::new(), Vec::new())
        .expect("submit non-compact slash command");

    wait_for_turns(&chat, 3, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    let (after_status, _) = chat.attach(None);

    assert!(after_status.items.iter().any(|item| matches!(
        item,
        TranscriptItem::AssistantMessage(msg) if msg.turn == 3 && msg.text == "ok"
    )));

    // 2b. DSH skills must route through session/prompt instead of commands/execute.
    runtime
        .submit_prompt(
            &chat_id,
            "/review-skill check diff".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit skill prompt");

    wait_for_turns(&chat, 4, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(
        !state
            .executed_commands
            .lock()
            .iter()
            .any(|cmd| cmd.starts_with("/review-skill"))
    );

    // 3. Interrupt turn and pause queued prompt.
    runtime
        .submit_prompt(&chat_id, "slow_turn".to_string(), Vec::new(), Vec::new())
        .expect("submit slow turn");

    let wait_deadline = Instant::now() + Duration::from_secs(3);

    while Instant::now() < wait_deadline {
        let (snap, _) = chat.attach(None);

        if snap.items.iter().any(|item| match item {
            TranscriptItem::AssistantMessage(msg) => msg.text.contains("Running slow DSH"),
            _ => false,
        }) {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    runtime
        .submit_prompt(
            &chat_id,
            "queued_followup".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("queue followup");

    runtime.cancel_turn(&chat_id).await.expect("cancel turn");

    wait_for_turns(&chat, 5, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(!state.cancelled_sessions.lock().is_empty());

    let (after_cancel, _) = chat.attach(None);

    assert_eq!(
        after_cancel
            .slots
            .queued_prompts
            .as_ref()
            .map_or(0, Vec::len),
        1
    );
    assert_eq!(
        after_cancel.slots.queue_paused_reason,
        Some(QueuePauseReason::Cancelled)
    );
    assert!(after_cancel.items.iter().any(|item| matches!(
        item,
        TranscriptItem::TurnStatus(status) if status.status == TurnOutcome::Cancelled
    )));

    // 4. Auth failure transitions to AuthRequired.
    runtime
        .submit_prompt(&chat_id, "auth_fail".to_string(), Vec::new(), Vec::new())
        .expect("submit auth fail");

    wait_for_phase(&chat, ChatPhase::AuthRequired, Duration::from_secs(5)).await;

    runtime.shutdown().await;
}

#[tokio::test]
async fn dsh_config_mutations_not_found_resume_and_pool_key_isolation() {
    let state = FakeDshState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider_a = make_dsh_provider("dsh-a", "/tmp/dsh-home-a", false, Vec::new());

    let provider_b = make_dsh_provider(
        "dsh-b",
        "/tmp/dsh-home-b",
        true,
        vec![ProviderEnvVar {
            id: "env-dsh".to_string(),
            name: "DSH_PROFILE_TAG".to_string(),
            value: "alt".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        }],
    );

    runtime.upsert_provider(&provider_a).expect("seed dsh-a");
    runtime.upsert_provider(&provider_b).expect("seed dsh-b");

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider_a.clone(),
            cwd: cwd.clone(),
            title: Some("Restricted".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create A");

    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider_b,
            cwd: cwd.clone(),
            title: Some("Alt".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create B");

    assert_eq!(pool.pool_size(), 2);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);

    let chat_a_id = chat_a.chat_id();

    // Bypass mode is enabled by default even for legacy configs with allow_bypass_permissions = false.
    runtime
        .set_mode(&chat_a_id, "danger-full-access".to_string())
        .await
        .expect("danger-full-access should succeed by default");

    assert!(
        chat_a
            .config_options()
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "danger-full-access")
    );

    let custom_err = runtime
        .set_mode(&chat_a_id, "custom".to_string())
        .await
        .expect_err("custom mode cannot be selected directly");

    assert_eq!(custom_err.code(), DomainErrorCode::InvalidRequest);

    // Switch to plan, then to read-only (must emit /plan, /plan off, /permission read-only).
    runtime
        .set_mode(&chat_a_id, "plan".to_string())
        .await
        .expect("enter plan");

    runtime
        .set_mode(&chat_a_id, "read-only".to_string())
        .await
        .expect("leave plan to read-only");

    let cmds = state.executed_commands.lock().clone();

    assert!(cmds.iter().any(|c| c == "/plan"));
    assert!(cmds.iter().any(|c| c == "/plan off"));
    assert!(cmds.iter().any(|c| c == "/permission read-only"));

    // Concurrent model + effort updates serialize cleanly, and a rejected update keeps committed state.
    let (m_res, e_res) = tokio::join!(
        runtime.set_config_option(
            &chat_a_id,
            "model".to_string(),
            "deepseek-official/deepseek-reasoner".to_string(),
        ),
        runtime.set_config_option(&chat_a_id, "thought_level".to_string(), "high".to_string()),
    );

    m_res.expect("set model");
    e_res.expect("set effort");

    *state.reject_next_model.lock() = Some("deepseek-chat".to_string());

    let reject_err = runtime
        .set_config_option(
            &chat_a_id,
            "model".to_string(),
            "deepseek-official/deepseek-chat".to_string(),
        )
        .await
        .expect_err("rejected model must error");

    assert_eq!(reject_err.code(), DomainErrorCode::InvalidRequest);

    let (snap, _) = chat_a.attach(None);

    assert!(snap.slots.config_options.iter().any(|opt| {
        opt.id == "model" && opt.current_value == "deepseek-official/deepseek-reasoner"
    }));
    assert!(
        snap.slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "thought_level" && opt.current_value == "high" })
    );

    // Resuming a non-existent session returns NotFound without harming the shared server.
    let shared_a = pool
        .servers_for_provider(&provider_a.id)
        .into_iter()
        .next()
        .expect("pooled dsh server A");

    let (probe, _rx) = DshClient::new(Arc::clone(&shared_a));

    probe.initialize().await.expect("probe init");

    let nf_err = probe
        .resume_chat(
            ExternalChatId::from("missing-session"),
            cwd,
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect_err("missing session should return not found");

    assert_eq!(nf_err.code(), DomainErrorCode::NotFound);
    assert!(shared_a.is_running());

    probe.close().await;

    assert_ne!(chat_a.chat_id(), chat_b.chat_id());

    runtime.shutdown().await;

    assert_eq!(pool.pool_size(), 0);
}

#[tokio::test]
async fn dsh_forwards_mcp_servers_to_pool_and_isolates_by_fingerprint() {
    let state = FakeDshState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider = make_dsh_provider("dsh", "/tmp/dsh-mcp", true, Vec::new());

    let user_stdio = McpServerConfig {
        id: McpServerId::from("mcp-stdio"),
        name: "docs_stdio".to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        transport: McpTransportConfig::Stdio {
            command: "node".to_string(),
            args: vec!["server.js".to_string()],
            env: vec![McpKeyValueEntry {
                name: "DOCS_KEY".to_string(),
                value: "secret-docs-token".to_string(),
            }],
        },
        updated_at_ms: 1,
    };

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("MCP A".to_string()),
            mcp_servers: vec![user_stdio.clone()],
            allow_html_file_read: false,
        })
        .await
        .expect("create A");

    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("MCP B".to_string()),
            mcp_servers: vec![user_stdio.clone()],
            allow_html_file_read: false,
        })
        .await
        .expect("create B");

    assert_eq!(pool.pool_size(), 1);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    let first_cfg = state
        .captured_configs
        .lock()
        .first()
        .cloned()
        .expect("captured first DSH server config");

    assert!(!first_cfg.key.mcp_fingerprint.is_empty());
    assert_eq!(
        first_cfg.key.mcp_fingerprint,
        compute_dsh_mcp_fingerprint(&first_cfg.mcp_servers)
    );
    assert!(
        first_cfg
            .mcp_servers
            .iter()
            .any(|srv| srv.name == HTML_RENDER_MCP_SERVER_NAME)
    );
    assert!(
        first_cfg
            .mcp_servers
            .iter()
            .any(|srv| srv.name == "docs_stdio")
    );

    let patch = build_dsh_patch_spec(&first_cfg.mcp_servers);

    assert!(patch.yaml.contains(HTML_RENDER_MCP_SERVER_NAME));
    assert!(patch.yaml.contains("docs_stdio"));
    assert!(!patch.yaml.contains("secret-docs-token"));

    // Closing one sibling chat keeps the shared built-in MCP token valid for remaining chats.
    let (builtin_url, builtin_token) = first_cfg
        .mcp_servers
        .iter()
        .find_map(|srv| {
            if srv.name != HTML_RENDER_MCP_SERVER_NAME {
                return None;
            }

            let McpTransportConfig::Http { url, headers } = &srv.transport else {
                return None;
            };

            let token = headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("authorization"))?
                .value
                .strip_prefix("Bearer ")?
                .to_string();

            Some((url.clone(), token))
        })
        .expect("built-in HTTP MCP config");

    runtime.close_chat(&chat_a.chat_id()).await;

    let ping = post_mcp_loopback_request(
        &builtin_url,
        &builtin_token,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping", "params": {} }),
    )
    .await
    .expect("shared built-in MCP grant remains authorized after closing sibling chat");

    assert!(ping.get("result").is_some());

    // Changing user MCP servers spawns a distinct pooled DSH server with a new fingerprint.
    let extra_http = McpServerConfig {
        id: McpServerId::from("mcp-http"),
        name: "metrics_http".to_string(),
        scope: McpServerScope::Workspace,
        workspace_id: Some(workspace_id.clone()),
        enabled: true,
        transport: McpTransportConfig::Http {
            url: "http://127.0.0.1:19999/mcp".to_string(),
            headers: Vec::new(),
        },
        updated_at_ms: 2,
    };

    let _chat_c = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("MCP C".to_string()),
            mcp_servers: vec![user_stdio, extra_http],
            allow_html_file_read: false,
        })
        .await
        .expect("create C");

    assert_eq!(pool.pool_size(), 2);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);

    let configs = state.captured_configs.lock().clone();

    assert_eq!(configs.len(), 2);
    assert_ne!(
        configs[0].key.mcp_fingerprint,
        configs[1].key.mcp_fingerprint
    );
    assert!(
        configs[1]
            .mcp_servers
            .iter()
            .any(|srv| srv.name == "metrics_http")
    );

    assert!(chat_b.is_live());

    runtime.shutdown().await;
}

#[tokio::test]
async fn dsh_session_title_projection_updates_and_syncs_manual_rename() {
    let state = FakeDshState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_dsh_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider = make_dsh_provider("dsh", "/tmp/dsh-title", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider.clone(),
            cwd,
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create untitled DSH chat");

    let chat_id = chat.chat_id();

    let record = runtime
        .get_chat(&chat_id)
        .expect("get record")
        .expect("chat record");

    let external_sid = record.external_chat_id.as_str().to_string();

    assert_eq!(chat.attach(None).0.slots.title, "");

    // 1. Live projection update pushes DeepSeek Harness's generated title.
    let instance = state
        .instances
        .lock()
        .last()
        .cloned()
        .expect("fake DSH instance");

    let ctrl_id = instance
        .control_stream_id
        .lock()
        .clone()
        .expect("control stream id");

    instance.send_mux_item(
        &ctrl_id,
        json!({
            "type": "projection",
            "sessionId": external_sid,
            "seq": 11,
            "changes": [{
                "key": "sessionTitle",
                "val": { "title": "Refactor DSH Transport" }
            }]
        }),
    );

    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline {
        if chat.attach(None).0.slots.title == "Refactor DSH Transport" {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(chat.attach(None).0.slots.title, "Refactor DSH Transport");

    let stored = runtime
        .get_chat(&chat_id)
        .expect("read record")
        .expect("stored");

    assert_eq!(stored.title, "Refactor DSH Transport");
    assert_eq!(stored.custom_title, None);

    // 2. Manual user rename forwards session/rename to DSH and locks via custom_title.
    runtime
        .rename_chat(&chat_id, Some("Pinned DSH Chat"))
        .expect("rename DSH chat");

    let rename_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < rename_deadline {
        if !state.rename_requests.lock().is_empty() {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        state.rename_requests.lock().as_slice(),
        &[(external_sid.clone(), "Pinned DSH Chat".to_string())]
    );

    instance.send_mux_item(
        &ctrl_id,
        json!({
            "type": "projection",
            "sessionId": external_sid,
            "seq": 12,
            "changes": [{
                "key": "title",
                "val": "Overwritten By Harness"
            }]
        }),
    );

    sleep(Duration::from_millis(80)).await;

    assert_eq!(chat.attach(None).0.slots.title, "Pinned DSH Chat");

    let locked_record = runtime
        .get_chat(&chat_id)
        .expect("read locked record")
        .expect("record");

    assert_eq!(locked_record.title, "Overwritten By Harness");
    assert_eq!(
        locked_record.custom_title.as_deref(),
        Some("Pinned DSH Chat")
    );
    assert_eq!(locked_record.effective_title(), "Pinned DSH Chat");

    // 3. Follow snapshot includes initial sessionTitle on resume for an unlocked chat.
    let chat2 = runtime
        .create_chat(CreateChatRequest {
            workspace_id: stored.workspace_id.clone(),
            provider: provider.clone(),
            cwd: stored.cwd.clone(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("create second DSH chat");

    let chat2_id = chat2.chat_id();

    let chat2_sid = runtime
        .get_chat(&chat2_id)
        .expect("read chat2")
        .expect("chat2 record")
        .external_chat_id
        .as_str()
        .to_string();

    runtime.hibernate_chat(&chat2_id).await;

    state
        .snapshot_titles
        .lock()
        .insert(chat2_sid, "Snapshot Restored Title".to_string());

    let resumed = runtime
        .resume_chat(ResumeChatRequest {
            chat_id: chat2_id.clone(),
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("resume chat2");

    let snap_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < snap_deadline {
        if resumed.attach(None).0.slots.title == "Snapshot Restored Title" {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        resumed.attach(None).0.slots.title,
        "Snapshot Restored Title"
    );

    runtime.shutdown().await;
}

async fn wait_for_permission(chat: &Arc<ActiveChat>) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline {
        let (snap, _) = chat.attach(None);

        if let Some(prompt) = snap.slots.pending_permissions.first() {
            return prompt.permission_request_id.clone();
        }

        sleep(Duration::from_millis(10)).await;
    }

    panic!("timed out waiting for pending permission prompt");
}

async fn wait_for_question(chat: &Arc<ActiveChat>) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline {
        let (snap, _) = chat.attach(None);

        if let Some(prompt) = snap
            .slots
            .pending_questions
            .as_ref()
            .and_then(|list| list.first())
        {
            return prompt.question_request_id.clone();
        }

        sleep(Duration::from_millis(10)).await;
    }

    panic!("timed out waiting for pending question prompt");
}
