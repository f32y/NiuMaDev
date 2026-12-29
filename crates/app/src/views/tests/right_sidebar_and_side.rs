use std::path::Path;

use gpui::TestAppContext;
use nmd_storage::preferences::AppPreferencesPatch;
use tempfile::TempDir;

use super::super::test_support::{AppTestHarness, pump_until};

#[gpui::test]
async fn right_sidebar_toggle_btw_side_tabs_hide_reopen_delete_and_zero_sidebar_redraw(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();

    let (ws, main_chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-right-sidebar-test"),
        Some("SidePanel"),
        None,
        Some("Main Chat"),
    );

    // Disable spring animations so redraw-count assertions measure store/layout isolation
    // instead of real-time wall-clock spring frames from Step 1's panel opening.
    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    h.park();

    let sidebar = h.sidebar();
    let topbar = h.topbar();

    // 1. Topbar toggle button opens the right sidebar without redrawing SidebarView.
    let data_rev_before = store.read_with(h.visual_cx, |s, _| s.data_revision());
    let sidebar_renders_before = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    assert!(
        h.bounds("right-sidebar-pane").is_none(),
        "right sidebar should start closed"
    );

    h.click("topbar-toggle-right-sidebar");

    assert!(
        store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        "clicking topbar toggle must open the right panel"
    );
    assert!(
        h.bounds("right-sidebar-pane").is_some(),
        "right-sidebar-pane must be rendered when open"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "opening right sidebar must not redraw SidebarView"
    );

    // 2. Pure right-panel store mutations (create side chat, switch tabs, hide, reopen,
    //    width live drag) must cause zero SidebarView and zero TopbarView redraws while open.
    let topbar_renders_while_open = topbar.read_with(h.visual_cx, |t, _| t.render_count());
    let s_direct = h.create_side_chat(&main_chat.chat_id, Some("Direct")).await;

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.data_revision()),
        data_rev_before,
        "creating a side chat must not bump data_revision"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "creating a side chat must not redraw SidebarView"
    );
    assert_eq!(
        topbar.read_with(h.visual_cx, |t, _| t.render_count()),
        topbar_renders_while_open,
        "creating a side chat while right panel is already open must not redraw TopbarView"
    );

    // Live ratio drag must not redraw SidebarView (TopbarView is the main-column header so its
    // PaneSlot legitimately re-layouts as the main column narrows).
    store.update(h.visual_cx, |s, cx| {
        s.set_right_panel_ratio_live(0.55, cx);
    });
    h.park();

    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "dragging right sidebar width must not redraw SidebarView"
    );

    // Delete the temporary direct side chat cleanly before testing /btw slash command flow.
    store.update(h.visual_cx, |s, cx| {
        s.delete_side_chat(&main_chat.chat_id, &s_direct.chat_id, cx);
    });
    h.park();

    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "deleting a side chat must not redraw SidebarView"
    );

    // 3. Submitting /btw from main composer opens a new side-chat tab without entering left sidebar.
    h.submit_prompt("/btw");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.right_panel_state(&main_chat.chat_id).open_tabs.len() == 1
            })
        })
        .await,
        "/btw must asynchronously open a new side-chat tab"
    );

    let side_chat_1 = store.read_with(h.visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);
        assert_eq!(panel.open_tabs.len(), 1);
        assert_eq!(panel.side_chats.len(), 1);
        assert_eq!(s.chats().len(), 1, "side chat must not enter left sidebar");
        panel.side_chats[0].chat_id.clone()
    });

    // 4. Clicking '+' in the right sidebar tab strip creates a second tab (multi-tab).
    h.click_no_park("right-sidebar-new-tab-btn");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.right_panel_state(&main_chat.chat_id).open_tabs.len() == 2
            })
        })
        .await,
        "clicking '+' must open a second side-chat tab"
    );

    let side_chat_2 = store.read_with(h.visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);
        assert_eq!(panel.open_tabs.len(), 2);
        assert_eq!(panel.side_chats.len(), 2);

        panel
            .active_side_chat_id()
            .cloned()
            .expect("second tab active")
    });
    assert_ne!(side_chat_1, side_chat_2);

    // 5. Closing tab 1 via its 'x' button only hides it (not deleted) and reveals hidden history.
    let sidebar_before_hide = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    h.click(&format!("right-sidebar-tab-close-{}", side_chat_1.as_str()));

    store.read_with(h.visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);
        assert_eq!(panel.open_tabs.len(), 1);
        assert_eq!(panel.side_chats.len(), 2);
        assert_eq!(panel.hidden_side_chats().len(), 1);
        assert_eq!(panel.hidden_side_chats()[0].chat_id, side_chat_1);
    });

    assert!(
        h.bounds("right-sidebar-hidden-history-trigger").is_some(),
        "hidden history button must appear when side chats are hidden"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_before_hide,
        "hiding a side-chat tab must not redraw SidebarView"
    );

    // 6. Explicit delete via header Trash + inline Confirm deletes side_chat_2 from storage and state.
    h.click("side-chat-delete-btn");
    h.click("side-chat-delete-confirm");

    store.read_with(h.visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);
        assert_eq!(panel.open_tabs.len(), 0);
        assert_eq!(panel.side_chats.len(), 1);
        assert_eq!(panel.hidden_side_chats()[0].chat_id, side_chat_1);
        assert_eq!(
            s.chats().iter().filter(|c| c.workspace_id == ws.id).count(),
            1
        );
    });

    // 7. Clicking the hidden row in empty state reopens side_chat_1 without redrawing SidebarView.
    let sidebar_before_reopen = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    h.click(&format!(
        "right-sidebar-hidden-row-{}",
        side_chat_1.as_str()
    ));

    store.read_with(h.visual_cx, |s, _| {
        let panel = s.right_panel_state(&main_chat.chat_id);
        assert_eq!(panel.open_tabs.len(), 1);
        assert_eq!(panel.active_side_chat_id(), Some(&side_chat_1));
    });

    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_before_reopen,
        "reopening a hidden side-chat tab must keep SidebarView render count flat"
    );
}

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
