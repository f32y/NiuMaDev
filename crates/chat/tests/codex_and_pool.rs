mod common;

use std::collections::{BTreeMap, HashMap};
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use common::{
    wait_for_permission, wait_for_permission_ne, wait_for_phase, wait_for_question, wait_for_turns,
    wait_for_url,
};
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{ExternalChatId, McpServerId, ProviderId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{
    AgentClient, BoxFuture, PermissionDecision, PromptStopReason, PromptSubmission,
    QuestionDecision, UrlDecision,
};
use nmd_chat::codex::{
    CodexClient, CodexPoolKey, CodexProcessPool, CodexServerConfig, CodexServerConnector,
    ConnectedCodexServer,
};
use nmd_chat::error::ChatError;
use nmd_chat::json_rpc::{DEFAULT_JSON_RPC_TIMEOUT, JsonRpcClient};
use nmd_chat::runtime::{
    ChatRuntime, ChatRuntimeConfig, CreateChatRequest, DefaultAgentClientFactory, ForkChatRequest,
    ResumeChatRequest, RewindChatRequest,
};
use nmd_chat::stdio_transport::{StdioLineTransport, StdioTransportConfig, WriteCancelOutcome};
use nmd_protocol::chat::{
    ChatPhase, QuestionPromptDeliveryMode, QuestionPromptSource, QueuePauseReason, RewindScope,
    SlashCommandType, ToolCallStatus, ToolDiffChangeType, TranscriptItem, TurnOutcome,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::Database;
use nmd_storage::blob_store::BlobStore;
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::provider::{
    CodexProviderOptions, ProviderConfig, ProviderEnvVar, ProviderModelSettings, ProviderOptions,
};
use nmd_storage::records::WorkspaceConfig;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, duplex, split};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};

struct FakeCodexServerControl {
    crash_tx: Option<oneshot::Sender<()>>,
}

struct FakeCodexState {
    spawn_count: AtomicUsize,
    initialize_count: AtomicUsize,
    connect_delay: Duration,
    next_thread_num: AtomicUsize,
    next_turn_num: AtomicUsize,
    interrupts: Mutex<Vec<(String, String)>>,
    settings_updates: Mutex<Vec<Value>>,
    reject_next_settings_model: Mutex<Option<String>>,
    server_replies: Mutex<HashMap<String, Value>>,
    reply_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    turn_interrupt_waiters: Mutex<HashMap<String, oneshot::Sender<()>>>,
    controls: Mutex<Vec<FakeCodexServerControl>>,
    threads: Mutex<Vec<Value>>,
    reject_thread_revert: Mutex<bool>,
    revert_requests: Mutex<Vec<(String, String)>>,
    rollback_requests: Mutex<Vec<(String, usize)>>,
    skills_response: Mutex<Option<Value>>,
    turn_inputs: Mutex<Vec<Value>>,
    turn_start_params: Mutex<Vec<Value>>,
    turn_steer_params: Mutex<Vec<Value>>,
    reject_next_steer_error: Mutex<Option<String>>,
    delay_steer_ack: AtomicBool,
    turn_steer_waiters: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    thread_start_params: Mutex<Vec<Value>>,
    thread_resume_params: Mutex<Vec<Value>>,
    thread_fork_params: Mutex<Vec<Value>>,
    thread_name_sets: Mutex<Vec<(String, String)>>,
    unsubscribed_threads: Mutex<Vec<String>>,
    resume_thread_names: Mutex<HashMap<String, String>>,
    generated_title_output: Mutex<String>,
    server_out_txs: Mutex<Vec<mpsc::UnboundedSender<String>>>,
}

impl FakeCodexState {
    fn new(connect_delay: Duration) -> Arc<Self> {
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

    fn send_latest_notification(&self, method: &str, params: Value) {
        if let Some(tx) = self.server_out_txs.lock().last().cloned() {
            send_rpc_notification(&tx, method, params);
        }
    }

    fn trigger_latest_crash(&self) {
        if let Some(mut ctrl) = self.controls.lock().pop()
            && let Some(tx) = ctrl.crash_tx.take()
        {
            let _ = tx.send(());
        }
    }
}

struct FakeCodexConnector {
    state: Arc<FakeCodexState>,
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

fn make_codex_provider(
    id: &str,
    home_path: &str,
    allow_bypass_permissions: bool,
    env: Vec<ProviderEnvVar>,
) -> ProviderConfig {
    ProviderConfig {
        id: ProviderId::from(id),
        name: "Codex".to_string(),
        icon: "codex".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Codex(CodexProviderOptions {
            binary_path: "codex".to_string(),
            home_path: home_path.to_string(),
            allow_bypass_permissions,
            extra_args: Vec::new(),
            debug_log: false,
            custom_api: None,
        }),
        env,
        models: None,
        prompt_cache_ttl: None,
        sort_order: 2,
    }
}

async fn setup_codex_runtime(
    state: Arc<FakeCodexState>,
    idle_shutdown: Duration,
) -> (
    TempDir,
    WorkspaceId,
    String,
    Arc<CodexProcessPool>,
    Arc<ChatRuntime>,
) {
    let connector = Arc::new(FakeCodexConnector { state });

    let pool =
        CodexProcessPool::with_options(connector, idle_shutdown, StdioTransportConfig::default());

    let factory = Arc::new(DefaultAgentClientFactory::with_codex_pool(Arc::clone(
        &pool,
    )));

    let provider = make_codex_provider("codex", "", true, Vec::new());

    let env = common::start_runtime_env(
        "ws-codex",
        "Codex Workspace",
        Some("codex"),
        Some(&provider),
        factory,
        5,
    )
    .await;

    let cwd = env.workspace_dir.to_string_lossy().to_string();

    (env.temp, env.workspace_id, cwd, pool, env.runtime)
}

#[tokio::test]
async fn codex_pool_multiplexes_sessions_dedups_cold_start_and_isolates_threads() {
    let state = FakeCodexState::new(Duration::from_millis(35));

    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider = make_codex_provider("codex", "/tmp/codex-home", true, Vec::new());

    let (r1, r2, r3) = tokio::join!(
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("Chat A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("Chat B".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
        runtime.create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("Chat C".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        }),
    );

    let chat_a = r1.expect("chat A");
    let chat_b = r2.expect("chat B");
    let chat_c = r3.expect("chat C");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(state.initialize_count.load(Ordering::SeqCst), 1);
    assert_eq!(pool.pool_size(), 1);

    let (snap_a, _) = chat_a.attach(None);

    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| opt.id == "mode")
    );
    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "model" && opt.current_value == "gpt-5.4-codex" })
    );
    assert!(
        snap_a
            .slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "thought_level" && opt.current_value == "medium" })
    );

    // Run full rich turn on Chat A and echo turn on Chat B simultaneously.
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

    assert_eq!(assistant_a, "Thread A complete.");

    let thought_a: String = final_a
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Thought(item) => Some(item.text.as_str()),
            _ => None,
        })
        .collect();

    assert_eq!(thought_a, "Inspecting repository layout");

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "commandExecution"
                && tc.status == ToolCallStatus::Completed
                && tc.exit_code == Some(0)
                && tc
                    .output_text
                    .as_deref()
                    .is_some_and(|out| out.contains("test result: ok."))
        }
        _ => false,
    }));

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "fileChange"
                && tc.diffs.as_ref().is_some_and(|diffs| {
                    diffs.len() == 2
                        && diffs[0].change_type == Some(ToolDiffChangeType::Edited)
                        && diffs[0].old_text.is_none()
                        && diffs[0].new_text.is_empty()
                        && diffs[0]
                            .precomputed
                            .as_ref()
                            .is_some_and(|pre| pre.added == 1 && pre.deleted == 1)
                        && diffs[1].change_type == Some(ToolDiffChangeType::Added)
                        && diffs[1]
                            .precomputed
                            .as_ref()
                            .is_some_and(|pre| pre.added == 1 && pre.deleted == 0)
                })
        }
        _ => false,
    }));

    assert!(final_a.items.iter().any(|item| match item {
        TranscriptItem::ToolCall(tc) => {
            tc.name == "niumadev__render_html"
                && tc
                    .output_text
                    .as_deref()
                    .is_some_and(|out| out.contains("r-123"))
        }
        _ => false,
    }));

    assert_eq!(final_a.slots.plan.len(), 2);
    assert_eq!(
        final_a
            .slots
            .usage
            .as_ref()
            .map(|u| (u.used_tokens, u.window_tokens)),
        Some((18_400, 200_000))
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
    assert!(!assistant_b.contains("Thread A"));
    assert!(final_b.slots.plan.is_empty());

    // Verify list_chats directly via CodexClient on the same shared server, plus fork & resume.
    let key = CodexPoolKey {
        provider_id: provider.id.clone(),
        binary_path: "codex".to_string(),
        home_path: "/tmp/codex-home".to_string(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let shared = pool.acquire(key);
    let (probe_client, _probe_rx) = CodexClient::new(shared);

    probe_client.initialize().await.expect("probe init");

    let listed = probe_client
        .list_chats(Some(cwd.clone()))
        .await
        .expect("list threads");

    assert_eq!(listed.len(), 3);

    probe_client.close().await;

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
            bot_context: None,
        })
        .await
        .expect("resume chat");

    assert_eq!(resumed.chat_id(), chat_c.chat_id());
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_single_chat_close_isolation_idle_teardown_and_crash_reconnect() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_millis(90)).await;

    let provider = make_codex_provider("codex", "/tmp/codex-idle", true, Vec::new());

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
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
            bot_session: None,
        })
        .await
        .expect("create B");

    let key = CodexPoolKey {
        provider_id: provider.id.clone(),
        binary_path: "codex".to_string(),
        home_path: "/tmp/codex-idle".to_string(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let shared_server = pool.acquire(key);

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);
    assert_eq!(shared_server.active_subscriber_count(), 2);

    // Closing Chat A must NOT terminate the shared server or disrupt Chat B.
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
        .expect("submit B after closing A");

    wait_for_turns(&chat_b, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat_b, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    // Closing the last subscriber triggers idle teardown after 90ms.
    runtime.close_chat(&chat_b.chat_id()).await;

    assert_eq!(shared_server.active_subscriber_count(), 0);

    let deadline = Instant::now() + Duration::from_secs(2);

    while shared_server.is_running() && Instant::now() < deadline {
        sleep(Duration::from_millis(15)).await;
    }

    assert!(
        !shared_server.is_running(),
        "expected shared server to tear down after idle timeout"
    );

    // Creating Chat C transparently spawns a fresh shared server.
    let chat_c = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: Some("C".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create C");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);
    assert!(shared_server.is_running());

    // Simulating unexpected EOF disconnects attached chats and lets new chats reconnect cleanly.
    state.trigger_latest_crash();

    wait_for_phase(&chat_c, ChatPhase::Error, Duration::from_secs(5)).await;

    let chat_d = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("D".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create D after crash");

    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 3);

    runtime
        .submit_prompt(
            &chat_d.chat_id(),
            "reconnected_ok".to_string(),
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
async fn codex_approvals_user_input_elicitation_cancel_and_auth_error() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider = make_codex_provider("codex", "/tmp/codex-interactive", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("Interactive".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    runtime
        .submit_prompt(
            &chat_id,
            "interactive_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit interactive");

    // 1. Command approval -> acceptForSession
    let perm_id_1 = wait_for_permission(&chat).await;

    runtime
        .respond_permission(
            &chat_id,
            &perm_id_1,
            PermissionDecision::Selected {
                option_id: "accept_session".to_string(),
            },
        )
        .expect("reply cmd approval");

    // 2. File change approval -> accept
    let perm_id_2 = wait_for_permission_ne(&chat, &perm_id_1).await;

    runtime
        .respond_permission(
            &chat_id,
            &perm_id_2,
            PermissionDecision::Selected {
                option_id: "accept".to_string(),
            },
        )
        .expect("reply file approval");

    // 3. Sandbox permissions approval -> allow_session
    let perm_id_3 = wait_for_permission_ne(&chat, &perm_id_2).await;

    runtime
        .respond_permission(
            &chat_id,
            &perm_id_3,
            PermissionDecision::Selected {
                option_id: "allow_session".to_string(),
            },
        )
        .expect("reply perm approval");

    // 4. Tool user input question
    let q_id = wait_for_question(&chat).await;

    let mut answers = BTreeMap::new();

    answers.insert("env".to_string(), json!("staging"));

    runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .expect("reply user input");

    // 5. MCP URL elicitation
    let url_id = wait_for_url(&chat).await;

    runtime
        .respond_url(&chat_id, &url_id, UrlDecision::Accepted)
        .expect("reply url elicitation");

    wait_for_turns(&chat, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    // Request 106 was auto-resolved via serverRequest/resolved, so no reply should exist for it.
    assert!(!state.server_replies.lock().contains_key("106"));

    // 6. Interrupt turn and verify queued prompt pauses cleanly.
    runtime
        .submit_prompt(&chat_id, "slow_turn".to_string(), Vec::new(), Vec::new())
        .expect("submit slow turn");

    let wait_deadline = Instant::now() + Duration::from_secs(3);

    while Instant::now() < wait_deadline {
        let (snap, _) = chat.attach(None);

        let has_delta = snap.items.iter().any(|item| match item {
            TranscriptItem::AssistantMessage(msg) => msg.text.contains("Working on long"),
            _ => false,
        });

        if has_delta {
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

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert_eq!(state.interrupts.lock().len(), 1);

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

    // 7. Auth failure transitions to AuthRequired.
    runtime
        .submit_prompt(&chat_id, "auth_fail".to_string(), Vec::new(), Vec::new())
        .expect("submit auth fail");

    wait_for_phase(&chat, ChatPhase::AuthRequired, Duration::from_secs(5)).await;

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_config_mutations_serialized_and_pool_key_isolation() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider_restricted =
        make_codex_provider("codex-a", "/tmp/codex-home-a", false, Vec::new());

    let provider_other_home = make_codex_provider(
        "codex-b",
        "/tmp/codex-home-b",
        true,
        vec![ProviderEnvVar {
            id: "env-1".to_string(),
            name: "CUSTOM_CODEX_FLAG".to_string(),
            value: "1".to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        }],
    );

    runtime
        .upsert_provider(&provider_restricted)
        .await
        .expect("seed codex-a");

    runtime
        .upsert_provider(&provider_other_home)
        .await
        .expect("seed codex-b");

    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider_restricted,
            cwd: cwd.clone(),
            title: Some("Restricted".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create restricted chat");

    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider_other_home,
            cwd,
            title: Some("Other Home".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create second pool chat");

    assert_eq!(pool.pool_size(), 2);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 2);

    let chat_a_id = chat_a.chat_id();

    // Bypass mode is enabled by default even for legacy configs with allow_bypass_permissions = false.
    runtime
        .set_mode(&chat_a_id, "full-access".to_string())
        .await
        .expect("full-access should succeed by default");

    assert!(
        chat_a
            .config_options()
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "full-access")
    );

    // Valid mode, model, and effort changes update config options cleanly.
    runtime
        .set_mode(&chat_a_id, "plan".to_string())
        .await
        .expect("set plan mode");

    runtime
        .set_config_option(&chat_a_id, "model".to_string(), "gpt-5.3-mini".to_string())
        .await
        .expect("set model");

    runtime
        .set_config_option(&chat_a_id, "thought_level".to_string(), "high".to_string())
        .await
        .expect("set effort");

    // Failed server model update must not corrupt committed local model state.
    *state.reject_next_settings_model.lock() = Some("gpt-5.4-codex".to_string());

    let reject_err = runtime
        .set_config_option(&chat_a_id, "model".to_string(), "gpt-5.4-codex".to_string())
        .await
        .expect_err("rejected model must fail");

    assert_eq!(reject_err.code(), DomainErrorCode::InvalidRequest);

    let (snap, _) = chat_a.attach(None);

    assert!(
        snap.slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "model" && opt.current_value == "gpt-5.3-mini" })
    );
    assert!(
        snap.slots
            .config_options
            .iter()
            .any(|opt| { opt.id == "thought_level" && opt.current_value == "high" })
    );
    assert_ne!(chat_a.chat_id(), chat_b.chat_id());

    runtime.shutdown().await;

    assert_eq!(pool.pool_size(), 0);
}

#[tokio::test]
async fn json_rpc_queued_cancel_timeout_and_error_codes() {
    let (client_stream, peer_stream) = duplex(1024);
    let (client_read, client_write) = split(client_stream);

    let (peer_read, mut peer_write) = split(peer_stream);

    let transport_config = StdioTransportConfig {
        max_frame_bytes: 2048,
        max_write_queue_items: 16,
        read_channel_capacity: 16,
    };

    let (transport, incoming_rx) =
        StdioLineTransport::start(client_read, client_write, transport_config);

    let (rpc, _events) = JsonRpcClient::start(transport, incoming_rx);

    // 1. Oversized single request fails locally without closing the shared JSON-RPC client.
    let huge = "x".repeat(4096);

    let oversized_err = rpc
        .request("echo", json!({ "data": huge }), DEFAULT_JSON_RPC_TIMEOUT)
        .await
        .expect_err("oversized payload must fail");

    assert_eq!(oversized_err.code(), DomainErrorCode::InvalidRequest);
    assert!(!rpc.is_closed());

    // 2. Fill the tiny duplex pipe buffer so a subsequent enqueue stays queued and can be cancelled.
    let filler = "a".repeat(800);

    let _fill_1 = rpc
        .enqueue_request("slow_fill", json!({ "p": filler }), Duration::from_secs(5))
        .expect("fill 1");

    let _fill_2 = rpc
        .enqueue_request("slow_fill", json!({ "p": filler }), Duration::from_secs(5))
        .expect("fill 2");

    let _fill_3 = rpc
        .enqueue_request("slow_fill", json!({ "p": filler }), Duration::from_secs(5))
        .expect("fill 3");

    let cancellable = rpc
        .enqueue_request(
            "never_sent",
            json!({ "marker": "CANCEL_ME" }),
            Duration::from_secs(5),
        )
        .expect("enqueue cancellable");

    let outcome = cancellable.cancel_token.cancel();

    assert_eq!(outcome, WriteCancelOutcome::RemovedFromQueue);

    let cancel_err = cancellable
        .response
        .await
        .expect_err("cancelled call must return error");

    assert_eq!(cancel_err.code(), DomainErrorCode::InvalidRequest);

    // Now start reading peer stream and respond selectively.
    let seen_methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_methods);

    let peer_task = tokio::spawn(async move {
        let mut reader = BufReader::new(peer_read);
        let mut line = String::new();

        loop {
            line.clear();

            let Ok(bytes) = reader.read_line(&mut line).await else {
                break;
            };

            if bytes == 0 {
                break;
            }

            let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };

            let method = msg
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();

            let id = msg.get("id").cloned().unwrap_or(Value::Null);

            seen_clone.lock().push(method.clone());

            let reply = match method.as_str() {
                "slow_fill" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                "hang_once" => continue,
                "missing_method" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "Method not found" }
                }),
                "bad_params" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "Invalid params" }
                }),
                "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": { "pong": true } }),
                _ => continue,
            };

            let encoded = format!("{reply}\n");
            let _ = peer_write.write_all(encoded.as_bytes()).await;
            let _ = peer_write.flush().await;
        }
    });

    // 3. Per-request timeout fails only that call; client stays open for subsequent calls.
    let timeout_err = rpc
        .request("hang_once", json!({}), Duration::from_millis(50))
        .await
        .expect_err("hang_once must time out");

    assert_eq!(timeout_err.code(), DomainErrorCode::Internal);
    assert!(!rpc.is_closed());

    // 4. JSON-RPC error code mapping.
    let unsupported_err = rpc
        .request("missing_method", json!({}), DEFAULT_JSON_RPC_TIMEOUT)
        .await
        .expect_err("missing_method must fail");

    assert_eq!(unsupported_err.code(), DomainErrorCode::Unsupported);

    let invalid_err = rpc
        .request("bad_params", json!({}), DEFAULT_JSON_RPC_TIMEOUT)
        .await
        .expect_err("bad_params must fail");

    assert_eq!(invalid_err.code(), DomainErrorCode::InvalidRequest);

    // 5. Healthy request succeeds and cancelled method was never transmitted.
    let ok = rpc
        .request("ping", json!({}), DEFAULT_JSON_RPC_TIMEOUT)
        .await
        .expect("ping must succeed");

    assert_eq!(ok["pong"], json!(true));
    assert!(!seen_methods.lock().iter().any(|m| m == "never_sent"));

    rpc.close().await;
    peer_task.abort();
}

#[tokio::test]
async fn codex_oversized_prompt_and_missing_resume_isolate_shared_server() {
    let state = FakeCodexState::new(Duration::ZERO);

    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });

    let pool = CodexProcessPool::with_options(
        connector,
        Duration::from_secs(30),
        StdioTransportConfig {
            max_frame_bytes: 2048,
            max_write_queue_items: 16,
            read_channel_capacity: 64,
        },
    );

    let key = CodexPoolKey {
        provider_id: ProviderId::from("codex-iso"),
        binary_path: "codex".to_string(),
        home_path: "/tmp/codex-iso".to_string(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let server = pool.acquire(key);
    let (client_a, _rx_a) = CodexClient::new(Arc::clone(&server));
    let (client_b, _rx_b) = CodexClient::new(Arc::clone(&server));

    client_a.initialize().await.expect("init A");
    client_b.initialize().await.expect("init B");

    let start_a = client_a
        .start_chat("/tmp/ws".to_string(), Vec::new(), Vec::new())
        .await
        .expect("start A");

    let start_b = client_b
        .start_chat("/tmp/ws".to_string(), Vec::new(), Vec::new())
        .await
        .expect("start B");

    // Oversized prompt on Client A must fail locally without tearing down shared server.
    let huge_prompt = PromptSubmission {
        text: "z".repeat(4096),
        images: Vec::new(),
        references: Vec::new(),
        title_prompt: None,
    };

    let err = client_a
        .send_prompt(start_a.external_chat_id.clone(), huge_prompt)
        .await
        .expect_err("oversized prompt should fail");

    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    assert!(server.is_running());

    // Missing thread resume returns NotFound without breaking shared server.
    let missing_err = client_a
        .resume_chat(
            ExternalChatId::from("missing-thread"),
            "/tmp/ws".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect_err("missing thread should return not found");

    assert_eq!(missing_err.code(), DomainErrorCode::NotFound);
    assert!(server.is_running());

    // Client B on the same shared server continues operating with zero reconnects.
    let ok_prompt = PromptSubmission {
        text: "still_healthy".to_string(),
        images: Vec::new(),
        references: Vec::new(),
        title_prompt: None,
    };

    let outcome = client_b
        .send_prompt(start_b.external_chat_id.clone(), ok_prompt)
        .await
        .expect("client B turn must succeed");

    assert_eq!(outcome.stop_reason, PromptStopReason::EndTurn);
    assert_eq!(state.spawn_count.load(Ordering::SeqCst), 1);

    // Concurrent config mutations serialize cleanly without clobbering each other.
    let (m_res, mod_res, eff_res) = tokio::join!(
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "mode".to_string(),
            "plan".to_string(),
        ),
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "model".to_string(),
            "gpt-5.3-mini".to_string(),
        ),
        client_b.set_config_option(
            start_b.external_chat_id.clone(),
            "thought_level".to_string(),
            "high".to_string(),
        ),
    );

    m_res.expect("mode ok");
    mod_res.expect("model ok");

    let final_opts = eff_res.expect("effort ok");

    assert!(
        final_opts
            .iter()
            .any(|opt| opt.id == "mode" && opt.current_value == "plan")
    );
    assert!(
        final_opts
            .iter()
            .any(|opt| opt.id == "model" && opt.current_value == "gpt-5.3-mini")
    );
    assert!(
        final_opts
            .iter()
            .any(|opt| opt.id == "thought_level" && opt.current_value == "high")
    );

    client_a.close().await;
    client_b.close().await;
    pool.shutdown().await;
}

#[tokio::test]
async fn codex_native_rewind_uses_thread_revert_and_falls_back_to_rollback() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider = make_codex_provider("codex", "/tmp/codex-home", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider.clone(),
            cwd,
            title: Some("Codex Rewind".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create codex chat");

    let chat_id = chat.chat_id();
    let thread_id = chat.external_chat_id();

    let (snap0, _) = chat.attach(None);

    let caps = snap0
        .slots
        .rewind_capabilities
        .expect("Codex rewind capabilities exposed");

    assert!(caps.conversation);
    assert!(!caps.files);

    for (prompt, turns) in [("codex_turn_one", 1), ("codex_turn_two", 2)] {
        runtime
            .submit_prompt(&chat_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit codex prompt");

        wait_for_turns(&chat, turns, Duration::from_secs(5)).await;
        wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;
    }

    // Codex rejects file rewind cleanly.
    let files_err = runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat_id.clone(),
            provider: provider.clone(),
            target_turn: 2,
            scope: RewindScope::FilesOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await;

    assert!(files_err.is_err());

    // Modern Codex server uses thread/revert with beforeTurnId.
    let outcome = runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat_id.clone(),
            provider: provider.clone(),
            target_turn: 2,
            scope: RewindScope::ConversationOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("codex thread/revert");

    assert_eq!(
        outcome.restored_prompt.as_ref().map(|d| d.text.as_str()),
        Some("codex_turn_two")
    );
    assert_eq!(
        *state.revert_requests.lock(),
        vec![(thread_id.as_str().to_string(), "turn-2".to_string())]
    );
    assert!(state.rollback_requests.lock().is_empty());
    assert!(chat.attach(None).0.items.iter().all(|item| item.turn() < 2));

    // Send a replacement Turn 2, then simulate an older Codex server lacking thread/revert.
    runtime
        .submit_prompt(
            &chat_id,
            "codex_turn_two_retry".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit retry turn 2");

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    *state.reject_thread_revert.lock() = true;

    let fallback = runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat_id.clone(),
            provider,
            target_turn: 2,
            scope: RewindScope::ConversationOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("codex thread/rollback fallback");

    assert_eq!(
        fallback.restored_prompt.as_ref().map(|d| d.text.as_str()),
        Some("codex_turn_two_retry")
    );
    assert_eq!(
        *state.rollback_requests.lock(),
        vec![(thread_id.as_str().to_string(), 1)]
    );
    assert!(chat.attach(None).0.items.iter().all(|item| item.turn() < 2));

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_unauthenticated_fails_fast_recovers_after_login_and_settles_error_notification() {
    struct AuthTestConnector {
        spawn_count: Arc<AtomicUsize>,
        signed_in: Arc<AtomicBool>,
        emit_error_without_completed: Arc<AtomicBool>,
    }

    impl CodexServerConnector for AuthTestConnector {
        fn connect(
            &self,
            config: &CodexServerConfig,
        ) -> BoxFuture<'_, Result<ConnectedCodexServer, ChatError>> {
            let spawn_count = Arc::clone(&self.spawn_count);
            let signed_in = Arc::clone(&self.signed_in);
            let emit_error = Arc::clone(&self.emit_error_without_completed);
            let transport_config = config.transport_config;

            Box::pin(async move {
                spawn_count.fetch_add(1, Ordering::SeqCst);

                let (client_stream, server_stream) = duplex(128 * 1024);
                let (client_read, client_write) = split(client_stream);

                let (server_read, mut server_write) = split(server_stream);

                tokio::spawn(async move {
                    let mut lines = BufReader::new(server_read).lines();

                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(value) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };

                        let method = value.get("method").and_then(Value::as_str).unwrap_or("");
                        let id = value.get("id").cloned();

                        let mut outgoing = Vec::new();

                        match method {
                            "initialize" => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": { "userAgent": "codex/0.116.0" }
                                    }));
                                }
                            }
                            "account/read" => {
                                if let Some(req_id) = id {
                                    let account = if signed_in.load(Ordering::SeqCst) {
                                        json!({ "email": "dev@example.com" })
                                    } else {
                                        Value::Null
                                    };

                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "requiresOpenaiAuth": true,
                                            "account": account
                                        }
                                    }));
                                }
                            }
                            "model/list" => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "data": [
                                                {
                                                    "id": "gpt-5.4-codex",
                                                    "model": "gpt-5.4-codex",
                                                    "displayName": "GPT-5.4 Codex",
                                                    "isDefault": true,
                                                    "defaultReasoningEffort": "medium",
                                                    "supportedReasoningEfforts": [
                                                        { "reasoningEffort": "medium" }
                                                    ]
                                                }
                                            ]
                                        }
                                    }));
                                }
                            }
                            "thread/start" => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "thread": {
                                                "id": "thread-auth-1",
                                                "model": "gpt-5.4-codex"
                                            }
                                        }
                                    }));
                                }
                            }
                            "turn/start" => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": {
                                            "turn": {
                                                "id": "turn-auth-1",
                                                "status": "inProgress"
                                            }
                                        }
                                    }));
                                }

                                if emit_error.load(Ordering::SeqCst) {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "method": "error",
                                        "params": {
                                            "threadId": "thread-auth-1",
                                            "willRetry": false,
                                            "error": {
                                                "message": "401 Unauthorized: token expired"
                                            }
                                        }
                                    }));
                                }
                            }
                            _ => {
                                if let Some(req_id) = id {
                                    outgoing.push(json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "error": {
                                            "code": -32601,
                                            "message": "Method not found"
                                        }
                                    }));
                                }
                            }
                        }

                        for payload in outgoing {
                            let encoded = format!("{payload}\n");

                            if server_write.write_all(encoded.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });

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

    let spawn_count = Arc::new(AtomicUsize::new(0));
    let signed_in = Arc::new(AtomicBool::new(false));
    let emit_error = Arc::new(AtomicBool::new(true));

    let connector = Arc::new(AuthTestConnector {
        spawn_count: Arc::clone(&spawn_count),
        signed_in: Arc::clone(&signed_in),
        emit_error_without_completed: Arc::clone(&emit_error),
    });

    let pool = CodexProcessPool::new(connector);

    let key = CodexPoolKey {
        provider_id: ProviderId::from("codex"),
        binary_path: String::new(),
        home_path: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    // 1. Unauthenticated initialize must fail fast with AuthRequired instead of hanging on turn/start.
    let server = pool.acquire(key.clone());
    let (client_1, _events_1) = CodexClient::new(Arc::clone(&server));

    let init_err = timeout(Duration::from_secs(3), client_1.initialize())
        .await
        .expect("unauthenticated initialize must not hang")
        .expect_err("unauthenticated initialize must return AuthRequired");

    assert_eq!(init_err.code(), DomainErrorCode::AuthRequired);
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    client_1.close().await;

    // 2. After running `codex login`, the next initialize spawns a fresh server and succeeds.
    signed_in.store(true, Ordering::SeqCst);

    let (client_2, _events_2) = CodexClient::new(pool.acquire(key));

    timeout(Duration::from_secs(3), client_2.initialize())
        .await
        .expect("signed-in initialize must finish quickly")
        .expect("signed-in initialize must succeed");

    assert_eq!(
        spawn_count.load(Ordering::SeqCst),
        2,
        "unauthenticated server must not be cached stale across reconnect"
    );

    // 3. A fatal `error` notification without `turn/completed` must settle send_prompt immediately.
    let started = client_2
        .start_chat("/tmp".to_string(), Vec::new(), Vec::new())
        .await
        .expect("start codex thread");

    let turn_err = timeout(
        Duration::from_secs(3),
        client_2.send_prompt(
            started.external_chat_id,
            PromptSubmission {
                text: "Hello".to_string(),
                images: Vec::new(),
                references: Vec::new(),
                title_prompt: None,
            },
        ),
    )
    .await
    .expect("fatal error notification must settle turn instead of hanging")
    .expect_err("error notification must fail turn");

    assert_eq!(turn_err.code(), DomainErrorCode::AuthRequired);
    assert_eq!(turn_err.user_message(), "401 Unauthorized: token expired");

    client_2.close().await;
    pool.shutdown().await;
}

#[tokio::test]
async fn codex_client_fetches_workspace_skills_and_attaches_skill_inputs() {
    let state = FakeCodexState::new(Duration::ZERO);

    *state.skills_response.lock() = Some(json!({
        "data": [
            {
                "cwd": "/repo",
                "skills": [
                    {
                        "name": "review-pr",
                        "shortDescription": "Review pull request",
                        "path": "/repo/.codex/skills/review-pr/SKILL.md",
                        "enabled": true
                    },
                    {
                        "name": "disabled-skill",
                        "description": "Hidden",
                        "path": "/repo/.codex/skills/disabled/SKILL.md",
                        "enabled": false
                    }
                ]
            }
        ]
    }));

    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });

    let pool = CodexProcessPool::new(connector);

    let key = CodexPoolKey {
        provider_id: ProviderId::from("codex-skills"),
        binary_path: String::new(),
        home_path: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let server = pool.acquire(key);
    let (client, _events) = CodexClient::new(server);

    client.initialize().await.expect("initialize codex");

    let started = client
        .start_chat("/repo".to_string(), Vec::new(), Vec::new())
        .await
        .expect("start codex chat");

    assert_eq!(started.commands.len(), 1);
    assert_eq!(started.commands[0].name, "review-pr");
    assert_eq!(started.commands[0].description, "Review pull request");
    assert_eq!(started.commands[0].command_type, SlashCommandType::Skill);
    assert_eq!(
        started.commands[0].path.as_deref(),
        Some("/repo/.codex/skills/review-pr/SKILL.md")
    );

    let outcome = client
        .send_prompt(
            started.external_chat_id,
            PromptSubmission {
                text: "Please run $review-pr on this diff".to_string(),
                images: Vec::new(),
                references: Vec::new(),
                title_prompt: None,
            },
        )
        .await
        .expect("send codex prompt with skill");

    assert_eq!(outcome.stop_reason, PromptStopReason::EndTurn);

    let recorded = state.turn_inputs.lock().clone();

    assert_eq!(recorded.len(), 1);

    let items = recorded[0].as_array().expect("turn input array");

    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["type"], "text");
    assert_eq!(items[0]["text"], "Please run $review-pr on this diff");
    assert_eq!(items[1]["type"], "skill");
    assert_eq!(items[1]["name"], "review-pr");
    assert_eq!(items[1]["path"], "/repo/.codex/skills/review-pr/SKILL.md");

    client.close().await;
    pool.shutdown().await;
}

#[tokio::test]
async fn codex_thread_start_nests_mcp_servers_inside_config() {
    let state = FakeCodexState::new(Duration::ZERO);

    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });

    let pool = CodexProcessPool::new(connector);

    let key = CodexPoolKey {
        provider_id: ProviderId::from("codex-mcp"),
        binary_path: String::new(),
        home_path: String::new(),
        allow_bypass_permissions: true,
        extra_args: Vec::new(),
        env_overrides: BTreeMap::new(),
        unset_env: Vec::new(),
        debug_log: false,
    };

    let server = pool.acquire(key);
    let (client, _events) = CodexClient::new(server);

    client.initialize().await.expect("initialize codex");

    let mcp_servers = vec![McpServerConfig {
        id: McpServerId::from("mcp-docs"),
        name: "docs_mcp".to_string(),
        scope: McpServerScope::Global,
        workspace_id: None,
        enabled: true,
        transport: McpTransportConfig::Stdio {
            command: "node".to_string(),
            args: vec!["docs.js".to_string()],
            env: Vec::new(),
            share_via_http: false,
        },
        updated_at_ms: 1,
    }];

    client
        .start_chat("/repo".to_string(), Vec::new(), mcp_servers)
        .await
        .expect("start codex chat with MCP");

    let recorded = state.thread_start_params.lock().clone();

    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].get("mcpServers").is_none());
    assert_eq!(recorded[0]["config"]["thread_unload_delay_secs"], json!(0));
    assert_eq!(
        recorded[0]["config"]["mcp_servers"]["docs_mcp"]["command"],
        json!("node")
    );

    client.close().await;
    pool.shutdown().await;
}

#[tokio::test]
async fn codex_forwards_workspace_additional_dirs_to_thread_and_sandbox_policy() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path().to_string_lossy().to_string();
    let extra_a = dir.path().join("shared-a").to_string_lossy().to_string();
    let extra_b = dir.path().join("shared-b").to_string_lossy().to_string();

    let state = FakeCodexState::new(Duration::ZERO);

    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });

    let pool = Arc::new(CodexProcessPool::new(connector));

    let factory = Arc::new(DefaultAgentClientFactory::with_codex_pool(Arc::clone(
        &pool,
    )));

    let db = Database::open(dir.path().join("runtime.db")).expect("open sqlite");

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-codex-dirs"),
        name: "Codex Dirs".to_string(),
        root_path: root.clone(),
        additional_dirs: vec![
            extra_a.clone(),
            "  ".to_string(),
            root.clone(),
            extra_b.clone(),
            extra_a.clone(),
        ],
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    db.write(move |db| {
        db.upsert_provider(&make_codex_provider("codex", "", true, Vec::new()), 1)?;

        db.upsert_workspace(&ws_seed, None)
    })
    .await
    .expect("seed codex dirs");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("open blobs"));

    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("open html renders"));

    let mut config = ChatRuntimeConfig::new(db, blobs, html_renders);

    config.coalesce_ms = 5;
    config.client_factory = Some(factory);

    let runtime = ChatRuntime::start(config).await.expect("start runtime");
    let provider = make_codex_provider("codex-dirs", "", true, Vec::new());

    runtime
        .upsert_provider(&provider)
        .await
        .expect("seed provider");

    let expected_roots = json!([root, extra_a, extra_b]);

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id: WorkspaceId::from("ws-codex-dirs"),
            provider: provider.clone(),
            cwd: root.clone(),
            title: Some("Codex Additional Dirs".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_session: None,
        })
        .await
        .expect("create codex chat");

    assert_eq!(
        state.thread_start_params.lock()[0]["runtimeWorkspaceRoots"],
        expected_roots
    );

    chat.submit_prompt("hello".to_string(), Vec::new(), Vec::new())
        .expect("submit codex prompt");

    timeout(Duration::from_secs(5), async {
        loop {
            let (snap, _) = chat.attach(None);

            if snap.slots.phase == ChatPhase::Ready
                && snap
                    .items
                    .iter()
                    .any(|item| matches!(item, TranscriptItem::AssistantMessage(_)))
            {
                break;
            }

            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("codex turn ready");

    assert_eq!(
        state.turn_start_params.lock()[0]["sandboxPolicy"]["writableRoots"],
        expected_roots
    );

    chat.set_mode("ask".to_string())
        .await
        .expect("switch codex mode");

    assert_eq!(
        state.settings_updates.lock().last().unwrap()["sandboxPolicy"]["writableRoots"],
        expected_roots
    );

    let _forked = runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat.chat_id(),
            provider: provider.clone(),
            max_seq_inclusive: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("fork codex chat");

    assert_eq!(
        state.thread_fork_params.lock()[0]["runtimeWorkspaceRoots"],
        expected_roots
    );

    let chat_id = chat.chat_id();

    runtime.hibernate_chat(&chat_id).await;

    let _resumed = runtime
        .resume_chat(ResumeChatRequest {
            chat_id,
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_context: None,
        })
        .await
        .expect("resume codex chat");

    assert_eq!(
        state.thread_resume_params.lock()[0]["runtimeWorkspaceRoots"],
        expected_roots
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_sticky_thought_level_persists_across_switches_chats_and_invalidates_on_save() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path().to_string_lossy().to_string();

    let state = FakeCodexState::new(Duration::ZERO);

    let connector = Arc::new(FakeCodexConnector {
        state: Arc::clone(&state),
    });

    let pool = Arc::new(CodexProcessPool::new(connector));

    let factory = Arc::new(DefaultAgentClientFactory::with_codex_pool(Arc::clone(
        &pool,
    )));

    let db = Database::open(dir.path().join("runtime.db")).expect("open sqlite");

    let ws_seed = WorkspaceConfig {
        id: WorkspaceId::from("ws-sticky"),
        name: "Sticky".to_string(),
        root_path: root.clone(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    };

    db.write(move |db| {
        db.upsert_provider(&make_codex_provider("codex", "", true, Vec::new()), 1)?;

        db.upsert_workspace(&ws_seed, None)
    })
    .await
    .expect("seed sticky test");

    let blobs = Arc::new(BlobStore::open(dir.path().join("blobs")).expect("open blobs"));

    let html_renders =
        Arc::new(HtmlRenderStore::open(dir.path().join("html")).expect("open html renders"));

    let mut config = ChatRuntimeConfig::new(db, blobs, html_renders);

    config.coalesce_ms = 5;
    config.client_factory = Some(factory);

    let runtime = ChatRuntime::start(config).await.expect("start runtime");

    let mut provider = make_codex_provider("codex-sticky", "", true, Vec::new());

    runtime
        .save_provider(&provider)
        .await
        .expect("save initial provider");

    let read_thought = |chat: &Arc<ActiveChat>| -> String {
        chat.config_options()
            .into_iter()
            .find(|opt| opt.id == "thought_level")
            .expect("thought_level option")
            .current_value
    };

    // 1. Chat A: set xhigh on gpt-5.4-codex, switch to gpt-5.3-mini (high), switch back to gpt-5.4-codex.
    let chat_a = runtime
        .create_chat(CreateChatRequest {
            workspace_id: WorkspaceId::from("ws-sticky"),
            provider: provider.clone(),
            cwd: root.clone(),
            title: Some("Chat A".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat A");

    assert_eq!(read_thought(&chat_a), "medium");

    chat_a
        .set_config_option("thought_level".to_string(), "xhigh".to_string())
        .await
        .expect("set xhigh on chat A");

    assert_eq!(read_thought(&chat_a), "xhigh");

    chat_a
        .set_config_option("model".to_string(), "gpt-5.3-mini".to_string())
        .await
        .expect("switch chat A to mini");

    assert_eq!(read_thought(&chat_a), "low");

    chat_a
        .set_config_option("thought_level".to_string(), "high".to_string())
        .await
        .expect("set high on mini in chat A");

    assert_eq!(read_thought(&chat_a), "high");

    // Switching back to gpt-5.4-codex in chat A restores session sticky "xhigh".
    chat_a
        .set_config_option("model".to_string(), "gpt-5.4-codex".to_string())
        .await
        .expect("switch chat A back to codex");

    assert_eq!(read_thought(&chat_a), "xhigh");

    // 2. Chat B: fresh session seeds gpt-5.4-codex -> medium locally, while switching to
    // gpt-5.3-mini picks up cross-chat sticky "high" from Chat A.
    let chat_b = runtime
        .create_chat(CreateChatRequest {
            workspace_id: WorkspaceId::from("ws-sticky"),
            provider: provider.clone(),
            cwd: root,
            title: Some("Chat B".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat B");

    assert_eq!(read_thought(&chat_b), "medium");

    chat_b
        .set_config_option("model".to_string(), "gpt-5.3-mini".to_string())
        .await
        .expect("switch chat B to mini");

    assert_eq!(
        read_thought(&chat_b),
        "high",
        "cross-chat sticky memory must restore manual choice for gpt-5.3-mini"
    );

    // Switching back to gpt-5.4-codex in Chat B restores Chat B's locally seeded "medium".
    chat_b
        .set_config_option("model".to_string(), "gpt-5.4-codex".to_string())
        .await
        .expect("switch chat B back to codex");

    assert_eq!(
        read_thought(&chat_b),
        "medium",
        "chat-local seeded entry must take precedence over cross-chat sticky memory"
    );

    // 3. Updating provider default_thought_level invalidates both runtime and session sticky memory.
    provider.models = Some(ProviderModelSettings {
        default_thought_level: Some("low".to_string()),
        ..ProviderModelSettings::default()
    });

    runtime
        .save_provider(&provider)
        .await
        .expect("save updated provider default effort");

    chat_b
        .set_config_option("model".to_string(), "gpt-5.3-mini".to_string())
        .await
        .expect("switch chat B to mini after invalidation");

    assert_eq!(
        read_thought(&chat_b),
        "low",
        "provider default_thought_level change must clear stale sticky entry"
    );

    chat_b
        .set_config_option("model".to_string(), "gpt-5.4-codex".to_string())
        .await
        .expect("switch chat B to codex after invalidation");

    assert_eq!(
        read_thought(&chat_b),
        "low",
        "provider default_thought_level change must clear session-local sticky entry too"
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_generates_ephemeral_title_syncs_rename_and_handles_thread_name_updated() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_dir, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(30)).await;

    let provider = make_codex_provider("codex", "/tmp/codex-title", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id: workspace_id.clone(),
            provider: provider.clone(),
            cwd: cwd.clone(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create untitled Codex chat");

    let chat_id = chat.chat_id();

    let primary_tid = runtime
        .get_chat(&chat_id)
        .await
        .expect("read record")
        .expect("record")
        .external_chat_id
        .as_str()
        .to_string();

    assert_eq!(chat.attach(None).0.slots.title, "");

    // 1. Slash prompt must not spawn an ephemeral title thread.
    runtime
        .submit_prompt(&chat_id, "/review".to_string(), Vec::new(), Vec::new())
        .expect("submit slash prompt");

    wait_for_turns(&chat, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(state.thread_name_sets.lock().is_empty());
    assert_eq!(chat.attach(None).0.slots.title, "");

    // 2. First plain prompt spawns ephemeral thread_title turn, sets thread name, and unsubscribes.
    runtime
        .submit_prompt(
            &chat_id,
            "Investigate why authentication crashes on cold startup".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit naming prompt");

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    let title_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < title_deadline {
        if chat.attach(None).0.slots.title == "Investigate auth crash"
            && !state.unsubscribed_threads.lock().is_empty()
        {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    let (snap, _) = chat.attach(None);

    assert_eq!(snap.slots.title, "Investigate auth crash");
    assert!(
        snap.slots
            .subagents
            .as_deref()
            .unwrap_or_default()
            .is_empty(),
        "ephemeral title thread must not appear as a subagent"
    );
    assert!(
        !snap.items.iter().any(|item| match item {
            TranscriptItem::AssistantMessage(msg) => msg.text.contains("Investigate auth crash"),
            _ => false,
        }),
        "ephemeral title JSON must not leak into main transcript"
    );
    assert_eq!(
        state.thread_name_sets.lock().as_slice(),
        &[(primary_tid.clone(), "Investigate auth crash".to_string())]
    );
    assert_eq!(state.unsubscribed_threads.lock().len(), 1);

    // 3. Passive thread/name/updated notification on primary thread updates unlocked title.
    state.send_latest_notification(
        "thread/name/updated",
        json!({
            "threadId": primary_tid,
            "threadName": "Remote Updated Title"
        }),
    );

    let remote_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < remote_deadline {
        if chat.attach(None).0.slots.title == "Remote Updated Title" {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(chat.attach(None).0.slots.title, "Remote Updated Title");

    // 4. Manual rename syncs thread/name/set and locks against subsequent thread/name/updated.
    runtime
        .rename_chat(&chat_id, Some("Pinned Codex Title"))
        .await
        .expect("manual Codex rename");

    let rename_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < rename_deadline {
        if state
            .thread_name_sets
            .lock()
            .iter()
            .any(|(tid, name)| tid == &primary_tid && name == "Pinned Codex Title")
        {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert!(
        state
            .thread_name_sets
            .lock()
            .iter()
            .any(|(tid, name)| tid == &primary_tid && name == "Pinned Codex Title")
    );

    state.send_latest_notification(
        "thread/name/updated",
        json!({
            "threadId": primary_tid,
            "threadName": "Late Harness Rename"
        }),
    );

    sleep(Duration::from_millis(80)).await;

    assert_eq!(chat.attach(None).0.slots.title, "Pinned Codex Title");

    // 5. Resuming a chat with thread.name in thread/resume response applies the restored name.
    let chat2 = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: provider.clone(),
            cwd,
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create second Codex chat");

    let chat2_id = chat2.chat_id();

    let chat2_tid = runtime
        .get_chat(&chat2_id)
        .await
        .expect("read chat2")
        .expect("chat2 record")
        .external_chat_id
        .as_str()
        .to_string();

    runtime.hibernate_chat(&chat2_id).await;

    state
        .resume_thread_names
        .lock()
        .insert(chat2_tid, "Resumed Thread Name".to_string());

    let resumed = runtime
        .resume_chat(ResumeChatRequest {
            chat_id: chat2_id,
            provider,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume chat2");

    let resume_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < resume_deadline {
        if resumed.attach(None).0.slots.title == "Resumed Thread Name" {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(resumed.attach(None).0.slots.title, "Resumed Thread Name");

    runtime.shutdown().await;
}

#[tokio::test]
async fn async_question_rejects_incomplete_and_duplicate_answers_and_allows_retry() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_temp, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: make_codex_provider("codex", "", true, Vec::new()),
            cwd,
            title: Some("Question retry".into()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .unwrap();

    let chat_id = chat.chat_id();

    runtime
        .submit_prompt(&chat_id, "async_question_mid_turn".into(), vec![], vec![])
        .unwrap();

    let q_id = wait_for_question(&chat).await;

    let answer = |deadline: Option<Value>| {
        let mut answers = BTreeMap::from([("q_0".to_string(), json!("Staging"))]);

        if let Some(value) = deadline {
            answers.insert("q_1".into(), value);
        }

        runtime.respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
    };

    for incomplete in [
        None,
        Some(json!("  ")),
        Some(Value::Null),
        Some(json!([null])),
        Some(json!({"text":"Friday"})),
        Some(json!(false)),
        Some(json!(0)),
    ] {
        let err = answer(incomplete).await.unwrap_err();

        assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    }

    let answers = BTreeMap::from([
        ("q_0".into(), json!(["Staging"])),
        ("q_1".into(), json!("Friday")),
    ]);

    let err = runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .unwrap_err();

    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
    assert_eq!(wait_for_question(&chat).await, q_id);
    assert!(state.turn_steer_params.lock().is_empty());

    *state.reject_next_steer_error.lock() = Some("Try again".into());

    assert!(answer(Some(json!("Friday"))).await.is_err());
    assert_eq!(wait_for_question(&chat).await, q_id);

    state.delay_steer_ack.store(true, Ordering::Relaxed);

    runtime
        .submit_prompt(&chat_id, "next".into(), vec![], vec![])
        .unwrap();

    let (first, second) =
        tokio::join!(biased; answer(Some(json!("Friday"))), answer(Some(json!("Friday"))));

    first.unwrap();

    assert_eq!(second.unwrap_err().code(), DomainErrorCode::Busy);

    let steers = state.turn_steer_params.lock().clone();

    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["expectedTurnId"], json!("turn-1"));

    assert_steer_before_completion(&chat, steers[0]["input"][0]["text"].as_str().unwrap()).await;

    assert!(
        chat.attach(None)
            .0
            .slots
            .pending_questions
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn queued_question_allows_retry_only_after_the_reply_is_discarded() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_temp, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider: make_codex_provider("codex", "", true, Vec::new()),
            cwd,
            title: Some("Queued answers".into()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .unwrap();

    let id = chat.chat_id();

    runtime
        .submit_prompt(&id, "async_question_mid_turn".into(), vec![], vec![])
        .unwrap();

    let request = wait_for_question(&chat).await;
    let reopen = || runtime.reopen_async_question(&id, "async-mid-1");

    let submit = || {
        runtime.respond_question(
            &id,
            &request,
            QuestionDecision::Accepted {
                answers: BTreeMap::from([
                    ("q_0".into(), json!("Staging")),
                    ("q_1".into(), json!("Friday")),
                ]),
            },
        )
    };

    let queue_reply = || async {
        *state.reject_next_steer_error.lock() = Some("cannot steer".into());

        submit().await.unwrap();

        let snapshot = chat.attach(None).0;
        let queued = snapshot.slots.queued_prompts.unwrap();

        assert_eq!(queued.len(), 1);
        assert_eq!(
            queued[0].async_question_message_id.as_deref(),
            Some("async-mid-1")
        );
        assert_eq!(
            reopen().unwrap_err().code(),
            DomainErrorCode::AlreadyResolved
        );
        assert_eq!(
            submit().await.unwrap_err().code(),
            DomainErrorCode::AlreadyResolved
        );

        queued.into_iter().next().unwrap()
    };

    let item = queue_reply().await;

    assert!(runtime.remove_queued_prompt(&id, &item.id).unwrap());

    reopen().unwrap();

    let item = queue_reply().await;

    runtime
        .update_queued_prompt(&id, &item.id, item.text, vec![], vec![])
        .unwrap();

    assert_eq!(
        reopen().unwrap_err().code(),
        DomainErrorCode::AlreadyResolved
    );

    runtime
        .update_queued_prompt(&id, &item.id, "replacement".into(), vec![], vec![])
        .unwrap();

    reopen().unwrap();
    runtime.clear_queue(&id).unwrap();

    queue_reply().await;

    runtime.clear_queue(&id).unwrap();
    reopen().unwrap();

    let item = queue_reply().await;

    runtime
        .steer_prompt(&id, "continue".into(), vec![], vec![])
        .await
        .unwrap();

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert_eq!(
        reopen().unwrap_err().code(),
        DomainErrorCode::AlreadyResolved
    );

    let inputs = state.turn_inputs.lock().clone();

    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1][0]["text"], item.text);

    // Rewinding past the queued answer turn restores the ability to reopen and re-answer.
    runtime
        .rewind_chat(RewindChatRequest {
            chat_id: id.clone(),
            provider: make_codex_provider("codex", "", true, Vec::new()),
            target_turn: 2,
            scope: RewindScope::ConversationOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .unwrap();

    reopen().unwrap();

    assert_eq!(wait_for_question(&chat).await, request);

    runtime.shutdown().await;
}

async fn assert_steer_before_completion(chat: &Arc<ActiveChat>, text: &str) {
    wait_for_turns(chat, 2, Duration::from_secs(5)).await;

    let snapshot = chat.attach(None).0;

    let position = |predicate: &dyn Fn(&TranscriptItem) -> bool| {
        snapshot
            .items
            .iter()
            .position(predicate)
            .expect("missing turn item")
    };

    let steer = position(
        &|item| matches!(item, TranscriptItem::UserMessage(m) if m.turn == 1 && m.text == text),
    );

    let completed = position(&|item| matches!(item, TranscriptItem::TurnStatus(s) if s.turn == 1));

    let next = position(
        &|item| matches!(item, TranscriptItem::UserMessage(m) if m.turn == 2 && m.text == "next"),
    );

    assert!(steer < completed && completed < next);
}

#[tokio::test]
async fn delayed_direct_and_queued_steers_commit_before_the_next_turn() {
    for from_queue in [false, true] {
        let state = FakeCodexState::new(Duration::ZERO);

        state.delay_steer_ack.store(true, Ordering::Relaxed);

        let (_temp, workspace_id, cwd, _pool, runtime) =
            setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

        let chat = runtime
            .create_chat(CreateChatRequest {
                workspace_id,
                provider: make_codex_provider("codex", "", true, Vec::new()),
                cwd,
                title: Some("Steer ordering".into()),
                mcp_servers: Vec::new(),
                allow_html_file_read: false,
                bot_session: None,
            })
            .await
            .unwrap();

        let id = chat.chat_id();

        runtime
            .submit_prompt(&id, "steerable_turn".into(), vec![], vec![])
            .unwrap();

        timeout(Duration::from_secs(5), async {
            while !state.turn_steer_waiters.lock().contains_key("turn-1") {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        runtime
            .submit_prompt(&id, "next".into(), vec![], vec![])
            .unwrap();

        if from_queue {
            runtime
                .submit_prompt(&id, "steer".into(), vec![], vec![])
                .unwrap();

            let snapshot = chat.attach(None).0;

            let item = snapshot
                .slots
                .queued_prompts
                .as_ref()
                .unwrap()
                .last()
                .unwrap();

            runtime.steer_queued_prompt(&id, &item.id).await.unwrap();
        } else {
            runtime
                .steer_prompt(&id, "steer".into(), vec![], vec![])
                .await
                .unwrap();
        }

        assert_steer_before_completion(&chat, "steer").await;

        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn codex_async_questions_mid_turn_steer_and_answer_later_lifecycle() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_temp, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

    let provider = make_codex_provider("codex", "", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("Async Q".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    // 1. Mid-turn async question arrives without blocking the turn or switching to AwaitingPermission.
    runtime
        .submit_prompt(
            &chat_id,
            "async_question_mid_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit mid-turn async question");

    let q_id = wait_for_question(&chat).await;
    let (snap, _) = chat.attach(None);

    assert_eq!(
        snap.slots.phase,
        ChatPhase::Prompting,
        "async questions must NOT flip phase to AwaitingPermission"
    );

    let pending_q = snap
        .slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
        .expect("pending async question");

    assert_eq!(pending_q.question_request_id, "async-msg:async-mid-1");
    assert_eq!(pending_q.source, QuestionPromptSource::AsyncMessage);
    assert_eq!(pending_q.delivery_mode, QuestionPromptDeliveryMode::Async);
    assert_eq!(pending_q.source_message_id.as_deref(), Some("async-mid-1"));
    assert_eq!(pending_q.questions.len(), 2);

    assert!(snap.items.iter().any(|item| matches!(
        item,
        TranscriptItem::AssistantMessage(msg)
            if msg.async_questions.as_ref().is_some_and(|aq| aq.message_id == "async-mid-1")
    )));

    // 2. Submitting whole-batch answers mid-turn sends real JSON-RPC `turn/steer` (no interrupt).
    let mut answers = BTreeMap::new();

    answers.insert("q_0".to_string(), json!("Staging"));
    answers.insert("q_1".to_string(), json!("Friday"));

    runtime
        .respond_question(&chat_id, &q_id, QuestionDecision::Accepted { answers })
        .await
        .expect("submit mid-turn async answers");

    wait_for_turns(&chat, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(
        state.interrupts.lock().is_empty(),
        "mid-turn async question answer must use turn/steer without interrupting turn"
    );

    let steers = state.turn_steer_params.lock().clone();

    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["expectedTurnId"], json!("turn-1"));

    assert_eq!(
        runtime
            .reopen_async_question(&chat_id, "async-mid-1")
            .unwrap_err()
            .code(),
        DomainErrorCode::AlreadyResolved
    );

    let steer_text = steers[0]["input"][0]["text"]
        .as_str()
        .expect("steer text payload");

    let parsed = nmd_chat_core::parse_async_question_reply_message(steer_text)
        .expect("valid <send_user_message_question_reply> block");

    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].answer, "Staging");
    assert_eq!(parsed[1].answer, "Friday");

    // 3. Async question emitted right before turn completion survives turn end and supports
    // dismiss ("Answer later") + reopen + answering after turn end via `turn/start`.
    runtime
        .submit_prompt(
            &chat_id,
            "async_question_after_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit after-turn async question");

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    let (after_snap, _) = chat.attach(None);

    let after_q = after_snap
        .slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
        .expect("async question must survive turn completion");

    assert_eq!(after_q.question_request_id, "async-msg:async-after-1");

    // Dismiss ("Answer later") clears pending floating card without creating a cancelled receipt.
    runtime
        .respond_question(
            &chat_id,
            &after_q.question_request_id,
            QuestionDecision::Cancelled,
        )
        .await
        .expect("dismiss async question");

    let (dismissed_snap, _) = chat.attach(None);

    assert!(
        dismissed_snap
            .slots
            .pending_questions
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    );
    assert!(
        !dismissed_snap
            .items
            .iter()
            .any(|item| matches!(item, TranscriptItem::QuestionAnswer(_))),
        "deferring an async question must not emit a Cancelled Q&A receipt"
    );

    // A historical question can be reopened without launching a client.
    runtime.hibernate_chat(&chat_id).await;
    runtime.attach_chat(&chat_id, None).await.unwrap();

    let chat = runtime.get_active_chat(&chat_id).unwrap();

    runtime
        .reopen_async_question(&chat_id, "async-after-1")
        .expect("reopen async question");

    let reopened_id = wait_for_question(&chat).await;

    assert_eq!(reopened_id, "async-msg:async-after-1");
    assert!(!chat.is_live());

    let mut late_answers = BTreeMap::new();

    late_answers.insert("q_0".to_string(), json!("Yes"));

    let reply = || QuestionDecision::Accepted {
        answers: late_answers.clone(),
    };

    let failure = runtime
        .respond_question_with_resume(&chat_id, &reopened_id, reply(), |_, _| async {
            Err(ChatError::not_ready("Unable to resume"))
        })
        .await
        .unwrap_err();

    assert_eq!(failure.code(), DomainErrorCode::NotReady);
    assert_eq!(wait_for_question(&chat).await, reopened_id);

    let (started, waiting) = oneshot::channel();

    let interrupted =
        runtime.respond_question_with_resume(&chat_id, &reopened_id, reply(), |_, _| async move {
            started.send(()).unwrap();

            pending().await
        });

    tokio::select! {
        result = interrupted => panic!("unexpected resume result: {result:?}"),
        ready = waiting => ready.unwrap(),
    }

    assert!(!chat.is_live());
    assert_eq!(wait_for_question(&chat).await, reopened_id);

    runtime
        .respond_question(&chat_id, &reopened_id, reply())
        .await
        .expect("answer reopened async question");

    assert!(chat.is_live());

    wait_for_turns(&chat, 3, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    let turn_inputs = state.turn_inputs.lock().clone();

    let last_turn_text = turn_inputs
        .last()
        .and_then(|input| input[0]["text"].as_str())
        .expect("turn/start text");

    let late_parsed = nmd_chat_core::parse_async_question_reply_message(last_turn_text)
        .expect("turn/start reply block");

    assert_eq!(late_parsed.len(), 1);
    assert_eq!(late_parsed[0].answer, "Yes");

    runtime.shutdown().await;
}

#[tokio::test]
async fn codex_native_mid_turn_steer_and_optional_user_input() {
    let state = FakeCodexState::new(Duration::ZERO);

    let (_temp, workspace_id, cwd, _pool, runtime) =
        setup_codex_runtime(Arc::clone(&state), Duration::from_secs(60)).await;

    let provider = make_codex_provider("codex", "", true, Vec::new());

    let chat = runtime
        .create_chat(CreateChatRequest {
            workspace_id,
            provider,
            cwd,
            title: Some("Steer & Optional".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");

    let chat_id = chat.chat_id();

    // 1. Regular mid-turn steer uses native Codex `turn/steer` without cancelling the turn.
    runtime
        .submit_prompt(
            &chat_id,
            "steerable_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("start steerable turn");

    let wait_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < wait_deadline {
        let (snap, _) = chat.attach(None);

        if snap.items.iter().any(|item| {
            matches!(
                item,
                TranscriptItem::AssistantMessage(msg) if msg.text.contains("Running steerable work")
            )
        }) {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    runtime
        .steer_prompt(
            &chat_id,
            "Prioritize tests first".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("native steer_prompt");

    wait_for_turns(&chat, 1, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert!(
        state.interrupts.lock().is_empty(),
        "Codex steer_prompt must use turn/steer instead of turn/interrupt"
    );

    let steers = state.turn_steer_params.lock().clone();

    assert_eq!(steers.len(), 1);
    assert_eq!(
        steers[0]["input"][0]["text"],
        json!("Prioritize tests first")
    );

    // 2. `item/tool/requestUserInput` with `isBlocking: false` normalizes to Optional mode and
    // skipping sends empty `{ "answers": {} }` back to Codex.
    runtime
        .submit_prompt(
            &chat_id,
            "optional_question_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("start optional question turn");

    let opt_id = wait_for_question(&chat).await;
    let (opt_snap, _) = chat.attach(None);

    let opt_prompt = opt_snap
        .slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
        .expect("optional question prompt");

    assert_eq!(
        opt_prompt.delivery_mode,
        QuestionPromptDeliveryMode::Optional
    );

    runtime
        .respond_question(&chat_id, &opt_id, QuestionDecision::Declined)
        .await
        .expect("skip optional question");

    wait_for_turns(&chat, 2, Duration::from_secs(5)).await;
    wait_for_phase(&chat, ChatPhase::Ready, Duration::from_secs(5)).await;

    assert_eq!(
        state.server_replies.lock().get("205"),
        Some(&json!({ "answers": {} }))
    );

    runtime.shutdown().await;
}
