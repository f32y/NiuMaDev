mod fake_cli;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::error::DomainErrorCode;
use nmd_base::id::{ChatId, WorkspaceId};
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{
    AgentClient, ClientEvent, OpenSessionRequest, QuestionDecision, UrlDecision,
};
use nmd_chat::claude::{ClaudeClient, ClaudeStreamConnector};
use nmd_chat::runtime::{AgentClientFactory, ChatRuntime};
use nmd_chat::stdio_transport::{
    MAX_STDIO_FRAME_BYTES, StdioIncoming, StdioTransportConfig, WriteCancelOutcome,
};
use nmd_protocol::chat::{
    ChatPhase, FileReference, FileReferenceType, PermissionOptionType, RewindScope,
    SlashCommandType, ToolCallStatus, ToolDiffChangeType, TranscriptItem,
};
use nmd_storage::blob_store::{BlobStore, MAX_ATTACHMENTS_PER_MESSAGE, MAX_IMAGE_BLOB_BYTES};
use nmd_storage::provider::{ClaudeProviderOptions, ProviderConfig, ProviderOptions};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::{sleep, timeout};

use self::fake_cli::{
    FakeClaudeState, InMemoryClaudeConnector, InMemoryClaudeFactory, extract_flag_value,
};
use crate::common::conformance::{
    assert_driver_lifecycle_conformance, assert_slow_cancel_pauses_queue,
};
use crate::common::duplex::start_duplex_stdio_transport;
use crate::common::{
    DEFAULT_WAIT, assistant_text, config_value, create_chat_req, fork_chat_req, make_provider,
    resume_chat_req, rewind_chat_req, select_permission, start_runtime_env, submit_and_wait,
    thought_text, upsert_workspace_additional_dirs, wait_for_slot, wait_for_title,
    wait_for_turn_count as wait_for_turns, wait_until, wait_until_phase,
};

struct ClaudeHarness {
    _temp: TempDir,
    runtime: Arc<ChatRuntime>,
    blobs: Arc<BlobStore>,
    workspace_id: WorkspaceId,
    workspace_dir: PathBuf,
    provider: ProviderConfig,
    state: Arc<Mutex<FakeClaudeState>>,
}

impl ClaudeHarness {
    fn cwd(&self) -> String {
        self.workspace_dir.to_string_lossy().to_string()
    }

    async fn create_chat(
        &self,
        title: Option<&str>,
        allow_html_file_read: bool,
    ) -> Arc<ActiveChat> {
        let mut req = create_chat_req(
            self.workspace_id.clone(),
            self.provider.clone(),
            self.cwd(),
            title,
        );
        req.allow_html_file_read = allow_html_file_read;

        self.runtime.create_chat(req).await.expect("create chat")
    }

    async fn resume_chat(&self, chat_id: ChatId, allow_html_file_read: bool) -> Arc<ActiveChat> {
        let mut req = resume_chat_req(chat_id, self.provider.clone());
        req.allow_html_file_read = allow_html_file_read;
        self.runtime.resume_chat(req).await.expect("resume chat")
    }

    async fn fork_chat(
        &self,
        source_chat_id: ChatId,
        max_seq_inclusive: Option<usize>,
        allow_html_file_read: bool,
    ) -> Arc<ActiveChat> {
        let mut req = fork_chat_req(source_chat_id, self.provider.clone(), max_seq_inclusive);
        req.allow_html_file_read = allow_html_file_read;
        self.runtime.fork_chat(req).await.expect("fork chat")
    }
}

async fn setup_claude_harness() -> ClaudeHarness {
    let state = Arc::new(Mutex::new(FakeClaudeState::new()));
    let factory: Arc<dyn AgentClientFactory> = Arc::new(InMemoryClaudeFactory {
        state: Arc::clone(&state),
    });

    let provider = make_provider(
        "claude",
        "Claude Code",
        "claude",
        true,
        1,
        ProviderOptions::Claude(ClaudeProviderOptions {
            binary_path: "claude".to_string(),
            allow_bypass_permissions: true,
            ..ClaudeProviderOptions::default()
        }),
        Vec::new(),
    );

    let env = start_runtime_env(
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

fn current_thought_level(chat: &Arc<ActiveChat>) -> Option<String> {
    chat.config_options()
        .into_iter()
        .find(|opt| opt.is_thought_level())
        .map(|opt| opt.current_value)
}

#[tokio::test]
async fn stdio_transport_enforces_frame_cap_queue_cap_and_isolates_caller_errors() {
    let worst_case_images_b64 = (MAX_IMAGE_BLOB_BYTES * MAX_ATTACHMENTS_PER_MESSAGE * 4) / 3;
    assert!(
        MAX_STDIO_FRAME_BYTES > worst_case_images_b64,
        "MAX_STDIO_FRAME_BYTES must exceed maximum valid five-image Base64 prompt"
    );

    let config = StdioTransportConfig {
        max_frame_bytes: 64,
        max_write_queue_items: 2,
        read_channel_capacity: 16,
    };
    let (transport, mut incoming_rx, peer_read, mut peer_write) =
        start_duplex_stdio_transport(1024, config);

    // 1. Outgoing frame above max_frame_bytes is rejected without tearing down the transport.
    let err = transport
        .write_line(&"a".repeat(65))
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
    let config = StdioTransportConfig {
        max_frame_bytes: MAX_STDIO_FRAME_BYTES,
        max_write_queue_items: 2,
        read_channel_capacity: 8,
    };
    let (transport, _incoming_rx, peer_read, _peer_write) =
        start_duplex_stdio_transport(16, config);

    let first = transport
        .enqueue_line(&"1".repeat(40))
        .expect("enqueue first frame");
    sleep(Duration::from_millis(20)).await;

    let second = transport
        .enqueue_line("frame-two-cancelled")
        .expect("enqueue second frame");
    let third = transport
        .enqueue_line("frame-three-kept")
        .expect("enqueue third frame");

    let overflow_err = transport
        .enqueue_line("frame-four-overflow")
        .err()
        .expect("queue overflow must reject caller");
    assert_eq!(overflow_err.code(), DomainErrorCode::Busy);

    assert_eq!(
        second.cancel_token.cancel(),
        WriteCancelOutcome::RemovedFromQueue
    );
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
    let chat = harness.create_chat(Some("Claude E2E"), true).await;
    let chat_id = chat.chat_id();

    let (snap0, _) = harness
        .runtime
        .attach_chat(&chat_id, None)
        .await
        .expect("attach");
    assert_eq!(snap0.slots.phase, ChatPhase::Ready);
    assert_eq!(snap0.slots.supports_images, Some(true));

    for opt_id in ["mode", "model", "thought_level"] {
        assert!(config_value(&snap0.slots.config_options, opt_id).is_some());
    }

    assert_eq!(snap0.slots.commands.len(), 1);
    assert_eq!(snap0.slots.commands[0].name, "compact");

    // 1. Streaming deltas + deduplication + TodoWrite plan + Edit diff + unknown message tolerance.
    submit_and_wait(&harness.runtime, &chat, "stream_diff_plan", 1).await;
    let (snap1, _) = chat.attach(None).await;
    assert_eq!(assistant_text(&snap1), "Hello from Claude!");
    assert_eq!(thought_text(&snap1), "Analyzing codebase...");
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

    let (mode_res, bad_model_res, effort_res) = tokio::join!(
        harness
            .runtime
            .set_config_option(&chat_id, "mode".to_string(), "acceptEdits".to_string()),
        harness.runtime.set_config_option(
            &chat_id,
            "model".to_string(),
            "broken-model".to_string()
        ),
        harness.runtime.set_config_option(
            &chat_id,
            "thought_level".to_string(),
            "high".to_string()
        ),
    );

    assert!(mode_res.is_ok());
    assert!(bad_model_res.is_err());
    assert!(effort_res.is_ok());

    let (snap_cfg, _) = chat.attach(None).await;
    assert_eq!(
        config_value(&snap_cfg.slots.config_options, "mode"),
        Some("acceptEdits")
    );
    assert_eq!(
        config_value(&snap_cfg.slots.config_options, "model"),
        Some("claude-sonnet-4-6")
    );

    // 3. Hibernate -> Resume (--resume) -> Native Fork (--resume + --fork-session)
    //    -> Truncated Fork (fresh --session-id with handoff digest).
    harness.runtime.hibernate_chat(&chat_id).await;
    assert_eq!(chat.phase(), ChatPhase::Idle);

    let resumed = harness.resume_chat(chat_id.clone(), true).await;
    assert!(resumed.is_live());
    let source_item_count = resumed.attach(None).await.0.items.len();

    let native_forked = harness.fork_chat(chat_id.clone(), None, true).await;
    assert_eq!(
        native_forked.attach(None).await.0.items.len(),
        source_item_count
    );

    let truncated_forked = harness.fork_chat(chat_id, Some(2), true).await;
    assert_eq!(truncated_forked.attach(None).await.0.items.len(), 3);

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
    let chat = harness.create_chat(None, false).await;
    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(&chat_id, "interactions".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit interactions");

    // 1. Approve Bash permission with allow_always.
    let perm_id = wait_for_slot(&chat, "permission", |slots| {
        let perm = slots.pending_permissions.first()?;
        assert_eq!(slots.phase, ChatPhase::AwaitingPermission);
        assert!(
            perm.options
                .iter()
                .any(|opt| opt.option_type == PermissionOptionType::AllowAlways)
        );

        Some(perm.permission_request_id.clone())
    })
    .await;

    harness
        .runtime
        .respond_permission(&chat_id, &perm_id, select_permission("allow_always"))
        .await
        .expect("respond permission");

    // 2. Answer AskUserQuestion selecting option opt_0 ("Tokio").
    let ask_id = wait_for_slot(&chat, "AskUserQuestion", |slots| {
        let q = slots.pending_questions.as_ref()?.first()?;
        assert_eq!(q.questions[0].prompt, "Select target runtime");
        Some(q.question_request_id.clone())
    })
    .await;

    let answers = BTreeMap::from([("q_0".to_string(), Value::String("opt_0".to_string()))]);

    harness
        .runtime
        .respond_question(&chat_id, &ask_id, QuestionDecision::Accepted { answers })
        .await
        .expect("respond AskUserQuestion");

    // 3. Accept URL elicitation.
    let url_id = wait_for_slot(&chat, "URL elicitation", |slots| {
        let url = slots.pending_url_elicitations.as_ref()?.first()?;
        assert_eq!(url.display_host, "github.com");
        Some(url.elicitation_request_id.clone())
    })
    .await;

    harness
        .runtime
        .respond_url(&chat_id, &url_id, UrlDecision::Accepted)
        .await
        .expect("respond url");

    wait_for_turns(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    {
        let guard = harness.state.lock();
        let perm = guard.last_permission_reply.as_ref().expect("perm reply");
        assert_eq!(perm["behavior"], json!("allow"));
        assert!(perm["updatedPermissions"].is_array());
        let ask = guard.last_ask_reply.as_ref().expect("ask reply");
        assert_eq!(ask["behavior"], json!("allow"));
        assert_eq!(
            ask["updatedInput"]["answers"]["Select target runtime"],
            json!("Tokio")
        );
        let url = guard.last_elicitation_reply.as_ref().expect("url reply");
        assert_eq!(url["action"], json!("accept"));
    }

    // 4. Slow turn + queued follow-up + cancel_turn -> interrupt sent & queue paused.
    assert_slow_cancel_pauses_queue(
        &harness.runtime,
        &chat,
        "slow_interrupt",
        "processing...",
        "queued_turn",
        2,
    )
    .await;

    assert_eq!(harness.state.lock().received_interrupts, 1);

    // 5. Auth error -> ChatPhase::AuthRequired.
    harness
        .runtime
        .submit_prompt(&chat_id, "auth_fail".to_string(), Vec::new(), Vec::new())
        .await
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

    let chat = harness.create_chat(None, false).await;

    let file_ref = FileReference {
        relative_path: "src/lib.rs".to_string(),
        absolute_path: "/workspace/src/lib.rs".to_string(),
        reference_type: FileReferenceType::File,
    };

    harness
        .runtime
        .submit_prompt(
            &chat.chat_id(),
            "inspect_screenshot".to_string(),
            vec![blob_ref],
            vec![file_ref],
        )
        .await
        .expect("submit large image prompt");

    wait_for_turns(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    {
        let guard = harness.state.lock();
        assert_eq!(
            guard.last_user_image_base64_len,
            Some((3 * 1024 * 1024 / 3) * 4)
        );
        assert!(guard.last_user_has_references);
    }

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_client_teardown_while_permission_and_turn_awaiting_completes_cleanly() {
    let harness = setup_claude_harness().await;
    let chat = harness.create_chat(None, false).await;
    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(&chat_id, "interactions".to_string(), Vec::new(), Vec::new())
        .await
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
    let chat = harness.create_chat(Some("Claude Rewind"), false).await;
    let chat_id = chat.chat_id();
    let initial_ext_id = chat.external_chat_id();

    assert!(
        harness.state.lock().spawned_args[0]
            .iter()
            .any(|arg| arg == "--replay-user-messages"),
        "Claude CLI args must request user message replay UUIDs"
    );

    let caps = chat
        .attach(None)
        .await
        .0
        .slots
        .rewind_capabilities
        .expect("Claude rewind capabilities exposed in slots");
    assert!(caps.conversation);
    assert!(caps.files);

    for (prompt, turns) in [("turn_one_prompt", 1), ("turn_two_prompt", 2)] {
        submit_and_wait(&harness.runtime, &chat, prompt, turns).await;
    }

    // 1. FilesOnly rewind reverts tracked files without modifying transcript or restarting CLI.
    let files_only = harness
        .runtime
        .rewind_chat(rewind_chat_req(
            chat_id.clone(),
            harness.provider.clone(),
            2,
            RewindScope::FilesOnly,
        ))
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
            .await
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
        .rewind_chat(rewind_chat_req(
            chat_id.clone(),
            harness.provider.clone(),
            2,
            RewindScope::ConversationAndFiles,
        ))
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

    assert!(
        chat.attach(None)
            .await
            .0
            .items
            .iter()
            .all(|item| item.turn() < 2),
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
            { "name": "commit", "description": "Create a commit" }
        ]));

        guard.system_init_slash_commands = Some(json!(["compact", "review"]));
        guard.system_init_skills = Some(json!(["commit", "deploy"]));
    }

    let connector: Arc<dyn ClaudeStreamConnector> = Arc::new(InMemoryClaudeConnector { state });
    let (client, mut events_rx) = ClaudeClient::with_connector(connector, true, Vec::new());
    client.initialize().await.expect("initialize claude");

    let started = client
        .open_session(OpenSessionRequest::start(
            "/repo".to_string(),
            Vec::new(),
            Vec::new(),
        ))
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

    for (idx, (name, desc, hint, kind)) in [
        (
            "compact",
            Some("Compact conversation history"),
            Some("[instructions]"),
            SlashCommandType::Command,
        ),
        (
            "commit",
            Some("Create a commit"),
            None,
            SlashCommandType::Skill,
        ),
        ("review", None, None, SlashCommandType::Command),
        ("deploy", None, None, SlashCommandType::Skill),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(updated[idx].name, name);

        if let Some(d) = desc {
            assert_eq!(updated[idx].description, d);
        }
        if let Some(h) = hint {
            assert_eq!(updated[idx].argument_hint.as_deref(), Some(h));
        }

        assert_eq!(updated[idx].command_type, kind);
    }

    client.close().await;
}

#[tokio::test]
async fn claude_forwards_workspace_additional_dirs_across_lifecycle_and_rewind() {
    let harness = setup_claude_harness().await;
    let root = harness.cwd();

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

    upsert_workspace_additional_dirs(
        &harness.runtime,
        &harness.workspace_id,
        "Claude Dirs",
        &root,
        vec![
            extra_a.clone(),
            " ".to_string(),
            root.clone(),
            extra_a.clone(),
            extra_b.clone(),
        ],
    )
    .await;

    let extract_add_dirs = |args: &[String]| -> Vec<String> {
        args.windows(2)
            .filter(|pair| pair[0] == "--add-dir")
            .map(|pair| pair[1].clone())
            .collect()
    };

    let expected = vec![extra_a, extra_b];

    // 1. create_chat
    let chat = harness
        .create_chat(Some("Claude Additional Dirs"), true)
        .await;

    assert_eq!(
        extract_add_dirs(&harness.state.lock().spawned_args[0]),
        expected,
        "create_chat must forward --add-dir"
    );

    submit_and_wait(&harness.runtime, &chat, "turn one", 1).await;

    // 2. fork_chat
    let _forked = harness.fork_chat(chat.chat_id(), None, true).await;

    assert_eq!(
        extract_add_dirs(&harness.state.lock().spawned_args[1]),
        expected,
        "fork_chat must forward --add-dir"
    );

    // 3. rewind_chat (restarts Claude CLI process)
    let mut rewind_req = rewind_chat_req(
        chat.chat_id(),
        harness.provider.clone(),
        1,
        RewindScope::ConversationOnly,
    );
    rewind_req.allow_html_file_read = true;

    harness
        .runtime
        .rewind_chat(rewind_req)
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
    let _resumed = harness.resume_chat(chat_id, true).await;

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

    let chat = harness.create_chat(None, false).await;
    let chat_id = chat.chat_id();
    assert_eq!(chat.attach(None).await.0.slots.title, "");

    // 1. Slash command must not trigger title generation.
    submit_and_wait(&harness.runtime, &chat, "/compact", 1).await;
    assert!(harness.state.lock().title_generation_requests.is_empty());
    assert_eq!(chat.attach(None).await.0.slots.title, "");

    // 2. Normal prompt triggers generate_session_title(persist=true) and updates title + SQLite.
    let prompt2 = "Help debug the Rust borrow checker error in active_chat.rs";
    submit_and_wait(&harness.runtime, &chat, prompt2, 2).await;
    wait_for_title(&chat, "Debug Rust borrow checker").await;
    assert_eq!(
        chat.attach(None).await.0.slots.title,
        "Debug Rust borrow checker"
    );
    assert_eq!(
        harness.state.lock().title_generation_requests,
        vec![(prompt2.to_string(), true)]
    );

    let stored = harness
        .runtime
        .get_chat(&chat_id)
        .await
        .expect("read record")
        .expect("stored");
    assert_eq!(stored.title, "Debug Rust borrow checker");
    assert_eq!(stored.custom_title, None);

    // 3. Subsequent prompt must not call generate_session_title again once named.
    let calls_after_named = harness.state.lock().title_generation_requests.len();

    submit_and_wait(
        &harness.runtime,
        &chat,
        "Explain how the fix handles lifetime elision",
        3,
    )
    .await;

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

    wait_until("rename_session request", DEFAULT_WAIT, || {
        !harness.state.lock().rename_session_requests.is_empty()
    })
    .await;

    assert_eq!(
        harness.state.lock().rename_session_requests,
        vec!["Pinned Claude Title".to_string()]
    );
    assert_eq!(chat.attach(None).await.0.slots.title, "Pinned Claude Title");
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn claude_title_generation_falls_back_to_provisional_title_on_null_or_error() {
    // 1. Null title response on short prompt, and 2. Control request error both fall back
    // to provisional_title_from_prompt and sync via rename_session.
    for (enable_title_gen, prompt) in [
        (true, "查一下登录超时"),
        (false, "Fix Claude custom endpoint timeout"),
    ] {
        let harness = setup_claude_harness().await;
        harness.state.lock().enable_title_generation = enable_title_gen;
        let chat = harness.create_chat(None, false).await;

        submit_and_wait(&harness.runtime, &chat, prompt, 1).await;

        wait_until("provisional fallback title", DEFAULT_WAIT, || {
            chat.slots().title == prompt && !harness.state.lock().rename_session_requests.is_empty()
        })
        .await;

        assert_eq!(chat.attach(None).await.0.slots.title, prompt);
        assert_eq!(
            harness.state.lock().rename_session_requests,
            vec![prompt.to_string()]
        );
        harness.runtime.shutdown().await;
    }
}

#[tokio::test]
async fn claude_explicit_effort_survives_early_and_delayed_system_init_frames() {
    // 1. Back-to-back `system/init` with CLI default effort "medium" must not clobber a
    //    `set_config_option` ("low" or alias "reasoning_effort"="high").
    let harness_early = setup_claude_harness().await;
    harness_early.state.lock().system_init_effort = Some("medium".to_string());
    let chat_early = harness_early
        .create_chat(Some("Early init race"), false)
        .await;
    let early_id = chat_early.chat_id();

    harness_early
        .runtime
        .set_config_option(&early_id, "thought_level".to_string(), "low".to_string())
        .await
        .expect("set low effort");

    sleep(Duration::from_millis(50)).await;

    assert_eq!(
        current_thought_level(&chat_early).as_deref(),
        Some("low"),
        "early system/init event queued before set_config_option must not overwrite effort"
    );

    harness_early
        .runtime
        .set_config_option(
            &early_id,
            "reasoning_effort".to_string(),
            "high".to_string(),
        )
        .await
        .expect("set high effort via alias");

    assert_eq!(current_thought_level(&chat_early).as_deref(), Some("high"));
    assert_eq!(
        harness_early.state.lock().applied_effort_levels,
        vec!["low".to_string(), "high".to_string()]
    );
    harness_early.runtime.shutdown().await;

    // 2. Delayed `system/init` preserves pre-turn override ("high"), and 3. adopts CLI default
    //    ("medium") when no override was set.
    for (title, set_override, expected) in [
        ("Delayed init effort", Some("high"), "high"),
        ("Unset init effort", None, "medium"),
    ] {
        let harness = setup_claude_harness().await;

        {
            let mut guard = harness.state.lock();
            guard.system_init_effort = Some("medium".to_string());
            guard.delay_system_init_until_prompt = true;
        }

        let chat = harness.create_chat(Some(title), false).await;

        if let Some(level) = set_override {
            harness
                .runtime
                .set_config_option(
                    &chat.chat_id(),
                    "thought_level".to_string(),
                    level.to_string(),
                )
                .await
                .expect("set effort");
        }

        submit_and_wait(&harness.runtime, &chat, "hello", 1).await;
        assert_eq!(current_thought_level(&chat).as_deref(), Some(expected));
        harness.runtime.shutdown().await;
    }
}

#[tokio::test]
async fn claude_driver_lifecycle_conformance() {
    let harness = setup_claude_harness().await;

    assert_driver_lifecycle_conformance(
        &harness.runtime,
        harness.workspace_id,
        harness.provider,
        harness.workspace_dir.to_string_lossy().to_string(),
        "claude",
    )
    .await;

    harness.runtime.shutdown().await;
}
