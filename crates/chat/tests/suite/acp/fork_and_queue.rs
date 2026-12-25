use std::time::Duration;

use nmd_chat::agent_client::PermissionDecision;
use nmd_chat::handoff::{FORK_HANDOFF_CLOSE_TAG, FORK_HANDOFF_OPEN_TAG};
use nmd_chat::runtime::{CreateChatRequest, ResumeChatRequest};
use nmd_protocol::chat::{ChatPhase, QueuePauseReason, TranscriptItem};
use tokio::time::{Instant, sleep};

use super::setup_test_harness;
use crate::common::{wait_for_turn_count, wait_until_phase};

#[tokio::test]
async fn fork_local_chat_truncates_by_turn_and_delivers_handoff_once() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Design Spec".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");
    let source_id = chat.chat_id();

    for (expected_turns, prompt) in [
        (1, "turn_one_goal"),
        (2, "turn_two_branch_point"),
        (3, "turn_three_should_be_excluded"),
    ] {
        harness
            .runtime
            .submit_prompt(&source_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit source prompt");
        wait_for_turn_count(&chat, expected_turns).await;
        wait_until_phase(&chat, ChatPhase::Ready).await;
    }

    // Fork at Turn 2 (middle of 3-turn conversation).
    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, Some(2))
        .await
        .expect("fork at turn 2");
    assert_ne!(forked_record.chat_id, source_id);
    assert_eq!(forked_record.title, "Design Spec (Fork #2)");
    assert_eq!(forked_record.parent_chat_id.as_ref(), Some(&source_id));
    assert_eq!(forked_record.forked_from_turn, Some(2));
    assert_eq!(forked_record.usage, None);

    let handoff = forked_record
        .pending_handoff_text
        .as_deref()
        .expect("turn fork must generate pending handoff digest");
    assert!(handoff.starts_with(FORK_HANDOFF_OPEN_TAG));
    assert!(handoff.ends_with(FORK_HANDOFF_CLOSE_TAG));
    assert!(handoff.contains("turn_one_goal"));
    assert!(handoff.contains("turn_two_branch_point"));
    assert!(
        !handoff.contains("turn_three_should_be_excluded"),
        "handoff must not leak truncated later turns"
    );

    // Resuming the forked local chat must keep only Turn 1-2 items.
    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume forked chat");
    let (forked_snap, _) = forked_active.attach(None);

    assert!(
        forked_snap.items.iter().all(|item| item.turn() <= 2),
        "forked transcript must contain no items beyond turn 2"
    );
    assert!(
        forked_snap.items.iter().any(|item| item.turn() == 2),
        "forked transcript must preserve turn 2"
    );

    // First prompt in forked chat delivers <niuma_fork_context> to the agent while keeping
    // the displayed UserMessage text clean.
    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "explore_option_b".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit first prompt in forked chat");

    wait_for_turn_count(&forked_active, 3).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;
    let (after_first, _) = forked_active.attach(None);

    let first_fork_user = after_first
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::UserMessage(msg) if msg.turn == 3 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 3 user message");

    assert_eq!(
        first_fork_user, "explore_option_b",
        "displayed user bubble must not contain raw handoff tags"
    );

    let first_fork_reply = after_first
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 3 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 3 assistant reply");

    assert!(first_fork_reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(first_fork_reply.contains("turn_two_branch_point"));
    assert!(first_fork_reply.contains("explore_option_b"));
    assert!(!first_fork_reply.contains("turn_three_should_be_excluded"));
    assert!(forked_active.pending_handoff_text().is_none());

    // Persisted pending_handoff_text must be cleared in SQLite after turn completion.
    let reloaded = harness
        .runtime
        .get_chat(&forked_record.chat_id)
        .await
        .expect("load forked chat")
        .expect("forked chat exists");
    assert!(reloaded.pending_handoff_text.is_none());

    // Second prompt in forked chat must NOT resend <niuma_fork_context>.
    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "second_follow_up".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit second prompt in forked chat");

    wait_for_turn_count(&forked_active, 4).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;
    let (after_second, _) = forked_active.attach(None);

    let second_fork_reply = after_second
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 4 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 4 assistant reply");
    assert_eq!(second_fork_reply, "echo:second_follow_up");

    assert!(
        harness.agent_state.lock().fork_requests.is_empty(),
        "truncated historical fork must not invoke native fork"
    );

    // Requesting a fork at a non-existent turn 0 fails cleanly instead of producing an empty fork.
    assert!(
        harness
            .runtime
            .fork_local_chat(&source_id, None, Some(0))
            .await
            .is_err()
    );

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_prefers_native_fork_for_latest_turn_and_clears_handoff() {
    let harness = setup_test_harness(0).await;

    let source = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Native Fork Source".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create source chat");
    let source_id = source.chat_id();
    let source_external_id = source.external_chat_id();

    for (prompt, expected_turns) in [("turn_one_goal", 1), ("turn_two_latest", 2)] {
        harness
            .runtime
            .submit_prompt(&source_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit source prompt");
        wait_for_turn_count(&source, expected_turns).await;
        wait_until_phase(&source, ChatPhase::Ready).await;
    }

    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, Some(2))
        .await
        .expect("fork at latest turn");
    assert_eq!(forked_record.title, "Native Fork Source (Fork)");
    assert!(
        forked_record.pending_handoff_text.is_some(),
        "local fork should store handoff digest as fallback before attach"
    );

    // Hydrate dormant ActiveChat first, matching real UI switching to the forked tab.
    let (_dormant_snap, _rx) = harness
        .runtime
        .attach_chat(&forked_record.chat_id, None)
        .await
        .expect("attach dormant forked chat");

    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume forked chat via native fork");

    assert_eq!(
        harness.agent_state.lock().fork_requests,
        vec![source_external_id.as_str().to_string()]
    );
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-fork-"),
        "native fork must bind forked remote session id"
    );
    assert!(
        forked_active.pending_handoff_text().is_none(),
        "dormant ActiveChat must drop fallback handoff after native fork succeeds"
    );

    let reloaded = harness
        .runtime
        .get_chat(&forked_record.chat_id)
        .await
        .expect("load forked chat")
        .expect("forked chat exists");
    assert!(reloaded.pending_handoff_text.is_none());
    assert!(reloaded.backend_meta.pending_native_fork.is_none());

    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "continue_natively".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit prompt on natively forked chat");

    wait_for_turn_count(&forked_active, 3).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;
    let (snap, _) = forked_active.attach(None);

    let reply = snap
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 3 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 3 assistant reply");

    assert_eq!(
        reply, "echo:continue_natively",
        "native fork must not prepend fallback handoff digest"
    );
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_falls_back_to_handoff_when_harness_lacks_fork() {
    let harness = setup_test_harness(0).await;
    harness.agent_state.lock().supports_fork = false;

    let source = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("No Fork Harness".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create source chat");
    let source_id = source.chat_id();

    harness
        .runtime
        .submit_prompt(
            &source_id,
            "initial_context_turn".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit source prompt");

    wait_for_turn_count(&source, 1).await;
    wait_until_phase(&source, ChatPhase::Ready).await;

    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, None)
        .await
        .expect("fork full chat");

    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume forked chat without native fork support");

    assert!(harness.agent_state.lock().fork_requests.is_empty());
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-session-")
    );
    assert!(forked_active.pending_handoff_text().is_some());

    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "follow_up_without_native_fork".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit fallback prompt");

    wait_for_turn_count(&forked_active, 2).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;
    let (snap, _) = forked_active.attach(None);

    let reply = snap
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 2 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 2 assistant reply");
    assert!(reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(reply.contains("initial_context_turn"));
    assert!(reply.contains("follow_up_without_native_fork"));
    assert!(forked_active.pending_handoff_text().is_none());

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_falls_back_to_handoff_when_native_fork_fails() {
    let harness = setup_test_harness(0).await;
    harness.agent_state.lock().fail_fork = true;

    let source = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Failing Native Fork".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create source chat");
    let source_id = source.chat_id();
    let source_external_id = source.external_chat_id();

    harness
        .runtime
        .submit_prompt(
            &source_id,
            "context_before_failure".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit source prompt");

    wait_for_turn_count(&source, 1).await;
    wait_until_phase(&source, ChatPhase::Ready).await;

    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, None)
        .await
        .expect("fork full chat");

    let _ = harness
        .runtime
        .attach_chat(&forked_record.chat_id, None)
        .await
        .expect("attach dormant forked chat");

    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume falls back after native fork error");

    assert_eq!(
        harness.agent_state.lock().fork_requests,
        vec![source_external_id.as_str().to_string()]
    );
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-session-")
    );
    assert!(forked_active.pending_handoff_text().is_some());

    let reloaded = harness
        .runtime
        .get_chat(&forked_record.chat_id)
        .await
        .expect("load forked chat")
        .expect("forked chat exists");
    assert!(reloaded.backend_meta.pending_native_fork.is_none());
    assert!(reloaded.pending_handoff_text.is_some());

    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "recover_via_handoff".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit recovery prompt");

    wait_for_turn_count(&forked_active, 2).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;
    let (snap, _) = forked_active.attach(None);

    let reply = snap
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 2 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 2 assistant reply");
    assert!(reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(reply.contains("context_before_failure"));
    assert!(reply.contains("recover_via_handoff"));
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_skips_native_fork_when_parent_chat_diverges() {
    let harness = setup_test_harness(0).await;

    let source = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Diverging Parent".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create source chat");
    let source_id = source.chat_id();

    for (prompt, expected_turns) in [("turn_one_base", 1), ("turn_two_fork_point", 2)] {
        harness
            .runtime
            .submit_prompt(&source_id, prompt.to_string(), Vec::new(), Vec::new())
            .expect("submit source prompt");
        wait_for_turn_count(&source, expected_turns).await;
        wait_until_phase(&source, ChatPhase::Ready).await;
    }

    // Fork at Turn 2 while Turn 2 is the latest turn.
    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, Some(2))
        .await
        .expect("fork at turn 2");

    // Advance the parent chat to Turn 3 before the forked chat sends its first prompt.
    harness
        .runtime
        .submit_prompt(
            &source_id,
            "turn_three_parent_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit parent turn 3");

    wait_for_turn_count(&source, 3).await;
    wait_until_phase(&source, ChatPhase::Ready).await;

    // Resuming the forked chat must detect parent divergence and fall back to fresh session + handoff.
    let forked_active = harness
        .runtime
        .resume_chat(ResumeChatRequest {
            chat_id: forked_record.chat_id.clone(),
            provider: harness.provider.clone(),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_context: None,
        })
        .await
        .expect("resume forked chat after parent diverged");

    assert!(
        harness.agent_state.lock().fork_requests.is_empty(),
        "diverged parent must not be natively forked"
    );
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-session-")
    );

    harness
        .runtime
        .submit_prompt(
            &forked_record.chat_id,
            "branch_without_turn_three".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit forked prompt");

    wait_for_turn_count(&forked_active, 3).await;
    wait_until_phase(&forked_active, ChatPhase::Ready).await;
    let (snap, _) = forked_active.attach(None);

    let reply = snap
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 3 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 3 assistant reply");

    assert!(reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(reply.contains("turn_two_fork_point"));
    assert!(
        !reply.contains("turn_three_parent_only"),
        "handoff must not include turns added to parent after forking"
    );

    harness.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_prompts_pause_reorder_edit_lock_and_steer_e2e() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Queued Controls".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");
    let chat_id = chat.chat_id();
    harness
        .runtime
        .submit_prompt(&chat_id, "slow_cancel".to_string(), Vec::new(), Vec::new())
        .expect("submit slow_cancel");

    let stream_deadline = Instant::now() + Duration::from_secs(5);

    loop {
        let (snap, _) = chat.attach(None);
        let started = snap.items.iter().any(|item| {
            matches!(item, TranscriptItem::AssistantMessage(msg) if msg.text.contains("working..."))
        });

        if started {
            break;
        }

        assert!(
            Instant::now() < stream_deadline,
            "timed out waiting for slow_cancel stream"
        );
        sleep(Duration::from_millis(10)).await;
    }

    for text in ["first_queued", "second_queued", "third_queued"] {
        harness
            .runtime
            .submit_prompt(&chat_id, text.to_string(), Vec::new(), Vec::new())
            .expect("enqueue item");
    }

    let (snap_queued, _) = chat.attach(None);
    let queued = snap_queued.slots.queued_prompts.expect("queued prompts");
    assert_eq!(queued.len(), 3);
    let id_first = queued[0].id.clone();
    let id_second = queued[1].id.clone();
    let id_third = queued[2].id.clone();
    chat.pause_queue();
    let (snap_paused, _) = chat.attach(None);
    assert_eq!(
        snap_paused.slots.queue_paused_reason,
        Some(QueuePauseReason::Manual)
    );

    assert!(chat.move_queued_prompt(&id_third, -1));
    let (snap_reordered, _) = chat.attach(None);

    let texts: Vec<String> = snap_reordered
        .slots
        .queued_prompts
        .expect("reordered queue")
        .into_iter()
        .map(|item| item.text)
        .collect();
    assert_eq!(texts, vec!["first_queued", "third_queued", "second_queued"]);

    assert!(
        chat.set_queued_prompt_editing(&id_first, true)
            .expect("lock edit")
    );
    assert!(
        chat.steer_queued_prompt(&id_first).await.is_err(),
        "steering an item while editing must be rejected"
    );

    assert!(
        chat.update_queued_prompt(
            &id_first,
            "first_edited".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("save edit")
    );

    chat.resume_queue().expect("clear manual pause while busy");
    let (snap_unpaused, _) = chat.attach(None);
    assert_eq!(snap_unpaused.slots.queue_paused_reason, None);

    // Steer "second_queued": cancels Turn 1 and immediately runs Turn 2 without pausing.
    chat.steer_queued_prompt(&id_second)
        .await
        .expect("steer queued prompt");
    wait_for_turn_count(&chat, 4).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap_done, _) = chat.attach(None);
    assert_eq!(snap_done.slots.queue_paused_reason, None);
    assert_eq!(
        snap_done.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );

    let user_turns: Vec<(u32, String)> = snap_done
        .items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::UserMessage(msg) => Some((msg.turn, msg.text.clone())),
            _ => None,
        })
        .collect();

    assert_eq!(
        user_turns,
        vec![
            (1, "slow_cancel".to_string()),
            (2, "second_queued".to_string()),
            (3, "first_edited".to_string()),
            (4, "third_queued".to_string()),
        ]
    );

    // Verify clear_queue clears both items and paused state.
    harness
        .runtime
        .submit_prompt(&chat_id, "slow_cancel".to_string(), Vec::new(), Vec::new())
        .expect("submit second slow_cancel");
    let clear_deadline = Instant::now() + Duration::from_secs(5);

    loop {
        let (snap, _) = chat.attach(None);

        let started = snap.items.iter().any(|item| {
            matches!(
                item,
                TranscriptItem::AssistantMessage(msg)
                    if msg.turn == 5 && msg.text.contains("working...")
            )
        });

        if started {
            break;
        }

        assert!(Instant::now() < clear_deadline);
        sleep(Duration::from_millis(10)).await;
    }

    harness
        .runtime
        .submit_prompt(&chat_id, "drop_me".to_string(), Vec::new(), Vec::new())
        .expect("enqueue drop_me");
    chat.pause_queue();
    chat.clear_queue();
    let (snap_cleared, _) = chat.attach(None);
    assert_eq!(snap_cleared.slots.queue_paused_reason, None);
    assert_eq!(
        snap_cleared.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );

    harness.runtime.cancel_turn(&chat_id).await.expect("cancel");
    wait_for_turn_count(&chat, 5).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    harness.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_prompt_editing_blocks_auto_drain_until_unlocked() {
    let harness = setup_test_harness(0).await;

    let chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Edit Lock Auto Drain".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create chat");
    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit permission_only");

    let perm_id = {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            let (snap, _) = chat.attach(None);

            if let Some(perm) = snap.slots.pending_permissions.first() {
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
        .submit_prompt(&chat_id, "edit_me".to_string(), Vec::new(), Vec::new())
        .expect("enqueue edit_me");

    let item_id = {
        let (snap, _) = chat.attach(None);

        snap.slots
            .queued_prompts
            .expect("queued")
            .into_iter()
            .next()
            .expect("first queued item")
            .id
    };

    assert!(
        chat.set_queued_prompt_editing(&item_id, true)
            .expect("lock edit")
    );

    harness
        .runtime
        .respond_permission(
            &chat_id,
            &perm_id,
            PermissionDecision::Selected {
                option_id: "allow_once".to_string(),
            },
        )
        .expect("allow permission");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    // Front item is being edited, so Turn 1 completing must leave it queued in Ready phase.
    let (snap_held, _) = chat.attach(None);
    let held_items = snap_held.slots.queued_prompts.expect("held queue");
    assert_eq!(held_items.len(), 1);
    assert_eq!(held_items[0].text, "edit_me");
    assert_eq!(held_items[0].editing, Some(true));
    assert_eq!(snap_held.slots.queue_paused_reason, None);

    // Saving the edit unlocks and immediately auto-drains Turn 2.
    assert!(
        chat.update_queued_prompt(
            &item_id,
            "edited_and_sent".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("save and auto-drain")
    );

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap_after, _) = chat.attach(None);
    assert_eq!(
        snap_after.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );

    let reply = snap_after
        .items
        .iter()
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) if msg.turn == 2 => Some(msg.text.as_str()),
            _ => None,
        })
        .expect("turn 2 reply");
    assert!(reply.contains("echo:edited_and_sent"));
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn create_side_chat_branches_clean_transcript_with_side_handoff_and_promotes_to_main() {
    use nmd_protocol::workspace::ChatType;

    let harness = setup_test_harness(0).await;

    let main_chat = harness
        .runtime
        .create_chat(CreateChatRequest {
            workspace_id: harness.workspace_id.clone(),
            provider: harness.provider.clone(),
            cwd: harness.workspace_dir.to_string_lossy().to_string(),
            title: Some("Main Design".to_string()),
            mcp_servers: Vec::new(),
            allow_html_file_read: false,
            bot_session: None,
        })
        .await
        .expect("create main chat");
    let main_id = main_chat.chat_id();

    harness
        .runtime
        .submit_prompt(
            &main_id,
            "explain side chat handoff".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .expect("submit main prompt");

    wait_for_turn_count(&main_chat, 1).await;
    wait_until_phase(&main_chat, ChatPhase::Ready).await;

    let side_record = harness
        .runtime
        .create_side_chat(&main_id, None)
        .await
        .expect("create side chat");

    assert_ne!(side_record.chat_id, main_id);
    assert_eq!(side_record.chat_type, ChatType::Side);
    assert_eq!(side_record.parent_chat_id.as_ref(), Some(&main_id));
    assert_eq!(side_record.forked_from_turn, Some(1));
    assert!(
        side_record.title.is_empty(),
        "untitled side chat should auto-title from first prompt"
    );

    let handoff = side_record
        .pending_handoff_text
        .as_deref()
        .expect("side chat should include read-only handoff fallback");
    assert!(handoff.starts_with(FORK_HANDOFF_OPEN_TAG));
    assert!(handoff.contains("side question branched from"));
    assert!(handoff.contains("explain side chat handoff"));

    // Side chat must NOT copy parent transcript items into its own SQLite transcript.
    let (side_snapshot, _) = harness
        .runtime
        .attach_chat(&side_record.chat_id, None)
        .await
        .expect("attach side chat");

    assert!(
        side_snapshot.items.is_empty(),
        "side chat starts with a clean transcript"
    );

    // Promoting converts chat_kind to Main while keeping parent_chat_id linkage.
    let promoted = harness
        .runtime
        .promote_side_chat(&side_record.chat_id)
        .await
        .expect("promote side chat")
        .expect("promoted record");
    assert_eq!(promoted.chat_type, ChatType::Main);
    assert_eq!(promoted.parent_chat_id.as_ref(), Some(&main_id));
    harness.runtime.shutdown().await;
}
