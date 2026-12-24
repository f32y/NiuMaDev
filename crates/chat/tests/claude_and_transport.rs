mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{
    AgentClient, BoxFuture, ClientEvent, PermissionDecision, QuestionDecision, SharedAgentClient,
    UrlDecision,
};
use nmd_chat::claude::{ClaudeClient, ClaudeStreamConnector, ConnectedClaudeStreams};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::{
    AgentClientFactory, ChatRuntime, ClientSpawnRequest, CreateChatRequest, ForkChatRequest,
    ResumeChatRequest, RewindChatRequest,
};
use nmd_chat::stdio_transport::{
    MAX_STDIO_FRAME_BYTES, StdioIncoming, StdioLineTransport, StdioTransportConfig,
    WriteCancelOutcome,
};
use nmd_protocol::chat::{
    ChatPhase, FileReference, FileReferenceType, PermissionOptionType, QueuePauseReason,
    RewindScope, SlashCommandType, ToolCallStatus, ToolDiffChangeType, TranscriptItem, TurnOutcome,
};
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::blob_store::{BlobStore, MAX_ATTACHMENTS_PER_MESSAGE, MAX_IMAGE_BLOB_BYTES};
use nmd_storage::provider::{ClaudeProviderOptions, ProviderConfig, ProviderOptions};
use nmd_storage::records::WorkspaceConfig;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, duplex, split};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};

#[derive(Default)]
struct FakeClaudeState {
    spawned_args: Vec<Vec<String>>,
    received_interrupts: usize,
    last_permission_reply: Option<Value>,
    last_ask_reply: Option<Value>,
    last_elicitation_reply: Option<Value>,
    last_user_image_base64_len: Option<usize>,
    last_user_has_references: bool,
    reject_next_model: Option<String>,
    interrupt_tx: Option<oneshot::Sender<()>>,
    permission_waiters: BTreeMap<String, oneshot::Sender<Value>>,
    next_message_seq: usize,
    rewind_file_requests: Vec<String>,
    init_commands_override: Option<Value>,
    system_init_slash_commands: Option<Value>,
    system_init_skills: Option<Value>,
    system_init_effort: Option<String>,
    delay_system_init_until_prompt: bool,
    applied_effort_levels: Vec<String>,
    enable_title_generation: bool,
    title_generation_requests: Vec<(String, bool)>,
    rename_session_requests: Vec<String>,
}

impl FakeClaudeState {
    fn new() -> Self {
        Self {
            next_message_seq: 1,
            ..Self::default()
        }
    }
}

struct InMemoryClaudeConnector {
    state: Arc<Mutex<FakeClaudeState>>,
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

struct InMemoryClaudeFactory {
    state: Arc<Mutex<FakeClaudeState>>,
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

fn extract_flag_value(args: &[String], flag: &str) -> Option<String> {
    let pos = args.iter().position(|arg| arg == flag)?;

    args.get(pos + 1).cloned()
}

struct ClaudeHarness {
    _temp: TempDir,
    runtime: Arc<ChatRuntime>,
    blobs: Arc<BlobStore>,
    workspace_id: WorkspaceId,
    workspace_dir: PathBuf,
    provider: ProviderConfig,
    state: Arc<Mutex<FakeClaudeState>>,
}

async fn setup_claude_harness() -> ClaudeHarness {
    let state = Arc::new(Mutex::new(FakeClaudeState::new()));

    let factory: Arc<dyn AgentClientFactory> = Arc::new(InMemoryClaudeFactory {
        state: Arc::clone(&state),
    });

    let provider = ProviderConfig {
        id: ProviderId::from("claude"),
        name: "Claude Code".to_string(),
        icon: "claude".to_string(),
        accent_color: None,
        enabled: true,
        is_builtin: true,
        options: ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: "claude".to_string(),
            allow_bypass_permissions: true,
            ..ClaudeProviderOptions::default()
        }),
        env: Vec::new(),
        models: None,
        prompt_cache_ttl: None,
        sort_order: 1,
    };

    let env = common::start_runtime_env(
        "ws-claude",
        "Claude Workspace",
        None,
        Some(&provider),
        factory,
        0,
    )
    .await;

    ClaudeHarness {
        _temp: env.temp,
        runtime: env.runtime,
        blobs: env.blobs,
        workspace_id: env.workspace_id,
        workspace_dir: env.workspace_dir,
        provider,
        state,
    }
}

async fn wait_for_turns(chat: &Arc<ActiveChat>, expected: usize) {
    common::wait_for_turns(chat, expected, common::DEFAULT_WAIT).await;
}

async fn wait_until_phase(chat: &Arc<ActiveChat>, expected: ChatPhase) {
    common::wait_for_phase(chat, expected, common::DEFAULT_WAIT).await;
}

#[tokio::test]
async fn stdio_transport_enforces_frame_cap_queue_cap_and_isolates_caller_errors() {
    let worst_case_images_b64 = (MAX_IMAGE_BLOB_BYTES * MAX_ATTACHMENTS_PER_MESSAGE * 4) / 3;

    assert!(
        MAX_STDIO_FRAME_BYTES > worst_case_images_b64,
        "MAX_STDIO_FRAME_BYTES must exceed maximum valid five-image Base64 prompt"
    );

    let (local_stream, peer_stream) = duplex(1024);
    let (local_read, local_write) = split(local_stream);

    let (peer_read, mut peer_write) = split(peer_stream);

    let config = StdioTransportConfig {
        max_frame_bytes: 64,
        max_write_queue_items: 2,
        read_channel_capacity: 16,
    };

    let (transport, mut incoming_rx) = StdioLineTransport::start(local_read, local_write, config);

    // 1. Outgoing frame above max_frame_bytes is rejected without tearing down the transport.
    let too_big = "a".repeat(65);

    let err = transport
        .write_line(&too_big)
        .await
        .expect_err("oversized outbound line must fail");

    assert_eq!(err.code(), DomainErrorCode::InvalidRequest);

    // 2. Exact boundary frame (64 bytes) still succeeds immediately afterwards.
    let exact = "b".repeat(64);

    let mut peer_lines = BufReader::new(peer_read).lines();

    transport
        .write_line(&exact)
        .await
        .expect("exact boundary frame must succeed");

    let received = timeout(Duration::from_secs(2), peer_lines.next_line())
        .await
        .expect("read timeout")
        .expect("read ok")
        .expect("non-eof");

    assert_eq!(received, exact);

    // 3. Incoming oversized frame emits OversizedFrame without breaking subsequent lines.
    peer_write
        .write_all(format!("{}\nhello-after-drop\n", "z".repeat(120)).as_bytes())
        .await
        .expect("write peer frames");

    peer_write.flush().await.expect("flush peer");

    let first_event = timeout(Duration::from_secs(2), incoming_rx.recv())
        .await
        .expect("recv 1 timeout")
        .expect("event 1");

    assert_eq!(
        first_event,
        StdioIncoming::OversizedFrame { dropped_bytes: 120 }
    );

    let second_event = timeout(Duration::from_secs(2), incoming_rx.recv())
        .await
        .expect("recv 2 timeout")
        .expect("event 2");

    assert_eq!(
        second_event,
        StdioIncoming::Line("hello-after-drop".to_string())
    );

    transport.close().await;
}

#[tokio::test]
async fn stdio_transport_cancellation_while_queued_removes_frame_before_transmission() {
    // Tiny duplex pipe (16 bytes) guarantees the writer blocks on a 40-byte frame while peer is not reading.
    let (local_stream, peer_stream) = duplex(16);
    let (local_read, local_write) = split(local_stream);
    let (peer_read, _peer_write) = split(peer_stream);

    let config = StdioTransportConfig {
        max_frame_bytes: MAX_STDIO_FRAME_BYTES,
        max_write_queue_items: 2,
        read_channel_capacity: 8,
    };

    let (transport, _incoming_rx) = StdioLineTransport::start(local_read, local_write, config);

    // Frame 1 fills the 16-byte duplex pipe and blocks inside writer_task.
    let first = transport
        .enqueue_line(&"1".repeat(40))
        .expect("enqueue first frame");

    // Yield briefly so writer_task pops frame 1 and blocks on write_all.
    sleep(Duration::from_millis(20)).await;

    // Frame 2 and Frame 3 occupy the 2-slot write queue.
    let second = transport
        .enqueue_line("frame-two-cancelled")
        .expect("enqueue second frame");

    let third = transport
        .enqueue_line("frame-three-kept")
        .expect("enqueue third frame");

    // Frame 4 overflows the 2-slot queue -> Busy error only for caller, transport stays alive.
    let overflow_err = transport
        .enqueue_line("frame-four-overflow")
        .err()
        .expect("queue overflow must reject caller");

    assert_eq!(overflow_err.code(), DomainErrorCode::Busy);

    // Cancel Frame 2 while it is still sitting in the queue.
    let cancel_outcome = second.cancel_token.cancel();

    assert_eq!(cancel_outcome, WriteCancelOutcome::RemovedFromQueue);
    assert!(second.completion.await.expect("ack sent").is_err());

    // Drain peer side: Frame 1 and Frame 3 must arrive; Frame 2 must never have been written.
    let mut peer_lines = BufReader::new(peer_read).lines();

    let got_first = timeout(Duration::from_secs(2), peer_lines.next_line())
        .await
        .expect("first timeout")
        .expect("first ok")
        .expect("first line");

    let got_third = timeout(Duration::from_secs(2), peer_lines.next_line())
        .await
        .expect("third timeout")
        .expect("third ok")
        .expect("third line");

    assert_eq!(got_first, "1".repeat(40));
    assert_eq!(got_third, "frame-three-kept");

    first
        .completion
        .await
        .expect("first ack")
        .expect("first ok");

    third
        .completion
        .await
        .expect("third ack")
        .expect("third ok");

    transport.close().await;
}

#[tokio::test]
async fn claude_client_full_stream_json_e2e_diffs_config_resume_and_fork() {
    let harness = setup_claude_harness().await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Claude E2E".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_session: None,
        })
        .await
        .expect("create claude chat");

    let chat_id = chat.chat_id();

    let (snap0, _) = harness
        .runtime
        .attach_chat(&chat_id, None)
        .await
        .expect("attach");

    assert_eq!(snap0.slots.phase, ChatPhase::Ready);
    assert_eq!(snap0.slots.supports_images, Some(true));
    assert!(
        snap0
            .slots
            .config_options
            .iter()
            .any(|opt| opt.id == "mode")
    );
    assert!(
        snap0
            .slots
            .config_options
            .iter()
            .any(|opt| opt.id == "model")
    );
    assert!(
        snap0
            .slots
            .config_options
            .iter()
            .any(|opt| opt.id == "thought_level")
    );
    assert_eq!(snap0.slots.commands.len(), 1);
    assert_eq!(snap0.slots.commands[0].name, "compact");

    // 1. Streaming deltas + deduplication + TodoWrite plan + Edit diff + unknown message tolerance.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "stream_diff_plan".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit stream_diff_plan");

    wait_for_turns(&chat, 1).await;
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

    let thought_text: String = snap1
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Thought(item) => Some(item.text.as_str()),
            _ => None,
        })
        .collect();

    assert_eq!(assistant_text, "Hello from Claude!");
    assert_eq!(thought_text, "Analyzing codebase...");
    assert_eq!(snap1.slots.plan.len(), 2);
    assert_eq!(snap1.slots.usage.map(|u| u.window_tokens), Some(200_000));

    let edit_tool = snap1
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::ToolCall(tc) if tc.name == "Edit" => Some(tc),
            _ => None,
        })
        .expect("Edit tool call must exist");

    assert_eq!(edit_tool.status, ToolCallStatus::Completed);

    let diffs = edit_tool
        .diffs
        .as_ref()
        .expect("Edit diff must be extracted");

    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].change_type, Some(ToolDiffChangeType::Edited));
    assert_eq!(diffs[0].old_text, None);
    assert!(diffs[0].new_text.is_empty());

    let pre = diffs[0]
        .precomputed
        .as_ref()
        .expect("Edit diff must carry precomputed hunks");

    assert!(
        pre.hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .any(|line| line.starts_with('+') && line.contains("new_val"))
    );

    // 2. Serialized config updates + error rollback safety: rejected model must not corrupt mode.
    harness.state.lock().reject_next_model = Some("broken-model".to_string());

    let mode_fut =
        harness
            .runtime
            .set_config_option(&chat_id, "mode".to_string(), "acceptEdits".to_string());

    let bad_model_fut = harness.runtime.set_config_option(
        &chat_id,
        "model".to_string(),
        "broken-model".to_string(),
    );

    let effort_fut = harness.runtime.set_config_option(
        &chat_id,
        "thought_level".to_string(),
        "high".to_string(),
    );

    let (mode_res, bad_model_res, effort_res) = tokio::join!(mode_fut, bad_model_fut, effort_fut);

    assert!(mode_res.is_ok());
    assert!(bad_model_res.is_err());
    assert!(effort_res.is_ok());

    let (snap_cfg, _) = chat.attach(None);

    let mode_val = snap_cfg
        .slots
        .config_options
        .iter()
        .find(|opt| opt.id == "mode")
        .map(|opt| opt.current_value.as_str());

    let model_val = snap_cfg
        .slots
        .config_options
        .iter()
        .find(|opt| opt.id == "model")
        .map(|opt| opt.current_value.as_str());

    assert_eq!(mode_val, Some("acceptEdits"));
    assert_eq!(model_val, Some("claude-sonnet-4-6"));

    // 3. Hibernate -> Resume (--resume) -> Native Fork (--resume + --fork-session)
    //    -> Truncated Fork (fresh --session-id with handoff digest).
    harness.runtime.hibernate_chat(&chat_id).await;

    assert_eq!(chat.phase(), ChatPhase::Idle);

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
        .expect("resume claude chat");

    assert!(resumed.is_live());

    let source_item_count = resumed.attach(None).0.items.len();

    let native_forked = harness
        .runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat_id.clone(),
            provider: harness.provider.clone(),
            max_seq_inclusive: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("native fork claude chat");

    assert_eq!(native_forked.attach(None).0.items.len(), source_item_count);

    let truncated_forked = harness
        .runtime
        .fork_chat(ForkChatRequest {
            source_chat_id: chat_id.clone(),
            provider: harness.provider.clone(),
            max_seq_inclusive: Some(2),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("truncated fork claude chat");

    assert_eq!(truncated_forked.attach(None).0.items.len(), 3);

    let truncated_record = harness
        .runtime
        .get_chat(&truncated_forked.chat_id())
        .await
        .expect("load truncated fork record")
        .expect("truncated fork record must exist");

    assert!(
        truncated_record
            .pending_handoff_text
            .as_deref()
            .is_some_and(|text| text.contains("<niuma_fork_context>"))
    );

    let spawned_args = harness.state.lock().spawned_args.clone();

    assert_eq!(spawned_args.len(), 4);
    assert!(spawned_args[0].iter().any(|arg| arg == "--session-id"));
    assert!(spawned_args[1].iter().any(|arg| arg == "--resume"));
    assert!(spawned_args[2].iter().any(|arg| arg == "--resume"));
    assert!(spawned_args[2].iter().any(|arg| arg == "--fork-session"));
    assert!(spawned_args[3].iter().any(|arg| arg == "--session-id"));
    assert!(!spawned_args[3].iter().any(|arg| arg == "--fork-session"));

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_client_can_use_tool_ask_user_question_url_elicitation_and_interrupt() {
    let harness = setup_claude_harness().await;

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
        .submit_prompt(&chat_id, "interactions".to_string(), Vec::new(), Vec::new())
        .expect("submit interactions");

    // 1. Approve Bash permission with allow_always.
    let perm_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(perm) = snap.slots.pending_permissions.first() {
                assert_eq!(snap.slots.phase, ChatPhase::AwaitingPermission);
                assert!(
                    perm.options
                        .iter()
                        .any(|opt| opt.option_type == PermissionOptionType::AllowAlways)
                );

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
                option_id: "allow_always".to_string(),
            },
        )
        .expect("respond permission");

    // 2. Answer AskUserQuestion selecting option opt_0 ("Tokio").
    let ask_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(q) = snap
                .slots
                .pending_questions
                .as_ref()
                .and_then(|list| list.first())
            {
                assert_eq!(q.questions[0].prompt, "Select target runtime");

                break q.question_request_id.clone();
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for AskUserQuestion"
            );

            sleep(Duration::from_millis(10)).await;
        }
    };

    let mut answers = BTreeMap::new();

    answers.insert("q_0".to_string(), Value::String("opt_0".to_string()));

    harness
        .runtime
        .respond_question(&chat_id, &ask_id, QuestionDecision::Accepted { answers })
        .await
        .expect("respond AskUserQuestion");

    // 3. Accept URL elicitation.
    let url_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(url) = snap
                .slots
                .pending_url_elicitations
                .as_ref()
                .and_then(|list| list.first())
            {
                assert_eq!(url.display_host, "github.com");

                break url.elicitation_request_id.clone();
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for URL elicitation"
            );

            sleep(Duration::from_millis(10)).await;
        }
    };

    harness
        .runtime
        .respond_url(&chat_id, &url_id, UrlDecision::Accepted)
        .expect("respond url");

    wait_for_turns(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    {
        let guard = harness.state.lock();
        let perm = guard.last_permission_reply.as_ref().expect("perm reply");

        assert_eq!(perm["behavior"], Value::String("allow".to_string()));
        assert!(perm["updatedPermissions"].is_array());

        let ask = guard.last_ask_reply.as_ref().expect("ask reply");

        assert_eq!(ask["behavior"], Value::String("allow".to_string()));
        assert_eq!(
            ask["updatedInput"]["answers"]["Select target runtime"],
            Value::String("Tokio".to_string())
        );

        let url = guard.last_elicitation_reply.as_ref().expect("url reply");

        assert_eq!(url["action"], Value::String("accept".to_string()));
    }

    // 4. Slow turn + queued follow-up + cancel_turn -> interrupt sent & queue paused.
    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "slow_interrupt".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("start slow_interrupt");

    let start_deadline = Instant::now() + Duration::from_secs(5);

    loop {
        let (snap, _) = chat.attach(None);

        let started = snap.items.iter().any(|item| {
            matches!(item, TranscriptItem::AssistantMessage(msg) if msg.text.contains("processing..."))
        });

        if started {
            break;
        }

        assert!(
            Instant::now() < start_deadline,
            "timed out waiting for stream"
        );

        sleep(Duration::from_millis(10)).await;
    }

    harness
        .runtime
        .submit_prompt(&chat_id, "queued_turn".to_string(), Vec::new(), Vec::new())
        .expect("queue follow-up");

    harness
        .runtime
        .cancel_turn(&chat_id)
        .await
        .expect("cancel turn");

    wait_for_turns(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert_eq!(harness.state.lock().received_interrupts, 1);

    let (snap_paused, _) = chat.attach(None);

    assert_eq!(
        snap_paused.slots.queue_paused_reason,
        Some(QueuePauseReason::Cancelled)
    );
    assert!(snap_paused.items.iter().any(|item| {
        matches!(item, TranscriptItem::TurnStatus(st) if st.status == TurnOutcome::Cancelled)
    }));

    // 5. Auth error -> ChatPhase::AuthRequired.
    harness
        .runtime
        .submit_prompt(&chat_id, "auth_fail".to_string(), Vec::new(), Vec::new())
        .expect("submit auth_fail");

    wait_for_turns(&chat, 3).await;
    wait_until_phase(&chat, ChatPhase::AuthRequired).await;

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_client_handles_large_image_attachment_and_file_references() {
    let harness = setup_claude_harness().await;

    // Build a valid ~3 MiB PNG-header payload (~4 MiB Base64) to exercise large frames smoothly.
    let mut png_bytes = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

    png_bytes.resize(3 * 1024 * 1024, 0x42);

    let blob_ref = harness
        .blobs
        .put(&png_bytes, "image/png")
        .expect("store 3 MiB png blob");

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

    let file_ref = FileReference {
        relative_path: "src/lib.rs".to_string(),
        absolute_path: "/workspace/src/lib.rs".to_string(),
        reference_type: FileReferenceType::File,
    };

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "inspect_screenshot".to_string(),
            vec![blob_ref],
            vec![file_ref],
        )
        .expect("submit large image prompt");

    wait_for_turns(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    {
        let guard = harness.state.lock();
        let expected_b64_len = (3 * 1024 * 1024 / 3) * 4;

        assert_eq!(guard.last_user_image_base64_len, Some(expected_b64_len));
        assert!(guard.last_user_has_references);
    }

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_client_teardown_while_permission_and_turn_awaiting_completes_cleanly() {
    let harness = setup_claude_harness().await;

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
        .submit_prompt(&chat_id, "interactions".to_string(), Vec::new(), Vec::new())
        .expect("submit interactions");

    wait_until_phase(&chat, ChatPhase::AwaitingPermission).await;

    timeout(Duration::from_secs(2), harness.runtime.close_chat(&chat_id))
        .await
        .expect("close_chat must not hang while awaiting permission");

    assert_eq!(chat.phase(), ChatPhase::Closed);

    timeout(Duration::from_secs(2), harness.runtime.shutdown())
        .await
        .expect("shutdown must complete promptly");
}

#[tokio::test]
async fn claude_native_rewind_supports_files_only_and_conversation_plus_files() {
    let harness = setup_claude_harness().await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Claude Rewind".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create claude chat");

    let chat_id = chat.chat_id();
    let initial_ext_id = chat.external_chat_id();

    let initial_args = harness.state.lock().spawned_args[0].clone();

    assert!(
        initial_args
            .iter()
            .any(|arg| arg == "--replay-user-messages"),
        "Claude CLI args must request user message replay UUIDs"
    );

    let (snap0, _) = chat.attach(None);

    let caps = snap0
        .slots
        .rewind_capabilities
        .expect("Claude rewind capabilities exposed in slots");

    assert!(caps.conversation);
    assert!(caps.files);

    for (prompt, turns) in [("turn_one_prompt", 1), ("turn_two_prompt", 2)] {
        harness
            .runtime
            .submit_prompt(&chat_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit prompt");

        wait_for_turns(&chat, turns).await;
        wait_until_phase(&chat, ChatPhase::Ready).await;
    }

    // 1. FilesOnly rewind reverts tracked files without modifying transcript or restarting CLI.
    let files_only = harness
        .runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat_id.clone(),
            provider: harness.provider.clone(),
            target_turn: 2,
            scope: RewindScope::FilesOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("files-only rewind");

    assert_eq!(files_only.scope, RewindScope::FilesOnly);
    assert!(files_only.restored_prompt.is_none());
    assert_eq!(
        files_only.files_changed.as_deref(),
        Some(&["src/main.rs".to_string()][..])
    );
    assert_eq!(
        harness.state.lock().rewind_file_requests,
        vec!["claude-user-2".to_string()]
    );
    assert_eq!(harness.state.lock().spawned_args.len(), 1);
    assert_eq!(
        chat.attach(None)
            .0
            .items
            .iter()
            .filter(|i| matches!(i, TranscriptItem::UserMessage(_)))
            .count(),
        2
    );

    // 2. ConversationAndFiles runs rewind_files first, then restarts with --resume-session-at.
    let both = harness
        .runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat_id.clone(),
            provider: harness.provider.clone(),
            target_turn: 2,
            scope: RewindScope::ConversationAndFiles,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
        })
        .await
        .expect("conversation + files rewind");

    assert_eq!(
        both.restored_prompt.as_ref().map(|d| d.text.as_str()),
        Some("turn_two_prompt")
    );
    assert_eq!(
        harness.state.lock().rewind_file_requests,
        vec!["claude-user-2".to_string(), "claude-user-2".to_string()]
    );

    let restart_args = harness
        .state
        .lock()
        .spawned_args
        .last()
        .cloned()
        .expect("restarted Claude args");

    assert_eq!(
        extract_flag_value(&restart_args, "--resume").as_deref(),
        Some(initial_ext_id.as_str())
    );
    assert_eq!(
        extract_flag_value(&restart_args, "--resume-session-at").as_deref(),
        Some("claude-asst-1")
    );
    assert!(restart_args.iter().any(|arg| arg == "--fork-session"));
    assert_ne!(chat.external_chat_id(), initial_ext_id);

    let (after_snap, _) = chat.attach(None);

    assert!(
        after_snap.items.iter().all(|item| item.turn() < 2),
        "turn 2 items must be truncated from active transcript"
    );

    let persisted_tail = harness
        .runtime
        .load_history_tail(&chat_id, 50)
        .await
        .expect("load persisted transcript");

    assert!(persisted_tail.items.iter().all(|item| item.turn() < 2));

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_system_init_preserves_command_descriptions_and_merges_skills() {
    let state = Arc::new(Mutex::new(FakeClaudeState::new()));

    {
        let mut guard = state.lock();

        guard.init_commands_override = Some(json!([
            {
                "name": "compact",
                "description": "Compact conversation history",
                "argumentHint": "[instructions]"
            },
            {
                "name": "commit",
                "description": "Create a commit"
            }
        ]));

        guard.system_init_slash_commands = Some(json!(["compact", "review"]));
        guard.system_init_skills = Some(json!(["commit", "deploy"]));
    }

    let connector: Arc<dyn ClaudeStreamConnector> = Arc::new(InMemoryClaudeConnector { state });

    let (client, mut events_rx) = ClaudeClient::with_connector(connector, true, Vec::new());

    client.initialize().await.expect("initialize claude");

    let started = client
        .start_chat("/repo".to_string(), Vec::new(), Vec::new())
        .await
        .expect("start claude chat");

    assert!(started.commands.len() >= 2);
    assert_eq!(started.commands[0].name, "compact");
    assert_eq!(
        started.commands[0].description,
        "Compact conversation history"
    );
    assert_eq!(
        started.commands[0].argument_hint.as_deref(),
        Some("[instructions]")
    );

    let updated = timeout(Duration::from_secs(3), async {
        while let Some(event) = events_rx.recv().await {
            if let ClientEvent::CommandsUpdated(commands) = event {
                return commands;
            }
        }

        panic!("expected CommandsUpdated from system/init");
    })
    .await
    .expect("timed out waiting for CommandsUpdated");

    assert_eq!(updated.len(), 4);
    assert_eq!(updated[0].name, "compact");
    assert_eq!(updated[0].description, "Compact conversation history");
    assert_eq!(updated[0].argument_hint.as_deref(), Some("[instructions]"));
    assert_eq!(updated[0].command_type, SlashCommandType::Command);

    assert_eq!(updated[1].name, "commit");
    assert_eq!(updated[1].description, "Create a commit");
    assert_eq!(updated[1].command_type, SlashCommandType::Skill);

    assert_eq!(updated[2].name, "review");
    assert_eq!(updated[2].command_type, SlashCommandType::Command);

    assert_eq!(updated[3].name, "deploy");
    assert_eq!(updated[3].command_type, SlashCommandType::Skill);

    client.close().await;
}

#[tokio::test]
async fn claude_forwards_workspace_additional_dirs_across_lifecycle_and_rewind() {
    let harness = setup_claude_harness().await;
    let root = harness.workspace_dir.to_string_lossy().to_string();

    let extra_a = harness
        .workspace_dir
        .join("lib-a")
        .to_string_lossy()
        .to_string();

    let extra_b = harness
        .workspace_dir
        .join("lib-b")
        .to_string_lossy()
        .to_string();

    harness
        .runtime
        .upsert_workspace(
            &WorkspaceConfig {
                id: harness.workspace_id.clone(),
                name: "Claude Dirs".to_string(),
                root_path: root.clone(),
                additional_dirs: vec![
                    extra_a.clone(),
                    " ".to_string(),
                    root.clone(),
                    extra_a.clone(),
                    extra_b.clone(),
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
        .expect("update workspace");

    let extract_add_dirs = |args: &[String]| -> Vec<String> {
        args.windows(2)
            .filter(|pair| pair[0] == "--add-dir")
            .map(|pair| pair[1].clone())
            .collect()
    };

    let expected = vec![extra_a.clone(), extra_b.clone()];

    // 1. create_chat
    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: root.clone(),
            title: Some("Claude Additional Dirs".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
            bot_session: None,
        })
        .await
        .expect("create claude chat");

    assert_eq!(
        extract_add_dirs(&harness.state.lock().spawned_args[0]),
        expected,
        "create_chat must forward --add-dir"
    );

    // Run 1 turn so rewind & native fork can run.
    chat.submit_prompt("turn one".to_string(), Vec::new(), Vec::new())
        .expect("submit turn 1");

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
    .expect("turn 1 ready");

    // 2. fork_chat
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
        .expect("fork claude chat");

    assert_eq!(
        extract_add_dirs(&harness.state.lock().spawned_args[1]),
        expected,
        "fork_chat must forward --add-dir"
    );

    // 3. rewind_chat (restarts Claude CLI process)
    harness
        .runtime
        .rewind_chat(RewindChatRequest {
            chat_id: chat.chat_id(),
            provider: harness.provider.clone(),
            target_turn: 1,
            scope: RewindScope::ConversationOnly,
            mcp_servers: Vec::new(),
            allow_html_file_read: true,
        })
        .await
        .expect("rewind claude chat");

    assert_eq!(
        extract_add_dirs(&harness.state.lock().spawned_args[2]),
        expected,
        "rewind_chat must preserve --add-dir when restarting Claude CLI"
    );

    // 4. hibernate & resume_chat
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
        .expect("resume claude chat");

    assert_eq!(
        extract_add_dirs(&harness.state.lock().spawned_args[3]),
        expected,
        "resume_chat must forward --add-dir"
    );

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_generates_session_title_skips_slash_retries_short_and_syncs_rename() {
    let harness = setup_claude_harness().await;

    harness.state.lock().enable_title_generation = true;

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
        .expect("create untitled Claude chat");

    let chat_id = chat.chat_id();

    assert_eq!(chat.attach(None).0.slots.title, "");

    // 1. Slash command must not trigger title generation.
    harness
        .runtime
        .submit_prompt(&chat_id, "/compact".to_string(), Vec::new(), Vec::new())
        .expect("submit slash command");

    wait_for_turns(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert!(harness.state.lock().title_generation_requests.is_empty());
    assert_eq!(chat.attach(None).0.slots.title, "");

    // 2. Normal prompt triggers generate_session_title(persist=true) and updates title + SQLite.
    let prompt2 = "Help debug the Rust borrow checker error in active_chat.rs".to_string();

    harness
        .runtime
        .submit_prompt(&chat_id, prompt2.clone(), Vec::new(), Vec::new())
        .expect("submit naming prompt");

    wait_for_turns(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let title_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < title_deadline {
        if chat.attach(None).0.slots.title == "Debug Rust borrow checker" {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(chat.attach(None).0.slots.title, "Debug Rust borrow checker");
    assert_eq!(
        harness.state.lock().title_generation_requests,
        vec![(prompt2, true)]
    );

    let stored = harness
        .runtime
        .get_chat(&chat_id)
        .await
        .expect("read record")
        .expect("stored");

    assert_eq!(stored.title, "Debug Rust borrow checker");
    assert_eq!(stored.custom_title, None);

    // 3. Subsequent prompt must NOT call generate_session_title again once named.
    let calls_after_named = harness.state.lock().title_generation_requests.len();

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "Explain how the fix handles lifetime elision".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit follow-up prompt");

    wait_for_turns(&chat, 3).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    assert_eq!(
        harness.state.lock().title_generation_requests.len(),
        calls_after_named
    );

    // 4. Manual user rename sends rename_session control request and sets custom_title.
    harness
        .runtime
        .rename_chat(&chat_id, Some("Pinned Claude Title"))
        .await
        .expect("rename Claude chat");

    let rename_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < rename_deadline {
        if !harness.state.lock().rename_session_requests.is_empty() {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        harness.state.lock().rename_session_requests,
        vec!["Pinned Claude Title".to_string()]
    );
    assert_eq!(chat.attach(None).0.slots.title, "Pinned Claude Title");

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_title_generation_falls_back_to_provisional_title_on_null_or_error() {
    // 1. Null title response (e.g., third-party endpoint incompatible with output_config.format)
    //    falls back to provisional_title_from_prompt and syncs via rename_session.
    let harness_null = setup_claude_harness().await;

    harness_null.state.lock().enable_title_generation = true;

    let chat_null = harness_null
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness_null.workspace_id.clone(),
            provider: harness_null.provider.clone(),
            cwd: harness_null.workspace_dir.to_string_lossy().to_string(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create untitled chat for null fallback");

    let null_chat_id = chat_null.chat_id();

    harness_null
        .runtime
        .submit_prompt(
            &null_chat_id,
            "查一下登录超时".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit short prompt returning null title");

    wait_for_turns(&chat_null, 1).await;
    wait_until_phase(&chat_null, ChatPhase::Ready).await;

    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline {
        if chat_null.attach(None).0.slots.title == "查一下登录超时"
            && !harness_null.state.lock().rename_session_requests.is_empty()
        {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(chat_null.attach(None).0.slots.title, "查一下登录超时");
    assert_eq!(
        harness_null.state.lock().rename_session_requests,
        vec!["查一下登录超时".to_string()]
    );

    harness_null.runtime.shutdown().await;

    // 2. Control request error also falls back to provisional_title_from_prompt.
    let harness_err = setup_claude_harness().await;

    harness_err.state.lock().enable_title_generation = false;

    let chat_err = harness_err
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness_err.workspace_id.clone(),
            provider: harness_err.provider.clone(),
            cwd: harness_err.workspace_dir.to_string_lossy().to_string(),
            title: None,
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create untitled chat for error fallback");

    let err_chat_id = chat_err.chat_id();

    harness_err
        .runtime
        .submit_prompt(
            &err_chat_id,
            "Fix Claude custom endpoint timeout".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit prompt when title generation errors");

    wait_for_turns(&chat_err, 1).await;
    wait_until_phase(&chat_err, ChatPhase::Ready).await;

    let err_deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < err_deadline {
        if chat_err.attach(None).0.slots.title == "Fix Claude custom endpoint timeout"
            && !harness_err.state.lock().rename_session_requests.is_empty()
        {
            break;
        }

        sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(
        chat_err.attach(None).0.slots.title,
        "Fix Claude custom endpoint timeout"
    );
    assert_eq!(
        harness_err.state.lock().rename_session_requests,
        vec!["Fix Claude custom endpoint timeout".to_string()]
    );

    harness_err.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_explicit_effort_survives_early_and_delayed_system_init_frames() {
    // 1. Back-to-back `system/init` with CLI default effort "medium" must not clobber an
    //    explicit `set_config_option` ("low" or alias "reasoning_effort"="high").
    let harness_early = setup_claude_harness().await;

    harness_early.state.lock().system_init_effort = Some("medium".to_string());

    let chat_early = harness_early
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness_early.workspace_id.clone(),
            provider: harness_early.provider.clone(),
            cwd: harness_early.workspace_dir.to_string_lossy().to_string(),
            title: Some("Early init race".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create early-init chat");

    let early_id = chat_early.chat_id();

    harness_early
        .runtime
        .set_config_option(&early_id, "thought_level".to_string(), "low".to_string())
        .await
        .expect("set low effort");

    sleep(Duration::from_millis(50)).await;

    let early_effort = chat_early
        .config_options()
        .into_iter()
        .find(|opt| opt.is_thought_level())
        .map(|opt| opt.current_value);

    assert_eq!(
        early_effort.as_deref(),
        Some("low"),
        "early system/init event queued before set_config_option must not overwrite explicit effort"
    );

    // Alias "reasoning_effort" is also accepted by ClaudeClient.
    harness_early
        .runtime
        .set_config_option(
            &early_id,
            "reasoning_effort".to_string(),
            "high".to_string(),
        )
        .await
        .expect("set high effort via alias");

    let alias_effort = chat_early
        .config_options()
        .into_iter()
        .find(|opt| opt.is_thought_level())
        .map(|opt| opt.current_value);

    assert_eq!(alias_effort.as_deref(), Some("high"));
    assert_eq!(
        harness_early.state.lock().applied_effort_levels,
        vec!["low".to_string(), "high".to_string()]
    );

    harness_early.runtime.shutdown().await;

    // 2. Delayed `system/init` emitted on first prompt with stale CLI default "medium" must
    //    not revert an explicit pre-turn effort ("high").
    let harness_delayed = setup_claude_harness().await;

    {
        let mut guard = harness_delayed.state.lock();

        guard.system_init_effort = Some("medium".to_string());
        guard.delay_system_init_until_prompt = true;
    }

    let chat_delayed = harness_delayed
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness_delayed.workspace_id.clone(),
            provider: harness_delayed.provider.clone(),
            cwd: harness_delayed.workspace_dir.to_string_lossy().to_string(),
            title: Some("Delayed init effort".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create delayed-init chat");

    let delayed_id = chat_delayed.chat_id();

    harness_delayed
        .runtime
        .set_config_option(&delayed_id, "thought_level".to_string(), "high".to_string())
        .await
        .expect("set high effort");

    harness_delayed
        .runtime
        .submit_prompt(&delayed_id, "hello".to_string(), Vec::new(), Vec::new())
        .expect("submit prompt");

    wait_for_turns(&chat_delayed, 1).await;
    wait_until_phase(&chat_delayed, ChatPhase::Ready).await;

    let delayed_effort = chat_delayed
        .config_options()
        .into_iter()
        .find(|opt| opt.is_thought_level())
        .map(|opt| opt.current_value);

    assert_eq!(
        delayed_effort.as_deref(),
        Some("high"),
        "delayed system/init with CLI default 'medium' must not overwrite explicit effort 'high'"
    );

    harness_delayed.runtime.shutdown().await;

    // 3. Without an explicit effort override, delayed `system/init` still adopts real CLI effort.
    let harness_default = setup_claude_harness().await;

    {
        let mut guard = harness_default.state.lock();

        guard.system_init_effort = Some("medium".to_string());
        guard.delay_system_init_until_prompt = true;
    }

    let chat_default = harness_default
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness_default.workspace_id.clone(),
            provider: harness_default.provider.clone(),
            cwd: harness_default.workspace_dir.to_string_lossy().to_string(),
            title: Some("Unset init effort".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create default-init chat");

    let default_id = chat_default.chat_id();

    harness_default
        .runtime
        .submit_prompt(&default_id, "hello".to_string(), Vec::new(), Vec::new())
        .expect("submit prompt");

    wait_for_turns(&chat_default, 1).await;
    wait_until_phase(&chat_default, ChatPhase::Ready).await;

    let observed_effort = chat_default
        .config_options()
        .into_iter()
        .find(|opt| opt.is_thought_level())
        .map(|opt| opt.current_value);

    assert_eq!(
        observed_effort.as_deref(),
        Some("medium"),
        "system/init should still populate CLI effort when no effort override was applied"
    );

    harness_default.runtime.shutdown().await;
}
