use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_chat::agent_client::{BoxFuture, ClientEvent, SharedAgentClient};
use nmd_chat::claude::{ClaudeClient, ClaudeStreamConnector, ConnectedClaudeStreams};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::{AgentClientFactory, ClientSpawnRequest};
use nmd_chat::stdio_transport::StdioTransportConfig;
use nmd_storage::provider::ProviderOptions;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use crate::common::duplex::{
    JsonLineTx, await_optional_reply, spawn_json_line_peer, start_duplex_stdio_transport,
    str_field, str_path,
};

#[derive(Default)]
pub(super) struct FakeClaudeState {
    pub(super) spawned_args: Vec<Vec<String>>,
    pub(super) received_interrupts: usize,
    pub(super) last_permission_reply: Option<Value>,
    pub(super) last_ask_reply: Option<Value>,
    pub(super) last_elicitation_reply: Option<Value>,
    pub(super) last_user_image_base64_len: Option<usize>,
    pub(super) last_user_has_references: bool,
    pub(super) reject_next_model: Option<String>,
    pub(super) interrupt_tx: Option<oneshot::Sender<()>>,
    pub(super) permission_waiters: HashMap<String, oneshot::Sender<Value>>,
    pub(super) next_message_seq: usize,
    pub(super) rewind_file_requests: Vec<String>,
    pub(super) init_commands_override: Option<Value>,
    pub(super) system_init_slash_commands: Option<Value>,
    pub(super) system_init_skills: Option<Value>,
    pub(super) system_init_effort: Option<String>,
    pub(super) delay_system_init_until_prompt: bool,
    pub(super) applied_effort_levels: Vec<String>,
    pub(super) enable_title_generation: bool,
    pub(super) title_generation_requests: Vec<(String, bool)>,
    pub(super) rename_session_requests: Vec<String>,
}

impl FakeClaudeState {
    pub(super) fn new() -> Self {
        Self {
            next_message_seq: 1,
            ..Self::default()
        }
    }
}

pub(super) struct InMemoryClaudeConnector {
    pub(super) state: Arc<Mutex<FakeClaudeState>>,
}

impl ClaudeStreamConnector for InMemoryClaudeConnector {
    fn connect(
        &self,
        args: Vec<String>,
        _cwd: PathBuf,
    ) -> BoxFuture<'_, Result<ConnectedClaudeStreams, ChatError>> {
        let state = Arc::clone(&self.state);

        Box::pin(async move {
            state.lock().spawned_args.push(args.clone());
            let (transport, incoming_rx, cli_read, cli_write) =
                start_duplex_stdio_transport(256 * 1024, StdioTransportConfig::default());
            spawn_fake_claude_cli(cli_read, cli_write, state, args);

            Ok(ConnectedClaudeStreams {
                transport,
                incoming_rx,
                process: None,
            })
        })
    }
}

pub(super) struct InMemoryClaudeFactory {
    pub(super) state: Arc<Mutex<FakeClaudeState>>,
}

impl AgentClientFactory for InMemoryClaudeFactory {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        let state = Arc::clone(&self.state);
        let allow_bypass = matches!(
            &request.provider.options,
            ProviderOptions::Claude(opts) if opts.allow_bypass_permissions
        );

        Box::pin(async move {
            let connector: Arc<dyn ClaudeStreamConnector> =
                Arc::new(InMemoryClaudeConnector { state });
            let (client, events_rx) =
                ClaudeClient::with_connector(connector, allow_bypass, Vec::new());
            Ok((client as SharedAgentClient, events_rx))
        })
    }
}

fn send_control_ok(out_tx: &JsonLineTx, req_id: &str, response: Value) {
    out_tx.send(json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": req_id, "response": response }
    }));
}

fn send_control_err(out_tx: &JsonLineTx, req_id: &str, error: &str) {
    out_tx.send(json!({
        "type": "control_response",
        "response": { "subtype": "error", "request_id": req_id, "error": error }
    }));
}

fn send_stream_event(out_tx: &JsonLineTx, event: Value) {
    out_tx
        .send(json!({ "type": "stream_event", "parent_tool_use_id": Value::Null, "event": event }));
}

fn send_result_ok(out_tx: &JsonLineTx) {
    out_tx.send(json!({ "type": "result", "subtype": "success", "is_error": false }));
}

fn send_system_init(
    out_tx: &JsonLineTx,
    session_id: &str,
    slash_commands: Option<Value>,
    skills: Option<Value>,
    effort: Option<String>,
) {
    let mut init_msg = json!({
        "type": "system",
        "subtype": "init",
        "session_id": session_id,
        "model": "claude-sonnet-4-6",
        "permissionMode": "auto"
    });

    if let Some(slash_cmds) = slash_commands {
        init_msg["slash_commands"] = slash_cmds;
    }
    if let Some(skills) = skills {
        init_msg["skills"] = skills;
    }
    if let Some(effort) = effort {
        init_msg["effort"] = Value::String(effort);
    }

    out_tx.send(init_msg);
}

async fn send_control_request_and_wait(
    out_tx: &JsonLineTx,
    state: &Arc<Mutex<FakeClaudeState>>,
    req_id: &str,
    request: Value,
) -> Value {
    let (tx, rx) = oneshot::channel();
    state
        .lock()
        .permission_waiters
        .insert(req_id.to_string(), tx);
    out_tx.send(json!({ "type": "control_request", "request_id": req_id, "request": request }));

    await_optional_reply(rx).await
}

fn spawn_fake_claude_cli<R, W>(
    incoming: R,
    outgoing: W,
    state: Arc<Mutex<FakeClaudeState>>,
    args: Vec<String>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let session_id = extract_flag_value(&args, "--session-id")
        .or_else(|| extract_flag_value(&args, "--resume"))
        .unwrap_or_else(|| "claude-ext-1".to_string());

    let active_session_id = if args.iter().any(|arg| arg == "--fork-session") {
        format!("{session_id}-fork")
    } else {
        session_id
    };

    let _ = spawn_json_line_peer(
        incoming,
        outgoing,
        None,
        move |msg, out_tx| match str_field(&msg, "type") {
            "control_response" => {
                if let Some(resp_obj) = msg.get("response").and_then(Value::as_object)
                    && let Some(req_id) = resp_obj.get("request_id").and_then(Value::as_str)
                    && let Some(tx) = state.lock().permission_waiters.remove(req_id)
                {
                    let _ = tx.send(resp_obj.get("response").cloned().unwrap_or(Value::Null));
                }
            }
            "control_request" => {
                handle_control_request(&msg, &active_session_id, &state, out_tx);
            }
            "user" => {
                let (delayed_effort, emit) = {
                    let mut guard = state.lock();
                    let emit = guard.delay_system_init_until_prompt;
                    guard.delay_system_init_until_prompt = false;
                    (guard.system_init_effort.clone(), emit)
                };

                if emit {
                    send_system_init(out_tx, &active_session_id, None, None, delayed_effort);
                }

                let prompt_text = extract_user_prompt_text(&msg, &state);
                let out_clone = out_tx.clone();
                let state_clone = Arc::clone(&state);
                tokio::spawn(async move {
                    handle_fake_claude_turn(prompt_text, out_clone, state_clone).await;
                });
            }
            _ => {}
        },
    );
}

fn handle_control_request(
    msg: &Value,
    active_session_id: &str,
    state: &Arc<Mutex<FakeClaudeState>>,
    out_tx: &JsonLineTx,
) {
    let req_id = str_field(msg, "request_id");

    match str_path(msg, &["request", "subtype"]) {
        "initialize" => {
            let (init_commands, sys_slash, sys_skills, sys_effort, delay_init) = {
                let guard = state.lock();

                (
                    guard.init_commands_override.clone().unwrap_or_else(
                        || json!([{ "name": "compact", "description": "Compact context" }]),
                    ),
                    guard.system_init_slash_commands.clone(),
                    guard.system_init_skills.clone(),
                    guard.system_init_effort.clone(),
                    guard.delay_system_init_until_prompt,
                )
            };

            send_control_ok(
                out_tx,
                req_id,
                json!({
                    "session_id": active_session_id,
                    "commands": init_commands,
                    "models": [
                        {
                            "value": "claude-sonnet-4-6",
                            "displayName": "Claude Sonnet 4.6",
                            "supportedEffortLevels": ["low", "medium", "high"],
                            "supportsAdaptiveThinking": true
                        },
                        {
                            "value": "claude-opus-4-6",
                            "displayName": "Claude Opus 4.6",
                            "supportedEffortLevels": ["medium", "high", "max"],
                            "supportsAdaptiveThinking": true
                        }
                    ]
                }),
            );

            if !delay_init {
                send_system_init(out_tx, active_session_id, sys_slash, sys_skills, sys_effort);
            }
        }
        "set_permission_mode" => {
            let mode = msg["request"]["mode"].as_str().unwrap_or("auto");
            send_control_ok(out_tx, req_id, json!({ "mode": mode }));
        }
        "set_model" => {
            let model = str_path(msg, &["request", "model"]);

            if state.lock().reject_next_model.as_deref() == Some(model) {
                send_control_err(out_tx, req_id, "Model unavailable");
            } else {
                send_control_ok(out_tx, req_id, json!({}));
            }
        }
        "apply_flag_settings" => {
            let effort = str_path(msg, &["request", "settings", "effortLevel"]);
            if !effort.is_empty() {
                state.lock().applied_effort_levels.push(effort.to_string());
            }
            send_control_ok(out_tx, req_id, json!({}));
        }
        "interrupt" => {
            let tx = {
                let mut guard = state.lock();
                guard.received_interrupts += 1;
                guard.interrupt_tx.take()
            };

            if let Some(tx) = tx {
                let _ = tx.send(());
            }

            send_control_ok(out_tx, req_id, json!({}));
        }
        "generate_session_title" => {
            let description = str_path(msg, &["request", "description"]).to_string();
            let persist = msg["request"]["persist"].as_bool().unwrap_or(false);

            let enabled = {
                let mut guard = state.lock();
                guard
                    .title_generation_requests
                    .push((description.clone(), persist));
                guard.enable_title_generation
            };

            if !enabled {
                send_control_err(out_tx, req_id, "Unknown subtype");
            } else if description.chars().count() < 10 {
                send_control_ok(out_tx, req_id, json!({ "title": Value::Null }));
            } else {
                send_control_ok(
                    out_tx,
                    req_id,
                    json!({ "title": "Debug Rust borrow checker" }),
                );
            }
        }
        "rename_session" => {
            let title = str_path(msg, &["request", "title"]).to_string();
            state.lock().rename_session_requests.push(title);
            send_control_ok(out_tx, req_id, json!({}));
        }
        "rewind_files" => {
            let user_msg_id = str_path(msg, &["request", "user_message_id"]).to_string();
            state.lock().rewind_file_requests.push(user_msg_id);

            send_control_ok(
                out_tx,
                req_id,
                json!({
                    "canRewind": true,
                    "filesChanged": ["src/main.rs"],
                    "insertions": 4,
                    "deletions": 1
                }),
            );
        }
        _ => send_control_err(out_tx, req_id, "Unknown subtype"),
    }
}

async fn handle_fake_claude_turn(
    scenario: String,
    out_tx: JsonLineTx,
    state: Arc<Mutex<FakeClaudeState>>,
) {
    match scenario.as_str() {
        "auth_fail" => {
            out_tx.send(json!({
                "type": "assistant",
                "parent_tool_use_id": Value::Null,
                "error": "authentication_failed",
                "message": { "id": "msg_auth", "content": [] }
            }));

            out_tx.send(json!({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": true,
                "errors": ["authentication_failed: please run /login"]
            }));
        }
        "stream_diff_plan" => {
            out_tx.send(json!({ "type": "future_claude_event_v9", "data": 123 }));

            send_stream_event(
                &out_tx,
                json!({
                    "type": "message_start",
                    "message": { "id": "msg_01", "usage": { "input_tokens": 500, "output_tokens": 1 } }
                }),
            );

            send_stream_event(
                &out_tx,
                json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "thinking", "thinking": "" } }),
            );

            for chunk in ["Analyzing ", "codebase..."] {
                send_stream_event(
                    &out_tx,
                    json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "thinking_delta", "thinking": chunk } }),
                );
            }

            send_stream_event(
                &out_tx,
                json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "text", "text": "" } }),
            );

            for chunk in ["Hello ", "from ", "Claude!"] {
                send_stream_event(
                    &out_tx,
                    json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "text_delta", "text": chunk } }),
                );
            }

            // Final assistant message repeats the same text/thinking plus Edit and TodoWrite tools.
            out_tx.send(json!({
                "type": "assistant",
                "parent_tool_use_id": Value::Null,
                "message": {
                    "id": "msg_01",
                    "content": [
                        { "type": "thinking", "thinking": "Analyzing codebase..." },
                        { "type": "text", "text": "Hello from Claude!" },
                        {
                            "type": "tool_use",
                            "id": "tu_todo",
                            "name": "TodoWrite",
                            "input": {
                                "todos": [
                                    { "content": "Patch main.rs", "status": "in_progress" },
                                    { "content": "Run checks", "status": "pending" }
                                ]
                            }
                        },
                        {
                            "type": "tool_use",
                            "id": "tu_edit",
                            "name": "Edit",
                            "input": {
                                "file_path": "/workspace/src/main.rs",
                                "old_string": "old_val",
                                "new_string": "new_val"
                            }
                        }
                    ],
                    "usage": { "input_tokens": 500, "output_tokens": 42 }
                }
            }));

            out_tx.send(json!({
                "type": "user",
                "parent_tool_use_id": Value::Null,
                "tool_use_result": {
                    "filePath": "/workspace/src/main.rs",
                    "originalFile": "fn main() { let x = old_val; }\n",
                    "oldString": "old_val",
                    "newString": "new_val",
                    "replaceAll": false
                },
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": "tu_edit",
                        "content": "Edited /workspace/src/main.rs",
                        "is_error": false
                    }]
                }
            }));

            out_tx.send(json!({
                "type": "result",
                "subtype": "success",
                "is_error": false,
                "usage": { "input_tokens": 500, "output_tokens": 42 },
                "modelUsage": { "claude-sonnet-4-6": { "contextWindow": 200000 } }
            }));
        }
        "interactions" => {
            let perm_reply = send_control_request_and_wait(
                &out_tx,
                &state,
                "req_perm_1",
                json!({
                    "subtype": "can_use_tool",
                    "tool_name": "Bash",
                    "tool_use_id": "tu_bash_1",
                    "input": { "command": "cargo test" },
                    "permission_suggestions": [{ "type": "addRules", "behavior": "allow" }]
                }),
            )
            .await;
            state.lock().last_permission_reply = Some(perm_reply);

            let ask_reply = send_control_request_and_wait(
                &out_tx,
                &state,
                "req_ask_1",
                json!({
                    "subtype": "can_use_tool",
                    "tool_name": "AskUserQuestion",
                    "tool_use_id": "tu_ask_1",
                    "input": {
                        "questions": [{
                            "header": "Runtime",
                            "question": "Select target runtime",
                            "multiSelect": false,
                            "options": [
                                { "label": "Tokio", "description": "Async multi-thread" },
                                { "label": "Smol", "description": "Lightweight" }
                            ]
                        }]
                    }
                }),
            )
            .await;
            state.lock().last_ask_reply = Some(ask_reply);

            let url_reply = send_control_request_and_wait(
                &out_tx,
                &state,
                "req_url_1",
                json!({
                    "subtype": "elicitation",
                    "mode": "url",
                    "elicitationId": "elicit-oauth-1",
                    "message": "Authorize GitHub connector",
                    "url": "https://github.com/login/oauth/authorize"
                }),
            )
            .await;
            state.lock().last_elicitation_reply = Some(url_reply);

            // Cancelled control_request that must not produce a response.
            out_tx.send(json!({
                "type": "control_request",
                "request_id": "req_cancel_me",
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": "Bash",
                    "tool_use_id": "tu_bash_cancel",
                    "input": { "command": "rm -rf /tmp/x" }
                }
            }));

            out_tx.send(json!({ "type": "control_cancel_request", "request_id": "req_cancel_me" }));
            send_result_ok(&out_tx);
        }
        "slow_interrupt" => {
            let (tx, rx) = oneshot::channel();
            state.lock().interrupt_tx = Some(tx);

            send_stream_event(
                &out_tx,
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "text_delta", "text": "processing..." }
                }),
            );

            let _ = timeout(Duration::from_secs(5), rx).await;
            send_result_ok(&out_tx);
        }
        other => {
            let seq = {
                let mut guard = state.lock();
                let current = guard.next_message_seq;
                guard.next_message_seq += 1;
                current
            };

            out_tx.send(json!({
                "type": "user",
                "uuid": format!("claude-user-{seq}"),
                "parent_tool_use_id": Value::Null,
                "message": { "role": "user", "content": other }
            }));

            out_tx.send(json!({
                "type": "assistant",
                "uuid": format!("claude-asst-{seq}"),
                "parent_tool_use_id": Value::Null,
                "message": {
                    "id": format!("msg_echo_{seq}"),
                    "content": [{ "type": "text", "text": format!("echo:{other}") }]
                }
            }));

            send_result_ok(&out_tx);
        }
    }
}

fn extract_user_prompt_text(msg: &Value, state: &Arc<Mutex<FakeClaudeState>>) -> String {
    let content = &msg["message"]["content"];

    if let Some(text) = content.as_str() {
        return text.to_string();
    }

    let mut prompt = String::new();

    if let Some(blocks) = content.as_array() {
        for block in blocks {
            match str_field(block, "type") {
                "text" => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        if text.starts_with("Referenced files:") {
                            state.lock().last_user_has_references = true;
                        } else {
                            prompt.push_str(text);
                        }
                    }
                }
                "image" => {
                    let data = str_path(block, &["source", "data"]);
                    if !data.is_empty() {
                        state.lock().last_user_image_base64_len = Some(data.len());
                    }
                }
                _ => {}
            }
        }
    }

    prompt
}

pub(super) fn extract_flag_value(args: &[String], flag: &str) -> Option<String> {
    let pos = args.iter().position(|arg| arg == flag)?;
    args.get(pos + 1).cloned()
}
