use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use gpui::{
    Focusable, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, OperatingSystem, ScrollDelta,
    ScrollEvent, ScrollSource, TestAppContext, TouchPhase, VisualTestContext, point, px, size,
};
use nmd_base::id::ChatId;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::fixtures::{ChatSnapshotBuilder, assistant_msg_at, user_msg_at};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::state::ChatWidthPreference;
use nmd_protocol::workspace::ChatType;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::records::ChatRecord;
use tempfile::TempDir;

use super::super::INSET_MARGIN;
use super::super::test_support::{
    AppTestHarness, click_debug_no_park, init_test_app, mount_main_view, pump_until,
    test_chat_record, test_workspace_config, wait_for_runtime,
};
use crate::app_runtime::AppRuntime;
use crate::app_state::{AuxTabId, RIGHT_PANEL_DEFAULT_RATIO};
use crate::shortcuts::{
    ACTION_CHAT_FOCUS_OR_QUOTE_SIDE, ACTION_NAV_TOGGLE_RIGHT_SIDEBAR, find_shortcut_conflicts,
    resolve_shortcut_for_os, shortcut_display_label,
};
use crate::window::TITLEBAR_HEIGHT;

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
async fn right_sidebar_toggle_animates_with_spring_snaps_on_chat_switch_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();

    let (ws, chat_a) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-right-sidebar-anim-test"),
        Some("RightAnim"),
        None,
        Some("Chat A"),
    );
    let chat_b = h.create_chat(&ws.id, None, Some("Chat B"));
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });
    h.park();

    let sidebar = h.sidebar();
    let sidebar_renders_before = sidebar.read_with(h.visual_cx, |s, _| s.render_count());

    let wrapper_width = |h: &mut AppTestHarness<'_>| {
        f32::from(
            h.bounds("right-sidebar-animated-wrapper")
                .expect("right sidebar wrapper")
                .size
                .width,
        )
    };

    // Initially closed at 0px with right-sidebar-pane unmounted.
    assert!(wrapper_width(&mut h) <= 0.5);
    assert!(h.bounds("right-sidebar-pane").is_none());

    // 1. Toggling right sidebar on current chat animates smoothly open.
    store.update(h.visual_cx, |store, cx| {
        store.toggle_right_panel(&chat_a.chat_id, cx);
    });
    h.park();
    assert!(
        h.step_frame(50) > 0,
        "opening right sidebar should schedule spring frames"
    );

    let mid_open_width = wrapper_width(&mut h);
    let _ = h.step_frame(600);

    assert_eq!(
        h.step_frame(0),
        0,
        "settled right sidebar open spring must not schedule idle frames"
    );

    let full_open_width = wrapper_width(&mut h);
    assert!(
        mid_open_width > 5.0 && mid_open_width < full_open_width - 5.0,
        "right sidebar should animate smoothly mid-open, got {mid_open_width} (target {full_open_width})"
    );
    assert!(h.bounds("right-sidebar-pane").is_some());
    assert!(
        h.bounds("right-sidebar-close-panel-btn").is_none(),
        "redundant right-sidebar close button should be removed in favor of topbar toggle"
    );

    // Titlebar-row alignment: left cluster, main header, right sidebar tab strip, and right
    // cluster all sit flush at y = 0 with height = TITLEBAR_HEIGHT and zero overlap.
    let main_header = h
        .bounds("topbar-main-header")
        .expect("topbar-main-header bounds");
    let tab_strip = h
        .bounds("right-sidebar-tab-strip")
        .expect("right-sidebar-tab-strip bounds");
    let left_cluster = h
        .bounds("topbar-left-cluster")
        .expect("topbar-left-cluster bounds");

    let right_cluster = h
        .bounds("topbar-right-cluster")
        .expect("topbar-right-cluster bounds");
    let new_tab_btn = h
        .bounds("right-sidebar-new-tab-btn")
        .expect("right-sidebar-new-tab-btn bounds");
    let drawer_btn = h
        .bounds("topbar-toggle-terminal-drawer")
        .expect("topbar-toggle-terminal-drawer bounds");

    assert!(
        h.bounds("topbar-find-in-chat").is_none(),
        "topbar-find-in-chat button should be removed from main header"
    );
    assert_eq!(main_header.origin.y, px(0.0));
    assert_eq!(tab_strip.origin.y, px(0.0));
    assert_eq!(left_cluster.origin.y, px(0.0));
    assert_eq!(right_cluster.origin.y, px(0.0));
    assert_eq!(main_header.size.height, px(TITLEBAR_HEIGHT));
    assert_eq!(tab_strip.size.height, px(TITLEBAR_HEIGHT));
    assert!(
        drawer_btn.right() <= main_header.right(),
        "main-chat actions must stay inside main header"
    );
    assert!(
        drawer_btn.right() < tab_strip.origin.x,
        "main-chat actions must sit to the left of right sidebar tab strip"
    );
    assert!(
        new_tab_btn.right() <= right_cluster.origin.x + px(1.0),
        "right sidebar tab strip actions must not overlap floating top-right cluster: btn_right={:?}, cluster_x={:?}",
        new_tab_btn.right(),
        right_cluster.origin.x
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "animating right sidebar must not redraw SidebarView"
    );

    // 2. Switching to Chat B (where right panel is closed) snaps immediately without animating.
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    h.park();

    assert_eq!(
        h.step_frame(0),
        0,
        "switching chats must snap right sidebar without scheduling spring frames"
    );
    assert!(wrapper_width(&mut h) <= 0.5);
    assert!(h.bounds("right-sidebar-pane").is_none());

    // Switching back to Chat A snaps open immediately.
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });
    h.park();
    assert_eq!(h.step_frame(0), 0);
    assert!((wrapper_width(&mut h) - full_open_width).abs() < 1.0);

    // 3. Toggling right sidebar closed animates back to 0px and unmounts right-sidebar-pane.
    store.update(h.visual_cx, |store, cx| {
        store.toggle_right_panel(&chat_a.chat_id, cx);
    });
    h.park();
    assert!(h.step_frame(50) > 0);

    let mid_close_width = wrapper_width(&mut h);
    assert!(
        mid_close_width > 5.0 && mid_close_width < full_open_width - 5.0,
        "right sidebar should animate smoothly mid-close, got {mid_close_width} (from {full_open_width})"
    );

    let _ = h.step_frame(600);
    assert_eq!(h.step_frame(0), 0);
    assert!(h.bounds("right-sidebar-pane").is_none());

    // 4. Under reduce_motion, reopening snaps immediately with zero scheduled frames.
    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        store.toggle_right_panel(&chat_a.chat_id, cx);
    });

    h.park();

    assert_eq!(
        h.step_frame(0),
        0,
        "reduce_motion must skip right sidebar animation frames"
    );
    assert!((wrapper_width(&mut h) - full_open_width).abs() < 1.0);
}

#[gpui::test]
async fn find_in_chat_topbar_button_and_side_chat_routing(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();

    let (_ws, main_chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-find-routing-test"),
        Some("FindRouting"),
        None,
        Some("Main Chat"),
    );

    let sidebar = h.sidebar();
    let topbar = h.topbar();
    let main_chat_view = h.active_chat_view();

    // 1. Topbar omits the redundant Find-in-Chat button; triggering FindInChat via shortcut
    //    opens main ChatView FindBar without bumping AppState revisions, and typing queries
    //    into FindBar must not redraw TopbarView or SidebarView.
    let data_rev_before = store.read_with(h.visual_cx, |s, _| s.data_revision());
    let settings_rev_before = store.read_with(h.visual_cx, |s, _| s.settings_revision());
    assert!(
        h.bounds("topbar-find-in-chat").is_none(),
        "topbar must not render the find-in-chat button"
    );

    let mod_prefix = h.visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    h.park();
    assert!(
        main_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must open the main chat FindBar"
    );

    let main_viewport = h
        .bounds(&format!("chat-view:{}", main_chat.chat_id.as_str()))
        .expect("main empty chat viewport bounds");
    let main_find_bounds = h
        .bounds(&format!("chat-find-bar:{}", main_chat.chat_id.as_str()))
        .expect("main empty chat FindBar bounds");

    assert!(
        main_find_bounds.top() >= main_viewport.top()
            && main_find_bounds.bottom() <= main_viewport.bottom()
            && main_find_bounds.left() >= main_viewport.left()
            && main_find_bounds.right() <= main_viewport.right(),
        "empty main chat FindBar ({main_find_bounds:?}) must be visible inside viewport ({main_viewport:?})"
    );
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.data_revision()),
        data_rev_before,
        "opening FindBar must not bump AppState data_revision"
    );
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.settings_revision()),
        settings_rev_before,
        "opening FindBar must not bump AppState settings_revision"
    );

    let topbar_renders_after_open = topbar.read_with(h.visual_cx, |t, _| t.render_count());
    let sidebar_renders_after_open = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    main_chat_view.update(h.visual_cx, |pane, cx| {
        pane.set_find_query("needle", cx);
    });
    h.park();

    assert_eq!(
        topbar.read_with(h.visual_cx, |t, _| t.render_count()),
        topbar_renders_after_open,
        "updating FindBar query must not redraw TopbarView"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_after_open,
        "updating FindBar query must not redraw SidebarView"
    );

    h.visual_cx.simulate_keystrokes("escape");
    h.park();
    assert!(
        !main_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "Escape should close main chat FindBar"
    );

    // 2. Opening a side chat and pressing secondary-f while focused inside SideChatPane
    //    opens the side chat FindBar instead of the main chat FindBar.
    store.update(h.visual_cx, |store, cx| {
        store.toggle_right_panel(&main_chat.chat_id, cx);
    });
    let side = h.create_side_chat(&main_chat.chat_id, Some("Side")).await;

    // Let the right sidebar open spring settle so buttons inside it are unclipped for hit testing.
    let _ = h.step_frame(600);
    let right_sidebar = h.right_sidebar();

    let (side_chat_view, side_input_focus) = right_sidebar.read_with(h.visual_cx, |panel, cx| {
        let pane = panel
            .active_side_chat_pane()
            .expect("active side chat pane");
        let pane_ref = pane.read(cx);
        (
            pane_ref.chat_view().clone(),
            pane_ref.input_focus_handle(cx),
        )
    });

    h.visual_cx.update(|window, cx| {
        window.focus(&side_input_focus, cx);
    });
    h.park();

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    h.park();
    assert!(
        side_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat while focused in SideChatPane must open the side chat FindBar"
    );

    let side_viewport = h
        .bounds(&format!("chat-view:{}", side.chat_id.as_str()))
        .expect("side chat viewport bounds");
    let side_find_bounds = h
        .bounds(&format!("chat-find-bar:{}", side.chat_id.as_str()))
        .expect("side chat FindBar bounds");

    assert!(
        side_find_bounds.top() >= side_viewport.top()
            && side_find_bounds.bottom() <= side_viewport.bottom()
            && side_find_bounds.left() >= side_viewport.left()
            && side_find_bounds.right() <= side_viewport.right(),
        "side chat FindBar ({side_find_bounds:?}) must be visible inside viewport ({side_viewport:?})"
    );
    assert!(
        !main_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat routed to SideChatPane must not open the main chat FindBar"
    );

    // Pressing Escape closes the side chat FindBar and returns focus to the side chat input.
    h.visual_cx.simulate_keystrokes("escape");
    h.park();
    assert!(
        !side_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "Escape must close the side chat FindBar"
    );
    assert!(
        h.visual_cx
            .update(|window, _cx| side_input_focus.is_focused(window)),
        "closing side chat FindBar must return focus to the side chat input, not the main composer"
    );

    // Clicking the side-chat header find button also opens the side chat FindBar.
    h.click("side-chat-find-btn");
    assert!(
        side_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "clicking side-chat-find-btn must open the side chat FindBar"
    );
}

#[gpui::test]
async fn side_chat_send_message_lays_out_transcript_and_does_not_panic_in_scrollbar(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();

    let (_ws, main_chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-side-chat-send-test"),
        Some("SideSend"),
        None,
        Some("Main Chat"),
    );

    store.update(h.visual_cx, |store, cx| {
        store.toggle_right_panel(&main_chat.chat_id, cx);
    });
    let _side = h.create_side_chat(&main_chat.chat_id, Some("Side")).await;

    // Let the right sidebar open spring settle so the transcript stage is fully visible.
    let _ = h.step_frame(600);
    let right_sidebar = h.right_sidebar();

    let (side_chat_view, side_input_focus) = right_sidebar.read_with(h.visual_cx, |panel, cx| {
        let pane = panel
            .active_side_chat_pane()
            .expect("active side chat pane");
        let pane_ref = pane.read(cx);
        (
            pane_ref.chat_view().clone(),
            pane_ref.input_focus_handle(cx),
        )
    });

    // Regression: SideChatPane's wrapper around ChatTranscriptHost::render_stage lacked
    // flex-col, collapsing the ChatView and its ListScrollbarView to 0px height and causing
    // Scrollbar to panic with `clamp(28.0, 1.0)` as soon as a message was sent.
    h.visual_cx.update(|window, cx| {
        window.focus(&side_input_focus, cx);
    });
    h.park();

    // 1. Push enough optimistic user messages to overflow the transcript scrollbar and verify
    //    both that the list viewport fills the stage (not 0px) and that Scrollbar renders safely.
    side_chat_view.update(h.visual_cx, |view, cx| {
        for idx in 0..12 {
            view.push_optimistic_user_message(
                format!("Side chat test message {idx}\nline 2\nline 3\nline 4"),
                None,
                cx,
            );
        }
    });

    h.park();

    let viewport_height_after = side_chat_view.read_with(h.visual_cx, |v, _| {
        f32::from(v.viewport_bounds().size.height)
    });
    assert!(
        viewport_height_after > 100.0,
        "side chat transcript viewport must fill the right sidebar stage after sending messages (got {viewport_height_after}px)"
    );

    // 2. Typing into the side-chat composer and clicking Send must also succeed without panicking.
    h.visual_cx.simulate_keystrokes("hello side chat");
    h.park();
    h.click("side-chat-composer-send");
}

#[gpui::test]
async fn side_chat_composer_centers_single_line_input_and_aligns_multiline_send_button(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();

    let (_ws, main_chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-side-chat-composer-align-test"),
        Some("SideAlign"),
        None,
        Some("Main Chat"),
    );

    store.update(h.visual_cx, |store, cx| {
        store.toggle_right_panel(&main_chat.chat_id, cx);
    });
    let _side = h.create_side_chat(&main_chat.chat_id, Some("Side")).await;
    let _ = h.step_frame(600);
    let right_sidebar = h.right_sidebar();

    let (side_input, side_input_focus) = right_sidebar.read_with(h.visual_cx, |panel, cx| {
        let pane = panel
            .active_side_chat_pane()
            .expect("active side chat pane");
        let pane_ref = pane.read(cx);
        (
            pane_ref.input_view().clone(),
            pane_ref.input_focus_handle(cx),
        )
    });

    let assert_single_line_centered = |visual_cx: &mut VisualTestContext, stage: &str| {
        let box_bounds = visual_cx
            .debug_bounds("side-chat-composer-box")
            .expect("side-chat-composer-box bounds");
        let send_bounds = visual_cx
            .debug_bounds("side-chat-composer-send")
            .expect("side-chat-composer-send bounds");

        let text_bounds = side_input
            .read_with(visual_cx, |input, _| input.text_bounds())
            .expect("side chat input text bounds");
        let text_top_gap = f32::from(text_bounds.top() - box_bounds.top());
        let text_bottom_gap = f32::from(box_bounds.bottom() - text_bounds.bottom());
        let btn_top_gap = f32::from(send_bounds.top() - box_bounds.top());
        let btn_bottom_gap = f32::from(box_bounds.bottom() - send_bounds.bottom());

        assert!(
            (text_top_gap - text_bottom_gap).abs() <= 0.5,
            "{stage}: single-line text must be vertically centered in composer box (top={text_top_gap}, bottom={text_bottom_gap})"
        );
        assert!(
            (btn_top_gap - btn_bottom_gap).abs() <= 0.5,
            "{stage}: send button must be vertically centered on single line (top={btn_top_gap}, bottom={btn_bottom_gap})"
        );
        assert!(
            (f32::from(text_bounds.center().y) - f32::from(send_bounds.center().y)).abs() <= 0.5,
            "{stage}: text center ({}) must align with send button center ({})",
            f32::from(text_bounds.center().y),
            f32::from(send_bounds.center().y)
        );
    };

    // 1. Default empty/placeholder single-line state.
    assert_single_line_centered(h.visual_cx, "empty placeholder");

    // 2. Focused single-line input state.
    h.visual_cx.update(|window, cx| {
        window.focus(&side_input_focus, cx);
    });
    h.park();

    h.visual_cx.simulate_input("single line prompt");
    h.park();
    assert_single_line_centered(h.visual_cx, "single line text");
    let single_box_bounds = h
        .bounds("side-chat-composer-box")
        .expect("single-line composer box bounds");
    let single_send_bounds = h
        .bounds("side-chat-composer-send")
        .expect("single-line send bounds");
    let single_btn_bottom_gap = f32::from(single_box_bounds.bottom() - single_send_bounds.bottom());

    // 3. Multi-line expansion keeps the send button anchored at bottom-right and aligned with the last line.
    h.visual_cx.simulate_keystrokes("shift-enter");
    h.visual_cx.simulate_input("line 2");
    h.visual_cx.simulate_keystrokes("shift-enter");
    h.visual_cx.simulate_input("line 3");
    h.park();

    let multi_box_bounds = h
        .bounds("side-chat-composer-box")
        .expect("multi-line composer box bounds");
    let multi_send_bounds = h
        .bounds("side-chat-composer-send")
        .expect("multi-line send bounds");
    let multi_text_bounds = side_input
        .read_with(h.visual_cx, |input, _| input.text_bounds())
        .expect("multi-line input text bounds");

    assert!(
        f32::from(multi_text_bounds.size.height) >= 58.0,
        "3 lines of text should grow text height to ~60px, got {}",
        f32::from(multi_text_bounds.size.height)
    );
    assert!(
        f32::from(multi_box_bounds.size.height) > f32::from(single_box_bounds.size.height) + 35.0,
        "composer box should expand for 3 lines"
    );

    let multi_btn_bottom_gap = f32::from(multi_box_bounds.bottom() - multi_send_bounds.bottom());
    assert!(
        (multi_btn_bottom_gap - single_btn_bottom_gap).abs() <= 0.5,
        "send button must keep bottom inset across multi-line expansion (single={single_btn_bottom_gap}, multi={multi_btn_bottom_gap})"
    );
    let last_line_center_y = f32::from(multi_text_bounds.bottom()) - 10.0;

    assert!(
        (f32::from(multi_send_bounds.center().y) - last_line_center_y).abs() <= 0.5,
        "send button center ({}) must align with last text line center ({last_line_center_y})",
        f32::from(multi_send_bounds.center().y)
    );
}

#[gpui::test]
async fn side_chat_persists_draft_across_restart_and_hands_off_on_promote(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let main_chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("SideDraft".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Main".to_string()), cx)
            .expect("main chat")
    });

    let side_1 = store
        .update(visual_cx, |store, cx| {
            store.create_side_chat(&main_chat.chat_id, Some("Side 1".to_string()), cx)
        })
        .await
        .expect("create side 1");

    visual_cx.run_until_parked();
    let right_sidebar = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    let side_1_input = right_sidebar.read_with(visual_cx, |panel, cx| {
        panel
            .active_side_chat_pane()
            .expect("side 1 pane")
            .read(cx)
            .input_view()
            .clone()
    });

    side_1_input.update_in(visual_cx, |input, window, cx| {
        input.set_text_and_emit("Side question draft", Some(window), cx);
    });

    let side_2 = store
        .update(visual_cx, |store, cx| {
            store.create_side_chat(&main_chat.chat_id, Some("Side 2".to_string()), cx)
        })
        .await
        .expect("create side 2");

    visual_cx.run_until_parked();

    let side_2_input = right_sidebar.read_with(visual_cx, |panel, cx| {
        panel
            .active_side_chat_pane()
            .expect("side 2 pane")
            .read(cx)
            .input_view()
            .clone()
    });

    side_2_input.update_in(visual_cx, |input, window, cx| {
        input.set_text_and_emit("Promote me draft", Some(window), cx);
    });

    // Immediately flush without waiting for debounce and shut down SQLite cleanly.
    view.update(visual_cx, |main_view, cx| {
        main_view.flush_pending_drafts(cx);
    });
    bridge.shutdown().await;

    // Reopen from disk and verify both side-chat drafts recover when opened.
    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen disk bridge");

    let (reopened_view, reopened_cx) = mount_main_view(reopened.clone(), cx);
    wait_for_runtime(&reopened, reopened_cx).await;
    let reopened_store = reopened_view.read_with(reopened_cx, |v, _| v.state().clone());
    reopened_store.update(reopened_cx, |store, cx| {
        store.set_right_panel_open(&main_chat.chat_id, true, cx);
    });

    assert!(
        pump_until(reopened_cx, |vcx| {
            reopened_store.read_with(vcx, |s, _| s.right_panel_state(&main_chat.chat_id).hydrated)
        })
        .await,
        "right panel side chats must hydrate from SQLite"
    );

    reopened_store.update(reopened_cx, |store, cx| {
        store.open_side_chat_tab(&main_chat.chat_id, &side_1.chat_id, cx);
    });
    reopened_cx.run_until_parked();
    let reopened_sidebar = reopened_view.read_with(reopened_cx, |v, cx| {
        v.workspace_view().read(cx).right_sidebar().clone()
    });

    let restored_side_1 = reopened_sidebar.read_with(reopened_cx, |panel, cx| {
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
    reopened_store.update(reopened_cx, |store, cx| {
        store.open_side_chat_tab(&main_chat.chat_id, &side_2.chat_id, cx);
    });
    reopened_cx.run_until_parked();

    let reopened_side_2_input = reopened_sidebar.read_with(reopened_cx, |panel, cx| {
        panel
            .active_side_chat_pane()
            .expect("restored side 2 pane")
            .read(cx)
            .input_view()
            .clone()
    });

    assert_eq!(
        reopened_side_2_input.read_with(reopened_cx, |input, _| input.text().to_string()),
        "Promote me draft"
    );

    reopened_side_2_input.update_in(reopened_cx, |input, window, cx| {
        input.set_text_and_emit("Promote updated draft", Some(window), cx);
    });
    reopened_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));
    let _ = reopened_cx.update(|window, cx| window.simulate_next_frame(cx));
    reopened_cx.run_until_parked();
    click_debug_no_park(reopened_cx, "side-chat-promote-btn");

    assert!(
        pump_until(reopened_cx, |vcx| {
            reopened_store.read_with(vcx, |s, _| s.active_chat_id() == Some(&side_2.chat_id))
        })
        .await,
        "promoted side chat must become the active main chat"
    );

    reopened_cx.run_until_parked();
    let reopened_composer = reopened_view.read_with(reopened_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, cx| c.draft_text(cx)),
        "Promote updated draft",
        "promoting a side chat must hand off its latest unsent draft to the main composer"
    );

    // Deleting side_1 cleans up its persisted draft in SQLite.
    reopened_store.update(reopened_cx, |store, cx| {
        store.delete_side_chat(&main_chat.chat_id, &side_1.chat_id, cx);
    });
    reopened_cx.run_until_parked();
    reopened.flush_db().await;
    let side_1_id = side_1.chat_id.clone();

    assert!(
        reopened
            .db_for_test()
            .read(move |db| db.get_draft(&side_1_id))
            .await
            .expect("read deleted side chat draft")
            .is_none(),
        "deleting a side chat must delete its persisted draft"
    );
}

#[gpui::test]
async fn right_sidebar_shortcuts_toggle_focus_ask_in_side_and_selection_menu(
    cx: &mut TestAppContext,
) {
    // 1. Default right-sidebar shortcuts resolve cleanly with zero conflicts on all OSes.
    let defaults = BTreeMap::new();

    for os in [
        OperatingSystem::Mac,
        OperatingSystem::Windows,
        OperatingSystem::Linux,
    ] {
        assert_eq!(
            resolve_shortcut_for_os(ACTION_NAV_TOGGLE_RIGHT_SIDEBAR, &defaults, os).as_deref(),
            Some("secondary-shift-b")
        );
        assert_eq!(
            resolve_shortcut_for_os(ACTION_CHAT_FOCUS_OR_QUOTE_SIDE, &defaults, os).as_deref(),
            Some("secondary-e")
        );
        assert!(
            find_shortcut_conflicts(&defaults, os).is_empty(),
            "default shortcuts must have zero conflicts on {os:?}"
        );
    }

    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();
    let overlays = h.overlays();
    let sidebar = h.sidebar();

    let (_ws, main_chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-right-shortcuts-test"),
        Some("SideShortcuts"),
        None,
        Some("Main Chat"),
    );

    let mod_prefix = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };

    let composer_focus = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    let right_sidebar = h.right_sidebar();
    let chat_view = h.active_chat_view();

    // Populate a transcript message in the main chat so we can test text selection later.
    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshotBuilder::new(main_chat.chat_id.clone())
                .revision(1)
                .phase(ChatPhase::Ready)
                .title("Main Chat")
                .items(vec![
                    user_msg_at("u1", 1, "Explain ownership", 1_000),
                    assistant_msg_at(
                        "a1",
                        1,
                        "Ownership keeps memory safe without a garbage collector.",
                        false,
                        2_000,
                    ),
                ])
                .build(),
            cx,
        );
    });

    h.park();

    // 2. Ctrl/Cmd+Shift+B on a fresh chat opens the right sidebar without auto-creating an
    //    empty side chat record and without bumping data_revision.
    let data_rev_before = store.read_with(h.visual_cx, |s, _| s.data_revision());
    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    h.park();

    assert!(
        store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        "secondary-shift-b must open the right sidebar"
    );
    assert!(
        store.read_with(h.visual_cx, |s, _| {
            s.right_panel_state(&main_chat.chat_id)
                .side_chats
                .is_empty()
        }),
        "Option A: opening empty right sidebar via secondary-shift-b must not auto-create an empty side chat"
    );
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.data_revision()),
        data_rev_before,
        "toggling right sidebar must not bump data_revision"
    );

    // Once the window is in keyboard input modality, subsequent keyboard toggles must cause
    // zero SidebarView redraws (isolated to right_panel_revision).
    let sidebar_renders_before_close = sidebar.read_with(h.visual_cx, |s, _| s.render_count());

    // Pressing secondary-shift-b again closes the right sidebar and focuses the main composer.
    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    h.park();

    assert!(
        !store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        "second secondary-shift-b must close the right sidebar"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before_close,
        "closing right sidebar via shortcut must not redraw SidebarView"
    );
    assert!(
        h.visual_cx
            .update(|window, _| composer_focus.is_focused(window)),
        "closing right sidebar via shortcut must return focus to main composer"
    );

    // 3. Ctrl/Cmd+E with no selection opens the right sidebar, creates a side chat tab, and
    //    focuses the side chat input.
    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-e"));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.is_right_panel_open(&main_chat.chat_id)
                    && s.right_panel_state(&main_chat.chat_id)
                        .active_side_chat_id()
                        .is_some()
            })
        })
        .await,
        "secondary-e must open right sidebar and create an active side chat tab"
    );

    h.park();

    let (side_input_focus, side_input) = right_sidebar.read_with(h.visual_cx, |panel, cx| {
        let pane = panel
            .active_side_chat_pane()
            .expect("active side chat pane");
        let pane_ref = pane.read(cx);
        (
            pane_ref.input_focus_handle(cx),
            pane_ref.input_view().clone(),
        )
    });

    assert!(
        h.visual_cx
            .update(|window, _| side_input_focus.is_focused(window)),
        "secondary-e must focus the side chat input"
    );

    // 4. With an active side tab: secondary-shift-b closes and returns focus to main composer;
    //    pressing it again reopens and automatically focuses the active side chat input.
    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    h.park();

    assert!(
        !store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        "secondary-shift-b must close the right sidebar from inside the side input"
    );
    assert!(
        h.visual_cx
            .update(|window, _| composer_focus.is_focused(window)),
        "closing right sidebar while side input is focused must immediately focus main composer"
    );

    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    h.park();

    assert!(
        store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        "secondary-shift-b must reopen the right sidebar"
    );
    assert!(
        h.visual_cx
            .update(|window, _| side_input_focus.is_focused(window)),
        "reopening right sidebar with an active side tab must focus the side chat input"
    );

    // Close right sidebar before testing selection quoting via shortcut and menus.
    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    h.park();
    assert!(!store.read_with(h.visual_cx, |s, _| {
        s.is_right_panel_open(&main_chat.chat_id)
    }));

    // 5. Drag-selecting text in main ChatView shows selection-menu-ask-in-side alongside Quote;
    //    pressing secondary-e expands right sidebar, quotes the selection, clears floating menu,
    //    and focuses side input.
    let seg_bounds = chat_view
        .read_with(h.visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("agent paragraph bounds");
    let drag_start = point(seg_bounds.left() + px(4.0), seg_bounds.center().y);
    let drag_end = point(seg_bounds.right() - px(4.0), seg_bounds.center().y);
    h.drag(drag_start, drag_end);

    assert!(h.bounds("selection-menu-quote").is_some());
    assert!(
        h.bounds("selection-menu-ask-in-side").is_some(),
        "main ChatView selection toolbar must show Side Question button"
    );

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-e"));
    h.park();

    assert!(
        store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        "secondary-e with selection must expand right sidebar"
    );
    assert!(
        h.bounds("transcript-selection-menu").is_none(),
        "secondary-e must clear selection and dismiss floating selection toolbar"
    );

    let draft_after_shortcut =
        side_input.read_with(h.visual_cx, |input, _| input.text().to_string());
    assert!(
        draft_after_shortcut.starts_with("> ") && draft_after_shortcut.contains("Ownership"),
        "secondary-e must quote selected text into side chat input: got {draft_after_shortcut:?}"
    );
    assert!(
        h.visual_cx
            .update(|window, _| side_input_focus.is_focused(window)),
        "secondary-e with selection must focus side chat input"
    );

    // 6. Clicking selection-menu-ask-in-side appends a blockquote into the side chat input.
    side_input.update_in(h.visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });
    h.park();
    h.drag(drag_start, drag_end);
    h.click("selection-menu-ask-in-side");

    let draft_after_toolbar =
        side_input.read_with(h.visual_cx, |input, _| input.text().to_string());
    assert!(
        draft_after_toolbar.starts_with("> ") && draft_after_toolbar.contains("Ownership"),
        "clicking selection-menu-ask-in-side must quote into side input: got {draft_after_toolbar:?}"
    );
    assert!(
        h.visual_cx
            .update(|window, _| side_input_focus.is_focused(window)),
        "clicking selection-menu-ask-in-side must focus side input"
    );

    // 7. Right-click selection context menu shows selection-context-ask-in-side and quotes too.
    side_input.update_in(h.visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });
    h.park();
    h.drag(drag_start, drag_end);
    let mid_pos = point(seg_bounds.center().x, seg_bounds.center().y);
    h.visual_cx
        .simulate_mouse_down(mid_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(mid_pos, MouseButton::Right, Modifiers::none());
    h.park();

    assert!(
        h.bounds("selection-context-ask-in-side").is_some(),
        "right-click selection context menu must expose Side Question action"
    );

    h.click("selection-context-ask-in-side");
    let draft_after_context =
        side_input.read_with(h.visual_cx, |input, _| input.text().to_string());
    assert!(
        draft_after_context.starts_with("> ") && draft_after_context.contains("Ownership"),
        "clicking selection-context-ask-in-side must quote into side input: got {draft_after_context:?}"
    );

    // 8. Selecting text inside SideChatPane's own ChatView must NOT show selection-menu-ask-in-side.
    let side_chat_view = right_sidebar.read_with(h.visual_cx, |panel, cx| {
        panel
            .active_side_chat_pane()
            .expect("active side chat pane")
            .read(cx)
            .chat_view()
            .clone()
    });

    let side_chat_id = store
        .read_with(h.visual_cx, |s, _| {
            s.right_panel_state(&main_chat.chat_id)
                .active_side_chat_id()
                .cloned()
        })
        .expect("active side chat id");

    // Let SideChatPane finish its initial async Tokio attach before injecting the synthetic
    // snapshot so the background attach response cannot race with the test's drag selection.
    let _ = pump_until(h.visual_cx, |vcx| {
        side_chat_view.read_with(vcx, |pane, _| {
            pane.cursor().revision > 0 || !pane.items().is_empty()
        })
    })
    .await;

    side_chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshotBuilder::new(side_chat_id)
                .revision(1)
                .phase(ChatPhase::Ready)
                .items(vec![assistant_msg_at(
                    "sa1",
                    1,
                    "Side reply content for selection check.",
                    false,
                    3_000,
                )])
                .build(),
            cx,
        );
    });

    h.park();

    let side_seg = side_chat_view
        .read_with(h.visual_cx, |pane, _| pane.segment_bounds(0, 0))
        .expect("side chat paragraph bounds");
    h.drag(
        point(side_seg.left() + px(4.0), side_seg.center().y),
        point(side_seg.right() - px(4.0), side_seg.center().y),
    );

    assert!(h.bounds("selection-menu-quote").is_some());
    assert!(
        h.bounds("selection-menu-ask-in-side").is_none(),
        "SideChatPane transcript selection menu must not show a redundant Side Question button"
    );

    // 9. Blocking modal suppresses both shortcuts, and custom keybinding override takes effect.
    let was_open_before_modal = store.read_with(h.visual_cx, |s, _| {
        s.is_right_panel_open(&main_chat.chat_id)
    });
    overlays.update(h.visual_cx, |o, cx| o.open_settings(cx));
    h.park();

    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        was_open_before_modal,
        "secondary-shift-b must be ignored while a blocking modal is open"
    );

    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.park();

    store.update(h.visual_cx, |store, cx| {
        store.set_keybinding(
            ACTION_NAV_TOGGLE_RIGHT_SIDEBAR,
            Some("secondary-alt-b".to_string()),
            cx,
        );
    });

    h.park();

    let updated_label = h.visual_cx.update(|_, cx| {
        shortcut_display_label(ACTION_NAV_TOGGLE_RIGHT_SIDEBAR, cx)
            .expect("overridden right sidebar shortcut label")
    });

    if cfg!(target_os = "macos") {
        assert!(updated_label.contains('⌥') && updated_label.contains('⌘'));
    } else {
        assert_eq!(updated_label.as_ref(), "Ctrl+Alt+B");
    }

    // Old default chord no longer toggles; new custom chord toggles cleanly.
    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        was_open_before_modal
    );

    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-alt-b"));
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_open(&main_chat.chat_id)),
        !was_open_before_modal,
        "custom keybinding override for nav.toggleRightSidebar must toggle the right sidebar"
    );
}

#[gpui::test]
async fn side_chat_up_down_recalls_prompt_history_and_restores_draft(cx: &mut TestAppContext) {
    let main_chat_id = ChatId::from("chat-side-history-main");
    let side_chat_id = ChatId::from("chat-side-history-side");

    // Seed workspace, main chat, and side chat transcript in SQLite before mounting MainView so
    // SideChatPane deterministically hydrates its history from SQLite on open.
    let mut h = AppTestHarness::builder()
        .seed_db(|db, root| {
            let root_path = root.to_string_lossy().to_string();
            let ws =
                test_workspace_config("ws-side-history", "SideHistoryWS", root_path.clone(), 1_000);
            db.upsert_workspace(&ws, None)?;

            let main_chat = ChatRecord {
                updated_at_ms: 1_500,
                last_activity_at_ms: Some(1_500),
                ..test_chat_record(
                    "chat-side-history-main",
                    &ws.id,
                    ProviderType::Claude,
                    root_path.clone(),
                    "Main Chat",
                    1_000,
                )
            };
            db.upsert_chat(&main_chat)?;

            let side_chat = ChatRecord {
                chat_type: ChatType::Side,
                parent_chat_id: Some(main_chat.chat_id.clone()),
                created_at_ms: 1_100,
                updated_at_ms: 2_000,
                last_activity_at_ms: Some(2_000),
                ..test_chat_record(
                    "chat-side-history-side",
                    &ws.id,
                    ProviderType::Claude,
                    root_path,
                    "Side",
                    1_100,
                )
            };
            db.upsert_chat(&side_chat)?;

            db.append_transcript_items(
                &side_chat.chat_id,
                0,
                &[
                    user_msg_at("side-u1", 1, "side first", 1_000),
                    user_msg_at("side-u2", 2, "side second", 2_000),
                ],
            )
        })
        .mount(cx);

    let store = h.store();
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&main_chat_id, cx);
        store.set_right_panel_open(&main_chat_id, true, cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.right_panel_state(&main_chat_id).hydrated)
        })
        .await,
        "right panel side chats must hydrate from SQLite"
    );

    store.update(h.visual_cx, |store, cx| {
        store.open_side_chat_tab(&main_chat_id, &side_chat_id, cx);
    });
    h.park();
    let right_sidebar = h.right_sidebar();

    assert!(
        pump_until(h.visual_cx, |vcx| {
            right_sidebar.read_with(vcx, |panel, cx| {
                panel
                    .active_side_chat_pane()
                    .is_some_and(|pane| pane.read(cx).prompt_history_len_for_test() == 2)
            })
        })
        .await,
        "SideChatPane prompt history should hydrate from SQLite transcript_items"
    );

    let side_input = right_sidebar.read_with(h.visual_cx, |panel, cx| {
        panel
            .active_side_chat_pane()
            .expect("active side chat pane")
            .read(cx)
            .input_view()
            .clone()
    });

    side_input.update_in(h.visual_cx, |input, window, cx| {
        input.set_text("side draft", window, cx);
        window.focus(&Focusable::focus_handle(input, cx), cx);
    });
    h.park();

    for (key, expected) in [
        ("up", "side second"),
        ("up", "side first"),
        ("down", "side second"),
        ("down", "side draft"),
    ] {
        h.visual_cx.simulate_keystrokes(key);
        h.park();
        assert_eq!(
            side_input.read_with(h.visual_cx, |i, _| i.text().to_string()),
            expected
        );
    }
}

#[gpui::test]
async fn right_panel_wide_ratio_persistence_maximize_restore_left_inset_and_chat_width_sync(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().disk_db().mount_ready(cx).await;

    // Resize the test window to a wide 1920px desktop viewport to verify removing 720px / 55% caps.
    h.visual_cx.simulate_resize(size(px(1920.0), px(900.0)));
    h.park();
    let store = h.store();

    let (_ws, main_chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-right-panel-wide-test"),
        Some("WidePanel"),
        None,
        Some("Wide Chat"),
    );

    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        store.set_right_panel_open(&main_chat.chat_id, true, cx);
    });

    let _side = h
        .create_side_chat(&main_chat.chat_id, Some("Wide Side"))
        .await;

    let sidebar = h.sidebar();
    let sidebar_renders_before = sidebar.read_with(h.visual_cx, |s, _| s.render_count());

    // 1. Real pointer drag on the split handle widens the right panel past both old 720px and
    //    55% window caps, persists ratio bps without truncation, and causes zero SidebarView redraws.
    let initial_pane_bounds = h
        .bounds("right-sidebar-pane")
        .expect("initial right-sidebar-pane bounds");
    let split_center = point(
        initial_pane_bounds.origin.x - px(INSET_MARGIN * 0.5),
        initial_pane_bounds.center().y,
    );
    let drag_target = point(split_center.x - px(520.0), split_center.y);

    h.visual_cx
        .simulate_mouse_move(split_center, None, Modifiers::none());
    h.drag(split_center, drag_target);

    let right_pane_bounds = h
        .bounds("right-sidebar-pane")
        .expect("right-sidebar-pane bounds after drag");
    let right_width_px = f32::from(right_pane_bounds.size.width);

    assert!(
        right_width_px > 1056.0,
        "dragging split handle on 1920px window must exceed old 55% (1056px) and 720px caps, got {right_width_px}"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "dragging right panel must not redraw SidebarView"
    );

    h.runtime.flush_db().await;

    let persisted_bps = h
        .rehydrate_from_disk()
        .persisted_app_state
        .desktop_ui
        .right_panel_width_bps
        .expect("persisted ratio bps");

    assert!(
        persisted_bps > 6500,
        "persisted ratio bps must reflect wide drag (>65%), got {persisted_bps}"
    );

    // Double-clicking the split handle resets back to the default ratio.
    let dragged_split_center = point(
        right_pane_bounds.origin.x - px(INSET_MARGIN * 0.5),
        right_pane_bounds.center().y,
    );
    h.visual_cx
        .simulate_mouse_move(dragged_split_center, None, Modifiers::none());

    h.visual_cx.simulate_event(MouseDownEvent {
        position: dragged_split_center,
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });

    h.visual_cx.simulate_event(MouseUpEvent {
        position: dragged_split_center,
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
    });

    h.park();

    assert!(
        (store.read_with(h.visual_cx, |s, _| s
            .right_panel_sizing()
            .ratio()
            .expect("ratio after reset"))
            - RIGHT_PANEL_DEFAULT_RATIO)
            .abs()
            < 0.001,
        "double-clicking split handle must reset ratio to default"
    );

    // Commit a wide 75% ratio to exercise maximize/restore width restoration.
    store.update(h.visual_cx, |s, cx| {
        s.commit_right_panel_ratio(0.75, Some(1240.0), cx);
    });
    h.park();
    let right_pane_bounds = h
        .bounds("right-sidebar-pane")
        .expect("right-sidebar-pane bounds at 75%");
    let right_width_px = f32::from(right_pane_bounds.size.width);
    assert!(
        right_width_px > 1056.0,
        "75% ratio on 1920px window must exceed old caps, got {right_width_px}"
    );

    // 2. SideChatPane follows the global ChatWidthPreference setting and updates live.
    let right_sidebar = h.right_sidebar();

    let side_chat_view = right_sidebar
        .read_with(h.visual_cx, |panel, cx| {
            panel
                .active_side_chat_pane()
                .map(|pane| pane.read(cx).chat_view().clone())
        })
        .expect("active side chat view");

    let initial_pref = store.read_with(h.visual_cx, |s, _| s.preferences().chat_width);
    assert_eq!(
        side_chat_view.read_with(h.visual_cx, |v, _| v.chat_width()),
        initial_pref
    );

    for width in [ChatWidthPreference::Full, ChatWidthPreference::Comfortable] {
        store.update(h.visual_cx, |s, cx| {
            s.update_prefs(|p| p.chat_width = Some(width), cx);
        });
        h.park();
        assert_eq!(
            side_chat_view.read_with(h.visual_cx, |v, _| v.chat_width()),
            width
        );
    }

    // 3. Clicking the top-right maximize button expands right sidebar across WorkspaceView,
    //    hides the main topbar header, and causes zero SidebarView redraws.
    let sidebar_renders_before_max = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    h.click("right-sidebar-maximize-btn");

    assert!(
        store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_maximized(&main_chat.chat_id)),
        "clicking maximize button must maximize right panel"
    );
    assert!(
        h.bounds("topbar-main-header").is_none(),
        "main topbar header must unmount while right panel is maximized"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before_max,
        "maximizing right panel must not redraw SidebarView"
    );

    let maximized_bounds = h
        .bounds("right-sidebar-pane")
        .expect("maximized right-sidebar-pane bounds");

    assert!(
        f32::from(maximized_bounds.size.width) > right_width_px + 250.0,
        "maximized right panel must expand over main column (before={right_width_px}, after={})",
        f32::from(maximized_bounds.size.width)
    );

    // 4. Collapsing the left sidebar while maximized must keep the tab strip clear of the
    //    floating top-left cluster (no overlap).
    store.update(h.visual_cx, |s, cx| s.toggle_sidebar(cx));
    h.park();
    let left_cluster = h
        .bounds("topbar-left-cluster")
        .expect("topbar-left-cluster bounds");
    let left_inset = h
        .bounds("right-sidebar-left-inset")
        .expect("right-sidebar-left-inset bounds");

    assert!(
        f32::from(left_inset.right()) >= f32::from(left_cluster.right()),
        "maximized right-sidebar left inset ({}) must clear floating topbar-left-cluster ({})",
        f32::from(left_inset.right()),
        f32::from(left_cluster.right())
    );

    // Re-open left sidebar before testing restore.
    store.update(h.visual_cx, |s, cx| s.toggle_sidebar(cx));
    h.park();

    // 5. Clicking the maximize/restore button again restores the prior 75% split and main column.
    let sidebar_renders_before_restore = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    h.click("right-sidebar-maximize-btn");

    assert!(
        !store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_maximized(&main_chat.chat_id)),
        "clicking restore button must unmaximize right panel"
    );
    assert!(
        h.bounds("topbar-main-header").is_some(),
        "main topbar header must reappear after restore"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before_restore,
        "restoring right panel must not redraw SidebarView"
    );

    let restored_bounds = h
        .bounds("right-sidebar-pane")
        .expect("restored right-sidebar-pane bounds");

    assert!(
        (f32::from(restored_bounds.size.width) - right_width_px).abs() < 2.0,
        "restored width ({}) must match prior split width ({right_width_px})",
        f32::from(restored_bounds.size.width)
    );

    // 6. FocusOrQuoteComposer while maximized automatically restores the split so the main
    //    composer becomes visible again.
    store.update(h.visual_cx, |s, cx| {
        s.set_right_panel_maximized(&main_chat.chat_id, true, cx);
    });
    h.park();
    assert!(store.read_with(h.visual_cx, |s, _| {
        s.is_right_panel_maximized(&main_chat.chat_id)
    }));

    h.view.update_in(h.visual_cx, |main_view, window, cx| {
        main_view.workspace_view().update(cx, |workspace, cx| {
            workspace.focus_or_quote_composer(window, cx);
        });
    });

    h.park();

    assert!(
        !store.read_with(h.visual_cx, |s, _| s
            .is_right_panel_maximized(&main_chat.chat_id)),
        "focusing main composer while maximized must auto-restore right panel"
    );
    assert!(h.bounds("topbar-main-header").is_some());

    // 7. Closing the right panel while maximized via topbar toggle resets maximized state.
    store.update(h.visual_cx, |s, cx| {
        s.set_right_panel_maximized(&main_chat.chat_id, true, cx);
    });
    h.park();
    h.click("topbar-toggle-right-sidebar");

    assert!(!store.read_with(h.visual_cx, |s, _| {
        s.is_right_panel_open(&main_chat.chat_id)
    }));
    assert!(!store.read_with(h.visual_cx, |s, _| {
        s.is_right_panel_maximized(&main_chat.chat_id)
    }));
}

#[gpui::test]
async fn right_sidebar_tab_strip_scrolls_horizontally_on_wheel_keeps_pill_width_and_reveals_active_tab(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();

    let (_ws, main_chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-right-tabs-scroll-test"),
        Some("TabsScroll"),
        None,
        Some("Main Chat"),
    );

    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        store.set_right_panel_open(&main_chat.chat_id, true, cx);
    });

    let mut side_ids = Vec::new();

    for idx in 1..=7 {
        let entry = h
            .create_side_chat(&main_chat.chat_id, Some(&format!("Side Tab {idx}")))
            .await;
        side_ids.push(entry.chat_id);
    }

    let sidebar = h.sidebar();
    let right_sidebar = h.right_sidebar();
    let tabs_handle = right_sidebar.read_with(h.visual_cx, |p, _| p.tabs_scroll_handle_for_test());

    let tabs_viewport_bounds = h
        .bounds("right-sidebar-tabs-scroll")
        .expect("right-sidebar-tabs-scroll bounds");
    let max_x = f32::from(tabs_handle.max_offset().x);
    assert!(
        max_x > 100.0,
        "7 side tabs must overflow horizontally instead of shrinking to fit, got max_offset.x = {max_x}"
    );

    // 1. Every tab pill retains minimum readable width (flex_shrink_0 + min_w).
    for id in &side_ids {
        if let Some(bounds) = h.bounds(&format!("right-sidebar-tab-{}", id.as_str())) {
            assert!(
                f32::from(bounds.size.width) >= 75.5,
                "tab pill must not shrink below min readable width, got {}",
                f32::from(bounds.size.width)
            );
        }
    }

    // 2. Newly created 7th tab is automatically scrolled into view at the far right.
    let offset_at_end = f32::from(tabs_handle.offset().x);
    assert!(
        offset_at_end < -50.0,
        "creating overflowing 7th tab must auto-scroll right, got offset.x = {offset_at_end}"
    );
    let last_bounds = h
        .bounds(&format!("right-sidebar-tab-{}", side_ids[6].as_str()))
        .expect("active 7th tab bounds");

    assert!(
        f32::from(last_bounds.right()) <= f32::from(tabs_viewport_bounds.right()) + 1.5,
        "active 7th tab right ({}) must be visible within viewport right ({})",
        f32::from(last_bounds.right()),
        f32::from(tabs_viewport_bounds.right())
    );
    assert!(
        h.bounds("right-sidebar-tabs-fade-left").is_some(),
        "left edge fade must show when scrolled right"
    );
    assert!(
        h.bounds("right-sidebar-tabs-fade-right").is_none(),
        "right edge fade must hide at the far right end"
    );

    // 3. Plain vertical mouse wheel (without Shift) scrolls the tab strip horizontally with
    //    zero SidebarView redraws.
    let sidebar_renders_before = sidebar.read_with(h.visual_cx, |s, _| s.render_count());

    let wheel_tabs = |visual_cx: &mut VisualTestContext, delta: ScrollDelta| {
        visual_cx.simulate_event(ScrollEvent {
            position: tabs_viewport_bounds.center(),
            delta,
            modifiers: Modifiers::none(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::default(),
        });

        visual_cx.run_until_parked();
    };

    wheel_tabs(h.visual_cx, ScrollDelta::Lines(point(0.0, 3.0)));
    let offset_after_wheel_up = f32::from(tabs_handle.offset().x);
    assert!(
        offset_after_wheel_up > offset_at_end + 40.0,
        "vertical wheel up without Shift must scroll tab strip left (before={offset_at_end}, after={offset_after_wheel_up})"
    );
    assert!(
        h.bounds("right-sidebar-tabs-fade-right").is_some(),
        "right edge fade must appear once scrolled away from the right edge"
    );

    wheel_tabs(h.visual_cx, ScrollDelta::Lines(point(0.0, -3.0)));
    let offset_after_wheel_down = f32::from(tabs_handle.offset().x);
    assert!(
        offset_after_wheel_down < offset_after_wheel_up - 40.0,
        "vertical wheel down without Shift must scroll tab strip right (before={offset_after_wheel_up}, after={offset_after_wheel_down})"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        sidebar_renders_before,
        "wheel-scrolling right sidebar tabs must not redraw SidebarView"
    );

    // 4. Native horizontal scroll (trackpad swipe / Shift+wheel) continues to work cleanly.
    wheel_tabs(h.visual_cx, ScrollDelta::Pixels(point(px(60.0), px(0.0))));
    let offset_after_native_hscroll = f32::from(tabs_handle.offset().x);
    assert!(
        offset_after_native_hscroll > offset_after_wheel_down + 20.0,
        "native horizontal scroll must still move tab strip (before={offset_after_wheel_down}, after={offset_after_native_hscroll})"
    );

    // 5. Selecting the off-screen first tab auto-scrolls it back into view, and reopening a
    //    hidden tab from history auto-scrolls it into view too.
    store.update(h.visual_cx, |s, cx| {
        s.select_right_panel_tab(
            &main_chat.chat_id,
            AuxTabId::SideChat(side_ids[0].clone()),
            cx,
        );
    });

    h.park();

    assert!(
        f32::from(tabs_handle.offset().x).abs() < 1.5,
        "selecting first tab must scroll back to left edge, got offset.x = {}",
        f32::from(tabs_handle.offset().x)
    );
    assert!(
        h.bounds("right-sidebar-tabs-fade-left").is_none(),
        "left edge fade must hide at left edge"
    );
    assert!(
        h.bounds("right-sidebar-tabs-fade-right").is_some(),
        "right edge fade must show at left edge when overflowing"
    );

    store.update(h.visual_cx, |s, cx| {
        s.close_right_panel_tab(
            &main_chat.chat_id,
            &AuxTabId::SideChat(side_ids[6].clone()),
            cx,
        );
        s.open_side_chat_tab(&main_chat.chat_id, &side_ids[6], cx);
    });

    h.park();

    assert!(
        f32::from(tabs_handle.offset().x) < -50.0,
        "reopening a hidden tab at the end must auto-scroll it into view, got offset.x = {}",
        f32::from(tabs_handle.offset().x)
    );
}
