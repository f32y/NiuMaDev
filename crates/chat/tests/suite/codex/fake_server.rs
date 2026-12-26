use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use nmd_chat::agent_client::BoxFuture;
use nmd_chat::codex::{CodexServerConfig, CodexServerConnector, ConnectedCodexServer};
use nmd_chat::error::ChatError;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

use crate::common::duplex::{
    JsonLineTx, await_reply, register_waiter, spawn_json_line_peer, start_duplex_stdio_transport,
    str_field,
};

struct FakeCodexServerControl {
    crash_tx: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
pub(super) struct FakeCodexState {
    pub(super) spawn_count: AtomicUsize,
    pub(super) initialize_count: AtomicUsize,
    pub(super) connect_delay: Duration,
    pub(super) signed_in: AtomicBool,
    pub(super) emit_auth_error_on_turn: AtomicBool,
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
    pub(super) server_out_txs: Mutex<Vec<JsonLineTx>>,
}

impl FakeCodexState {
    pub(super) fn new(connect_delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            connect_delay,
            signed_in: AtomicBool::new(true),
            next_thread_num: AtomicUsize::new(1),
            next_turn_num: AtomicUsize::new(1),
            generated_title_output: Mutex::new(
                json!({ "title": "Investigate auth crash" }).to_string(),
            ),
            ..Self::default()
        })
    }

    pub(super) fn send_latest_notification(&self, method: &str, params: Value) {
        if let Some(tx) = self.server_out_txs.lock().last().cloned() {
            tx.rpc_notify(method, params);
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
            let (transport, incoming_rx, server_read, server_write) =
                start_duplex_stdio_transport(512 * 1024, transport_config);

            let (crash_tx, crash_rx) = oneshot::channel();
            state.controls.lock().push(FakeCodexServerControl {
                crash_tx: Some(crash_tx),
            });
            spawn_fake_codex_server(server_read, server_write, state, crash_rx);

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
    write_half: W,
    state: Arc<FakeCodexState>,
    crash_rx: oneshot::Receiver<()>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let handler_state = Arc::clone(&state);
    let (out_tx, _) =
        spawn_json_line_peer(read_half, write_half, Some(crash_rx), move |msg, tx| {
            handle_codex_message(&handler_state, msg, tx);
        });
    state.server_out_txs.lock().push(out_tx);
}

fn handle_codex_message(state: &Arc<FakeCodexState>, msg: Value, out_tx: &JsonLineTx) {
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

        return;
    }

    let method = str_field(&msg, "method").to_string();
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    match method.as_str() {
        "initialize" => {
            state.initialize_count.fetch_add(1, Ordering::SeqCst);
            reply_ok(out_tx, id, json!({ "userAgent": "codex/0.48.0 (darwin)" }));
        }
        "initialized" => {}
        "model/list" => reply_ok(
            out_tx,
            id,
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
        ),
        "account/read" => {
            let account = if state.signed_in.load(Ordering::SeqCst) {
                json!({ "email": "dev@example.com" })
            } else {
                Value::Null
            };

            reply_ok(
                out_tx,
                id,
                json!({ "requiresOpenaiAuth": true, "account": account }),
            );
        }
        "skills/list" => {
            let payload = state
                .skills_response
                .lock()
                .clone()
                .unwrap_or_else(|| json!({ "data": [] }));
            reply_ok(out_tx, id, payload);
        }
        "thread/start" => {
            state.thread_start_params.lock().push(params.clone());
            let num = state.next_thread_num.fetch_add(1, Ordering::SeqCst);
            let thread_id = format!("thread-{num}");
            let cwd = str_field(&params, "cwd").to_string();
            let model = params
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("gpt-5.4-codex");

            state.threads.lock().push(json!({
                "id": thread_id,
                "cwd": cwd,
                "name": format!("Thread {num}"),
                "updatedAt": 1_700_000_000_u64 + (num as u64)
            }));

            reply_ok(
                out_tx,
                id,
                thread_open_reply(
                    json!({ "id": thread_id }),
                    model,
                    params
                        .get("approvalPolicy")
                        .cloned()
                        .unwrap_or(json!("on-request")),
                    params
                        .get("approvalsReviewer")
                        .cloned()
                        .unwrap_or(json!("auto_review")),
                ),
            );
        }
        "thread/resume" => {
            state.thread_resume_params.lock().push(params.clone());

            let thread_id = params
                .get("threadId")
                .and_then(Value::as_str)
                .unwrap_or("missing")
                .to_string();

            if thread_id == "missing-thread" {
                reply_err(out_tx, id, -32004, "Thread not found: no rollout");
            } else {
                let mut thread_obj = json!({ "id": thread_id });

                if let Some(name) = state.resume_thread_names.lock().get(&thread_id).cloned() {
                    thread_obj["name"] = Value::String(name);
                }

                reply_ok(
                    out_tx,
                    id,
                    thread_open_reply(
                        thread_obj,
                        "gpt-5.4-codex",
                        json!("on-request"),
                        json!("auto_review"),
                    ),
                );
            }
        }
        "thread/fork" => {
            state.thread_fork_params.lock().push(params.clone());
            let num = state.next_thread_num.fetch_add(1, Ordering::SeqCst);

            reply_ok(
                out_tx,
                id,
                thread_open_reply(
                    json!({ "id": format!("thread-fork-{num}") }),
                    "gpt-5.4-codex",
                    json!("on-request"),
                    json!("auto_review"),
                ),
            );
        }
        "thread/revert" => {
            state.revert_requests.lock().push((
                str_field(&params, "threadId").to_string(),
                str_field(&params, "beforeTurnId").to_string(),
            ));

            if *state.reject_thread_revert.lock() {
                reply_err(
                    out_tx,
                    id,
                    -32600,
                    "Invalid request: unknown variant thread/revert",
                );
            } else {
                reply_ok(out_tx, id, json!({}));
            }
        }
        "thread/rollback" => {
            let num_turns = params.get("numTurns").and_then(Value::as_u64).unwrap_or(0) as usize;
            state
                .rollback_requests
                .lock()
                .push((str_field(&params, "threadId").to_string(), num_turns));
            reply_ok(out_tx, id, json!({}));
        }
        "thread/list" => {
            let filter_cwd = params.get("cwd").and_then(Value::as_str);

            let items: Vec<Value> = state
                .threads
                .lock()
                .iter()
                .filter(|entry| {
                    filter_cwd
                        .is_none_or(|dir| entry.get("cwd").and_then(Value::as_str) == Some(dir))
                })
                .cloned()
                .collect();

            reply_ok(out_tx, id, json!({ "data": items }));
        }
        "thread/settings/update" => {
            let rejected_model = state.reject_next_settings_model.lock().clone();
            let requested_model = params.get("model").and_then(Value::as_str);

            if rejected_model.as_deref().is_some() && requested_model == rejected_model.as_deref() {
                *state.reject_next_settings_model.lock() = None;
                reply_err(out_tx, id, -32602, "Rejected model update");
            } else {
                state.settings_updates.lock().push(params);
                reply_ok(out_tx, id, json!({}));
            }
        }
        "turn/settings/update" => reply_ok(out_tx, id, json!({})),
        "turn/steer" => {
            let reject_msg = state.reject_next_steer_error.lock().take();

            if let Some(msg) = reject_msg {
                reply_err(out_tx, id, -32602, &msg);
                return;
            }

            state.turn_steer_params.lock().push(params.clone());
            let expected_turn_id = str_field(&params, "expectedTurnId").to_string();

            if let Some(waiter) = state.turn_steer_waiters.lock().remove(&expected_turn_id) {
                let _ = waiter.send(params);
            }

            if let Some(req_id) = id {
                let reply = json!({ "turnId": expected_turn_id });

                if state.delay_steer_ack.load(Ordering::Relaxed) {
                    let out_tx = out_tx.clone();
                    tokio::spawn(async move {
                        sleep(Duration::from_millis(150)).await;
                        out_tx.rpc_ok(req_id, reply);
                    });
                } else {
                    out_tx.rpc_ok(req_id, reply);
                }
            }
        }
        "turn/interrupt" => {
            let thread_id = str_field(&params, "threadId").to_string();
            let turn_id = str_field(&params, "turnId").to_string();
            state.interrupts.lock().push((thread_id, turn_id.clone()));

            if let Some(waiter) = state.turn_interrupt_waiters.lock().remove(&turn_id) {
                let _ = waiter.send(());
            }

            reply_ok(out_tx, id, json!({}));
        }
        "thread/name/set" => {
            state.thread_name_sets.lock().push((
                str_field(&params, "threadId").to_string(),
                str_field(&params, "name").to_string(),
            ));
            reply_ok(out_tx, id, json!({}));
        }
        "thread/unsubscribe" => {
            state
                .unsubscribed_threads
                .lock()
                .push(str_field(&params, "threadId").to_string());
            reply_ok(out_tx, id, json!({}));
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

            let thread_id = str_field(&params, "threadId").to_string();
            let turn_num = state.next_turn_num.fetch_add(1, Ordering::SeqCst);
            let turn_id = format!("turn-{turn_num}");

            let prompt_text = params
                .get("input")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .map(|item| str_field(item, "text"))
                .unwrap_or_default()
                .to_string();

            // Register interrupt waiter synchronously before replying to turn/start so
            // an immediate turn/interrupt cannot race ahead of turn execution.
            let (interrupt_tx, interrupt_rx) = oneshot::channel();
            state
                .turn_interrupt_waiters
                .lock()
                .insert(turn_id.clone(), interrupt_tx);

            reply_ok(
                out_tx,
                id,
                json!({ "turn": { "id": turn_id, "status": "inProgress" } }),
            );

            if state.emit_auth_error_on_turn.load(Ordering::SeqCst) {
                out_tx.rpc_notify(
                    "error",
                    json!({
                        "threadId": thread_id,
                        "willRetry": false,
                        "error": { "message": "401 Unauthorized: token expired" }
                    }),
                );

                return;
            }

            let out_clone = out_tx.clone();
            let state_clone = Arc::clone(state);

            if turn_trigger.as_deref() == Some("thread_title") {
                let generated = state.generated_title_output.lock().clone();

                tokio::spawn(async move {
                    send_turn_status(
                        &out_clone,
                        "turn/started",
                        &thread_id,
                        &turn_id,
                        "inProgress",
                    );

                    send_agent_delta(&out_clone, &thread_id, "title-msg-1", &generated);

                    send_turn_status(
                        &out_clone,
                        "turn/completed",
                        &thread_id,
                        &turn_id,
                        "completed",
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
        _ => reply_err(out_tx, id, -32601, &format!("Unknown method '{method}'")),
    }
}

async fn run_fake_turn(
    out_tx: &JsonLineTx,
    state: &Arc<FakeCodexState>,
    thread_id: &str,
    turn_id: &str,
    prompt_text: &str,
    mut interrupt_rx: oneshot::Receiver<()>,
) {
    send_turn_status(out_tx, "turn/started", thread_id, turn_id, "inProgress");

    match prompt_text {
        "run_full_turn" => {
            send_item_delta(
                out_tx,
                "item/reasoning/summaryTextDelta",
                thread_id,
                "reason-1",
                "Inspecting repository layout",
            );

            send_item_event(
                out_tx,
                "item/completed",
                thread_id,
                json!({
                    "id": "reason-1",
                    "type": "reasoning",
                    "summary": ["Inspecting repository layout"]
                }),
            );

            send_item_event(
                out_tx,
                "item/started",
                thread_id,
                json!({
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "command": "cargo test --lib",
                    "status": "inProgress"
                }),
            );

            for chunk in ["running 12 tests\n", "test result: ok.\n"] {
                send_item_delta(
                    out_tx,
                    "item/commandExecution/outputDelta",
                    thread_id,
                    "cmd-1",
                    chunk,
                );
            }

            send_item_event(
                out_tx,
                "item/completed",
                thread_id,
                json!({
                    "id": "cmd-1",
                    "type": "commandExecution",
                    "status": "completed",
                    "exitCode": 0
                }),
            );

            send_item_event(
                out_tx,
                "item/started",
                thread_id,
                json!({
                    "id": "edit-1",
                    "type": "fileChange",
                    "status": "inProgress",
                    "changes": [{ "path": "src/main.rs" }]
                }),
            );

            send_item_event(
                out_tx,
                "item/completed",
                thread_id,
                json!({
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
                }),
            );

            send_item_event(
                out_tx,
                "item/started",
                thread_id,
                json!({
                    "id": "mcp-1",
                    "type": "mcpToolCall",
                    "server": "niumadev",
                    "tool": "render_html",
                    "status": "inProgress"
                }),
            );

            send_item_event(
                out_tx,
                "item/completed",
                thread_id,
                json!({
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
                }),
            );

            out_tx.rpc_notify(
                "turn/plan/updated",
                json!({
                    "threadId": thread_id,
                    "plan": [
                        { "step": "Run unit tests", "status": "completed" },
                        { "step": "Apply patch", "status": "inProgress" }
                    ]
                }),
            );

            out_tx.rpc_notify(
                "thread/tokenUsage/updated",
                json!({
                    "threadId": thread_id,
                    "tokenUsage": {
                        "modelContextWindow": 200_000,
                        "last": { "totalTokens": 18_400 }
                    }
                }),
            );

            for chunk in ["Thread A ", "complete."] {
                send_agent_delta(out_tx, thread_id, "msg-1", chunk);
            }

            send_item_event(
                out_tx,
                "item/completed",
                thread_id,
                json!({ "id": "msg-1", "type": "agentMessage", "text": "Thread A complete." }),
            );

            send_turn_status(out_tx, "turn/completed", thread_id, turn_id, "completed");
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
            out_tx.rpc_request(
                json!(106),
                "item/commandExecution/requestApproval",
                json!({
                    "threadId": thread_id,
                    "itemId": "cmd-auto-resolved",
                    "command": "echo auto"
                }),
            );

            sleep(Duration::from_millis(15)).await;
            out_tx.rpc_notify(
                "serverRequest/resolved",
                json!({ "threadId": thread_id, "requestId": 106 }),
            );

            send_agent_delta(
                out_tx,
                thread_id,
                "msg-interactive",
                "Interactive checks complete.",
            );

            send_turn_status(out_tx, "turn/completed", thread_id, turn_id, "completed");
        }
        "slow_turn" => {
            send_agent_delta(
                out_tx,
                thread_id,
                "msg-slow",
                "Working on long calculation...",
            );

            let interrupted = timeout(Duration::from_secs(5), &mut interrupt_rx)
                .await
                .is_ok();

            send_turn_status(
                out_tx,
                "turn/completed",
                thread_id,
                turn_id,
                if interrupted {
                    "interrupted"
                } else {
                    "completed"
                },
            );
        }
        "auth_fail" => out_tx.rpc_notify(
            "turn/completed",
            json!({
                "threadId": thread_id,
                "turn": {
                    "id": turn_id,
                    "status": "failed",
                    "error": { "message": "Unauthorized: run codex login to sign in" }
                }
            }),
        ),
        "async_question_mid_turn" => {
            let steer_rx = register_waiter(&state.turn_steer_waiters, turn_id.to_string());

            send_item_event(
                out_tx,
                "item/completed",
                thread_id,
                json!({
                    "id": "async-mid-1",
                    "type": "agentMessage",
                    "text": "Which environment should I deploy to?\n- Staging\n- Production\n\nWhat deadline should I target?",
                    "phase": "final_answer",
                    "delivery": "async",
                    "questions": [
                        { "title": "Which environment should I deploy to?", "options": ["Staging", "Production"] },
                        { "title": "What deadline should I target?" }
                    ]
                }),
            );

            await_steer_or_interrupt(
                out_tx,
                thread_id,
                turn_id,
                steer_rx,
                &mut interrupt_rx,
                "msg-after-steer",
                "Got your async answers mid-turn.",
            )
            .await;
        }
        "async_question_after_turn" => {
            send_item_event(
                out_tx,
                "item/completed",
                thread_id,
                json!({
                    "id": "async-after-1",
                    "type": "agentMessage",
                    "text": "Should I also update the changelog?\n- Yes\n- No",
                    "phase": "final_answer",
                    "delivery": "async",
                    "questions": [{ "title": "Should I also update the changelog?", "options": ["Yes", "No"] }]
                }),
            );

            send_turn_status(out_tx, "turn/completed", thread_id, turn_id, "completed");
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

            send_agent_delta(
                out_tx,
                thread_id,
                "msg-opt-done",
                "Continued after skipping optional question.",
            );

            send_turn_status(out_tx, "turn/completed", thread_id, turn_id, "completed");
        }
        "steerable_turn" => {
            let steer_rx = register_waiter(&state.turn_steer_waiters, turn_id.to_string());

            send_agent_delta(
                out_tx,
                thread_id,
                "msg-steerable-1",
                "Running steerable work...",
            );

            await_steer_or_interrupt(
                out_tx,
                thread_id,
                turn_id,
                steer_rx,
                &mut interrupt_rx,
                "msg-steerable-2",
                "Steer applied cleanly.",
            )
            .await;
        }
        other => {
            sleep(Duration::from_millis(10)).await;

            send_agent_delta(
                out_tx,
                thread_id,
                &format!("msg-{turn_id}"),
                &format!("Echo({thread_id}): {other}"),
            );

            send_turn_status(out_tx, "turn/completed", thread_id, turn_id, "completed");
        }
    }
}

async fn await_steer_or_interrupt(
    out_tx: &JsonLineTx,
    thread_id: &str,
    turn_id: &str,
    steer_rx: oneshot::Receiver<Value>,
    interrupt_rx: &mut oneshot::Receiver<()>,
    reply_msg_id: &str,
    reply_text: &str,
) {
    tokio::select! {
        _ = steer_rx => {
            send_agent_delta(out_tx, thread_id, reply_msg_id, reply_text);
            send_turn_status(out_tx, "turn/completed", thread_id, turn_id, "completed");
        }

        _ = interrupt_rx => {
            send_turn_status(out_tx, "turn/completed", thread_id, turn_id, "interrupted");
        }
    }
}

async fn request_from_client(
    out_tx: &JsonLineTx,
    state: &Arc<FakeCodexState>,
    id: Value,
    method: &str,
    params: Value,
) -> Value {
    let rx = register_waiter(&state.reply_waiters, id.to_string());
    out_tx.rpc_request(id, method, params);
    await_reply(rx, "client reply").await
}

fn reply_ok(out_tx: &JsonLineTx, id: Option<Value>, result: Value) {
    if let Some(req_id) = id {
        out_tx.rpc_ok(req_id, result);
    }
}

fn reply_err(out_tx: &JsonLineTx, id: Option<Value>, code: i32, message: &str) {
    if let Some(req_id) = id {
        out_tx.rpc_err(req_id, code, message);
    }
}

fn thread_open_reply(
    thread: Value,
    model: &str,
    approval_policy: Value,
    approvals_reviewer: Value,
) -> Value {
    json!({
        "thread": thread,
        "model": model,
        "reasoningEffort": "medium",
        "approvalPolicy": approval_policy,
        "approvalsReviewer": approvals_reviewer,
        "sandbox": { "type": "workspaceWrite" }
    })
}

fn send_turn_status(
    out_tx: &JsonLineTx,
    method: &str,
    thread_id: &str,
    turn_id: &str,
    status: &str,
) {
    out_tx.rpc_notify(
        method,
        json!({ "threadId": thread_id, "turn": { "id": turn_id, "status": status } }),
    );
}

fn send_item_event(out_tx: &JsonLineTx, method: &str, thread_id: &str, item: Value) {
    out_tx.rpc_notify(method, json!({ "threadId": thread_id, "item": item }));
}

fn send_item_delta(out_tx: &JsonLineTx, method: &str, thread_id: &str, item_id: &str, delta: &str) {
    out_tx.rpc_notify(
        method,
        json!({ "threadId": thread_id, "itemId": item_id, "delta": delta }),
    );
}

fn send_agent_delta(out_tx: &JsonLineTx, thread_id: &str, item_id: &str, delta: &str) {
    send_item_delta(out_tx, "item/agentMessage/delta", thread_id, item_id, delta);
}
