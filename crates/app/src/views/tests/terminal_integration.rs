use std::fs;
use std::path::Path;
use std::time::Duration;

use gpui::{Focusable, TestAppContext};
use nmd_storage::records::{TerminalPlacement, WorkspaceConfig};

use super::super::test_support::AppTestHarness;
use crate::app_state::ChatSummary;

fn create_repo_workspace_and_chat(
    h: &mut AppTestHarness<'_>,
    ws_name: &str,
) -> (WorkspaceConfig, ChatSummary) {
    let workspace_dir = h.temp_dir.path().join("repo");
    fs::create_dir_all(&workspace_dir).expect("workspace dir");
    h.create_workspace_and_chat(&workspace_dir, Some(ws_name), None, None)
}

#[gpui::test]
async fn promote_drawer_to_tab_preserves_live_pty_and_scrollback_without_restart(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::disk(cx);
    let (_ws, chat) = create_repo_workspace_and_chat(&mut h, "Repo");
    let (drawer_id, pane_before, controller, session) =
        h.open_chat_drawer_with_mock_pty(&chat.chat_id);
    controller.push_output(b"PROMOTE_MARKER_12345\r\n");
    h.wait_for_terminal_text(&session, "PROMOTE_MARKER_12345");

    let store = h.store();

    let promoted = store.update(h.visual_cx, |store, cx| {
        store
            .promote_terminal_drawer_to_tab(&drawer_id, cx)
            .expect("promote")
    });
    assert!(promoted);
    h.park();

    let (pane_after, placement, active_terminal_id) =
        h.view.read_with(h.visual_cx, |main_view, cx| {
            let store = main_view.state().read(cx);
            let term = store.terminal_by_id(&drawer_id).expect("promoted terminal");

            (
                main_view
                    .workspace_view()
                    .read(cx)
                    .hosted_terminal_pane(&drawer_id)
                    .expect("hosted pane after promote"),
                term.placement.clone(),
                store.active_terminal_id().cloned(),
            )
        });

    assert_eq!(pane_before.entity_id(), pane_after.entity_id());
    assert!(!controller.is_closed());
    assert_eq!(placement, TerminalPlacement::WorkspaceTab);
    assert_eq!(active_terminal_id.as_ref(), Some(&drawer_id));
    assert!(
        session
            .latest_frame()
            .plain_text()
            .contains("PROMOTE_MARKER_12345")
    );
}

#[gpui::test]
async fn terminal_drawer_auto_closes_and_releases_memory_on_clean_exit(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);

    let (_ws, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-term-clean-exit"),
        Some("CleanExit"),
        None,
        Some("Chat"),
    );

    let store = h.store();

    let drawer_term = store
        .update(h.visual_cx, |store, cx| {
            store.toggle_chat_drawer(&chat.chat_id, cx)
        })
        .expect("open chat drawer");

    h.park();
    let (pane, controller, session) = h.attach_mock_terminal(drawer_term.id.clone());
    controller.push_output(b"shell ready\r\n");
    h.wait_for_terminal_text(&session, "shell ready");
    let term_focus = pane.read_with(h.visual_cx, |p, cx| p.focus_handle(cx));
    h.visual_cx.update(|window, cx| {
        window.focus(&term_focus, cx);
    });
    h.park();

    assert!(
        h.visual_cx
            .update(|window, _| term_focus.is_focused(window))
    );

    let weak_pane = pane.downgrade();
    drop(pane);
    drop(session);

    // Simulate normal shell exit (e.g. user typed `exit`, status 0).
    controller.exit(Some(0));

    assert!(
        h.wait_sync(Duration::from_secs(3), |vcx| {
            store.read_with(vcx, |s, _| s.terminal_by_id(&drawer_term.id).is_none())
        }),
        "drawer terminal must be removed from AppState after clean exit (code 0)"
    );

    // Let the collapse spring settle so GPUI drops any cached drawer view elements.
    let _ = h.step_frame(600);
    let _ = h.step_frame(0);

    assert!(
        h.runtime
            .terminal_registry()
            .and_then(|r| r.get(&drawer_term.id))
            .is_none(),
        "clean exit must remove session from TerminalRuntimeRegistry"
    );

    let workspace_view = h
        .view
        .read_with(h.visual_cx, |v, _| v.workspace_view().clone());

    assert!(
        workspace_view.read_with(h.visual_cx, |w, _| {
            w.hosted_terminal_pane(&drawer_term.id).is_none()
        }),
        "clean exit must drop HostedTerminal from WorkspaceView"
    );

    assert!(
        weak_pane.upgrade().is_none(),
        "clean exit must release the final strong reference to TerminalPane"
    );

    let settled_height = f32::from(
        h.bounds("terminal-drawer-animated-wrapper")
            .expect("collapsed drawer wrapper")
            .size
            .height,
    );

    assert!(
        settled_height <= 0.5,
        "drawer wrapper must collapse to 0px after clean exit, got {settled_height}"
    );
    let composer_focus = workspace_view.read_with(h.visual_cx, |w, cx| w.composer_focus_handle(cx));

    assert!(
        h.visual_cx
            .update(|window, _| composer_focus.is_focused(window)),
        "focus must return to the chat composer when the focused terminal drawer auto-closes"
    );

    // Reopening after auto-close must create a fresh drawer cleanly.
    let reopened = store
        .update(h.visual_cx, |store, cx| {
            store.toggle_chat_drawer(&chat.chat_id, cx)
        })
        .expect("reopen drawer");
    assert_ne!(reopened.id, drawer_term.id);
    assert!(reopened.is_drawer_open());
}

#[gpui::test]
async fn closing_terminal_drawer_button_does_not_reenter_workspace_view(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let (_ws, chat) = create_repo_workspace_and_chat(&mut h, "DrawerCloseRepo");
    let store = h.store();

    store.update(h.visual_cx, |store, cx| {
        store.update_prefs(
            |p| {
                p.confirm_before_close_tab = Some(false);
                p.reduce_motion = Some(true);
            },
            cx,
        );
    });

    let (drawer_id, _pane, _controller, _session) = h.open_chat_drawer_with_mock_pty(&chat.chat_id);
    h.park();

    assert!(store.read_with(h.visual_cx, |s, _| s.terminal_by_id(&drawer_id).is_some()));

    h.click("terminal-drawer-close");

    assert!(
        !h.overlays()
            .read_with(h.visual_cx, |o, _| o.is_confirm_open()),
        "idle drawer close with confirm disabled must execute directly without prompting"
    );
    assert!(
        store.read_with(h.visual_cx, |s, _| s.terminal_by_id(&drawer_id).is_none()),
        "clicking drawer close button must close the drawer without re-entrantly updating WorkspaceView"
    );
}
