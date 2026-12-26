use nmd_chat::handoff::{FORK_HANDOFF_CLOSE_TAG, FORK_HANDOFF_OPEN_TAG};
use nmd_protocol::chat::{ChatPhase, QueuePauseReason, TranscriptItem};
use nmd_protocol::workspace::ChatType;

use super::setup_test_harness;
use crate::common::{
    DEFAULT_WAIT, select_permission, submit_and_wait, turn_assistant_text,
    wait_for_assistant_contains, wait_for_permission, wait_for_turn_count, wait_until_async,
    wait_until_phase,
};

#[tokio::test]
async fn fork_local_chat_truncates_by_turn_and_delivers_handoff_once() {
    let harness = setup_test_harness(0).await;
    let chat = harness.create_chat(Some("Design Spec"), false).await;
    let source_id = chat.chat_id();

    for (expected_turns, prompt) in [
        (1, "turn_one_goal"),
        (2, "turn_two_branch_point"),
        (3, "turn_three_should_be_excluded"),
    ] {
        submit_and_wait(&harness.runtime, &chat, prompt, expected_turns).await;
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
        .resume_chat(forked_record.chat_id.clone(), false)
        .await;
    let (forked_snap, _) = forked_active.attach(None).await;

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
    submit_and_wait(&harness.runtime, &forked_active, "explore_option_b", 3).await;
    let (after_first, _) = forked_active.attach(None).await;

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

    let first_fork_reply = turn_assistant_text(&after_first, 3);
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

    // Second prompt in forked chat must not resend <niuma_fork_context>.
    submit_and_wait(&harness.runtime, &forked_active, "second_follow_up", 4).await;
    let (after_second, _) = forked_active.attach(None).await;
    assert_eq!(
        turn_assistant_text(&after_second, 4),
        "echo:second_follow_up"
    );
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
    let source = harness.create_chat(Some("Native Fork Source"), false).await;
    let source_id = source.chat_id();
    let source_external_id = source.external_chat_id();

    for (prompt, expected_turns) in [("turn_one_goal", 1), ("turn_two_latest", 2)] {
        submit_and_wait(&harness.runtime, &source, prompt, expected_turns).await;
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
        .resume_chat(forked_record.chat_id.clone(), false)
        .await;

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

    submit_and_wait(&harness.runtime, &forked_active, "continue_natively", 3).await;
    let (snap, _) = forked_active.attach(None).await;

    assert_eq!(
        turn_assistant_text(&snap, 3),
        "echo:continue_natively",
        "native fork must not prepend fallback handoff digest"
    );

    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_falls_back_to_handoff_when_harness_lacks_fork() {
    let harness = setup_test_harness(0).await;
    harness.agent_state.lock().supports_fork = false;

    let source = harness.create_chat(Some("No Fork Harness"), false).await;
    submit_and_wait(&harness.runtime, &source, "initial_context_turn", 1).await;

    let forked_record = harness
        .runtime
        .fork_local_chat(&source.chat_id(), None, None)
        .await
        .expect("fork full chat");

    let forked_active = harness
        .resume_chat(forked_record.chat_id.clone(), false)
        .await;

    assert!(harness.agent_state.lock().fork_requests.is_empty());
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-session-")
    );
    assert!(forked_active.pending_handoff_text().is_some());

    submit_and_wait(
        &harness.runtime,
        &forked_active,
        "follow_up_without_native_fork",
        2,
    )
    .await;

    let (snap, _) = forked_active.attach(None).await;
    let reply = turn_assistant_text(&snap, 2);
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
        .create_chat(Some("Failing Native Fork"), false)
        .await;
    let source_external_id = source.external_chat_id();
    submit_and_wait(&harness.runtime, &source, "context_before_failure", 1).await;

    let forked_record = harness
        .runtime
        .fork_local_chat(&source.chat_id(), None, None)
        .await
        .expect("fork full chat");

    let _ = harness
        .runtime
        .attach_chat(&forked_record.chat_id, None)
        .await
        .expect("attach dormant forked chat");

    let forked_active = harness
        .resume_chat(forked_record.chat_id.clone(), false)
        .await;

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

    submit_and_wait(&harness.runtime, &forked_active, "recover_via_handoff", 2).await;
    let (snap, _) = forked_active.attach(None).await;
    let reply = turn_assistant_text(&snap, 2);
    assert!(reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(reply.contains("context_before_failure"));
    assert!(reply.contains("recover_via_handoff"));
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_skips_native_fork_when_parent_chat_diverges() {
    let harness = setup_test_harness(0).await;
    let source = harness.create_chat(Some("Diverging Parent"), false).await;
    let source_id = source.chat_id();

    for (prompt, expected_turns) in [("turn_one_base", 1), ("turn_two_fork_point", 2)] {
        submit_and_wait(&harness.runtime, &source, prompt, expected_turns).await;
    }

    // Fork at Turn 2 while Turn 2 is the latest turn, then advance parent to Turn 3.
    let forked_record = harness
        .runtime
        .fork_local_chat(&source_id, None, Some(2))
        .await
        .expect("fork at turn 2");

    submit_and_wait(&harness.runtime, &source, "turn_three_parent_only", 3).await;

    // Resuming the forked chat must detect parent divergence and fall back to fresh session + handoff.
    let forked_active = harness
        .resume_chat(forked_record.chat_id.clone(), false)
        .await;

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

    submit_and_wait(
        &harness.runtime,
        &forked_active,
        "branch_without_turn_three",
        3,
    )
    .await;

    let (snap, _) = forked_active.attach(None).await;
    let reply = turn_assistant_text(&snap, 3);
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
    let chat = harness.create_chat(Some("Queued Controls"), false).await;
    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(&chat_id, "slow_cancel".to_string(), Vec::new(), Vec::new())
        .await
        .expect("submit slow_cancel");

    wait_for_assistant_contains(&chat, "working...").await;

    for text in ["first_queued", "second_queued", "third_queued"] {
        harness
            .runtime
            .submit_prompt(&chat_id, text.to_string(), Vec::new(), Vec::new())
            .await
            .expect("enqueue item");
    }

    let queued = chat
        .attach(None)
        .await
        .0
        .slots
        .queued_prompts
        .expect("queued prompts");
    assert_eq!(queued.len(), 3);

    let (id_first, id_second, id_third) = (
        queued[0].id.clone(),
        queued[1].id.clone(),
        queued[2].id.clone(),
    );

    chat.pause_queue();
    assert_eq!(
        chat.attach(None).await.0.slots.queue_paused_reason,
        Some(QueuePauseReason::Manual)
    );

    assert!(chat.move_queued_prompt(&id_third, -1).await);

    let texts: Vec<String> = chat
        .attach(None)
        .await
        .0
        .slots
        .queued_prompts
        .expect("reordered queue")
        .into_iter()
        .map(|item| item.text)
        .collect();
    assert_eq!(texts, vec!["first_queued", "third_queued", "second_queued"]);

    assert!(
        chat.set_queued_prompt_editing(&id_first, true)
            .await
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
        .await
        .expect("save edit")
    );

    chat.resume_queue()
        .await
        .expect("clear manual pause while busy");
    assert_eq!(chat.attach(None).await.0.slots.queue_paused_reason, None);

    // Steer "second_queued": cancels Turn 1 and immediately runs Turn 2 without pausing.
    chat.steer_queued_prompt(&id_second)
        .await
        .expect("steer queued prompt");
    wait_for_turn_count(&chat, 4).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;
    let (snap_done, _) = chat.attach(None).await;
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
        .await
        .expect("submit second slow_cancel");

    wait_until_async("turn 5 working stream", DEFAULT_WAIT, || async {
        chat.attach(None).await.0.items.iter().any(|item| {
            matches!(
                item,
                TranscriptItem::AssistantMessage(msg)
                    if msg.turn == 5 && msg.text.contains("working...")
            )
        })
    })
    .await;

    harness
        .runtime
        .submit_prompt(&chat_id, "drop_me".to_string(), Vec::new(), Vec::new())
        .await
        .expect("enqueue drop_me");

    chat.pause_queue();
    chat.clear_queue();
    let (snap_cleared, _) = chat.attach(None).await;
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
        .create_chat(Some("Edit Lock Auto Drain"), false)
        .await;
    let chat_id = chat.chat_id();

    harness
        .runtime
        .submit_prompt(
            &chat_id,
            "permission_only".to_string(),
            Vec::new(),
            Vec::new(),
        )
        .await
        .expect("submit permission_only");

    let perm_id = wait_for_permission(&chat).await;

    harness
        .runtime
        .submit_prompt(&chat_id, "edit_me".to_string(), Vec::new(), Vec::new())
        .await
        .expect("enqueue edit_me");

    let item_id = chat
        .attach(None)
        .await
        .0
        .slots
        .queued_prompts
        .expect("queued")
        .into_iter()
        .next()
        .expect("first queued item")
        .id;

    assert!(
        chat.set_queued_prompt_editing(&item_id, true)
            .await
            .expect("lock edit")
    );

    harness
        .runtime
        .respond_permission(&chat_id, &perm_id, select_permission("allow_once"))
        .await
        .expect("allow permission");

    wait_for_turn_count(&chat, 1).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    // Front item is being edited, so Turn 1 completing must leave it queued in Ready phase.
    let (snap_held, _) = chat.attach(None).await;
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
        .await
        .expect("save and auto-drain")
    );

    wait_for_turn_count(&chat, 2).await;
    wait_until_phase(&chat, ChatPhase::Ready).await;

    let (snap_after, _) = chat.attach(None).await;
    assert_eq!(
        snap_after.slots.queued_prompts.as_ref().map(Vec::len),
        Some(0)
    );
    assert!(turn_assistant_text(&snap_after, 2).contains("echo:edited_and_sent"));
    harness.runtime.shutdown().await;
}

#[tokio::test]
async fn create_side_chat_branches_clean_transcript_with_side_handoff_and_promotes_to_main() {
    let harness = setup_test_harness(0).await;
    let main_chat = harness.create_chat(Some("Main Design"), false).await;
    let main_id = main_chat.chat_id();

    submit_and_wait(&harness.runtime, &main_chat, "explain side chat handoff", 1).await;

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

    // Side chat must not copy parent transcript items into its own SQLite transcript.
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
