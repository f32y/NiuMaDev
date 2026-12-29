use std::sync::Arc;

use nmd_chat::active_chat::ActiveChat;
use nmd_chat::handoff::{FORK_HANDOFF_CLOSE_TAG, FORK_HANDOFF_OPEN_TAG};
use nmd_protocol::chat::TranscriptItem;

use super::{AcpHarness, setup_test_harness};
use crate::common::{snapshot, turn_assistant_text};

async fn assert_handoff_fallback_turn(
    harness: &AcpHarness,
    forked_active: &Arc<ActiveChat>,
    follow_up: &str,
    expected_turn: usize,
    expected_context: &str,
    excluded_context: Option<&str>,
) {
    assert!(
        forked_active
            .external_chat_id()
            .as_str()
            .starts_with("ext-session-")
    );

    harness
        .submit_and_wait(forked_active, follow_up, expected_turn)
        .await;

    let snap = snapshot(forked_active).await;
    let reply = turn_assistant_text(&snap, expected_turn as u32);
    assert!(reply.contains(FORK_HANDOFF_OPEN_TAG));
    assert!(reply.contains(expected_context));
    assert!(reply.contains(follow_up));

    if let Some(excluded) = excluded_context {
        assert!(
            !reply.contains(excluded),
            "handoff must not include turns excluded from the fork"
        );
    }

    assert!(forked_active.pending_handoff_text().is_none());
}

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
        harness.submit_and_wait(&chat, prompt, expected_turns).await;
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
    let forked_snap = snapshot(&forked_active).await;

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
    assert_handoff_fallback_turn(
        &harness,
        &forked_active,
        "explore_option_b",
        3,
        "turn_two_branch_point",
        Some("turn_three_should_be_excluded"),
    )
    .await;

    let after_first = snapshot(&forked_active).await;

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

    // Persisted pending_handoff_text must be cleared in SQLite after turn completion.
    assert!(
        harness
            .get_chat(&forked_record.chat_id)
            .await
            .pending_handoff_text
            .is_none()
    );

    // Second prompt in forked chat must not resend <niuma_fork_context>.
    harness
        .submit_and_wait(&forked_active, "second_follow_up", 4)
        .await;
    let after_second = snapshot(&forked_active).await;
    assert_eq!(
        turn_assistant_text(&after_second, 4),
        "echo:second_follow_up"
    );
    assert!(
        harness.state.lock().fork_requests.is_empty(),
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

    harness.shutdown().await;
}

#[tokio::test]
async fn fork_local_chat_falls_back_to_handoff_when_native_fork_fails() {
    let harness = setup_test_harness(0).await;
    harness.state.lock().fail_fork = true;

    let source = harness
        .create_chat(Some("Failing Native Fork"), false)
        .await;
    let source_external_id = source.external_chat_id();
    harness
        .submit_and_wait(&source, "context_before_failure", 1)
        .await;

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
        harness.state.lock().fork_requests,
        vec![source_external_id.as_str().to_string()]
    );
    assert!(forked_active.pending_handoff_text().is_some());

    let reloaded = harness.get_chat(&forked_record.chat_id).await;
    assert!(reloaded.backend_meta.pending_native_fork.is_none());
    assert!(reloaded.pending_handoff_text.is_some());

    assert_handoff_fallback_turn(
        &harness,
        &forked_active,
        "recover_via_handoff",
        2,
        "context_before_failure",
        None,
    )
    .await;

    harness.shutdown().await;
}
