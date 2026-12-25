use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use nmd_chat::agent_client::BoxFuture;
use nmd_chat::codex::{CodexServerConfig, CodexServerConnector, ConnectedCodexServer};
use nmd_chat::error::ChatError;
use nmd_chat::stdio_transport::StdioLineTransport;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, duplex, split};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};

struct FakeCodexServerControl {
    crash_tx: Option<oneshot::Sender<()>>,
}

pub(super) struct FakeCodexState {
    pub(super) spawn_count: AtomicUsize,
    pub(super) initialize_count: AtomicUsize,
    pub(super) connect_delay: Duration,
    pub(super) next_thread_num: AtomicUsize,
    pub(super) next_turn_num: AtomicUsize,
    pub(super) interrupts: Mutex<Vec<(String, String)>>,
    pub(super) settings_updates: Mutex<Vec<Value>>,
    pub(super) reject_next_settings_model: Mutex<Option<String>>,
    pub(super) server_replies: Mutex<HashMap<String, Value>>,
    pub(super) reply_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    pub(super) turn_interrupt_waiters: Mutex<HashMap<String, oneshot::Sender<()>>>,
    controls: Mutex<Vec<FakeCodexServerControl>>,
    pub(super) threads: Mutex<Vec<Value>>,
    pub(super) reject_thread_revert: Mutex<bool>,
    pub(super) revert_requests: Mutex<Vec<(String, String)>>,
    pub(super) rollback_requests: Mutex<Vec<(String, usize)>>,
    pub(super) skills_response: Mutex<Option<Value>>,
    pub(super) turn_inputs: Mutex<Vec<Value>>,
    pub(super) turn_start_params: Mutex<Vec<Value>>,
    pub(super) turn_steer_params: Mutex<Vec<Value>>,
    pub(super) reject_next_steer_error: Mutex<Option<String>>,
    pub(super) delay_steer_ack: AtomicBool,
    pub(super) turn_steer_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    pub(super) thread_start_params: Mutex<Vec<Value>>,
    pub(super) thread_resume_params: Mutex<Vec<Value>>,
    pub(super) thread_fork_params: Mutex<Vec<Value>>,
    pub(super) thread_name_sets: Mutex<Vec<(String, String)>>,
    pub(super) unsubscribed_threads: Mutex<Vec<String>>,
    pub(super) resume_thread_names: Mutex<HashMap<String, String>>,
    pub(super) generated_title_output: Mutex<String>,
    pub(super) server_out_txs: Mutex<Vec<mpsc::UnboundedSender<String>>>,
}

impl FakeCodexState {
    pub(super) fn new(connect_delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            spawn_count: AtomicUsize::new(0),
            initialize_count: AtomicUsize::new(0),
            connect_delay,
            next_thread_num: AtomicUsize::new(1),
            next_turn_num: AtomicUsize::new(1),
            interrupts: Mutex::new(Vec::new()),
            settings_updates: Mutex::new(Vec::new()),
            reject_next_settings_model: Mutex::new(None),
            server_replies: Mutex::new(HashMap::new()),
            reply_waiters: Mutex::new(HashMap::new()),
            turn_interrupt_waiters: Mutex::new(HashMap::new()),
            controls: Mutex::new(Vec::new()),
            threads: Mutex::new(Vec::new()),
            reject_thread_revert: Mutex::new(false),
            revert_requests: Mutex::new(Vec::new()),
            rollback_requests: Mutex::new(Vec::new()),
            skills_response: Mutex::new(None),
            turn_inputs: Mutex::new(Vec::new()),
            turn_start_params: Mutex::new(Vec::new()),
            turn_steer_params: Mutex::new(Vec::new()),
            reject_next_steer_error: Mutex::new(None),
            delay_steer_ack: AtomicBool::new(false),
            turn_steer_waiters: Mutex::new(HashMap::new()),
            thread_start_params: Mutex::new(Vec::new()),
            thread_resume_params: Mutex::new(Vec::new()),
            thread_fork_params: Mutex::new(Vec::new()),
            thread_name_sets: Mutex::new(Vec::new()),
            unsubscribed_threads: Mutex::new(Vec::new()),
            resume_thread_names: Mutex::new(HashMap::new()),
            generated_title_output: Mutex::new(
                json!({ "title": "Investigate auth crash" }).to_string(),
            ),
            server_out_txs: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn send_latest_notification(&self, method: &str, params: Value) {
        if let Some(tx) = self.server_out_txs.lock().last().cloned() {
            send_rpc_notification(&tx, method, params);
        }
    }

    pub(super) fn trigger_latest_crash(&self) {
        if let Some(mut ctrl) = self.controls.lock().pop()
            && let Some(tx) = ctrl.crash_tx.take()
        {
            let _ = tx.send(());
        }
    }
}

pub(super) struct FakeCodexConnector {
    pub(super) state: Arc<FakeCodexState>,
}

impl CodexServerConnector for FakeCodexConnector {
    fn connect(
        &self,
        config: &CodexServerConfig,
    ) -> BoxFuture<'_, Result<ConnectedCodexServer, ChatError>> {
        let state = Arc::clone(&self.state);
        let transport_config = config.transport_config;

        Box::pin(async move {
            if !state.connect_delay.is_zero() {
                sleep(state.connect_delay).await;
            }

            state.spawn_count.fetch_add(1, Ordering::SeqCst);
            let (client_stream, server_stream) = duplex(512 * 1024);
            let (client_read, client_write) = split(client_stream);
            let (server_read, server_write) = split(server_stream);

            let (crash_tx, crash_rx) = oneshot::channel();
            state.controls.lock().push(FakeCodexServerControl {
                crash_tx: Some(crash_tx),
            });
            spawn_fake_codex_server(server_read, server_write, state, crash_rx);
            let (transport, incoming_rx) =
                StdioLineTransport::start(client_read, client_write, transport_config);

            Ok(ConnectedCodexServer {
                transport,
                incoming_rx,
                process: None,
            })
        })
    }
}

fn spawn_fake_codex_server<R, W>(
    read_half: R,
    mut write_half: W,
    state: Arc<FakeCodexState>,
    mut crash_rx: oneshot::Receiver<()>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    state.server_out_txs.lock().push(out_tx.clone());

    let writer_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut crash_rx => {
                    let _ = write_half.shutdown().await;
                    break;
                }

                maybe_line = out_rx.recv() => {
                    let Some(line) = maybe_line else {
                        break;
                    };
                    if write_half.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                    if write_half.write_all(b"\n").await.is_err() {
                        break;
                    }
                    if write_half.flush().await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    tokio::spawn(async move {
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();

        loop {
            line.clear();

            let Ok(bytes) = reader.read_line(&mut line).await else {
                break;
            };
            if bytes == 0 {
                break;
            }

            let trimmed = line.trim();

            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            if msg.get("method").is_none()
                && let Some(id_val) = msg.get("id")
            {
                let key = id_val.to_string();
                let payload = msg.get("result").cloned().unwrap_or(Value::Null);
                state
                    .server_replies
                    .lock()
                    .insert(key.clone(), payload.clone());

                if let Some(waiter) = state.reply_waiters.lock().remove(&key) {
                    let _ = waiter.send(payload);
                }

                continue;
            }

            let method = msg
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();

            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);

            match method.as_str() {
                "initialize" => {
                    state.initialize_count.fetch_add(1, Ordering::SeqCst);

                    if let Some(req_id) = id {
                        send_rpc_ok(
                            &out_tx,
                            req_id,
                            json!({ "userAgent": "codex/0.48.0 (darwin)" }),
                        );
                    }
                }
                "initialized" => {}
                "model/list" => {
                    if let Some(req_id) = id {
                        send_rpc_ok(
                            &out_tx,
                            req_id,
                            json!({
                                "data": [
                                    {
                                        "id": "gpt-5.4-codex",
                                        "model": "gpt-5.4-codex",
                                        "displayName": "GPT-5.4 Codex",
                                        "description": "Primary coding model",
                                        "isDefault": true,
                                        "defaultReasoningEffort": "medium",
                                        "supportedReasoningEfforts": [
                                            { "reasoningEffort": "low" },
                                            { "reasoningEffort": "medium" },
                                            { "reasoningEffort": "high" },
                                            { "reasoningEffort": "xhigh" }
                                        ]
                                    },
                                    {
                                        "id": "gpt-5.3-mini",
                                        "model": "gpt-5.3-mini",
                                        "displayName": "GPT-5.3 Mini",
                                        "isDefault": false,
                                        "defaultReasoningEffort": "low",
                                        "supportedReasoningEfforts": [
                                            { "reasoningEffort": "low" },
                                            { "reasoningEffort": "high" }
                                        ]
                                    }
                                ]
                            }),
                        );
                    }
                }
                "account/read" => {
                    if let Some(req_id) = id {
                        send_rpc_ok(
                            &out_tx,
                            req_id,
                            json!({
                                "requiresOpenaiAuth": true,
                                "account": { "email": "dev@example.com" }
                            }),
                        );
                    }
                }
                "skills/list" => {
                    if let Some(req_id) = id {
                        let payload = state
                            .skills_response
                            .lock()
                            .clone()
                            .unwrap_or_else(|| json!({ "data": [] }));
                        send_rpc_ok(&out_tx, req_id, payload);
                    }
                }
                "thread/start" => {
                    state.thread_start_params.lock().push(params.clone());
                    let num = state.next_thread_num.fetch_add(1, Ordering::SeqCst);
                    let thread_id = format!("thread-{num}");

                    let cwd = params
                        .get("cwd")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();

                    let model = params
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("gpt-5.4-codex")
                        .to_string();

                    state.threads.lock().push(json!({
                        "id": thread_id,
                        "cwd": cwd,
                        "name": format!("Thread {num}"),
                        "updatedAt": 1_700_000_000_u64 + (num as u64)
                    }));

                    if let Some(req_id) = id {
                        send_rpc_ok(
                            &out_tx,
                            req_id,
                            json!({
                                "thread": { "id": thread_id },
                                "model": model,
                                "reasoningEffort": "medium",
                                "approvalPolicy": params.get("approvalPolicy").cloned().unwrap_or(json!("on-request")),
                                "approvalsReviewer": params.get("approvalsReviewer").cloned().unwrap_or(json!("auto_review")),
                                "sandbox": { "type": "workspaceWrite" }
                            }),
                        );
                    }
                }
                "thread/resume" => {
                    state.thread_resume_params.lock().push(params.clone());

                    let thread_id = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or("missing")
                        .to_string();

                    if thread_id == "missing-thread" {
                        if let Some(req_id) = id {
                            send_rpc_err(&out_tx, req_id, -32004, "Thread not found: no rollout");
                        }
                    } else if let Some(req_id) = id {
                        let mut thread_obj = json!({ "id": thread_id });

                        if let Some(name) =
                            state.resume_thread_names.lock().get(&thread_id).cloned()
                        {
                            thread_obj["name"] = Value::String(name);
                        }

                        send_rpc_ok(
                            &out_tx,
                            req_id,
                            json!({
                                "thread": thread_obj,
                                "model": "gpt-5.4-codex",
                                "reasoningEffort": "medium",
                                "approvalPolicy": "on-request",
                                "approvalsReviewer": "auto_review",
                                "sandbox": { "type": "workspaceWrite" }
                            }),
                        );
                    }
                }
                "thread/fork" => {
                    state.thread_fork_params.lock().push(params.clone());
                    let num = state.next_thread_num.fetch_add(1, Ordering::SeqCst);
                    let thread_id = format!("thread-fork-{num}");

                    if let Some(req_id) = id {
                        send_rpc_ok(
                            &out_tx,
                            req_id,
                            json!({
                                "thread": { "id": thread_id },
                                "model": "gpt-5.4-codex",
                                "reasoningEffort": "medium",
                                "approvalPolicy": "on-request",
                                "approvalsReviewer": "auto_review",
                                "sandbox": { "type": "workspaceWrite" }
                            }),
                        );
                    }
                }
                "thread/revert" => {
                    let thread_id = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();

                    let before_turn_id = params
                        .get("beforeTurnId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();

                    state
                        .revert_requests
                        .lock()
                        .push((thread_id, before_turn_id));

                    if let Some(req_id) = id {
                        if *state.reject_thread_revert.lock() {
                            send_rpc_err(
                                &out_tx,
                                req_id,
                                -32600,
                                "Invalid request: unknown variant thread/revert",
                            );
                        } else {
                            send_rpc_ok(&out_tx, req_id, json!({}));
                        }
                    }
                }
                "thread/rollback" => {
                    let thread_id = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();

                    let num_turns =
                        params.get("numTurns").and_then(Value::as_u64).unwrap_or(0) as usize;
                    state.rollback_requests.lock().push((thread_id, num_turns));

                    if let Some(req_id) = id {
                        send_rpc_ok(&out_tx, req_id, json!({}));
                    }
                }
                "thread/list" => {
                    let filter_cwd = params.get("cwd").and_then(Value::as_str);

                    let items: Vec<Value> = state
                        .threads
                        .lock()
                        .iter()
                        .filter(|entry| {
                            filter_cwd.is_none_or(|dir| {
                                entry.get("cwd").and_then(Value::as_str) == Some(dir)
                            })
                        })
                        .cloned()
                        .collect();

                    if let Some(req_id) = id {
                        send_rpc_ok(&out_tx, req_id, json!({ "data": items }));
                    }
                }
                "thread/settings/update" => {
                    let rejected_model = state.reject_next_settings_model.lock().clone();
                    let requested_model = params.get("model").and_then(Value::as_str);

                    if rejected_model.as_deref().is_some()
                        && requested_model == rejected_model.as_deref()
                    {
                        *state.reject_next_settings_model.lock() = None;
                        if let Some(req_id) = id {
                            send_rpc_err(&out_tx, req_id, -32602, "Rejected model update");
                        }
                    } else {
                        state.settings_updates.lock().push(params);
                        if let Some(req_id) = id {
                            send_rpc_ok(&out_tx, req_id, json!({}));
                        }
                    }
                }
                "turn/settings/update" => {
                    if let Some(req_id) = id {
                        send_rpc_ok(&out_tx, req_id, json!({}));
                    }
                }
                "turn/steer" => {
                    let reject_msg = state.reject_next_steer_error.lock().take();

                    if let Some(msg) = reject_msg {
                        if let Some(req_id) = id {
                            send_rpc_err(&out_tx, req_id, -32602, &msg);
                        }
                    } else {
                        state.turn_steer_params.lock().push(params.clone());

                        let expected_turn_id = params
                            .get("expectedTurnId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();

                        if let Some(waiter) =
                            state.turn_steer_waiters.lock().remove(&expected_turn_id)
                        {
                            let _ = waiter.send(params.clone());
                        }

                        if let Some(req_id) = id {
                            let reply = json!({ "turnId": expected_turn_id });

                            if state.delay_steer_ack.load(Ordering::Relaxed) {
                                // Let the turn/completed notification overtake the RPC response.
                                let out_tx = out_tx.clone();
                                tokio::spawn(async move {
                                    sleep(Duration::from_millis(150)).await;
                                    send_rpc_ok(&out_tx, req_id, reply);
                                });
                            } else {
                                send_rpc_ok(&out_tx, req_id, reply);
                            }
                        }
                    }
                }
                "turn/interrupt" => {
                    let thread_id = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();

                    let turn_id = params
                        .get("turnId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();

                    state
                        .interrupts
                        .lock()
                        .push((thread_id.clone(), turn_id.clone()));

                    if let Some(waiter) = state.turn_interrupt_waiters.lock().remove(&turn_id) {
                        let _ = waiter.send(());
                    }
                    if let Some(req_id) = id {
                        send_rpc_ok(&out_tx, req_id, json!({}));
                    }
                }
                "thread/name/set" => {
                    let tid = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();

                    let name = params
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    state.thread_name_sets.lock().push((tid, name));

                    if let Some(req_id) = id {
                        send_rpc_ok(&out_tx, req_id, json!({}));
                    }
                }
                "thread/unsubscribe" => {
                    let tid = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    state.unsubscribed_threads.lock().push(tid);

                    if let Some(req_id) = id {
                        send_rpc_ok(&out_tx, req_id, json!({}));
                    }
                }
                "turn/start" => {
                    let turn_trigger = params
                        .get("turnTrigger")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    state.turn_start_params.lock().push(params.clone());

                    if let Some(input) = params.get("input") {
                        state.turn_inputs.lock().push(input.clone());
                    }

                    let thread_id = params
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();

                    let turn_num = state.next_turn_num.fetch_add(1, Ordering::SeqCst);
                    let turn_id = format!("turn-{turn_num}");

                    let prompt_text = params
                        .get("input")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(|item| item.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();

                    // Register interrupt waiter synchronously before replying to turn/start so
                    // an immediate turn/interrupt cannot race ahead of turn execution.
                    let (interrupt_tx, interrupt_rx) = oneshot::channel();
                    state
                        .turn_interrupt_waiters
                        .lock()
                        .insert(turn_id.clone(), interrupt_tx);

                    if let Some(req_id) = id {
                        send_rpc_ok(
                            &out_tx,
                            req_id,
                            json!({
                                "turn": {
                                    "id": turn_id,
                                    "status": "inProgress"
                                }
                            }),
                        );
                    }

                    let out_clone = out_tx.clone();
                    let state_clone = Arc::clone(&state);

                    if turn_trigger.as_deref() == Some("thread_title") {
                        let generated = state.generated_title_output.lock().clone();

                        tokio::spawn(async move {
                            send_rpc_notification(
                                &out_clone,
                                "turn/started",
                                json!({
                                    "threadId": thread_id,
                                    "turn": { "id": turn_id, "status": "inProgress" }
                                }),
                            );

                            send_rpc_notification(
                                &out_clone,
                                "item/agentMessage/delta",
                                json!({
                                    "threadId": thread_id,
                                    "itemId": "title-msg-1",
                                    "delta": generated
                                }),
                            );

                            send_rpc_notification(
                                &out_clone,
                                "turn/completed",
                                json!({
                                    "threadId": thread_id,
                                    "turn": { "id": turn_id, "status": "completed" }
                                }),
                            );
                        });
                    } else {
                        tokio::spawn(async move {
                            run_fake_turn(
                                &out_clone,
                                &state_clone,
                                &thread_id,
                                &turn_id,
                                &prompt_text,
                                interrupt_rx,
                            )
                            .await;
                        });
                    }
                }
                _ => {
                    if let Some(req_id) = id {
                        send_rpc_err(
                            &out_tx,
                            req_id,
                            -32601,
                            &format!("Unknown method '{method}'"),
                        );
                    }
                }
            }
        }

        writer_handle.abort();
    });
}

async fn run_fake_turn(
    out_tx: &mpsc::UnboundedSender<String>,
    state: &Arc<FakeCodexState>,
    thread_id: &str,
    turn_id: &str,
    prompt_text: &str,
    mut interrupt_rx: oneshot::Receiver<()>,
) {
    send_rpc_notification(
        out_tx,
        "turn/started",
        json!({
            "threadId": thread_id,
            "turn": { "id": turn_id, "status": "inProgress" }
        }),
    );

    match prompt_text {
        "run_full_turn" => {
            send_rpc_notification(
                out_tx,
                "item/reasoning/summaryTextDelta",
                json!({
                    "threadId": thread_id,
                    "itemId": "reason-1",
                    "delta": "Inspecting repository layout"
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/completed",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "reason-1",
                        "type": "reasoning",
                        "summary": ["Inspecting repository layout"]
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/started",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "cmd-1",
                        "type": "commandExecution",
                        "command": "cargo test --lib",
                        "status": "inProgress"
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/commandExecution/outputDelta",
                json!({
                    "threadId": thread_id,
                    "itemId": "cmd-1",
                    "delta": "running 12 tests\n"
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/commandExecution/outputDelta",
                json!({
                    "threadId": thread_id,
                    "itemId": "cmd-1",
                    "delta": "test result: ok.\n"
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/completed",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "cmd-1",
                        "type": "commandExecution",
                        "status": "completed",
                        "exitCode": 0
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/started",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "edit-1",
                        "type": "fileChange",
                        "status": "inProgress",
                        "changes": [{ "path": "src/main.rs" }]
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/completed",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "edit-1",
                        "type": "fileChange",
                        "status": "completed",
                        "changes": [
                            {
                                "path": "src/main.rs",
                                "kind": { "type": "update" },
                                "diff": "@@ -1 +1 @@\n-old\n+new\n"
                            },
                            {
                                "path": "src/extra.rs",
                                "kind": { "type": "add" },
                                "diff": "pub fn extra() {}\n"
                            }
                        ]
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/started",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "mcp-1",
                        "type": "mcpToolCall",
                        "server": "niumadev",
                        "tool": "render_html",
                        "status": "inProgress"
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/completed",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "mcp-1",
                        "type": "mcpToolCall",
                        "server": "niumadev",
                        "tool": "render_html",
                        "status": "completed",
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": "{\"renderId\":\"r-123\",\"title\":\"Chart\"}"
                            }]
                        }
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "turn/plan/updated",
                json!({
                    "threadId": thread_id,
                    "plan": [
                        { "step": "Run unit tests", "status": "completed" },
                        { "step": "Apply patch", "status": "inProgress" }
                    ]
                }),
            );

            send_rpc_notification(
                out_tx,
                "thread/tokenUsage/updated",
                json!({
                    "threadId": thread_id,
                    "tokenUsage": {
                        "modelContextWindow": 200_000,
                        "last": { "totalTokens": 18_400 }
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/agentMessage/delta",
                json!({
                    "threadId": thread_id,
                    "itemId": "msg-1",
                    "delta": "Thread A "
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/agentMessage/delta",
                json!({
                    "threadId": thread_id,
                    "itemId": "msg-1",
                    "delta": "complete."
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/completed",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "msg-1",
                        "type": "agentMessage",
                        "text": "Thread A complete."
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": { "id": turn_id, "status": "completed" }
                }),
            );
        }
        "interactive_turn" => {
            let cmd_reply = request_from_client(
                out_tx,
                state,
                json!(101),
                "item/commandExecution/requestApproval",
                json!({
                    "threadId": thread_id,
                    "itemId": "cmd-approve-1",
                    "command": "rm -rf target/tmp"
                }),
            )
            .await;
            assert_eq!(cmd_reply["decision"], json!("acceptForSession"));

            let file_reply = request_from_client(
                out_tx,
                state,
                json!(102),
                "item/fileChange/requestApproval",
                json!({
                    "threadId": thread_id,
                    "itemId": "file-approve-1",
                    "reason": "Write src/lib.rs"
                }),
            )
            .await;
            assert_eq!(file_reply["decision"], json!("accept"));

            let perm_reply = request_from_client(
                out_tx,
                state,
                json!(103),
                "item/permissions/requestApproval",
                json!({
                    "threadId": thread_id,
                    "itemId": "perm-approve-1",
                    "reason": "Allow network read",
                    "permissions": { "network": ["docs.rs"] }
                }),
            )
            .await;
            assert_eq!(perm_reply["scope"], json!("session"));
            assert_eq!(perm_reply["permissions"], json!({ "network": ["docs.rs"] }));

            let input_reply = request_from_client(
                out_tx,
                state,
                json!(104),
                "item/tool/requestUserInput",
                json!({
                    "threadId": thread_id,
                    "itemId": "ask-1",
                    "questions": [{
                        "id": "env",
                        "header": "Environment",
                        "question": "Select deployment target",
                        "options": [
                            { "label": "staging", "description": "Staging cluster" },
                            { "label": "prod", "description": "Production cluster" }
                        ]
                    }]
                }),
            )
            .await;
            assert_eq!(input_reply["answers"]["env"]["answers"], json!(["staging"]));

            let url_reply = request_from_client(
                out_tx,
                state,
                json!(105),
                "mcpServer/elicitation/request",
                json!({
                    "threadId": thread_id,
                    "mode": "url",
                    "elicitationId": "elic-codex-1",
                    "url": "https://auth.example.com/oauth",
                    "message": "Authorize MCP connector"
                }),
            )
            .await;
            assert_eq!(url_reply["action"], json!("accept"));

            // Also verify serverRequest/resolved cancels a pending request without waiting for reply.
            send_rpc_server_request(
                out_tx,
                json!(106),
                "item/commandExecution/requestApproval",
                json!({
                    "threadId": thread_id,
                    "itemId": "cmd-auto-resolved",
                    "command": "echo auto"
                }),
            );

            sleep(Duration::from_millis(15)).await;

            send_rpc_notification(
                out_tx,
                "serverRequest/resolved",
                json!({
                    "threadId": thread_id,
                    "requestId": 106
                }),
            );

            send_rpc_notification(
                out_tx,
                "item/agentMessage/delta",
                json!({
                    "threadId": thread_id,
                    "itemId": "msg-interactive",
                    "delta": "Interactive checks complete."
                }),
            );

            send_rpc_notification(
                out_tx,
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": { "id": turn_id, "status": "completed" }
                }),
            );
        }
        "slow_turn" => {
            send_rpc_notification(
                out_tx,
                "item/agentMessage/delta",
                json!({
                    "threadId": thread_id,
                    "itemId": "msg-slow",
                    "delta": "Working on long calculation..."
                }),
            );

            let interrupted = timeout(Duration::from_secs(5), &mut interrupt_rx)
                .await
                .is_ok();

            send_rpc_notification(
                out_tx,
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": {
                        "id": turn_id,
                        "status": if interrupted { "interrupted" } else { "completed" }
                    }
                }),
            );
        }
        "auth_fail" => {
            send_rpc_notification(
                out_tx,
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": {
                        "id": turn_id,
                        "status": "failed",
                        "error": { "message": "Unauthorized: run codex login to sign in" }
                    }
                }),
            );
        }
        "async_question_mid_turn" => {
            let (steer_tx, steer_rx) = oneshot::channel();
            state
                .turn_steer_waiters
                .lock()
                .insert(turn_id.to_string(), steer_tx);

            send_rpc_notification(
                out_tx,
                "item/completed",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "async-mid-1",
                        "type": "agentMessage",
                        "text": "Which environment should I deploy to?\n- Staging\n- Production\n\nWhat deadline should I target?",
                        "phase": "final_answer",
                        "delivery": "async",
                        "questions": [
                            {
                                "title": "Which environment should I deploy to?",
                                "options": ["Staging", "Production"]
                            },
                            {
                                "title": "What deadline should I target?"
                            }
                        ]
                    }
                }),
            );

            // Wait for the mid-turn steer reply (or interrupt) so the turn remains active while
            // the user answers asynchronously.
            tokio::select! {
                _ = steer_rx => {
                    send_rpc_notification(
                        out_tx,
                        "item/agentMessage/delta",
                        json!({
                            "threadId": thread_id,
                            "itemId": "msg-after-steer",
                            "delta": "Got your async answers mid-turn."
                        }),
                    );

                    send_rpc_notification(
                        out_tx,
                        "turn/completed",
                        json!({
                            "threadId": thread_id,
                            "turn": { "id": turn_id, "status": "completed" }
                        }),
                    );
                }

                _ = &mut interrupt_rx => {
                    send_rpc_notification(
                        out_tx,
                        "turn/completed",
                        json!({
                            "threadId": thread_id,
                            "turn": { "id": turn_id, "status": "interrupted" }
                        }),
                    );
                }
            }
        }
        "async_question_after_turn" => {
            send_rpc_notification(
                out_tx,
                "item/completed",
                json!({
                    "threadId": thread_id,
                    "item": {
                        "id": "async-after-1",
                        "type": "agentMessage",
                        "text": "Should I also update the changelog?\n- Yes\n- No",
                        "phase": "final_answer",
                        "delivery": "async",
                        "questions": [
                            {
                                "title": "Should I also update the changelog?",
                                "options": ["Yes", "No"]
                            }
                        ]
                    }
                }),
            );

            send_rpc_notification(
                out_tx,
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": { "id": turn_id, "status": "completed" }
                }),
            );
        }
        "optional_question_turn" => {
            let reply = request_from_client(
                out_tx,
                state,
                json!(205),
                "item/tool/requestUserInput",
                json!({
                    "threadId": thread_id,
                    "turnId": turn_id,
                    "itemId": "opt-q-1",
                    "isBlocking": false,
                    "questions": [{
                        "id": "confirm_opt",
                        "header": "Optional",
                        "question": "Apply formatting pass?",
                        "options": [
                            { "label": "Yes", "description": "Run formatter" },
                            { "label": "No", "description": "Skip formatter" }
                        ]
                    }]
                }),
            )
            .await;
            assert_eq!(reply, json!({ "answers": {} }));

            send_rpc_notification(
                out_tx,
                "item/agentMessage/delta",
                json!({
                    "threadId": thread_id,
                    "itemId": "msg-opt-done",
                    "delta": "Continued after skipping optional question."
                }),
            );

            send_rpc_notification(
                out_tx,
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": { "id": turn_id, "status": "completed" }
                }),
            );
        }
        "steerable_turn" => {
            let (steer_tx, steer_rx) = oneshot::channel();
            state
                .turn_steer_waiters
                .lock()
                .insert(turn_id.to_string(), steer_tx);

            send_rpc_notification(
                out_tx,
                "item/agentMessage/delta",
                json!({
                    "threadId": thread_id,
                    "itemId": "msg-steerable-1",
                    "delta": "Running steerable work..."
                }),
            );

            tokio::select! {
                _ = steer_rx => {
                    send_rpc_notification(
                        out_tx,
                        "item/agentMessage/delta",
                        json!({
                            "threadId": thread_id,
                            "itemId": "msg-steerable-2",
                            "delta": "Steer applied cleanly."
                        }),
                    );

                    send_rpc_notification(
                        out_tx,
                        "turn/completed",
                        json!({
                            "threadId": thread_id,
                            "turn": { "id": turn_id, "status": "completed" }
                        }),
                    );
                }

                _ = &mut interrupt_rx => {
                    send_rpc_notification(
                        out_tx,
                        "turn/completed",
                        json!({
                            "threadId": thread_id,
                            "turn": { "id": turn_id, "status": "interrupted" }
                        }),
                    );
                }
            }
        }
        other => {
            sleep(Duration::from_millis(10)).await;

            send_rpc_notification(
                out_tx,
                "item/agentMessage/delta",
                json!({
                    "threadId": thread_id,
                    "itemId": format!("msg-{turn_id}"),
                    "delta": format!("Echo({thread_id}): {other}")
                }),
            );

            send_rpc_notification(
                out_tx,
                "turn/completed",
                json!({
                    "threadId": thread_id,
                    "turn": { "id": turn_id, "status": "completed" }
                }),
            );
        }
    }
}

async fn request_from_client(
    out_tx: &mpsc::UnboundedSender<String>,
    state: &Arc<FakeCodexState>,
    id: Value,
    method: &str,
    params: Value,
) -> Value {
    let key = id.to_string();
    let (tx, rx) = oneshot::channel();
    state.reply_waiters.lock().insert(key, tx);
    send_rpc_server_request(out_tx, id, method, params);

    timeout(Duration::from_secs(5), rx)
        .await
        .expect("timed out waiting for client reply")
        .expect("reply channel closed")
}

fn send_rpc_ok(out_tx: &mpsc::UnboundedSender<String>, id: Value, result: Value) {
    let line = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
    .to_string();
    let _ = out_tx.send(line);
}

fn send_rpc_err(out_tx: &mpsc::UnboundedSender<String>, id: Value, code: i32, message: &str) {
    let line = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
    .to_string();
    let _ = out_tx.send(line);
}

fn send_rpc_notification(out_tx: &mpsc::UnboundedSender<String>, method: &str, params: Value) {
    let line = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
    .to_string();
    let _ = out_tx.send(line);
}

fn send_rpc_server_request(
    out_tx: &mpsc::UnboundedSender<String>,
    id: Value,
    method: &str,
    params: Value,
) {
    let line = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string();
    let _ = out_tx.send(line);
}
