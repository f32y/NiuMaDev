use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_chat::agent_client::{BoxFuture, ClientEvent, SharedAgentClient};
use nmd_chat::claude::{ClaudeClient, ClaudeStreamConnector, ConnectedClaudeStreams};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::{AgentClientFactory, ClientSpawnRequest};
use nmd_chat::stdio_transport::{StdioLineTransport, StdioTransportConfig};
use nmd_storage::provider::ProviderOptions;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, duplex, split};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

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
    pub(super) permission_waiters: BTreeMap<String, oneshot::Sender<Value>>,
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
            let (client_stream, cli_stream) = duplex(256 * 1024);
            let (client_read, client_write) = split(client_stream);
            let (cli_read, cli_write) = split(cli_stream);
            spawn_fake_claude_cli(cli_read, cli_write, state, args);

            let (transport, incoming_rx) = StdioLineTransport::start(
                client_read,
                client_write,
                StdioTransportConfig::default(),
            );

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

        let allow_bypass = match &request.provider.options {
            ProviderOptions::Claude(opts) => opts.allow_bypass_permissions,
            _ => false,
        };

        Box::pin(async move {
            let connector: Arc<dyn ClaudeStreamConnector> =
                Arc::new(InMemoryClaudeConnector { state });
            let (client, events_rx) =
                ClaudeClient::with_connector(connector, allow_bypass, Vec::new());
            Ok((client as SharedAgentClient, events_rx))
        })
    }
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
    tokio::spawn(async move {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();

        let writer_task = tokio::spawn(async move {
            let mut writer = outgoing;

            while let Some(msg) = out_rx.recv().await {
                let Ok(mut line) = serde_json::to_string(&msg) else {
                    continue;
                };

                line.push('\n');

                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }

                let _ = writer.flush().await;
            }
        });

        let session_id = extract_flag_value(&args, "--session-id")
            .or_else(|| extract_flag_value(&args, "--resume"))
            .unwrap_or_else(|| "claude-ext-1".to_string());
        let is_fork = args.iter().any(|arg| arg == "--fork-session");

        let active_session_id = if is_fork {
            format!("{session_id}-fork")
        } else {
            session_id
        };

        let mut reader = BufReader::new(incoming);
        let mut line_buf = String::new();

        loop {
            line_buf.clear();

            let Ok(read_len) = reader.read_line(&mut line_buf).await else {
                break;
            };
            if read_len == 0 {
                break;
            }

            let trimmed = line_buf.trim();

            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("");

            if msg_type == "control_response" {
                if let Some(resp_obj) = msg.get("response").and_then(Value::as_object)
                    && let Some(req_id) = resp_obj.get("request_id").and_then(Value::as_str)
                {
                    let waiter = state.lock().permission_waiters.remove(req_id);
                    if let Some(tx) = waiter {
                        let _ = tx.send(resp_obj.get("response").cloned().unwrap_or(Value::Null));
                    }
                }

                continue;
            }

            if msg_type == "control_request" {
                let req_id = msg
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();

                let subtype = msg
                    .get("request")
                    .and_then(|r| r.get("subtype"))
                    .and_then(Value::as_str)
                    .unwrap_or("");

                match subtype {
                    "initialize" => {
                        let (init_commands, sys_slash_commands, sys_skills, sys_effort, delay_init) = {
                            let guard = state.lock();

                            (
                                guard.init_commands_override.clone().unwrap_or_else(|| {
                                    json!([
                                        { "name": "compact", "description": "Compact context" }
                                    ])
                                }),
                                guard.system_init_slash_commands.clone(),
                                guard.system_init_skills.clone(),
                                guard.system_init_effort.clone(),
                                guard.delay_system_init_until_prompt,
                            )
                        };

                        let _ = out_tx.send(json!({
                            "type": "control_response",
                            "response": {
                                "subtype": "success",
                                "request_id": req_id,
                                "response": {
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
                                }
                            }
                        }));

                        let mut init_msg = json!({
                            "type": "system",
                            "subtype": "init",
                            "session_id": active_session_id,
                            "model": "claude-sonnet-4-6",
                            "permissionMode": "auto"
                        });

                        if let Some(slash_cmds) = sys_slash_commands {
                            init_msg["slash_commands"] = slash_cmds;
                        }
                        if let Some(skills) = sys_skills {
                            init_msg["skills"] = skills;
                        }
                        if let Some(effort) = sys_effort {
                            init_msg["effort"] = Value::String(effort);
                        }
                        if !delay_init {
                            let _ = out_tx.send(init_msg);
                        }
                    }
                    "set_permission_mode" => {
                        let mode = msg["request"]["mode"].as_str().unwrap_or("auto");

                        let _ = out_tx.send(json!({
                            "type": "control_response",
                            "response": {
                                "subtype": "success",
                                "request_id": req_id,
                                "response": { "mode": mode }
                            }
                        }));
                    }
                    "set_model" => {
                        let model = msg["request"]["model"].as_str().unwrap_or("");
                        let should_reject =
                            state.lock().reject_next_model.as_deref() == Some(model);

                        if should_reject {
                            let _ = out_tx.send(json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "error",
                                    "request_id": req_id,
                                    "error": "Model unavailable"
                                }
                            }));
                        } else {
                            let _ = out_tx.send(json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "success",
                                    "request_id": req_id,
                                    "response": {}
                                }
                            }));
                        }
                    }
                    "apply_flag_settings" => {
                        if let Some(effort) = msg["request"]["settings"]["effortLevel"]
                            .as_str()
                            .map(str::to_string)
                        {
                            state.lock().applied_effort_levels.push(effort);
                        }

                        let _ = out_tx.send(json!({
                            "type": "control_response",
                            "response": {
                                "subtype": "success",
                                "request_id": req_id,
                                "response": {}
                            }
                        }));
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

                        let _ = out_tx.send(json!({
                            "type": "control_response",
                            "response": {
                                "subtype": "success",
                                "request_id": req_id,
                                "response": {}
                            }
                        }));
                    }
                    "generate_session_title" => {
                        let description = msg["request"]["description"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let persist = msg["request"]["persist"].as_bool().unwrap_or(false);

                        let enabled = {
                            let mut guard = state.lock();
                            guard
                                .title_generation_requests
                                .push((description.clone(), persist));
                            guard.enable_title_generation
                        };

                        if !enabled {
                            let _ = out_tx.send(json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "error",
                                    "request_id": req_id,
                                    "error": "Unknown subtype"
                                }
                            }));
                        } else if description.chars().count() < 10 {
                            let _ = out_tx.send(json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "success",
                                    "request_id": req_id,
                                    "response": { "title": Value::Null }
                                }
                            }));
                        } else {
                            let _ = out_tx.send(json!({
                                "type": "control_response",
                                "response": {
                                    "subtype": "success",
                                    "request_id": req_id,
                                    "response": { "title": "Debug Rust borrow checker" }
                                }
                            }));
                        }
                    }
                    "rename_session" => {
                        let title = msg["request"]["title"].as_str().unwrap_or("").to_string();
                        state.lock().rename_session_requests.push(title);

                        let _ = out_tx.send(json!({
                            "type": "control_response",
                            "response": {
                                "subtype": "success",
                                "request_id": req_id,
                                "response": {}
                            }
                        }));
                    }
                    "rewind_files" => {
                        let user_msg_id = msg["request"]["user_message_id"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        state.lock().rewind_file_requests.push(user_msg_id);

                        let _ = out_tx.send(json!({
                            "type": "control_response",
                            "response": {
                                "subtype": "success",
                                "request_id": req_id,
                                "response": {
                                    "canRewind": true,
                                    "filesChanged": ["src/main.rs"],
                                    "insertions": 4,
                                    "deletions": 1
                                }
                            }
                        }));
                    }
                    _ => {
                        let _ = out_tx.send(json!({
                            "type": "control_response",
                            "response": {
                                "subtype": "error",
                                "request_id": req_id,
                                "error": "Unknown subtype"
                            }
                        }));
                    }
                }

                continue;
            }

            if msg_type == "user" {
                let (delayed_effort, should_emit_delayed_init) = {
                    let mut guard = state.lock();
                    let emit = guard.delay_system_init_until_prompt;
                    guard.delay_system_init_until_prompt = false;
                    (guard.system_init_effort.clone(), emit)
                };

                if should_emit_delayed_init {
                    let mut init_msg = json!({
                        "type": "system",
                        "subtype": "init",
                        "session_id": active_session_id,
                        "model": "claude-sonnet-4-6",
                        "permissionMode": "auto"
                    });

                    if let Some(effort) = delayed_effort {
                        init_msg["effort"] = Value::String(effort);
                    }

                    let _ = out_tx.send(init_msg);
                }

                let prompt_text = extract_user_prompt_text(&msg, &state);
                let out_clone = out_tx.clone();
                let state_clone = Arc::clone(&state);
                tokio::spawn(async move {
                    handle_fake_claude_turn(prompt_text, out_clone, state_clone).await;
                });
            }
        }

        drop(out_tx);
        let _ = writer_task.await;
    });
}

async fn handle_fake_claude_turn(
    scenario: String,
    out_tx: mpsc::UnboundedSender<Value>,
    state: Arc<Mutex<FakeClaudeState>>,
) {
    if scenario == "auth_fail" {
        let _ = out_tx.send(json!({
            "type": "assistant",
            "parent_tool_use_id": Value::Null,
            "error": "authentication_failed",
            "message": { "id": "msg_auth", "content": [] }
        }));

        let _ = out_tx.send(json!({
            "type": "result",
            "subtype": "error_during_execution",
            "is_error": true,
            "errors": ["authentication_failed: please run /login"]
        }));

        return;
    }

    if scenario == "stream_diff_plan" {
        // Send an unknown future message type to verify tolerance.
        let _ = out_tx.send(json!({
            "type": "future_claude_event_v9",
            "data": 123
        }));

        let _ = out_tx.send(json!({
            "type": "stream_event",
            "parent_tool_use_id": Value::Null,
            "event": {
                "type": "message_start",
                "message": {
                    "id": "msg_01",
                    "usage": { "input_tokens": 500, "output_tokens": 1 }
                }
            }
        }));

        let _ = out_tx.send(json!({
            "type": "stream_event",
            "parent_tool_use_id": Value::Null,
            "event": {
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "thinking", "thinking": "" }
            }
        }));

        for chunk in ["Analyzing ", "codebase..."] {
            let _ = out_tx.send(json!({
                "type": "stream_event",
                "parent_tool_use_id": Value::Null,
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "thinking_delta", "thinking": chunk }
                }
            }));
        }

        let _ = out_tx.send(json!({
            "type": "stream_event",
            "parent_tool_use_id": Value::Null,
            "event": {
                "type": "content_block_start",
                "index": 1,
                "content_block": { "type": "text", "text": "" }
            }
        }));

        for chunk in ["Hello ", "from ", "Claude!"] {
            let _ = out_tx.send(json!({
                "type": "stream_event",
                "parent_tool_use_id": Value::Null,
                "event": {
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": { "type": "text_delta", "text": chunk }
                }
            }));
        }

        // Final assistant message repeats the same text/thinking plus Edit and TodoWrite tools.
        // Deduplication by message.id must prevent duplicating already-streamed text.
        let _ = out_tx.send(json!({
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

        let _ = out_tx.send(json!({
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
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "tu_edit",
                        "content": "Edited /workspace/src/main.rs",
                        "is_error": false
                    }
                ]
            }
        }));

        let _ = out_tx.send(json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "usage": { "input_tokens": 500, "output_tokens": 42 },
            "modelUsage": {
                "claude-sonnet-4-6": { "contextWindow": 200000 }
            }
        }));

        return;
    }

    if scenario == "interactions" {
        // 1. Permission control_request with suggestions.
        let (perm_tx, perm_rx) = oneshot::channel();
        state
            .lock()
            .permission_waiters
            .insert("req_perm_1".to_string(), perm_tx);

        let _ = out_tx.send(json!({
            "type": "control_request",
            "request_id": "req_perm_1",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "tool_use_id": "tu_bash_1",
                "input": { "command": "cargo test" },
                "permission_suggestions": [{ "type": "addRules", "behavior": "allow" }]
            }
        }));

        let perm_reply = timeout(Duration::from_secs(5), perm_rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(Value::Null);
        state.lock().last_permission_reply = Some(perm_reply);

        // 2. AskUserQuestion control_request.
        let (ask_tx, ask_rx) = oneshot::channel();
        state
            .lock()
            .permission_waiters
            .insert("req_ask_1".to_string(), ask_tx);

        let _ = out_tx.send(json!({
            "type": "control_request",
            "request_id": "req_ask_1",
            "request": {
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
            }
        }));

        let ask_reply = timeout(Duration::from_secs(5), ask_rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(Value::Null);
        state.lock().last_ask_reply = Some(ask_reply);

        // 3. URL elicitation control_request.
        let (url_tx, url_rx) = oneshot::channel();
        state
            .lock()
            .permission_waiters
            .insert("req_url_1".to_string(), url_tx);

        let _ = out_tx.send(json!({
            "type": "control_request",
            "request_id": "req_url_1",
            "request": {
                "subtype": "elicitation",
                "mode": "url",
                "elicitationId": "elicit-oauth-1",
                "message": "Authorize GitHub connector",
                "url": "https://github.com/login/oauth/authorize"
            }
        }));

        let url_reply = timeout(Duration::from_secs(5), url_rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(Value::Null);
        state.lock().last_elicitation_reply = Some(url_reply);

        // 4. Cancelled control_request that must NOT produce a response.
        let _ = out_tx.send(json!({
            "type": "control_request",
            "request_id": "req_cancel_me",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "tool_use_id": "tu_bash_cancel",
                "input": { "command": "rm -rf /tmp/x" }
            }
        }));

        let _ = out_tx.send(json!({
            "type": "control_cancel_request",
            "request_id": "req_cancel_me"
        }));

        let _ = out_tx.send(json!({
            "type": "result",
            "subtype": "success",
            "is_error": false
        }));

        return;
    }

    if scenario == "slow_interrupt" {
        let (tx, rx) = oneshot::channel();
        state.lock().interrupt_tx = Some(tx);

        let _ = out_tx.send(json!({
            "type": "stream_event",
            "parent_tool_use_id": Value::Null,
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "text_delta", "text": "processing..." }
            }
        }));

        let _ = timeout(Duration::from_secs(5), rx).await;

        let _ = out_tx.send(json!({
            "type": "result",
            "subtype": "success",
            "is_error": false
        }));

        return;
    }

    let seq = {
        let mut guard = state.lock();
        let current = guard.next_message_seq;
        guard.next_message_seq += 1;
        current
    };

    let _ = out_tx.send(json!({
        "type": "user",
        "uuid": format!("claude-user-{seq}"),
        "parent_tool_use_id": Value::Null,
        "message": {
            "role": "user",
            "content": scenario
        }
    }));

    let _ = out_tx.send(json!({
        "type": "assistant",
        "uuid": format!("claude-asst-{seq}"),
        "parent_tool_use_id": Value::Null,
        "message": {
            "id": format!("msg_echo_{seq}"),
            "content": [{ "type": "text", "text": format!("echo:{scenario}") }]
        }
    }));

    let _ = out_tx.send(json!({
        "type": "result",
        "subtype": "success",
        "is_error": false
    }));
}

fn extract_user_prompt_text(msg: &Value, state: &Arc<Mutex<FakeClaudeState>>) -> String {
    let content = &msg["message"]["content"];

    if let Some(text) = content.as_str() {
        return text.to_string();
    }

    let mut prompt = String::new();

    if let Some(blocks) = content.as_array() {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        if text.starts_with("Referenced files:") {
                            state.lock().last_user_has_references = true;
                        } else {
                            prompt.push_str(text);
                        }
                    }
                }
                Some("image") => {
                    if let Some(data) = block
                        .get("source")
                        .and_then(|s| s.get("data"))
                        .and_then(Value::as_str)
                    {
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
