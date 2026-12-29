use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Modifiers, MouseButton, ScrollDelta, ScrollEvent, ScrollSource, SharedString, TestAppContext,
    TouchPhase, point, px,
};
use nmd_base::id::TranscriptItemId;
use nmd_chat_core::{PagePrependRequest, TranscriptStreamKey};
use nmd_chat_ui::{ChatViewEvent, MessageActionTarget, PreparedRow, WorkStep};
use nmd_protocol::chat::{
    ChatPatch, ChatPhase, ChatSnapshot, ChatTurnMetrics, QuestionPrompt,
    QuestionPromptDeliveryMode, QuestionPromptSource, ToolCallStatus, ToolCallType, ToolDiff,
    ToolDiffChangeType, TurnOutcome, UrlPrompt, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
    derive_view_slots_activity,
};
use nmd_ui::CollapsibleMotion;
use parking_lot::Mutex;

use super::common::{
    ChatViewHarness, assistant_item, thought_item, tool_item, turn_status_span, user_item,
};

#[gpui::test]
async fn chat_view_applies_streaming_patches_and_history_prepends(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-stream-1", "NiuMaDev");

    let metrics_events = Arc::new(Mutex::new(Vec::new()));
    let metrics_sink = Arc::clone(&metrics_events);

    h.subscribe(move |event| {
        if let ChatViewEvent::MetricsChanged { metrics, .. } = event {
            metrics_sink.lock().push(metrics.clone());
        }
    });

    h.apply_snapshot(ChatSnapshot {
        chat_id: h.chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 2,
            end_index: 4,
            total_items: 4,
        },
        items: vec![
            user_item("u2", 2, "Hello", 5000),
            assistant_item("a2", 2, "Hi", true, 5100),
        ],
        slots: ViewSlots {
            phase: ChatPhase::Prompting,
            active_turn_started_at_ms: Some(5000),
            ..ViewSlots::default()
        },
    });

    let summary = h.apply_ops(vec![ViewOp::AppendText {
        item_id: TranscriptItemId::from("a2"),
        delta: " there!".to_string(),
    }]);

    assert!(summary.items_changed);
    assert!(!summary.phase_changed);
    assert!(!summary.composer_slots_changed);

    // Prepend an older history page and verify total rows increase while cursor start drops to 0.
    h.update(|pane, cx| {
        let request_epoch = pane.window_epoch();

        pane.prepend_history_page(
            PagePrependRequest {
                stream: TranscriptStreamKey::Main(pane.chat_id().clone()),
                request_epoch,
                expected_before_seq: 2,
                start_seq: 0,
                has_more_before: false,
                total_items: 4,
                items: vec![
                    user_item("u1", 1, "Earlier prompt", 1000),
                    assistant_item("a1", 1, "Earlier reply", false, 1500),
                ],
            },
            cx,
        );
    });

    h.visual_cx.run_until_parked();

    h.read(|pane| {
        assert!(!pane.has_more_history());
        assert_eq!(pane.cursor().start_index, 0);
        assert!(pane.row_count() >= 4);
    });

    // Finish turn with backend turn metrics and verify MetricsChanged fires once.
    let settled_metrics = ChatTurnMetrics {
        turn: 2,
        ttft_ms: Some(120),
        api_ttft_ms: None,
        cache_hit_rate: None,
        cached_read_tokens: None,
        cache_write_tokens: None,
        total_input_tokens: Some(40),
        output_tokens: Some(12),
        generation_ms: Some(300),
        tokens_per_sec: Some(40.0),
        tokens_per_sec_estimated: false,
        streaming: false,
        updated_at_ms: 5400,
    };

    h.apply_ops(vec![
        ViewOp::SetStreaming {
            item_id: TranscriptItemId::from("a2"),
            streaming: false,
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::TurnMetrics(Some(settled_metrics.clone())),
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Ready),
        },
    ]);

    let emitted = metrics_events.lock();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].as_ref(), Some(&settled_metrics));
}

#[gpui::test]
async fn chat_view_wheel_scroll_handler_does_not_reborrow_list_state(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-scroll-reborrow", "NiuMaDev");
    let mut items = Vec::new();

    for turn in 1..=25u32 {
        items.push(user_item(
            format!("u-{turn}"),
            turn,
            "Scrollable user turn prompt",
            u64::from(turn) * 1000,
        ));

        items.push(assistant_item(
            format!("a-{turn}"),
            turn,
            "Scrollable assistant reply paragraph with enough vertical height to overflow viewport.",
            false,
            u64::from(turn) * 1000 + 500,
        ));
    }

    h.apply_snapshot(ChatSnapshot {
        chat_id: h.chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 20,
            end_index: 20 + items.len(),
            total_items: 20 + items.len(),
        },
        items,
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
    });

    h.visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(120.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    h.visual_cx.run_until_parked();
    assert!(h.read(|pane| pane.show_scroll_to_bottom()));
}

#[gpui::test]
fn chat_status_ignores_async_questions_but_keeps_rpc_waits(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-questions", "NiuMaDev");

    let asynchronous = QuestionPrompt {
        question_request_id: "async".into(),
        source: QuestionPromptSource::AsyncMessage,
        delivery_mode: QuestionPromptDeliveryMode::Async,
        source_message_id: Some("message".into()),
        tool_call_id: None,
        message: None,
        questions: Vec::new(),
        subagent_id: None,
        subagent_label: None,
    };

    let optional = QuestionPrompt {
        question_request_id: "rpc".into(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode: QuestionPromptDeliveryMode::Optional,
        source_message_id: None,
        ..asynchronous.clone()
    };

    let url = UrlPrompt {
        elicitation_request_id: "url".into(),
        elicitation_id: "login".into(),
        tool_call_id: None,
        message: "Log in".into(),
        url: "https://example.invalid".into(),
        display_host: "example.invalid".into(),
        subagent_id: None,
        subagent_label: None,
    };

    let mut slots = ViewSlots {
        phase: ChatPhase::Prompting,
        pending_questions: Some(vec![asynchronous]),
        ..ViewSlots::default()
    };

    let check =
        |h: &mut ChatViewHarness<'_>, slots: &ViewSlots, waiting: bool, question: Option<&str>| {
            h.apply_items_with_slots(Vec::new(), slots.clone());

            h.read(|pane| {
                let PreparedRow::PendingStatus(status) = pane.rows().last().unwrap().as_ref()
                else {
                    panic!("missing active turn status");
                };

                assert_eq!(status.waiting_input, waiting);
                assert_eq!(status.waiting_approval, waiting);
            });

            assert_eq!(
                derive_view_slots_activity(slots).has_pending_question,
                question.is_some()
            );
            assert_eq!(
                slots
                    .first_blocking_question()
                    .map(|q| q.question_request_id.as_str()),
                question
            );
        };

    check(&mut h, &slots, false, None);
    slots.pending_url_elicitations = Some(vec![url]);
    check(&mut h, &slots, true, None);
    slots.pending_url_elicitations = None;
    slots.pending_questions.as_mut().unwrap().push(optional);
    check(&mut h, &slots, true, Some("rpc"));
}

#[gpui::test]
async fn chat_view_optimistic_user_message_reconciles_without_duplicates(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-optimistic", "NiuMaDev");

    // Frame 0: optimistic bubble + starting shimmer appear immediately before runtime responds.
    let pending_id = h.update(|pane, cx| {
        pane.push_optimistic_user_message(
            "Hello immediately".to_string(),
            Some("Starting Claude...".into()),
            cx,
        )
    });

    h.visual_cx.run_until_parked();

    h.read(|pane| {
        assert_eq!(pane.row_count(), 2);
        assert!(matches!(
            pane.rows()[0].as_ref(),
            PreparedRow::UserMessage(_)
        ));
        assert!(matches!(
            pane.rows()[1].as_ref(),
            PreparedRow::PendingStatus(_)
        ));
    });

    // Intermediate Ready slot from attach_client does not drop the pending status while waiting.
    h.apply_ops(vec![ViewOp::ReplaceSlot {
        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
    }]);

    assert_eq!(h.read(|pane| pane.row_count()), 2);

    // Real UserMessage arrives and replaces the optimistic bubble with zero duplicates.
    h.apply_ops(vec![
        ViewOp::SpliceItems {
            from_index: 0,
            delete_count: 0,
            items: vec![user_item("real-u1", 1, "Hello immediately", 1000)],
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
        },
    ]);

    h.read(|pane| {
        let user_rows = pane
            .rows()
            .iter()
            .filter(|row| matches!(row.as_ref(), PreparedRow::UserMessage(_)))
            .count();

        assert_eq!(
            user_rows, 1,
            "optimistic and real user bubbles must deduplicate"
        );
        assert!(matches!(
            pane.rows()[1].as_ref(),
            PreparedRow::PendingStatus(_)
        ));
    });

    // Finish turn 1 before verifying rollback on a failed turn 2 prompt.
    h.apply_ops(vec![ViewOp::ReplaceSlot {
        slot: ViewSlotPatch::Phase(ChatPhase::Ready),
    }]);

    // Rollback on another failed prompt removes it cleanly.
    let failed_id =
        h.update(|pane, cx| pane.push_optimistic_user_message("Will fail".to_string(), None, cx));
    assert_ne!(pending_id, failed_id);
    h.update(|pane, cx| {
        pane.rollback_optimistic_user_message(&failed_id, cx);
    });
    assert_eq!(h.read(|pane| pane.row_count()), 1);
}

#[gpui::test]
async fn chat_view_exclusively_fades_hovered_historical_and_latest_actions(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-hover-actions", "NiuMaDev");

    let latest_diff = ToolDiff {
        path: "src/lib.rs".to_string(),
        old_text: Some("pub fn old() {}\n".to_string()),
        new_text: "pub fn updated() {}\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    h.apply_items(
        vec![
            user_item("u1", 1, "First question", 1_750_000_000_000),
            assistant_item("a1", 1, "First answer", false, 1_750_000_001_000),
            turn_status_span(
                "ts1",
                1,
                TurnOutcome::Completed,
                1_750_000_000_000,
                1_750_000_002_000,
            ),
            user_item("u2", 2, "Second question", 1_750_000_010_000),
            tool_item(
                "t2",
                2,
                ToolCallType::Edit,
                ToolCallStatus::Completed,
                "Edit src/lib.rs",
                Some(vec![latest_diff]),
                1_750_000_010_500,
            ),
            assistant_item("a2", 2, "Second answer", false, 1_750_000_011_000),
            turn_status_span(
                "ts2",
                2,
                TurnOutcome::Completed,
                1_750_000_010_000,
                1_750_000_012_000,
            ),
        ],
        ChatPhase::Ready,
    );

    // Idle state: all agent turns (including the latest turn with a diff summary) and user
    // bubbles hide their quick-action bar until hovered.
    h.read(|pane| {
        assert_eq!(pane.row_count(), 7);
        assert_eq!(pane.active_action_target(), None);
    });

    assert!(h.bounds("turn-actions:turn-footer-2").is_none());
    assert!(h.bounds("turn-actions:turn-footer-1").is_none());
    assert!(h.bounds("user-actions:user-u1").is_none());

    // Hovering the latest turn fades in its action bar and settles with zero idle frames.
    h.update(|pane, cx| {
        pane.set_message_row_hover(
            "assistant-a2".into(),
            MessageActionTarget::AgentTurn(2),
            true,
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);

    assert_eq!(
        h.read(|pane| pane.active_action_target()),
        Some(MessageActionTarget::AgentTurn(2))
    );
    assert!(h.bounds("turn-actions:turn-footer-2").is_some());
    assert!(h.bounds("turn-actions:turn-footer-1").is_none());

    // Moving hover directly to historical turn 1 transfers the exclusive action bar and
    // cross-fades turn 1 in while fading turn 2 out.
    h.update(|pane, cx| {
        pane.set_message_row_hover(
            "assistant-a1".into(),
            MessageActionTarget::AgentTurn(1),
            true,
            cx,
        );
    });

    h.visual_cx.run_until_parked();

    assert_eq!(
        h.read(|pane| pane.active_action_target()),
        Some(MessageActionTarget::AgentTurn(1))
    );

    // Mid-flight: spring fade schedules frames and both rows are mounted during cross-fade.
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));

    let mid_callbacks = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    h.visual_cx.run_until_parked();

    assert!(
        mid_callbacks > 0,
        "action bar fade spring should schedule frames mid-flight"
    );
    assert!(h.bounds("turn-actions:turn-footer-1").is_some());
    assert!(h.bounds("turn-actions:turn-footer-2").is_some());

    // Once settled, turn 1 is visible, turn 2 is hidden, and no idle frames remain.
    h.advance_frames(1, 500);

    let settled_callbacks = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        settled_callbacks, 0,
        "settled action fade spring must not schedule idle frames"
    );

    assert!(h.bounds("turn-actions:turn-footer-1").is_some());
    assert!(h.bounds("turn-actions:turn-footer-2").is_none());

    // Moving from assistant body to footer within turn 1 survives out-of-order leave with 0 redraws.
    let renders_before_same_turn_move = h.read(|pane| pane.render_count());

    h.update(|pane, cx| {
        pane.set_message_row_hover(
            "turn-footer-1".into(),
            MessageActionTarget::AgentTurn(1),
            true,
            cx,
        );

        pane.set_message_row_hover(
            "assistant-a1".into(),
            MessageActionTarget::AgentTurn(1),
            false,
            cx,
        );
    });

    h.visual_cx.run_until_parked();

    h.read(|pane| {
        assert_eq!(
            pane.active_action_target(),
            Some(MessageActionTarget::AgentTurn(1))
        );
        assert_eq!(pane.render_count(), renders_before_same_turn_move);
    });

    // Leaving historical turn 1 hides every action bar instead of pinning the latest turn.
    h.update(|pane, cx| {
        pane.set_message_row_hover(
            "turn-footer-1".into(),
            MessageActionTarget::AgentTurn(1),
            false,
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);

    assert_eq!(h.read(|pane| pane.active_action_target()), None);
    assert!(h.bounds("turn-actions:turn-footer-2").is_none());
    assert!(h.bounds("turn-actions:turn-footer-1").is_none());

    // Hovering and leaving the diff-bearing latest turn footer reveals and hides its action bar.
    h.update(|pane, cx| {
        pane.set_message_row_hover(
            "turn-footer-2".into(),
            MessageActionTarget::AgentTurn(2),
            true,
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);

    assert_eq!(
        h.read(|pane| pane.active_action_target()),
        Some(MessageActionTarget::AgentTurn(2))
    );
    assert!(h.bounds("turn-actions:turn-footer-2").is_some());

    h.update(|pane, cx| {
        pane.set_message_row_hover(
            "turn-footer-2".into(),
            MessageActionTarget::AgentTurn(2),
            false,
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);

    assert_eq!(h.read(|pane| pane.active_action_target()), None);
    assert!(h.bounds("turn-actions:turn-footer-2").is_none());

    // Hovering a historical user bubble fades in its copy bar and leaving hides it.
    h.update(|pane, cx| {
        pane.set_message_row_hover(
            "user-u1".into(),
            MessageActionTarget::User("user-u1".into()),
            true,
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);

    assert_eq!(
        h.read(|pane| pane.active_action_target()),
        Some(MessageActionTarget::User("user-u1".into()))
    );
    assert!(h.bounds("user-actions:user-u1").is_some());
    assert!(h.bounds("turn-actions:turn-footer-2").is_none());

    h.update(|pane, cx| {
        pane.set_message_row_hover(
            "user-u1".into(),
            MessageActionTarget::User("user-u1".into()),
            false,
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);
    assert!(h.bounds("user-actions:user-u1").is_none());
    assert!(h.bounds("turn-actions:turn-footer-2").is_none());

    // Sending a new optimistic user prompt keeps all action bars hidden until hovered.
    h.update(|pane, cx| {
        pane.push_optimistic_user_message(
            "Third question".to_string(),
            Some("Working...".into()),
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);

    let latest_user_key = h.read(|pane| {
        assert_eq!(pane.active_action_target(), None);

        match pane.rows().get(7).map(|row| row.as_ref()) {
            Some(PreparedRow::UserMessage(user)) => user.key.clone(),
            other => panic!("expected optimistic user row at index 7, got {other:?}"),
        }
    });

    let latest_user_selector = format!("user-actions:{latest_user_key}");
    assert!(h.bounds(&latest_user_selector).is_none());
    assert!(h.bounds("turn-actions:turn-footer-2").is_none());

    h.update(|pane, cx| {
        pane.set_message_row_hover(
            latest_user_key.clone(),
            MessageActionTarget::User(latest_user_key.clone()),
            true,
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);

    assert_eq!(
        h.read(|pane| pane.active_action_target()),
        Some(MessageActionTarget::User(latest_user_key.clone()))
    );
    assert!(h.bounds(&latest_user_selector).is_some());

    h.update(|pane, cx| {
        pane.set_message_row_hover(
            latest_user_key.clone(),
            MessageActionTarget::User(latest_user_key),
            false,
            cx,
        );
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(1, 500);
    assert!(h.bounds(&latest_user_selector).is_none());
}

#[gpui::test]
async fn chat_view_keeps_working_shimmer_until_normal_stop_and_inserts_interrupted_on_cancel(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-work-and-interrupt", "NiuMaDev");

    // Turn 1: tool call already Completed, yet agent is still actively prompting.
    h.apply_items_with_slots(
        vec![
            user_item("u1", 1, "Run diagnostics", 1_750_000_000_000),
            tool_item(
                "t1",
                1,
                ToolCallType::Read,
                ToolCallStatus::Completed,
                "Read Cargo.toml",
                None,
                1_750_000_001_000,
            ),
        ],
        ViewSlots {
            phase: ChatPhase::Prompting,
            active_turn_started_at_ms: Some(1_750_000_000_000),
            ..ViewSlots::default()
        },
    );

    h.read(|pane| {
        assert_eq!(
            pane.row_count(),
            2,
            "streaming WorkGroup owns the bottom status without duplicating PendingStatus"
        );

        match pane.rows()[1].as_ref() {
            PreparedRow::WorkGroup(work) => {
                assert!(
                    work.streaming,
                    "trailing WorkGroup must stay streaming while turn is active"
                );
                assert_eq!(work.outcome, None);
                assert_eq!(work.ended_at_ms, None);
            }
            other => panic!("expected streaming WorkGroup at row 1, got {other:?}"),
        }
    });

    // Normal completion transitions the WorkGroup to settled Completed (`Worked for ...`).
    h.apply_ops(vec![
        ViewOp::SpliceItems {
            from_index: 2,
            delete_count: 0,
            items: vec![turn_status_span(
                "ts1",
                1,
                TurnOutcome::Completed,
                1_750_000_000_000,
                1_750_000_006_000,
            )],
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Ready),
        },
    ]);

    h.read(|pane| {
        match pane.rows()[1].as_ref() {
            PreparedRow::WorkGroup(work) => {
                assert!(!work.streaming);
                assert_eq!(work.outcome, Some(TurnOutcome::Completed));
                assert_eq!(work.ended_at_ms, Some(1_750_000_006_000));
            }
            other => panic!("expected settled WorkGroup at row 1, got {other:?}"),
        }

        assert!(
            !pane
                .rows()
                .iter()
                .any(|row| matches!(row.as_ref(), PreparedRow::TurnInterrupted(_)))
        );
    });

    // Turn 2: interrupted mid-work settles WorkGroup as Cancelled (not Worked for) and inserts Interrupted row.
    h.apply_ops(vec![
        ViewOp::SpliceItems {
            from_index: 3,
            delete_count: 0,
            items: vec![
                user_item("u2", 2, "Long task", 1_750_000_010_000),
                tool_item(
                    "t2",
                    2,
                    ToolCallType::Execute,
                    ToolCallStatus::InProgress,
                    "cargo test",
                    None,
                    1_750_000_011_000,
                ),
                turn_status_span(
                    "ts2",
                    2,
                    TurnOutcome::Cancelled,
                    1_750_000_010_000,
                    1_750_000_015_000,
                ),
            ],
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Ready),
        },
    ]);

    h.read(|pane| {
        assert!(matches!(
            pane.rows()[3].as_ref(),
            PreparedRow::WorkGroup(work)
                if !work.streaming && work.outcome == Some(TurnOutcome::Cancelled)
        ));
        assert!(matches!(
            pane.rows()[4].as_ref(),
            PreparedRow::TurnInterrupted(row) if row.turn == 2
        ));
    });

    assert!(
        h.bounds("turn-interrupted:turn-interrupted-2").is_some(),
        "Interrupted message row must render after cancellation"
    );

    // Turn 3: interrupted before any tool or assistant output still inserts Interrupted row.
    h.apply_ops(vec![
        ViewOp::SpliceItems {
            from_index: 6,
            delete_count: 0,
            items: vec![
                user_item("u3", 3, "Cancel right away", 1_750_000_020_000),
                turn_status_span(
                    "ts3",
                    3,
                    TurnOutcome::Cancelled,
                    1_750_000_020_000,
                    1_750_000_021_000,
                ),
            ],
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Ready),
        },
    ]);

    assert!(
        h.bounds("turn-interrupted:turn-interrupted-3").is_some(),
        "Interrupted row must render even when cancelled before output"
    );
}

#[gpui::test]
async fn chat_view_work_group_and_diff_collapsibles_animate_smoothly_and_unmount_on_collapse(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-collapsible-anim", "NiuMaDev");

    let diff = ToolDiff {
        path: "src/lib.rs".to_string(),
        old_text: Some("fn before() {}\n".to_string()),
        new_text: "fn after() {}\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    h.apply_items(
        vec![
            user_item("u1", 1, "Run checks and edit lib.rs", 1_750_000_000_000),
            tool_item(
                "t1",
                1,
                ToolCallType::Execute,
                ToolCallStatus::Completed,
                "cargo test",
                None,
                1_750_000_001_000,
            ),
            tool_item(
                "t2",
                1,
                ToolCallType::Edit,
                ToolCallStatus::Completed,
                "Edit src/lib.rs",
                Some(vec![diff]),
                1_750_000_002_000,
            ),
            assistant_item("a1", 1, "All checks passed.", false, 1_750_000_003_000),
        ],
        ChatPhase::Ready,
    );

    let (work_key, sg_ids, step_ids, footer_key) = h.read(|pane| {
        let (work, sg_ids, step_ids) = pane
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => {
                    let sgs: Vec<SharedString> =
                        wg.semantic_groups.iter().map(|g| g.id.clone()).collect();

                    let steps: Vec<SharedString> = wg
                        .semantic_groups
                        .iter()
                        .flat_map(|g| g.steps.iter())
                        .filter_map(|s| match s {
                            WorkStep::Command { id, .. }
                            | WorkStep::Edit { id, .. }
                            | WorkStep::GenericTool { id, .. } => Some(id.clone()),
                            _ => None,
                        })
                        .collect();

                    Some((wg.key.clone(), sgs, steps))
                }
                _ => None,
            })
            .expect("work group key");

        let footer = pane
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(tf) => Some(tf.key.clone()),
                _ => None,
            })
            .expect("turn footer key");

        (work, sg_ids, step_ids, footer)
    });
    assert_eq!(sg_ids.len(), 2, "expected Explore + Edit semantic groups");
    assert!(!step_ids.is_empty());

    let work_reveal_selector = format!("work-group-reveal:{work_key}");
    let sg0_reveal_selector = format!("semantic-group-reveal:{}", sg_ids[0]);
    let sg1_reveal_selector = format!("semantic-group-reveal:{}", sg_ids[1]);
    let step0_reveal_selector = format!("tool-step-reveal:{}", step_ids[0]);
    let footer_reveal_selector = format!("diff-footer-reveal:{footer_key}");
    let file0_reveal_selector = format!("diff-file-reveal:{footer_key}-file-0");
    let exit_ms = CollapsibleMotion::EXIT_DURATION.as_millis() as u64 + 60;

    assert!(h.bounds(&work_reveal_selector).is_none());
    assert!(h.bounds(&footer_reveal_selector).is_none());

    // Expand WorkGroup and verify intermediate animated height before settling.
    h.update(|pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });
    h.visual_cx.run_until_parked();
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    h.visual_cx.run_until_parked();
    assert!(
        frames > 0,
        "WorkGroup expand must schedule animation frames"
    );

    let mid_work_h = f32::from(
        h.bounds(&work_reveal_selector)
            .expect("mid-expand work group reveal bounds")
            .size
            .height,
    );

    h.settle_collapse();

    let full_work_h = f32::from(
        h.bounds(&work_reveal_selector)
            .expect("settled work group reveal bounds")
            .size
            .height,
    );

    assert!(
        mid_work_h > 1.0 && mid_work_h < full_work_h,
        "WorkGroup height must animate smoothly: mid={mid_work_h}, full={full_work_h}"
    );
    assert!(
        h.bounds(&sg0_reveal_selector).is_none() && h.bounds(&sg1_reveal_selector).is_none(),
        "expanding WorkGroup must keep all child semantic groups collapsed"
    );

    // Expanding a single semantic group opens only that clicked group, keeping siblings and steps collapsed.
    h.update(|pane, cx| {
        pane.toggle_semantic_group(sg_ids[0].clone(), cx);
    });
    h.visual_cx.run_until_parked();
    h.settle_collapse();

    assert!(
        h.bounds(&sg0_reveal_selector).is_some(),
        "clicked semantic group must expand"
    );
    assert!(
        h.bounds(&sg1_reveal_selector).is_none(),
        "sibling semantic group must stay collapsed"
    );
    assert!(
        h.bounds(&step0_reveal_selector).is_none(),
        "child tool step must stay collapsed until clicked"
    );

    // Collapse WorkGroup: stays mounted mid-exit and unmounts after EXIT_DURATION.
    h.update(|pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });
    h.visual_cx.run_until_parked();
    assert!(
        h.bounds(&work_reveal_selector).is_some(),
        "WorkGroup must stay mounted while collapsing"
    );

    h.advance_frames(1, exit_ms);
    assert!(
        h.bounds(&work_reveal_selector).is_none(),
        "WorkGroup subtree must unmount after collapse finishes"
    );

    // Expand and collapse TurnFooter diff summary smoothly without auto-expanding child files.
    h.update(|pane, cx| {
        pane.toggle_diff_footer(footer_key.clone(), cx);
    });
    h.visual_cx.run_until_parked();
    h.settle_collapse();

    let full_footer_h = f32::from(
        h.bounds(&footer_reveal_selector)
            .expect("settled diff footer reveal bounds")
            .size
            .height,
    );
    assert!(full_footer_h > 20.0);
    assert!(
        h.bounds(&file0_reveal_selector).is_none(),
        "expanding TurnFooter summary must keep per-file DiffCards collapsed"
    );

    h.update(|pane, cx| {
        pane.toggle_diff_footer(footer_key, cx);
    });
    h.visual_cx.run_until_parked();
    h.advance_frames(1, exit_ms);

    assert!(
        h.bounds(&footer_reveal_selector).is_none(),
        "TurnFooter file list must unmount after collapse finishes"
    );
}

#[gpui::test]
async fn chat_view_streaming_text_fades_smoothly_settles_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-stream-fade", "NiuMaDev");

    // 1. Historical snapshot must render settled with zero fade and zero animation frames.
    h.apply_items(
        vec![
            user_item("u1", 1, "Explain streaming", 1_750_000_000_000),
            assistant_item(
                "a1",
                1,
                "Historical settled reply.",
                false,
                1_750_000_001_000,
            ),
        ],
        ChatPhase::Ready,
    );

    assert_eq!(
        h.read(|p| p.registered_min_fade_alpha("assistant-a1")),
        None,
        "historical messages must never fade in on snapshot load"
    );

    let idle_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(idle_frames, 0, "settled history must schedule zero frames");

    // 2. Live streaming assistant message + appended burst fades smoothly across frames.
    h.apply_ops(vec![
        ViewOp::SpliceItems {
            from_index: 2,
            delete_count: 0,
            items: vec![
                user_item("u2", 2, "Stream a reply", 1_750_000_010_000),
                assistant_item("a2", 2, "Hello `code` ", true, 1_750_000_011_000),
            ],
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
        },
    ]);

    let initial_alpha = h
        .read(|p| p.registered_min_fade_alpha("assistant-a2"))
        .expect("fresh streaming chunk must be fading in");

    assert!(
        initial_alpha < 0.15,
        "initial streaming alpha should start near 0, got {initial_alpha}"
    );
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(80));
    let mid_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    h.visual_cx.run_until_parked();
    assert!(mid_frames > 0, "active fade must schedule animation frames");

    let mid_alpha = h
        .read(|p| p.registered_min_fade_alpha("assistant-a2"))
        .expect("chunk must still be fading at 80ms");

    assert!(
        mid_alpha > initial_alpha && mid_alpha < 0.99,
        "fade alpha must advance smoothly: initial={initial_alpha}, mid={mid_alpha}"
    );

    // 3. Append final burst and immediately mark SetStreaming(false): tail keeps settling smoothly.
    h.apply_ops(vec![
        ViewOp::AppendText {
            item_id: TranscriptItemId::from("a2"),
            delta: "and a longer burst of words streaming smoothly to completion.".to_string(),
        },
        ViewOp::SetStreaming {
            item_id: TranscriptItemId::from("a2"),
            streaming: false,
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Ready),
        },
    ]);

    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(60));

    let settling_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));

    h.visual_cx.run_until_parked();
    assert!(
        settling_frames > 0,
        "tail chunks must continue fading after SetStreaming(false)"
    );
    assert!(
        h.read(|p| p.registered_min_fade_alpha("assistant-a2"))
            .is_some(),
        "tail burst must still be mid-fade 60ms after SetStreaming(false)"
    );

    // 4. Advance past fade duration + wave stagger -> fully settled with 0 animation frames.
    h.advance_frames(1, 320);

    assert_eq!(
        h.read(|p| p.registered_min_fade_alpha("assistant-a2")),
        None,
        "all chunks must settle to full opacity after fade duration"
    );

    let settled_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        settled_frames, 0,
        "settled streaming message must stop scheduling animation frames"
    );

    // 5. Under reduce_motion, new streaming text renders at full opacity with zero frames.
    h.visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    h.apply_ops(vec![ViewOp::SpliceItems {
        from_index: 4,
        delete_count: 0,
        items: vec![assistant_item(
            "a3",
            3,
            "Instant under reduced motion.",
            true,
            1_750_000_020_000,
        )],
    }]);

    assert_eq!(
        h.read(|p| p.registered_min_fade_alpha("assistant-a3")),
        None,
        "reduce_motion must skip streaming fade completely"
    );

    let reduced_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        reduced_frames, 0,
        "reduce_motion must schedule zero animation frames"
    );
}

#[gpui::test]
async fn chat_view_scrolling_away_and_back_to_bottom_never_retriggers_streaming_fade(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-stream-fade-scroll-remount", "NiuMaDev");
    let mut items = Vec::new();

    for turn in 1..=25u32 {
        items.push(user_item(
            format!("u-{turn}"),
            turn,
            "Long conversation prompt to force virtualized scrolling past overdraw",
            u64::from(turn) * 1000,
        ));

        items.push(assistant_item(
            format!("a-{turn}"),
            turn,
            "Historical assistant response with enough height to push the tail well past overdraw.",
            false,
            u64::from(turn) * 1000 + 500,
        ));
    }

    let base_count = items.len();

    h.apply_items(items, ChatPhase::Ready);

    // Start a live streaming assistant message with a completed prefix block and a trailing line.
    h.apply_ops(vec![
        ViewOp::SpliceItems {
            from_index: base_count,
            delete_count: 0,
            items: vec![assistant_item(
                "a-tail",
                26,
                "First paragraph already stable.\n\nBottom trailing line.",
                true,
                1_750_000_050_000,
            )],
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
        },
    ]);

    assert!(
        h.read(|p| p.registered_min_fade_alpha("assistant-a-tail"))
            .is_some(),
        "initial live trailing line must fade in"
    );

    // Let the initial fade finish while keeping the item actively streaming (still within stale window).
    h.advance_frames(1, 240);

    assert_eq!(
        h.read(|p| p.registered_min_fade_alpha("assistant-a-tail")),
        None,
        "trailing line must settle after fade duration"
    );

    // 1. Rapidly scroll far up (unmounting the bottom row past LIST_OVERDRAW_PX), then snap back to bottom.
    h.update(|pane, cx| pane.scroll_to_top(cx));
    h.visual_cx.run_until_parked();
    assert!(
        h.read(|p| p.show_scroll_to_bottom()),
        "scrolling to top must move viewport away from tail row"
    );
    h.update(|pane, cx| {
        pane.scroll_by_wheel(ScrollDelta::Pixels(point(px(0.0), px(-20_000.0))), cx);
    });
    h.visual_cx.run_until_parked();

    assert_eq!(
        h.read(|p| p.registered_min_fade_alpha("assistant-a-tail")),
        None,
        "rapidly scrolling back to the bottom must never re-trigger fade-in on settled bottom text"
    );

    let remount_frames = h
        .visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        remount_frames, 0,
        "scrolling back to settled streaming text must schedule zero fade animation frames"
    );

    // 2. Appending a brand-new paragraph while visible at the bottom still fades in smoothly.
    h.apply_ops(vec![ViewOp::AppendText {
        item_id: TranscriptItemId::from("a-tail"),
        delta: "\n\nFresh third paragraph.".to_string(),
    }]);

    let new_para_alpha = h
        .read(|p| p.registered_min_fade_alpha("assistant-a-tail"))
        .expect("newly streamed paragraph while visible must still fade in");

    assert!(
        new_para_alpha < 0.15,
        "new paragraph fade should start near 0, got {new_para_alpha}"
    );
    h.advance_frames(1, 240);

    // 3. Stale off-screen text appended while scrolled away must not fade when scrolling back later.
    h.update(|pane, cx| pane.scroll_to_top(cx));
    h.visual_cx.run_until_parked();

    h.apply_ops(vec![ViewOp::AppendText {
        item_id: TranscriptItemId::from("a-tail"),
        delta: "\n\nOffscreen fourth paragraph.".to_string(),
    }]);

    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    h.update(|pane, cx| {
        pane.scroll_by_wheel(ScrollDelta::Pixels(point(px(0.0), px(-20_000.0))), cx);
    });
    h.visual_cx.run_until_parked();

    assert_eq!(
        h.read(|p| p.registered_min_fade_alpha("assistant-a-tail")),
        None,
        "stale off-screen streaming text must appear settled without replaying fade-in"
    );
}

#[gpui::test]
async fn scroll_to_bottom_button_hides_at_bottom_across_scroll_click_and_scrollbar_drag(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-scroll-to-bottom-sync", "NiuMaDev");
    let mut items = Vec::new();

    for turn in 1..=25u32 {
        items.push(user_item(
            format!("u-{turn}"),
            turn,
            "Long conversation prompt to make the transcript scrollable",
            u64::from(turn) * 1000,
        ));

        items.push(assistant_item(
            format!("a-{turn}"),
            turn,
            "Assistant response with enough vertical content to exceed one viewport.",
            false,
            u64::from(turn) * 1000 + 500,
        ));
    }

    h.apply_items(items, ChatPhase::Ready);

    assert!(
        !h.read(|pane| pane.show_scroll_to_bottom()),
        "initial tail-following view must hide jump-to-bottom button"
    );

    // 1. Scrolling up shows the button; scrolling back into the bottom padding hides it.
    h.visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(240.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    h.visual_cx.run_until_parked();
    assert!(h.read(|pane| pane.show_scroll_to_bottom()));

    // Scroll down to within 10px of the bottom (inside bottom padding).
    h.visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-230.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    h.visual_cx.run_until_parked();
    assert!(
        !h.read(|pane| pane.show_scroll_to_bottom()),
        "button must hide once the viewport is within the bottom padding"
    );

    // 2. Smooth scroll_to_bottom keeps the button hidden throughout the animation and on arrival.
    h.visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(360.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    h.visual_cx.run_until_parked();
    assert!(h.read(|pane| pane.show_scroll_to_bottom()));
    h.update(|pane, cx| pane.scroll_to_bottom(cx));

    for _ in 0..20 {
        h.advance_frames(1, 25);
        assert!(
            !h.read(|pane| pane.show_scroll_to_bottom()),
            "smooth scroll_to_bottom must not flash or strand the button"
        );
    }

    // 3. Programmatic scroll_by_wheel back to bottom (which bypasses scroll_handler) hides button.
    h.visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(200.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    h.visual_cx.run_until_parked();
    assert!(h.read(|pane| pane.show_scroll_to_bottom()));
    h.update(|pane, cx| {
        pane.scroll_by_wheel(ScrollDelta::Pixels(point(px(0.0), px(-300.0))), cx);
    });
    h.visual_cx.run_until_parked();
    assert!(
        !h.read(|pane| pane.show_scroll_to_bottom()),
        "returning to bottom via scroll_by_wheel must hide the button after layout"
    );

    // 4. Clicking the bottom of the scrollbar track after scrolling up must also hide the button.
    h.visual_cx.simulate_event(ScrollEvent {
        position: point(px(200.0), px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(300.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    h.visual_cx.run_until_parked();
    assert!(h.read(|pane| pane.show_scroll_to_bottom()));
    let viewport = h.visual_cx.update(|window, _| window.viewport_size());
    let track_bottom = point(viewport.width - px(5.0), viewport.height - px(8.0));
    h.visual_cx
        .simulate_mouse_down(track_bottom, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(track_bottom, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    assert!(
        !h.read(|pane| pane.show_scroll_to_bottom()),
        "dragging or clicking the scrollbar to the bottom must hide the button"
    );
}

#[gpui::test]
async fn chat_view_optimistic_ready_chat_transitions_to_prompting_and_rolls_back(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-optimistic-ready", "NiuMaDev");

    h.apply_snapshot(ChatSnapshot {
        chat_id: h.chat_id.clone(),
        cursor: ViewCursor {
            revision: 2,
            start_index: 0,
            end_index: 2,
            total_items: 2,
        },
        items: vec![
            user_item("u1", 1, "First message", 1_750_000_000_000),
            assistant_item("a1", 1, "First reply", false, 1_750_000_001_000),
        ],
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
    });

    let optimistic_id = h.update(|pane, cx| {
        pane.push_optimistic_user_message("Second message".to_string(), None, cx)
    });

    h.read(|pane| {
        assert_eq!(pane.slots().phase, ChatPhase::Prompting);

        let user_texts: Vec<&str> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some(user.text.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(user_texts, vec!["First message", "Second message"]);
    });

    h.update(|pane, cx| {
        pane.rollback_optimistic_user_message(&optimistic_id, cx);
    });

    h.read(|pane| {
        assert_eq!(pane.slots().phase, ChatPhase::Ready);

        let user_texts: Vec<&str> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some(user.text.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(user_texts, vec!["First message"]);
    });

    // Re-push optimistic prompt and confirm the runtime UserMessage flushes immediately
    // even when the slot is already in Prompting and frame pacing would otherwise defer updates.
    let chat_id = h.chat_id.clone();

    h.update(|pane, cx| {
        pane.push_optimistic_user_message("Third message".to_string(), None, cx);

        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id,
                from_revision: 2,
                to_revision: 3,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 2,
                        delete_count: 0,
                        items: vec![user_item("u2", 2, "Third message", 1_750_000_002_000)],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    h.read(|pane| {
        assert_eq!(pane.slots().phase, ChatPhase::Prompting);

        let user_rows: Vec<(&str, &str)> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some((user.item_id.as_str(), user.text.as_ref())),
                _ => None,
            })
            .collect();

        assert_eq!(
            user_rows,
            vec![("u1", "First message"), ("u2", "Third message")]
        );
    });
}

#[gpui::test]
async fn optimistic_user_message_acknowledges_past_four_items_and_ignores_prior_identical_text(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-optimistic-resync", "NiuMaDev");

    // Verify acknowledgement still matches when a Ready snapshot contains 5 items after the user
    // message (exceeding a fixed trailing-4 scan window).
    h.update(|pane, cx| {
        pane.push_optimistic_user_message(
            "Deploy build".to_string(),
            Some("Working...".into()),
            cx,
        );
    });

    let turn_one_items = vec![
        user_item("u1", 1, "Deploy build", 1_750_000_000_000),
        thought_item("th1", 1, "Checking build", false, 1_750_000_000_100),
        tool_item(
            "t1",
            1,
            ToolCallType::Read,
            ToolCallStatus::Completed,
            "Read Cargo.toml",
            None,
            1_750_000_000_200,
        ),
        tool_item(
            "t2",
            1,
            ToolCallType::Execute,
            ToolCallStatus::Completed,
            "cargo test",
            None,
            1_750_000_000_300,
        ),
        tool_item(
            "t3",
            1,
            ToolCallType::Execute,
            ToolCallStatus::Completed,
            "cargo build",
            None,
            1_750_000_000_400,
        ),
        assistant_item("a1", 1, "Deployed.", false, 1_750_000_000_500),
    ];

    h.apply_items(turn_one_items.clone(), ChatPhase::Ready);

    h.read(|pane| {
        let user_texts: Vec<&str> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some(user.text.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(user_texts, vec!["Deploy build"]);
        assert!(
            !pane.is_turn_active(),
            "turn must not remain stuck active once user message was acknowledged past 4 trailing items"
        );
    });

    // Re-submitting identical text must keep the new optimistic bubble when a resync snapshot
    // only contains the older turn at an earlier sequence number.
    h.update(|pane, cx| {
        pane.push_optimistic_user_message(
            "Deploy build".to_string(),
            Some("Working...".into()),
            cx,
        );
    });

    h.apply_items(turn_one_items, ChatPhase::Ready);

    h.read(|pane| {
        let user_texts: Vec<&str> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some(user.text.as_ref()),
                _ => None,
            })
            .collect();

        assert_eq!(
            user_texts,
            vec!["Deploy build", "Deploy build"],
            "prior identical user message at an older sequence must not falsely acknowledge a new optimistic submission"
        );
    });

    // Committing the second turn at abs_seq = 6 acknowledges the queued optimistic entry.
    let chat_id = h.chat_id.clone();

    h.update(|pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id,
                from_revision: 1,
                to_revision: 2,
                ops: vec![
                    ViewOp::SpliceItems {
                        from_index: 6,
                        delete_count: 0,
                        items: vec![user_item("u2", 2, "Deploy build", 1_750_000_001_000)],
                    },
                    ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                    },
                ],
            }],
            cx,
        );
    });

    h.read(|pane| {
        let user_rows: Vec<(&str, &str)> = pane
            .rows()
            .iter()
            .filter_map(|row| match row.as_ref() {
                PreparedRow::UserMessage(user) => Some((user.item_id.as_str(), user.text.as_ref())),
                _ => None,
            })
            .collect();

        assert_eq!(
            user_rows,
            vec![("u1", "Deploy build"), ("u2", "Deploy build")]
        );
    });
}
