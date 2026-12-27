mod fake_cli;

use std::sync::Arc;
use std::time::Duration;

use nmd_agent_backends::claude::{ClaudeClient, ClaudeStreamConnector};
use nmd_base::error::DomainErrorCode;
use nmd_chat::active_chat::ActiveChat;
use nmd_chat::agent_client::{AgentClient, ClientEvent, OpenSessionRequest};
use nmd_chat::runtime::AgentClientFactory;
use nmd_chat::stdio_transport::{
    MAX_STDIO_FRAME_BYTES, StdioIncoming, StdioTransportConfig, WriteCancelOutcome,
};
use nmd_protocol::chat::{
    ChatPhase, FileReference, FileReferenceType, PermissionOptionType, RewindScope,
    SlashCommandType, ToolCallStatus, ToolDiffChangeType, TranscriptItem,
};
use nmd_protocol::provider::ProviderType;
use nmd_storage::blob_store::{MAX_ATTACHMENTS_PER_MESSAGE, MAX_IMAGE_BLOB_BYTES};
use nmd_storage::provider::HarnessOptions;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::{sleep, timeout};

use self::fake_cli::{
    FakeClaudeState, InMemoryClaudeConnector, InMemoryClaudeFactory, extract_flag_value,
};
use crate::common::conformance::{
    ConfigRollbackSpec, InteractiveConformanceSpec, TitleConformanceSpec,
    assert_additional_dirs_lifecycle_conformance, assert_config_mutations_and_rollback_conformance,
    assert_driver_lifecycle_conformance, assert_hibernate_and_resume,
    assert_interactive_cancel_and_auth_conformance,
    assert_session_title_lock_and_rename_conformance,
};
use crate::common::duplex::start_duplex_stdio_transport;
use crate::common::{
    BackendTestHarness, DEFAULT_WAIT, assistant_text, config_value, make_provider, snapshot,
    thought_text, wait_for_title, wait_for_turn_count, wait_until, wait_until_phase,
};

type ClaudeHarness = BackendTestHarness<Arc<Mutex<FakeClaudeState>>>;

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
        HarnessOptions {
            command: "claude".to_string(),
            allow_bypass_permissions: true,
            ..HarnessOptions::default_for(ProviderType::Claude)
        },
        Vec::new(),
    );

    BackendTestHarness::start(
        "ws-claude",
        "Claude Workspace",
        None,
        provider,
        factory,
        0,
        state,
    )
    .await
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

    let snap0 = snapshot(&chat).await;
    assert_eq!(snap0.slots.phase, ChatPhase::Ready);
    assert_eq!(snap0.slots.supports_images, Some(true));

    for opt_id in ["mode", "model", "thought_level"] {
        assert!(config_value(&snap0.slots.config_options, opt_id).is_some());
    }

    assert_eq!(snap0.slots.commands.len(), 1);
    assert_eq!(snap0.slots.commands[0].name, "compact");

    // 1. Streaming deltas + deduplication + TodoWrite plan + Edit diff + unknown message tolerance.
    harness.submit_and_wait(&chat, "stream_diff_plan", 1).await;
    let snap1 = snapshot(&chat).await;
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
        .expect("Edit diff must include precomputed hunks");

    assert!(
        pre.hunks
            .iter()
            .flat_map(|hunk| hunk.lines.iter())
            .any(|line| line.starts_with('+') && line.contains("new_val"))
    );

    // 2. Serialized config updates + error rollback safety: rejected model must not corrupt mode.
    harness.state.lock().reject_next_model = Some("broken-model".to_string());

    assert_config_mutations_and_rollback_conformance(
        &harness.runtime,
        &chat,
        ConfigRollbackSpec {
            concurrent_pair: Some([("mode", "acceptEdits"), ("thought_level", "high")]),
            concurrent_rejected: Some(("model", "broken-model", None)),
            expected_values: &[("mode", "acceptEdits"), ("model", "claude-sonnet-4-6")],
            ..ConfigRollbackSpec::default()
        },
        || {},
    )
    .await;

    // 3. Hibernate -> Resume (--resume) -> Native Fork (--resume + --fork-session)
    //    -> Truncated Fork (fresh --session-id with handoff digest).
    let resumed = assert_hibernate_and_resume(&harness, &chat, true, async || {}).await;
    let source_item_count = snapshot(&resumed).await.items.len();

    let native_forked = harness.fork_chat(chat_id.clone(), None, true).await;
    assert_eq!(
        snapshot(&native_forked).await.items.len(),
        source_item_count
    );

    let truncated_forked = harness.fork_chat(chat_id, Some(2), true).await;
    assert_eq!(snapshot(&truncated_forked).await.items.len(), 3);
    assert!(
        harness
            .get_chat(&truncated_forked.chat_id())
            .await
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
    harness.shutdown().await;
}

#[tokio::test]
async fn claude_client_can_use_tool_ask_user_question_url_elicitation_and_interrupt() {
    let harness = setup_claude_harness().await;

    assert_interactive_cancel_and_auth_conformance(
        &harness,
        InteractiveConformanceSpec {
            chat_title: None,
            prompt: "interactions",
            permissions: &["allow_always"],
            check_permission: Some(|perm, phase| {
                assert_eq!(phase, ChatPhase::AwaitingPermission);
                assert!(
                    perm.options
                        .iter()
                        .any(|opt| opt.option_type == PermissionOptionType::AllowAlways)
                );
            }),
            question_answer: ("q_0", Value::String("opt_0".to_string())),
            check_question: Some(|q| {
                assert_eq!(q.questions[0].prompt, "Select target runtime");
            }),
            url_host: Some(Some("github.com")),
            slow_prompt: "slow_interrupt",
            slow_needle: "processing...",
            queued_prompt: "queued_turn",
            cancel_expected_turns: 2,
            auth_prompt: "auth_fail",
            auth_expected_turns: Some(3),
        },
        async |_, _| {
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
        },
        |_| {
            assert_eq!(harness.state.lock().received_interrupts, 1);
        },
    )
    .await;

    harness.shutdown().await;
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

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    {
        let guard = harness.state.lock();
        assert_eq!(
            guard.last_user_image_base64_len,
            Some((3 * 1024 * 1024 / 3) * 4)
        );
        assert!(guard.last_user_has_references);
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn claude_client_teardown_while_permission_and_turn_awaiting_completes_cleanly() {
    let harness = setup_claude_harness().await;
    let chat = harness.create_chat(None, false).await;
    let chat_id = chat.chat_id();

    harness.submit(&chat_id, "interactions").await;
    wait_until_phase(&chat, ChatPhase::AwaitingPermission).await;

    timeout(Duration::from_secs(2), harness.runtime.close_chat(&chat_id))
        .await
        .expect("close_chat must not hang while awaiting permission");
    assert_eq!(chat.phase(), ChatPhase::Closed);

    timeout(Duration::from_secs(2), harness.shutdown())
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

    let caps = snapshot(&chat)
        .await
        .slots
        .rewind_capabilities
        .expect("Claude rewind capabilities exposed in slots");
    assert!(caps.conversation && caps.files);

    for (prompt, turns) in [("turn_one_prompt", 1), ("turn_two_prompt", 2)] {
        harness.submit_and_wait(&chat, prompt, turns).await;
    }

    // 1. FilesOnly rewind reverts tracked files without modifying transcript or restarting CLI.
    let files_only = harness
        .rewind_chat(chat_id.clone(), 2, RewindScope::FilesOnly, false)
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
        snapshot(&chat)
            .await
            .items
            .iter()
            .filter(|i| matches!(i, TranscriptItem::UserMessage(_)))
            .count(),
        2
    );

    // 2. ConversationAndFiles runs rewind_files first, then restarts with --resume-session-at.
    let both = harness
        .rewind_chat(chat_id.clone(), 2, RewindScope::ConversationAndFiles, false)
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
        snapshot(&chat)
            .await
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
    harness.shutdown().await;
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

    let extract_add_dirs = |args: &[String]| -> Vec<String> {
        args.windows(2)
            .filter(|pair| pair[0] == "--add-dir")
            .map(|pair| pair[1].clone())
            .collect()
    };

    assert_additional_dirs_lifecycle_conformance(
        &harness,
        "Claude Additional Dirs",
        async |chat, _| {
            harness
                .rewind_chat(chat.chat_id(), 1, RewindScope::ConversationOnly, true)
                .await
                .expect("rewind claude chat");
        },
        async |ctx| {
            let expected = ctx.expected_strings();
            let spawned = harness.state.lock().spawned_args.clone();
            assert_eq!(spawned.len(), 4);

            for (idx, stage) in ["create_chat", "fork_chat", "rewind_chat", "resume_chat"]
                .into_iter()
                .enumerate()
            {
                assert_eq!(
                    extract_add_dirs(&spawned[idx]),
                    expected,
                    "{stage} must forward --add-dir"
                );
            }
        },
    )
    .await;

    harness.shutdown().await;
}

#[tokio::test]
async fn claude_generates_session_title_skips_slash_retries_short_and_syncs_rename() {
    let harness = setup_claude_harness().await;
    harness.state.lock().enable_title_generation = true;
    let prompt2 = "Help debug the Rust borrow checker error in active_chat.rs";

    assert_session_title_lock_and_rename_conformance(
        &harness,
        TitleConformanceSpec {
            slash_skip_prompt: Some("/compact"),
            expected_initial_title: "Debug Rust borrow checker",
            manual_title: "Pinned Claude Title",
            expected_later_title: None,
            verify_unlock: false,
            expected_resumed_title: None,
        },
        async |chat| {
            assert!(harness.state.lock().title_generation_requests.is_empty());
            harness.submit_and_wait(chat, prompt2, 2).await;
            wait_for_title(chat, "Debug Rust borrow checker").await;
            assert_eq!(
                harness.state.lock().title_generation_requests,
                vec![(prompt2.to_string(), true)]
            );

            // Subsequent prompt must not call generate_session_title again once named.
            let calls_after_named = harness.state.lock().title_generation_requests.len();
            harness
                .submit_and_wait(chat, "Explain how the fix handles lifetime elision", 3)
                .await;
            assert_eq!(
                harness.state.lock().title_generation_requests.len(),
                calls_after_named
            );
        },
        async |_| {
            wait_until("rename_session request", DEFAULT_WAIT, || {
                !harness.state.lock().rename_session_requests.is_empty()
            })
            .await;
            assert_eq!(
                harness.state.lock().rename_session_requests,
                vec!["Pinned Claude Title".to_string()]
            );
        },
        async |_| {},
        |_| {},
    )
    .await;

    harness.shutdown().await;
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

        harness.submit_and_wait(&chat, prompt, 1).await;
        wait_until("provisional fallback title", DEFAULT_WAIT, || {
            chat.slots().title == prompt && !harness.state.lock().rename_session_requests.is_empty()
        })
        .await;

        assert_eq!(snapshot(&chat).await.slots.title, prompt);
        assert_eq!(
            harness.state.lock().rename_session_requests,
            vec![prompt.to_string()]
        );
        harness.shutdown().await;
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
        .set_option(&early_id, "thought_level", "low")
        .await;
    sleep(Duration::from_millis(50)).await;

    assert_eq!(
        current_thought_level(&chat_early).as_deref(),
        Some("low"),
        "early system/init event queued before set_config_option must not overwrite effort"
    );

    harness_early
        .set_option(&early_id, "reasoning_effort", "high")
        .await;
    assert_eq!(current_thought_level(&chat_early).as_deref(), Some("high"));
    assert_eq!(
        harness_early.state.lock().applied_effort_levels,
        vec!["low".to_string(), "high".to_string()]
    );
    harness_early.shutdown().await;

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
                .set_option(&chat.chat_id(), "thought_level", level)
                .await;
        }

        harness.submit_and_wait(&chat, "hello", 1).await;
        assert_eq!(current_thought_level(&chat).as_deref(), Some(expected));
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn claude_driver_lifecycle_conformance() {
    let harness = setup_claude_harness().await;
    assert_driver_lifecycle_conformance(&harness, "claude").await;
    harness.shutdown().await;
}
