use gpui::TestAppContext;
use nmd_chat_ui::PreparedRow;
use nmd_protocol::chat::{ChatPhase, ViewOp, ViewSlotPatch};

use super::common::{ChatViewHarness, user_item};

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
