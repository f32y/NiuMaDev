use std::sync::Arc;

use gpui::TestAppContext;
use nmd_base::id::TranscriptItemId;
use nmd_chat_ui::ChatViewEvent;
use nmd_protocol::chat::{
    ChatPhase, PlanStep, PlanStepStatus, TranscriptItem, TurnOutcome, TurnStatusItem, ViewOp,
    ViewSlotPatch, ViewSlots,
};
use parking_lot::Mutex;

use super::common::{ChatViewHarness, assistant_item, user_item};

#[gpui::test]
async fn chat_view_docks_plan_bar_only_when_inline_plan_card_scrolls_out_of_view(
    cx: &mut TestAppContext,
) {
    let mut h = ChatViewHarness::mount(cx, "chat-plan-dock", "NiuMaDev");

    let docked_events = Arc::new(Mutex::new(Vec::<bool>::new()));
    let docked_sink = Arc::clone(&docked_events);

    h.subscribe(move |event| {
        if let ChatViewEvent::PlanDockedChanged { docked, .. } = event {
            docked_sink.lock().push(*docked);
        }
    });

    let plan = vec![
        PlanStep {
            content: "Analyze task".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Stream long response".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        },
    ];

    let mut items = Vec::new();

    for turn in 1..=10u32 {
        items.push(user_item(
            format!("u-{turn}"),
            turn,
            format!("History prompt {turn}"),
            1000 + u64::from(turn) * 100,
        ));

        items.push(assistant_item(
            format!("a-{turn}"),
            turn,
            format!("History reply {turn}\n\nParagraph two for spacing.\n\nParagraph three."),
            false,
            1050 + u64::from(turn) * 100,
        ));
    }

    items.push(user_item("u-latest", 11, "Latest prompt", 5000));
    items.push(assistant_item("a-latest", 11, "Short reply.", true, 5100));
    let total_items = items.len();

    h.apply_items_with_slots(
        items,
        ViewSlots {
            phase: ChatPhase::Prompting,
            plan,
            ..ViewSlots::default()
        },
    );

    assert!(
        h.bounds("inline-plan-card").is_some(),
        "inline PlanCard must be visible initially"
    );
    assert!(
        !h.read(|pane| pane.is_plan_docked()),
        "PlanBar must stay undocked while inline PlanCard is in view"
    );

    // Push a long response that scrolls the inline PlanCard above the viewport.
    let long_chunk = (0..60)
        .map(|i| format!("\n\nStreaming paragraph {i}: detailed architecture notes and checks."))
        .collect::<String>();

    h.apply_ops(vec![ViewOp::AppendText {
        item_id: TranscriptItemId::from("a-latest"),
        delta: long_chunk,
    }]);

    assert!(
        h.read(|pane| pane.is_plan_docked()),
        "PlanBar must dock once long output pushes inline PlanCard above the viewport"
    );

    // Scroll to the top of history so the inline PlanCard is below the viewport.
    h.update(|pane, cx| {
        pane.scroll_to_top(cx);
    });
    h.visual_cx.run_until_parked();
    assert!(
        h.read(|pane| pane.is_plan_docked()),
        "PlanBar must remain docked when inline PlanCard is below the viewport"
    );

    // Completing all steps while still Prompting keeps the inline PlanCard and docked PlanBar live.
    let completed_plan = vec![
        PlanStep {
            content: "Analyze task".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
        PlanStep {
            content: "Stream long response".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        },
    ];

    h.apply_ops(vec![ViewOp::ReplaceSlot {
        slot: ViewSlotPatch::Plan(completed_plan.clone()),
    }]);

    assert!(
        h.read(|pane| pane.inline_plan_row_index().is_some()),
        "inline PlanCard must stay mounted while the turn is still streaming"
    );
    assert!(
        h.read(|pane| pane.is_plan_docked()),
        "PlanBar must remain docked while scrolled away from an active turn's completed PlanCard"
    );

    // Settling the turn collapses the live PlanCard into a plan chip and undocks PlanBar.
    h.apply_ops(vec![
        ViewOp::SetStreaming {
            item_id: TranscriptItemId::from("a-latest"),
            streaming: false,
        },
        ViewOp::SpliceItems {
            from_index: total_items,
            delete_count: 0,
            items: vec![TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                id: TranscriptItemId::from("ts-latest"),
                turn: 11,
                status: TurnOutcome::Completed,
                started_at_ms: 5000,
                ended_at_ms: 5600,
                duration_ms: 600,
                plan: Some(completed_plan),
                created_at_ms: 5600,
            }))],
        },
        ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Ready),
        },
    ]);

    assert!(
        h.read(|pane| pane.inline_plan_row_index().is_none()),
        "inline PlanCard must unmount once the turn settles"
    );
    assert!(
        !h.read(|pane| pane.is_plan_docked()),
        "PlanBar must undock once the turn settles"
    );
    assert!(
        docked_events.lock().as_slice() == [true, false],
        "expected PlanDockedChanged transitions [true, false], got {:?}",
        docked_events.lock().as_slice()
    );
}
