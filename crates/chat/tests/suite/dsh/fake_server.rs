use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nmd_chat::agent_client::BoxFuture;
use nmd_chat::dsh::{DshBackendHandle, DshServerConfig, DshServerConnector};
use nmd_chat::error::ChatError;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;

const TEST_COOKIE: &str = "dsh-auth-test=secret-token-42";

enum FakeWsOutbound {
    Text(String),
    FragmentedText(Vec<u8>, Vec<u8>),
    Ping(Vec<u8>),
    DropConnection,
}

pub(super) struct FakeDshServerInstance {
    ws_tx: Mutex<Option<mpsc::UnboundedSender<FakeWsOutbound>>>,
    pub(super) events_stream_id: Mutex<Option<String>>,
    pub(super) control_stream_id: Mutex<Option<String>>,
    pub(super) follow_streams: Mutex<HashMap<String, String>>,
    pub(super) accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl FakeDshServerInstance {
    pub(super) fn send_mux_item(&self, stream_id: &str, value: Value) {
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

    pub(super) fn send_ping(&self, data: Vec<u8>) {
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

pub(super) struct FakeDshState {
    pub(super) connect_delay: Duration,
    pub(super) spawn_count: AtomicUsize,
    pub(super) auth_exchanges: AtomicUsize,
    pub(super) ws_connections: AtomicUsize,
    pub(super) pong_count: AtomicUsize,
    pub(super) next_session_num: AtomicUsize,
    pub(super) next_turn_num: AtomicUsize,
    pub(super) cancelled_streams: Mutex<Vec<String>>,
    pub(super) cancelled_sessions: Mutex<Vec<String>>,
    pub(super) executed_commands: Mutex<Vec<String>>,
    pub(super) rename_requests: Mutex<Vec<(String, String)>>,
    pub(super) snapshot_titles: Mutex<HashMap<String, String>>,
    pub(super) reject_next_model: Mutex<Option<String>>,
    pub(super) waterfall_results: Mutex<HashMap<String, Value>>,
    pub(super) waterfall_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    pub(super) turn_cancel_waiters: Mutex<HashMap<String, oneshot::Sender<()>>>,
    pub(super) sessions: Mutex<Vec<Value>>,
    pub(super) instances: Mutex<Vec<Arc<FakeDshServerInstance>>>,
    pub(super) captured_configs: Mutex<Vec<DshServerConfig>>,
}

impl FakeDshState {
    pub(super) fn new(connect_delay: Duration) -> Arc<Self> {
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

    pub(super) fn trigger_latest_ws_crash(&self) {
        if let Some(inst) = self.instances.lock().last().cloned() {
            inst.crash_ws();
        }
    }
}

pub(super) struct FakeDshConnector {
    pub(super) state: Arc<FakeDshState>,
}

impl DshServerConnector for FakeDshConnector {
    fn connect(
        &self,
        config: &DshServerConfig,
    ) -> BoxFuture<'_, Result<DshBackendHandle, ChatError>> {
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
                .map_err(|err| ChatError::internal(format!("bind fake DSH server: {err}")))?;
            let addr = listener
                .local_addr()
                .map_err(|err| ChatError::internal(format!("local_addr: {err}")))?;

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

        let accept = derive_accept_key(ws_key.as_bytes());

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
                    { "value": "read-only", "name": "read-only" },
                    { "value": "workspace-write", "name": "workspace-write" },
                    { "value": "danger-full-access", "name": "danger-full-access" },
                    { "value": "auto", "name": "auto" }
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
            let msg_seq = turn_num * 100 + 10;

            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "assistant-stream",
                    "frame": {
                        "type": "start",
                        "attemptId": "att-1",
                        "revision": 1,
                        "startedAfterSeq": msg_seq - 1,
                        "turn": turn_num,
                        "step": 1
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
                        "revision": 2,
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
                        "revision": 3,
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
                        "revision": 4,
                        "index": 2,
                        "time": 1003,
                        "chunk": { "type": "text-delta", "text": "complete." }
                    }
                }),
            );

            // Real DSH commits and enqueues the durable assistant/message BEFORE emitting the
            // terminal assistant-stream `end` frame; it must NOT duplicate streamed reasoning/text.
            instance.send_mux_item(
                &follow_id,
                json!({
                    "type": "event",
                    "event": {
                        "type": "assistant/message",
                        "seq": msg_seq,
                        "time": 1004,
                        "surfaceOp": "append",
                        "data": {
                            "turn": turn_num,
                            "step": 1,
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
                    "type": "assistant-stream",
                    "frame": {
                        "type": "end",
                        "attemptId": "att-1",
                        "revision": 5,
                        "index": 3,
                        "outcome": {
                            "kind": "committed",
                            "eventType": "assistant/message",
                            "seq": msg_seq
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
