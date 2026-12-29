use std::sync::Arc;

use gpui::{
    Modifiers, MouseButton, ScrollDelta, ScrollEvent, ScrollSource, TestAppContext, TouchPhase,
    point, px,
};
use nmd_base::id::TranscriptItemId;
use nmd_chat_core::{PagePrependRequest, TranscriptStreamKey};
use nmd_chat_ui::{ChatViewEvent, PreparedRow};
use nmd_protocol::chat::{
    ChatPhase, ChatSnapshot, ChatTurnMetrics, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
};
use parking_lot::Mutex;

use super::common::{ChatViewHarness, assistant_item, user_item};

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
