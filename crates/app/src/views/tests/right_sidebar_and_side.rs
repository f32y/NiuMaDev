use gpui::TestAppContext;
use tempfile::TempDir;

use super::super::test_support::{AppTestHarness, pump_until};

#[gpui::test]
async fn side_chat_persists_draft_across_restart_and_hands_off_on_promote(cx: &mut TestAppContext) {
    let ws_dir = TempDir::new().expect("workspace dir");

    let (temp_dir, main_chat_id, side_1_id, side_2_id) = {
        let mut h = AppTestHarness::builder().disk_db().mount_ready(cx).await;
        let (_ws, main_chat) =
            h.create_workspace_and_chat(ws_dir.path(), Some("SideDraft"), None, Some("Main"));

        let side_1 = h.create_side_chat(&main_chat.chat_id, Some("Side 1")).await;
        let right_sidebar = h.right_sidebar();

        let side_1_input = right_sidebar.read_with(h.visual_cx, |panel, cx| {
            panel
                .active_side_chat_pane()
                .expect("side 1 pane")
                .read(cx)
                .input_view()
                .clone()
        });

        side_1_input.update_in(h.visual_cx, |input, window, cx| {
            input.set_text_and_emit("Side question draft", Some(window), cx);
        });

        let side_2 = h.create_side_chat(&main_chat.chat_id, Some("Side 2")).await;

        let side_2_input = right_sidebar.read_with(h.visual_cx, |panel, cx| {
            panel
                .active_side_chat_pane()
                .expect("side 2 pane")
                .read(cx)
                .input_view()
                .clone()
        });

        side_2_input.update_in(h.visual_cx, |input, window, cx| {
            input.set_text_and_emit("Promote me draft", Some(window), cx);
        });

        let dir = h.shutdown_for_restart().await;
        (dir, main_chat.chat_id, side_1.chat_id, side_2.chat_id)
    };

    // Reopen from disk and verify both side-chat drafts recover when opened.
    let mut h = AppTestHarness::builder()
        .reopen_dir(temp_dir)
        .mount_ready(cx)
        .await;
    let reopened_store = h.store();
    h.update_store(|store, cx| store.set_right_panel_open(&main_chat_id, true, cx));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            reopened_store.read_with(vcx, |s, _| s.right_panel_state(&main_chat_id).hydrated)
        })
        .await,
        "right panel side chats must hydrate from SQLite"
    );

    h.update_store(|store, cx| store.open_side_chat_tab(&main_chat_id, &side_1_id, cx));
    h.park();
    let reopened_sidebar = h.right_sidebar();

    let restored_side_1 = reopened_sidebar.read_with(h.visual_cx, |panel, cx| {
        panel
            .active_side_chat_pane()
            .expect("restored side 1 pane")
            .read(cx)
            .input_view()
            .read(cx)
            .text()
            .to_string()
    });
    assert_eq!(restored_side_1, "Side question draft");

    // Reopen side_2, edit without waiting for debounce, and promote into a main chat tab.
    h.update_store(|store, cx| store.open_side_chat_tab(&main_chat_id, &side_2_id, cx));
    h.park();

    let reopened_side_2_input = reopened_sidebar.read_with(h.visual_cx, |panel, cx| {
        panel
            .active_side_chat_pane()
            .expect("restored side 2 pane")
            .read(cx)
            .input_view()
            .clone()
    });

    assert_eq!(
        reopened_side_2_input.read_with(h.visual_cx, |input, _| input.text().to_string()),
        "Promote me draft"
    );

    reopened_side_2_input.update_in(h.visual_cx, |input, window, cx| {
        input.set_text_and_emit("Promote updated draft", Some(window), cx);
    });
    let _ = h.step_frame(600);
    h.click_no_park("side-chat-promote-btn");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            reopened_store.read_with(vcx, |s, _| s.active_chat_id() == Some(&side_2_id))
        })
        .await,
        "promoted side chat must become the active main chat"
    );

    h.park();

    assert_eq!(
        h.draft_text(),
        "Promote updated draft",
        "promoting a side chat must hand off its latest unsent draft to the main composer"
    );

    // Deleting side_1 cleans up its persisted draft in SQLite.
    h.update_store(|store, cx| store.delete_side_chat(&main_chat_id, &side_1_id, cx));
    h.park();
    h.runtime.flush_db().await;
    let deleted_side_1 = side_1_id.clone();

    assert!(
        h.runtime
            .db()
            .read(move |db| db.get_draft(&deleted_side_1))
            .await
            .expect("read deleted side chat draft")
            .is_none(),
        "deleting a side chat must delete its persisted draft"
    );
}
