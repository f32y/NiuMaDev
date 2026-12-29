use std::sync::Arc;

use gpui::TestAppContext;
use nmd_base::id::TranscriptItemId;
use nmd_chat_ui::{ChatViewEvent, INITIAL_VISIBLE_DIFF_LINES, PreparedRow};
use nmd_protocol::chat::{
    ChatPhase, PlanStep, PlanStepStatus, ToolCallStatus, ToolCallType, ToolDiff,
    ToolDiffChangeType, TranscriptItem, TurnOutcome, TurnStatusItem, ViewOp, ViewSlotPatch,
    ViewSlots,
};
use parking_lot::Mutex;

use super::common::{ChatViewHarness, assistant_item, tool_item, user_item};

#[gpui::test]
async fn diff_card_caps_initial_lines_at_160_expands_and_copies_patch(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-diff-card", "NiuMaDev");

    let copied = Arc::new(Mutex::new(Vec::<String>::new()));
    let copied_clone = Arc::clone(&copied);

    h.subscribe(move |event| {
        if let ChatViewEvent::CopyText(text) = event {
            copied_clone.lock().push(text.to_string());
        }
    });

    let added_lines: Vec<String> = (1..=220)
        .map(|n| format!("pub fn line_{n}() {{}}"))
        .collect();

    let large_diff = ToolDiff {
        path: "src/large.rs".to_string(),
        old_text: None,
        new_text: added_lines.join("\n"),
        change_type: Some(ToolDiffChangeType::Added),
        truncated: None,
        precomputed: None,
    };

    let small_diff = ToolDiff {
        path: "src/small.rs".to_string(),
        old_text: Some("pub fn old_name() {}\n".to_string()),
        new_text: "pub fn new_name() {}\n".to_string(),
        change_type: Some(ToolDiffChangeType::Edited),
        truncated: None,
        precomputed: None,
    };

    h.apply_items(
        vec![
            user_item("u1", 1, "Generate large file", 1_750_000_000_000),
            tool_item(
                "t1",
                1,
                ToolCallType::Edit,
                ToolCallStatus::Completed,
                "Create src/large.rs",
                Some(vec![large_diff, small_diff]),
                1_750_000_001_000,
            ),
            assistant_item("a1", 1, "Done.", false, 1_750_000_002_000),
        ],
        ChatPhase::Ready,
    );

    let footer_key = h.read(|pane| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => Some(footer.key.clone()),
                _ => None,
            })
            .expect("turn footer key")
    });
    assert_eq!(footer_key.as_ref(), "turn-footer-1");

    // Review button opens both the TurnDiffSummary and every file DiffCard.
    h.update(|pane, cx| {
        pane.review_diff_footer(footer_key.clone(), cx);
    });
    h.visual_cx.run_until_parked();

    // Advance the CollapsibleReveal spring to settled open height.
    h.settle_collapse();

    assert_eq!(INITIAL_VISIBLE_DIFF_LINES, 160);
    assert!(
        h.bounds("diff-card:turn-footer-1-file-0").is_some(),
        "DiffCard must mount when TurnDiffSummary file is expanded"
    );
    assert!(
        h.bounds("diff-expand:turn-footer-1-file-0").is_some(),
        "diff expand bar must appear for diffs over 160 lines"
    );

    h.click("diff-copy:turn-footer-1-file-1");

    {
        let patches = copied.lock();
        assert_eq!(patches.len(), 1);
        assert!(patches[0].contains("--- a/src/small.rs"));
        assert!(patches[0].contains("+++ b/src/small.rs"));
        assert!(patches[0].contains("-pub fn old_name() {}"));
        assert!(patches[0].contains("+pub fn new_name() {}"));
    }

    h.click("diff-expand:turn-footer-1-file-0");

    assert!(
        h.bounds("diff-collapse:turn-footer-1-file-0").is_some(),
        "clicking expand must reveal all diff lines and swap to collapse bar"
    );
}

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
