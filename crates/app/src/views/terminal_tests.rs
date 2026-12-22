use std::fs;
use std::thread::sleep;
use std::time::{Duration, Instant};

use gpui::{Entity, Focusable, Modifiers, MouseButton, TestAppContext, VisualTestContext};
use gpui_tokio::Tokio;
use nmd_base::FieldPatch;
use nmd_base::id::{TerminalId, TerminalProfileId};
use nmd_chat_ui::ChatViewEvent;
use nmd_protocol::terminal::{
    TerminalPreferencesPatch, TerminalProfile, TerminalProfileIcon, TerminalProfileSource,
};
use nmd_storage::records::TerminalPlacement;
use nmd_terminal::{MockPty, MockPtyController, PtySize, SessionConfig, TerminalSession};
use nmd_terminal_ui::{TerminalPane, TerminalPaneEvent, create_wake_hook};
use serde_json::{Value, from_str};
use tempfile::TempDir;

use super::MainView;
use super::settings_dialog::SettingsSection;
use super::test_support::{click_debug, init_test_app as init_terminal_test_app, mount_main_view};
use crate::app_runtime::AppRuntime;
use crate::app_state::{TerminalRuntimeState, WorkspaceTabRef};

fn attach_mock_terminal(
    view: &Entity<MainView>,
    terminal_id: TerminalId,
    visual_cx: &mut VisualTestContext,
) -> (Entity<TerminalPane>, MockPtyController, TerminalSession) {
    let (pty, controller) = MockPty::pair();
    let (wake_hook, wake_signal, wake_rx) = create_wake_hook();

    let session_cfg = SessionConfig {
        size: PtySize {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        },
        command_blocks: true,
        shell_integration: false,
        wake: Some(wake_hook),
        ..SessionConfig::default()
    };

    let (pane, session) = view.update(visual_cx, |main_view, cx| {
        let handle = Tokio::handle(cx);

        let _registry = main_view
            .state()
            .read(cx)
            .runtime()
            .ensure_terminal_registry(cx);

        let (session, events) =
            TerminalSession::from_pty(&handle, pty, session_cfg).expect("mock terminal session");

        let pane = main_view.workspace_view().update(cx, |workspace_view, cx| {
            workspace_view
                .attach_test_terminal_session(
                    terminal_id,
                    session.clone(),
                    events,
                    Some((wake_signal, wake_rx)),
                    cx,
                )
                .expect("attach mock terminal")
        });

        (pane, session)
    });

    visual_cx.run_until_parked();

    (pane, controller, session)
}

fn wait_for_screen_text(
    session: &TerminalSession,
    needle: &str,
    visual_cx: &mut VisualTestContext,
) {
    let deadline = Instant::now() + Duration::from_secs(3);

    while Instant::now() < deadline {
        visual_cx.run_until_parked();

        if session.latest_frame().plain_text().contains(needle) {
            return;
        }

        sleep(Duration::from_millis(10));
    }

    visual_cx.run_until_parked();

    assert!(
        session.latest_frame().plain_text().contains(needle),
        "timed out waiting for terminal text containing {needle:?}; got: {:?}",
        session.latest_frame().plain_text()
    );
}

#[gpui::test]
async fn terminal_drawer_and_tab_output_isolates_shell_and_chat_renders(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let drawer_id = view.update(visual_cx, |main_view, cx| {
        let store = main_view.state().clone();

        let ws = store
            .update(cx, |store, cx| {
                store.add_workspace(
                    workspace_dir.to_string_lossy().into_owned(),
                    Some("Repo".to_string()),
                    cx,
                )
            })
            .expect("add workspace");

        let chat = store
            .update(cx, |store, cx| {
                store.create_chat(Some(ws.id), None, None, cx)
            })
            .expect("create chat");

        let drawer = store
            .update(cx, |store, cx| {
                store.open_or_create_chat_drawer(&chat.chat_id, cx)
            })
            .expect("open chat drawer");

        drawer.id
    });

    let (_pane, controller, session) = attach_mock_terminal(&view, drawer_id.clone(), visual_cx);

    visual_cx.run_until_parked();

    let (chat_before, composer_before, status_before, sidebar_before, topbar_before) = view
        .read_with(visual_cx, |main_view, cx| {
            let ws_view = main_view.workspace_view().read(cx);

            let chat_renders = ws_view
                .active_chat_view()
                .expect("active chat view")
                .read(cx)
                .render_count();

            (
                chat_renders,
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
                main_view.sidebar_render_count(cx),
                main_view.topbar_render_count(cx),
            )
        });

    for idx in 0..40 {
        controller.push_output(format!("drawer output burst line {idx}\r\n").as_bytes());
    }

    wait_for_screen_text(&session, "drawer output burst line 39", visual_cx);

    visual_cx.run_until_parked();

    let (chat_after, composer_after, status_after, sidebar_after, topbar_after, drawer_renders) =
        view.read_with(visual_cx, |main_view, cx| {
            let ws_view = main_view.workspace_view().read(cx);

            let chat_renders = ws_view
                .active_chat_view()
                .expect("active chat view")
                .read(cx)
                .render_count();

            (
                chat_renders,
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
                main_view.sidebar_render_count(cx),
                main_view.topbar_render_count(cx),
                ws_view.terminal_drawer_pane().read(cx).render_count(),
            )
        });

    assert!(drawer_renders >= 1, "TerminalDrawerPane must have mounted");
    assert_eq!(
        chat_after - chat_before,
        0,
        "ChatView must not re-render on PTY output"
    );
    assert_eq!(
        composer_after - composer_before,
        0,
        "ComposerView must not re-render on PTY output"
    );
    assert_eq!(
        status_after - status_before,
        0,
        "StatusBar must not re-render on PTY output"
    );
    assert_eq!(
        sidebar_after - sidebar_before,
        0,
        "SidebarView must not re-render on PTY output"
    );
    assert_eq!(
        topbar_after - topbar_before,
        0,
        "TopbarView must not re-render on PTY output"
    );

    // Promote to standalone tab and confirm high-frequency output stays isolated.
    view.update(visual_cx, |main_view, cx| {
        main_view.state().update(cx, |store, cx| {
            store
                .promote_terminal_drawer_to_tab(&drawer_id, cx)
                .expect("promote drawer")
        });
    });

    visual_cx.run_until_parked();

    let (sidebar_tab_before, topbar_tab_before) = view.read_with(visual_cx, |main_view, cx| {
        (
            main_view.sidebar_render_count(cx),
            main_view.topbar_render_count(cx),
        )
    });

    for idx in 0..40 {
        controller.push_output(format!("tab output burst line {idx}\r\n").as_bytes());
    }

    wait_for_screen_text(&session, "tab output burst line 39", visual_cx);

    visual_cx.run_until_parked();

    let (sidebar_tab_after, topbar_tab_after) = view.read_with(visual_cx, |main_view, cx| {
        (
            main_view.sidebar_render_count(cx),
            main_view.topbar_render_count(cx),
        )
    });

    assert_eq!(sidebar_tab_after - sidebar_tab_before, 0);
    assert_eq!(topbar_tab_after - topbar_tab_before, 0);
}

#[gpui::test]
async fn promote_drawer_to_tab_preserves_live_pty_and_scrollback_without_restart(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let drawer_id = view.update(visual_cx, |main_view, cx| {
        let store = main_view.state().clone();

        let ws = store
            .update(cx, |store, cx| {
                store.add_workspace(
                    workspace_dir.to_string_lossy().into_owned(),
                    Some("Repo".to_string()),
                    cx,
                )
            })
            .expect("add workspace");

        let chat = store
            .update(cx, |store, cx| {
                store.create_chat(Some(ws.id), None, None, cx)
            })
            .expect("create chat");

        store
            .update(cx, |store, cx| {
                store.open_or_create_chat_drawer(&chat.chat_id, cx)
            })
            .expect("open drawer")
            .id
    });

    let (pane_before, controller, session) =
        attach_mock_terminal(&view, drawer_id.clone(), visual_cx);

    controller.push_output(b"PROMOTE_MARKER_12345\r\n");

    wait_for_screen_text(&session, "PROMOTE_MARKER_12345", visual_cx);

    let promoted = view.update(visual_cx, |main_view, cx| {
        main_view
            .state()
            .update(cx, |store, cx| {
                store.promote_terminal_drawer_to_tab(&drawer_id, cx)
            })
            .expect("promote")
    });

    assert!(promoted);

    visual_cx.run_until_parked();

    let (pane_after, placement, active_terminal_id) = view.read_with(visual_cx, |main_view, cx| {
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
async fn reset_chat_rebinds_live_terminal_drawer_without_restart(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (old_chat_id, drawer_id) = view.update(visual_cx, |main_view, cx| {
        let store = main_view.state().clone();

        let ws = store
            .update(cx, |store, cx| {
                store.add_workspace(
                    workspace_dir.to_string_lossy().into_owned(),
                    Some("Repo".to_string()),
                    cx,
                )
            })
            .expect("add workspace");

        let chat = store
            .update(cx, |store, cx| {
                store.create_chat(Some(ws.id), None, None, cx)
            })
            .expect("create chat");

        let drawer = store
            .update(cx, |store, cx| {
                store.open_or_create_chat_drawer(&chat.chat_id, cx)
            })
            .expect("open drawer");

        (chat.chat_id, drawer.id)
    });

    let (pane_before, controller, session) =
        attach_mock_terminal(&view, drawer_id.clone(), visual_cx);

    controller.push_output(b"KEEP_ALIVE_RESET\r\n");

    wait_for_screen_text(&session, "KEEP_ALIVE_RESET", visual_cx);

    let new_chat = view.update(visual_cx, |main_view, cx| {
        main_view
            .state()
            .update(cx, |store, cx| store.reset_chat(&old_chat_id, cx))
            .expect("reset chat")
    });

    assert_ne!(new_chat.chat_id, old_chat_id);

    visual_cx.run_until_parked();

    let (rebound_drawer, pane_after) = view.read_with(visual_cx, |main_view, cx| {
        let store = main_view.state().read(cx);

        (
            store.chat_drawer(&new_chat.chat_id).cloned(),
            main_view
                .workspace_view()
                .read(cx)
                .hosted_terminal_pane(&drawer_id),
        )
    });

    let rebound = rebound_drawer.expect("drawer rebound to reset chat");

    assert_eq!(rebound.id, drawer_id);
    assert!(rebound.is_drawer_open());
    assert_eq!(
        pane_after.expect("pane preserved").entity_id(),
        pane_before.entity_id()
    );
    assert!(!controller.is_closed());
    assert!(
        session
            .latest_frame()
            .plain_text()
            .contains("KEEP_ALIVE_RESET")
    );
}

#[gpui::test]
async fn terminal_close_hibernate_guards_and_mixed_tab_navigation(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (ws_id, chat_id, term_id) = view.update(visual_cx, |main_view, cx| {
        let store = main_view.state().clone();

        let ws = store
            .update(cx, |store, cx| {
                store.add_workspace(
                    workspace_dir.to_string_lossy().into_owned(),
                    Some("Repo".to_string()),
                    cx,
                )
            })
            .expect("add workspace");

        let chat = store
            .update(cx, |store, cx| {
                store.create_chat(Some(ws.id.clone()), None, None, cx)
            })
            .expect("create chat");

        let term = store
            .update(cx, |store, cx| {
                store.create_terminal_tab(Some(ws.id.clone()), None, None, cx)
            })
            .expect("create terminal tab");

        (ws.id, chat.chat_id, term.id)
    });

    let (_pane, controller, _session) = attach_mock_terminal(&view, term_id.clone(), visual_cx);

    // Verify mixed tab order, cycling, index selection, and custom title reset on empty string.
    view.update(visual_cx, |main_view, cx| {
        main_view.state().update(cx, |store, cx| {
            let initial = store.workspace_tabs(&ws_id);

            assert_eq!(
                initial,
                vec![
                    WorkspaceTabRef::Terminal(term_id.clone()),
                    WorkspaceTabRef::Chat(chat_id.clone()),
                ]
            );

            store.reorder_workspace_tab(
                &ws_id,
                &WorkspaceTabRef::Chat(chat_id.clone()),
                &WorkspaceTabRef::Terminal(term_id.clone()),
                cx,
            );

            assert_eq!(
                store.workspace_tabs(&ws_id),
                vec![
                    WorkspaceTabRef::Chat(chat_id.clone()),
                    WorkspaceTabRef::Terminal(term_id.clone()),
                ]
            );

            store.select_workspace_tab_index(1, cx);

            assert_eq!(store.active_chat_id(), Some(&chat_id));

            store.cycle_workspace_tab(1, cx);

            assert_eq!(store.active_terminal_id(), Some(&term_id));

            store
                .rename_terminal(&term_id, Some("Build Server"), cx)
                .expect("rename");

            assert_eq!(
                store
                    .terminal_by_id(&term_id)
                    .and_then(|t| t.custom_title.as_deref()),
                Some("Build Server")
            );

            store
                .rename_terminal(&term_id, Some("   "), cx)
                .expect("clear rename");

            assert_eq!(
                store
                    .terminal_by_id(&term_id)
                    .and_then(|t| t.custom_title.as_deref()),
                None
            );

            store.set_terminal_busy(&term_id, true, cx);

            assert_eq!(store.busy_tab_count(), 1);
        });
    });

    // Closing a busy terminal opens a confirmation dialog instead of closing immediately.
    view.update_in(visual_cx, |main_view, window, cx| {
        main_view.request_close_active_tab(window, cx);
    });

    visual_cx.run_until_parked();

    let (confirm_open, still_present) = view.read_with(visual_cx, |main_view, cx| {
        (
            main_view.overlays().read(cx).has_blocking_modal(),
            main_view
                .state()
                .read(cx)
                .terminal_by_id(&term_id)
                .is_some(),
        )
    });

    assert!(confirm_open);
    assert!(still_present);

    // Hibernating tears down the PTY and marks the tab Hibernated; resuming restores Dormant.
    view.update(visual_cx, |main_view, cx| {
        main_view.state().update(cx, |store, cx| {
            store.hibernate_terminal(&term_id, cx);
        });
    });

    visual_cx.run_until_parked();

    let deadline = Instant::now() + Duration::from_secs(2);

    while !controller.is_closed() && Instant::now() < deadline {
        visual_cx.run_until_parked();

        sleep(Duration::from_millis(10));
    }

    assert!(controller.is_closed());

    let (is_hibernated, state, hosted_after_hib) = view.read_with(visual_cx, |main_view, cx| {
        let term = main_view
            .state()
            .read(cx)
            .terminal_by_id(&term_id)
            .expect("hibernated terminal remains in list");

        (
            term.hibernated,
            term.state,
            main_view
                .workspace_view()
                .read(cx)
                .hosted_terminal_pane(&term_id)
                .is_some(),
        )
    });

    assert!(is_hibernated);
    assert_eq!(state, TerminalRuntimeState::Hibernated);
    assert!(!hosted_after_hib);

    view.update(visual_cx, |main_view, cx| {
        main_view.state().update(cx, |store, cx| {
            store.resume_terminal(&term_id, cx);
        });
    });

    visual_cx.run_until_parked();

    let resumed_state = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .terminal_by_id(&term_id)
            .map(|t| (t.hibernated, t.state))
    });

    assert_eq!(resumed_state, Some((false, TerminalRuntimeState::Dormant)));
}

#[gpui::test]
async fn bidirectional_send_to_terminal_and_ask_agent_integration(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (chat_id, drawer_id) = view.update(visual_cx, |main_view, cx| {
        let store = main_view.state().clone();

        let ws = store
            .update(cx, |store, cx| {
                store.add_workspace(
                    workspace_dir.to_string_lossy().into_owned(),
                    Some("Repo".to_string()),
                    cx,
                )
            })
            .expect("add workspace");

        let chat = store
            .update(cx, |store, cx| {
                store.create_chat(Some(ws.id), None, None, cx)
            })
            .expect("create chat");

        let drawer = store
            .update(cx, |store, cx| {
                store.open_or_create_chat_drawer(&chat.chat_id, cx)
            })
            .expect("open drawer");

        (chat.chat_id, drawer.id)
    });

    let (pane, controller, _session) = attach_mock_terminal(&view, drawer_id.clone(), visual_cx);

    // Chat -> Terminal: SendToTerminal inserts command without executing it.
    view.update(visual_cx, |main_view, cx| {
        let chat_view = main_view
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view");

        chat_view.update(cx, |_pane, cx| {
            cx.emit(ChatViewEvent::SendToTerminal("cargo test --locked".into()));
        });
    });

    let deadline = Instant::now() + Duration::from_secs(2);

    while controller.written_input().is_empty() && Instant::now() < deadline {
        visual_cx.run_until_parked();

        sleep(Duration::from_millis(10));
    }

    let written = String::from_utf8_lossy(&controller.written_input()).into_owned();

    assert!(written.contains("cargo test --locked"), "got: {written:?}");
    assert!(!written.contains('\r') && !written.contains('\n'));

    // Terminal -> Agent: custom block action appends formatted Markdown to bound chat composer.
    pane.update(visual_cx, |_pane, cx| {
        cx.emit(TerminalPaneEvent::CustomBlockAction {
            action_id: super::terminal_panes::ASK_AGENT_BLOCK_ACTION_ID.into(),
            command: Some("git status".to_string()),
            cwd: Some("file:///C:/repo".to_string()),
            exit_code: Some(1),
            output: "fatal: ```not a git repo```".to_string(),
        });
    });

    visual_cx.run_until_parked();

    let draft = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .workspace_view()
            .read(cx)
            .composer_view()
            .read(cx)
            .draft_text_for_test(cx)
    });

    assert!(draft.contains("Command: `git status`"), "draft: {draft:?}");
    assert!(draft.contains("Directory: `C:/repo`"), "draft: {draft:?}");
    assert!(draft.contains("Exit code: `1`"), "draft: {draft:?}");
    assert!(draft.contains("````\nfatal: ```not a git repo```\n````"));

    // Promote terminal, hibernate the only chat, and verify AskAgent falls back to clipboard.
    view.update(visual_cx, |main_view, cx| {
        main_view.state().update(cx, |store, cx| {
            store
                .promote_terminal_drawer_to_tab(&drawer_id, cx)
                .expect("promote");

            store.hibernate_chat(&chat_id, cx);
        });
    });

    visual_cx.run_until_parked();

    pane.update(visual_cx, |_pane, cx| {
        cx.emit(TerminalPaneEvent::CustomBlockAction {
            action_id: super::terminal_panes::ASK_AGENT_BLOCK_ACTION_ID.into(),
            command: Some("echo hi".to_string()),
            cwd: None,
            exit_code: Some(0),
            output: "hi".to_string(),
        });
    });

    visual_cx.run_until_parked();

    let clip = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();

    assert!(clip.contains("Command: `echo hi`"), "clipboard: {clip:?}");
    assert!(clip.contains("```\nhi\n```"), "clipboard: {clip:?}");
}

#[gpui::test]
async fn terminal_settings_appearance_and_diagnostics_mount_and_persist(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let term_id = view.update(visual_cx, |main_view, cx| {
        let store = main_view.state().clone();

        let ws = store
            .update(cx, |store, cx| {
                store.add_workspace(
                    workspace_dir.to_string_lossy().into_owned(),
                    Some("Repo".to_string()),
                    cx,
                )
            })
            .expect("add workspace");

        store
            .update(cx, |store, cx| {
                store.create_terminal_tab(Some(ws.id), None, None, cx)
            })
            .expect("create terminal")
            .id
    });

    let (_pane, _controller, _session) = attach_mock_terminal(&view, term_id, visual_cx);

    // Deep-link to Terminal settings and verify Terminal, Appearance, and Diagnostics sections render.
    view.update(visual_cx, |main_view, cx| {
        main_view.overlays().update(cx, |overlays, cx| {
            overlays.open_terminal_settings(cx);
        });
    });

    visual_cx.run_until_parked();

    view.update(visual_cx, |main_view, cx| {
        main_view.settings_dialog().update(cx, |dialog, cx| {
            dialog.set_section_for_test(SettingsSection::Appearance, cx);
        });
    });

    visual_cx.run_until_parked();

    view.update(visual_cx, |main_view, cx| {
        main_view.settings_dialog().update(cx, |dialog, cx| {
            dialog.set_section_for_test(SettingsSection::Diagnostics, cx);
        });
    });

    visual_cx.run_until_parked();

    let (active_ptys, _blocks_bytes) = view.read_with(visual_cx, |main_view, cx| {
        main_view.state().read(cx).runtime().terminal_diagnostics()
    });

    assert_eq!(active_ptys, 1);
}

#[gpui::test]
async fn terminal_settings_scan_system_shells_runs_on_tokio_runtime(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let terminal_panel = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .settings_dialog()
            .read(cx)
            .terminal_panel_for_test()
            .clone()
    });

    terminal_panel.update(visual_cx, |panel, cx| {
        panel.scan_system_shells(cx);
    });

    let deadline = Instant::now() + Duration::from_secs(5);

    while Instant::now() < deadline {
        visual_cx.run_until_parked();

        let scanning = terminal_panel.read_with(visual_cx, |panel, _| panel.is_scanning_for_test());

        if !scanning {
            break;
        }

        sleep(Duration::from_millis(10));
    }

    visual_cx.run_until_parked();

    assert!(
        !terminal_panel.read_with(visual_cx, |panel, _| panel.is_scanning_for_test()),
        "scan_system_shells should finish cleanly on Tokio runtime"
    );

    let detected_count = view.read_with(visual_cx, |main_view, cx| {
        main_view.state().read(cx).merged_terminal_profiles().len()
    });

    assert!(
        detected_count > 0,
        "expected at least one detected shell profile"
    );
}

#[test]
fn terminal_locales_have_matching_keys_between_en_and_zh_cn() {
    let en: Value =
        from_str(include_str!("../../../../assets/locales/en.json")).expect("valid en.json");

    let zh: Value =
        from_str(include_str!("../../../../assets/locales/zh-CN.json")).expect("valid zh-CN.json");

    for section in ["terminal", "terminal_settings", "terminal_appearance"] {
        let en_keys: Vec<&str> = en[section]
            .as_object()
            .expect("en section object")
            .keys()
            .map(String::as_str)
            .collect();

        let zh_keys: Vec<&str> = zh[section]
            .as_object()
            .expect("zh section object")
            .keys()
            .map(String::as_str)
            .collect();

        assert_eq!(
            en_keys, zh_keys,
            "locale key mismatch in section {section:?}"
        );
    }
}

#[gpui::test]
async fn temporary_shell_workspace_shows_badge_activates_and_purges_on_cleanup(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let perm_dir = temp_dir.path().join("perm-repo");
    let temp_keep_dir = temp_dir.path().join("temp-keep");
    let temp_drop_dir = temp_dir.path().join("temp-drop");

    fs::create_dir_all(&perm_dir).expect("perm dir");
    fs::create_dir_all(&temp_keep_dir).expect("temp keep dir");
    fs::create_dir_all(&temp_drop_dir).expect("temp drop dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge.clone(), window, cx)
    });

    let (perm_ws, temp_keep_ws, temp_drop_ws) = view.update(visual_cx, |main_view, cx| {
        main_view.state().update(cx, |store, cx| {
            let perm = store
                .add_workspace(perm_dir.to_string_lossy().into_owned(), None, cx)
                .expect("permanent workspace");

            let keep = store
                .open_directory_from_shell(&temp_keep_dir, cx)
                .expect("temporary workspace to activate");

            let drop_ws = store
                .open_directory_from_shell(&temp_drop_dir, cx)
                .expect("temporary workspace to purge");

            store
                .create_terminal_tab(Some(drop_ws.id.clone()), None, None, cx)
                .expect("temporary terminal");

            (perm, keep, drop_ws)
        })
    });

    assert!(!perm_ws.temporary);
    assert!(temp_keep_ws.temporary);
    assert!(temp_drop_ws.temporary);

    visual_cx.run_until_parked();

    let keep_badge_sel: &'static str =
        Box::leak(format!("ws-temp-badge:{}", temp_keep_ws.id.as_str()).into_boxed_str());

    let perm_badge_sel: &'static str =
        Box::leak(format!("ws-temp-badge:{}", perm_ws.id.as_str()).into_boxed_str());

    let keep_header_sel: &'static str =
        Box::leak(format!("ws-header:{}", temp_keep_ws.id.as_str()).into_boxed_str());

    assert!(
        visual_cx.debug_bounds(keep_badge_sel).is_some(),
        "temporary workspace should render sidebar badge"
    );
    assert!(
        visual_cx.debug_bounds(perm_badge_sel).is_none(),
        "permanent workspace should not render temporary badge"
    );

    // Right-click the temporary workspace header and choose Activate.
    let header_bounds = visual_cx
        .debug_bounds(keep_header_sel)
        .expect("temp workspace header bounds");

    visual_cx.simulate_mouse_down(
        header_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    click_debug(visual_cx, "sidebar-ws-menu-activate");

    let keep_is_temp = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .workspaces()
            .iter()
            .find(|ws| ws.id == temp_keep_ws.id)
            .expect("activated workspace")
            .temporary
    });

    assert!(!keep_is_temp, "activated workspace must become permanent");
    assert!(
        visual_cx.debug_bounds(keep_badge_sel).is_none(),
        "temporary badge should disappear after Activate"
    );

    // Purging on exit or next startup removes remaining temporary workspaces and their tabs.
    let purge = bridge
        .cleanup_temporary_workspaces()
        .await
        .expect("purge temporary workspaces");

    assert_eq!(purge.workspace_ids, vec![temp_drop_ws.id.clone()]);
    assert_eq!(purge.terminal_ids.len(), 1);

    let hydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("re-hydrate state");

    let remaining_ids: Vec<_> = hydrated.workspaces.iter().map(|ws| ws.id.clone()).collect();

    assert!(remaining_ids.contains(&perm_ws.id));
    assert!(remaining_ids.contains(&temp_keep_ws.id));
    assert!(!remaining_ids.contains(&temp_drop_ws.id));
    assert!(hydrated.terminals.is_empty());
    assert_ne!(
        hydrated.persisted_app_state.desktop_ui.active_workspace_id,
        Some(temp_drop_ws.id)
    );
}

#[gpui::test]
async fn welcome_panel_shows_chat_and_terminal_split_menu_respecting_hidden_profiles(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("welcome-repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge.clone(), window, cx)
    });

    view.update(visual_cx, |main_view, cx| {
        main_view.state().update(cx, |store, cx| {
            let visible_default = TerminalProfile {
                id: TerminalProfileId::from("profile-pwsh"),
                name: "PowerShell".to_string(),
                command: "pwsh".to_string(),
                args: Vec::new(),
                env: Default::default(),
                starting_directory: None,
                icon: TerminalProfileIcon::Powershell,
                color_scheme_id: None,
                source: TerminalProfileSource::Custom,
                hidden: false,
            };

            let visible_bash = TerminalProfile {
                id: TerminalProfileId::from("profile-bash"),
                name: "Git Bash".to_string(),
                command: "bash".to_string(),
                args: Vec::new(),
                env: Default::default(),
                starting_directory: None,
                icon: TerminalProfileIcon::Bash,
                color_scheme_id: None,
                source: TerminalProfileSource::Custom,
                hidden: false,
            };

            let hidden_cmd = TerminalProfile {
                id: TerminalProfileId::from("profile-hidden"),
                name: "Hidden Shell".to_string(),
                command: "cmd".to_string(),
                args: Vec::new(),
                env: Default::default(),
                starting_directory: None,
                icon: TerminalProfileIcon::Cmd,
                color_scheme_id: None,
                source: TerminalProfileSource::Custom,
                hidden: true,
            };

            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    profiles: Some(vec![visible_default, visible_bash, hidden_cmd]),
                    default_profile_id: FieldPatch::Set(TerminalProfileId::from("profile-pwsh")),
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );

            store
                .open_directory_from_shell(&workspace_dir, cx)
                .expect("open temp workspace");
        });
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("welcome-start-chat").is_some(),
        "New Chat button should render on welcome panel"
    );
    assert!(
        visual_cx.debug_bounds("welcome-start-terminal").is_some(),
        "New Terminal main button should render on welcome panel"
    );

    let dropdown_trigger = visual_cx
        .debug_bounds("welcome-terminal-profiles-trigger")
        .expect("New Terminal dropdown trigger should render");

    visual_cx.simulate_mouse_down(
        dropdown_trigger.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("welcome-terminal-profile:profile-pwsh")
            .is_some(),
        "visible default profile should appear in dropdown"
    );
    assert!(
        visual_cx
            .debug_bounds("welcome-terminal-profile:profile-bash")
            .is_some(),
        "visible secondary profile should appear in dropdown"
    );
    assert!(
        visual_cx
            .debug_bounds("welcome-terminal-profile:profile-hidden")
            .is_none(),
        "hidden profile must be excluded from dropdown"
    );

    click_debug(visual_cx, "welcome-manage-terminal-profiles");

    let settings_open = view.read_with(visual_cx, |main_view, cx| {
        main_view.overlays().read(cx).is_settings_open()
    });

    assert!(
        settings_open,
        "clicking Manage Terminal Profiles should open Settings"
    );

    // Close settings and verify clicking the main New Terminal button opens the default profile.
    view.update(visual_cx, |main_view, cx| {
        main_view.overlays().update(cx, |overlays, cx| {
            overlays.close_non_onboarding_modals(cx);
        });
    });

    visual_cx.run_until_parked();

    click_debug(visual_cx, "welcome-start-terminal");

    let launched_profile = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .active_terminal()
            .and_then(|term| term.profile_id.clone())
    });

    assert_eq!(
        launched_profile,
        Some(TerminalProfileId::from("profile-pwsh")),
        "clicking New Terminal should launch the default profile"
    );
}

#[gpui::test]
async fn find_in_chat_shortcut_does_not_intercept_terminal_focus(cx: &mut TestAppContext) {
    use gpui::Focusable;

    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let drawer_id = view.update(visual_cx, |main_view, cx| {
        let store = main_view.state().clone();

        let ws = store
            .update(cx, |store, cx| {
                store.add_workspace(
                    workspace_dir.to_string_lossy().into_owned(),
                    Some("TermFindRepo".to_string()),
                    cx,
                )
            })
            .expect("add workspace");

        let chat = store
            .update(cx, |store, cx| {
                store.create_chat(Some(ws.id), None, None, cx)
            })
            .expect("create chat");

        store
            .update(cx, |store, cx| {
                store.open_or_create_chat_drawer(&chat.chat_id, cx)
            })
            .expect("open chat drawer")
            .id
    });

    let (terminal_pane, _controller, _session) =
        attach_mock_terminal(&view, drawer_id.clone(), visual_cx);

    visual_cx.run_until_parked();

    let (main_chat_view, composer_focus, terminal_focus) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view
                .active_chat_view_for_test()
                .expect("active chat view"),
            ws_view.composer_focus_handle(cx),
            terminal_pane.read(cx).focus_handle(cx),
        )
    });

    visual_cx.update(|window, cx| {
        window.focus(&terminal_focus, cx);
    });

    visual_cx.run_until_parked();

    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == gpui::OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    assert!(
        !main_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must not intercept keystrokes while Terminal context is focused"
    );

    // Returning focus to the chat composer restores normal FindInChat behavior.
    visual_cx.update(|window, cx| {
        window.focus(&composer_focus, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    assert!(
        main_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must open the main chat FindBar once focus leaves Terminal"
    );
}

#[gpui::test]
async fn terminal_drawer_toggle_animates_with_spring_snaps_on_chat_switch_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("repo");

    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                workspace_dir.to_string_lossy().into_owned(),
                Some("DrawerAnim".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat A".to_string()), cx)
            .expect("chat_a");

        let chat_b = store
            .create_chat(Some(ws.id), None, Some("Chat B".to_string()), cx)
            .expect("chat_b");

        store.select_chat(&chat_a.chat_id, cx);

        (chat_a, chat_b)
    });

    visual_cx.run_until_parked();

    let closed_initial = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("initial drawer wrapper")
            .size
            .height,
    );

    assert!(closed_initial <= 0.5);

    // 1. Opening drawer on current chat animates smoothly open.
    let drawer_id = store
        .update(visual_cx, |store, cx| {
            store.open_or_create_chat_drawer(&chat_a.chat_id, cx)
        })
        .expect("open drawer")
        .id;

    let (_pane, _controller, _session) = attach_mock_terminal(&view, drawer_id, visual_cx);

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let open_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        open_callbacks > 0,
        "opening terminal drawer should schedule spring frames"
    );

    let mid_open_height = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("mid-open drawer wrapper")
            .size
            .height,
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled drawer open spring must not schedule idle frames"
    );

    let full_open_height = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("settled open drawer wrapper")
            .size
            .height,
    );

    assert!(
        mid_open_height > 5.0 && mid_open_height < full_open_height - 5.0,
        "drawer should animate smoothly mid-open, got {mid_open_height} (target {full_open_height})"
    );

    // 2. Live height drag snaps immediately without scheduling spring frames.
    store.update(visual_cx, |store, cx| {
        store.set_terminal_drawer_height_live(300, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "live drawer resize must snap without animation frames"
    );

    let resized_height = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("resized drawer wrapper")
            .size
            .height,
    );

    assert!(resized_height >= 300.0);

    // 3. Switching to Chat B (closed drawer) snaps immediately with zero frames.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "switching chats must snap drawer without scheduling frames"
    );

    let snapped_closed = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("snapped closed drawer wrapper")
            .size
            .height,
    );

    assert!(snapped_closed <= 0.5);

    // Switch back to Chat A -> snaps open immediately.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    let snapped_open = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("snapped open drawer wrapper")
            .size
            .height,
    );

    assert!((snapped_open - resized_height).abs() < 1.0);

    // 4. Minimizing drawer animates smoothly back to 0px and settles cleanly.
    store.update(visual_cx, |store, cx| {
        store.minimize_chat_drawer(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let close_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(close_callbacks > 0);

    let mid_close_height = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("mid-close drawer wrapper")
            .size
            .height,
    );

    assert!(
        mid_close_height > 5.0 && mid_close_height < resized_height - 5.0,
        "drawer should animate smoothly mid-close, got {mid_close_height} (from {resized_height})"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    let settled_closed = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("settled closed drawer wrapper")
            .size
            .height,
    );

    assert!(settled_closed <= 0.5);

    // 5. Under reduce_motion, reopening snaps immediately with zero frames.
    store.update(visual_cx, |store, cx| {
        store.set_reduce_motion(true, cx);

        let _ = store.toggle_chat_drawer(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must skip drawer animation frames"
    );

    let reduced_height = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("reduced motion reopened drawer wrapper")
            .size
            .height,
    );

    assert!((reduced_height - resized_height).abs() < 1.0);
}

#[gpui::test]
async fn terminal_drawer_keeps_ctrl_e_and_focus_when_right_sidebar_shortcuts_trigger(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (chat, drawer_term) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-term-side-shortcut".to_string(),
                Some("TermSide".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat = store
            .create_chat(Some(ws.id), None, Some("Chat".to_string()), cx)
            .expect("create chat");

        let drawer = store
            .toggle_chat_drawer(&chat.chat_id, cx)
            .expect("open chat drawer");

        (chat, drawer)
    });

    visual_cx.run_until_parked();

    let (pane, controller, _session) =
        attach_mock_terminal(&view, drawer_term.id.clone(), visual_cx);

    let term_focus = pane.read_with(visual_cx, |p, cx| p.focus_handle(cx));

    visual_cx.update(|window, cx| {
        window.focus(&term_focus, cx);
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.update(|window, _| term_focus.is_focused(window)));

    // 1. Pressing secondary-e inside a focused Terminal must NOT open the right sidebar
    //    (Workspace && !Terminal context preserves Ctrl+E end-of-line in shells).
    let mod_prefix = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-e"));
    visual_cx.run_until_parked();

    assert!(
        !store.read_with(visual_cx, |s, _| s.is_right_panel_open(&chat.chat_id)),
        "secondary-e inside Terminal must not hijack keybinding to open right sidebar"
    );
    assert!(
        visual_cx.update(|window, _| term_focus.is_focused(window)),
        "terminal drawer must keep focus after secondary-e"
    );

    if !cfg!(target_os = "macos") {
        let deadline = Instant::now() + Duration::from_secs(2);

        while controller.written_input().is_empty() && Instant::now() < deadline {
            visual_cx.run_until_parked();

            sleep(Duration::from_millis(10));
        }

        let pty_bytes = controller.written_input();

        assert!(
            pty_bytes.contains(&0x05),
            "Ctrl+E on Windows/Linux must still reach the PTY as 0x05: got {pty_bytes:?}"
        );
    }

    // 2. If the right sidebar is open while focus is in the terminal drawer, closing the right
    //    sidebar via secondary-shift-b must NOT steal focus away from the terminal drawer.
    store.update(visual_cx, |store, cx| {
        store.set_right_panel_open(&chat.chat_id, true, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        window.focus(&term_focus, cx);
    });

    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    visual_cx.run_until_parked();

    assert!(
        !store.read_with(visual_cx, |s, _| s.is_right_panel_open(&chat.chat_id)),
        "secondary-shift-b must still close the right sidebar"
    );
    assert!(
        visual_cx.update(|window, _| term_focus.is_focused(window)),
        "closing right sidebar while terminal drawer is focused must preserve terminal drawer focus"
    );
}

fn wait_until_condition(
    visual_cx: &mut VisualTestContext,
    mut predicate: impl FnMut(&mut VisualTestContext) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);

    while Instant::now() < deadline {
        visual_cx.run_until_parked();

        if predicate(visual_cx) {
            return true;
        }

        sleep(Duration::from_millis(10));
    }

    visual_cx.run_until_parked();

    predicate(visual_cx)
}

#[gpui::test]
async fn terminal_drawer_auto_closes_and_releases_memory_on_clean_exit(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (chat, drawer_term) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-term-clean-exit".to_string(),
                Some("CleanExit".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat = store
            .create_chat(Some(ws.id), None, Some("Chat".to_string()), cx)
            .expect("create chat");

        let drawer = store
            .toggle_chat_drawer(&chat.chat_id, cx)
            .expect("open chat drawer");

        (chat, drawer)
    });

    visual_cx.run_until_parked();

    let (pane, controller, session) =
        attach_mock_terminal(&view, drawer_term.id.clone(), visual_cx);

    controller.push_output(b"shell ready\r\n");

    wait_for_screen_text(&session, "shell ready", visual_cx);

    let term_focus = pane.read_with(visual_cx, |p, cx| p.focus_handle(cx));

    visual_cx.update(|window, cx| {
        window.focus(&term_focus, cx);
    });

    visual_cx.run_until_parked();

    assert!(visual_cx.update(|window, _| term_focus.is_focused(window)));

    let weak_pane = pane.downgrade();

    drop(pane);
    drop(session);

    // Simulate normal shell exit (e.g. user typed `exit`, status 0).
    controller.exit(Some(0));

    assert!(
        wait_until_condition(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.terminal_by_id(&drawer_term.id).is_none())
        }),
        "drawer terminal must be removed from AppState after clean exit (code 0)"
    );

    // Let the collapse spring settle so GPUI drops any cached drawer view elements.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |s, _| {
            s.runtime()
                .terminal_registry()
                .and_then(|r| r.get(&drawer_term.id))
                .is_none()
        }),
        "clean exit must remove session from TerminalRuntimeRegistry"
    );

    let workspace_view = view.read_with(visual_cx, |v, _| v.workspace_view().clone());

    assert!(
        workspace_view.read_with(visual_cx, |w, _| {
            w.hosted_terminal_pane(&drawer_term.id).is_none()
        }),
        "clean exit must drop HostedTerminal from WorkspaceView"
    );

    assert!(
        weak_pane.upgrade().is_none(),
        "clean exit must release the final strong reference to TerminalPane"
    );

    let settled_height = f32::from(
        visual_cx
            .debug_bounds("terminal-drawer-animated-wrapper")
            .expect("collapsed drawer wrapper")
            .size
            .height,
    );

    assert!(
        settled_height <= 0.5,
        "drawer wrapper must collapse to 0px after clean exit, got {settled_height}"
    );

    let composer_focus = workspace_view.read_with(visual_cx, |w, cx| w.composer_focus_handle(cx));

    assert!(
        visual_cx.update(|window, _| composer_focus.is_focused(window)),
        "focus must return to the chat composer when the focused terminal drawer auto-closes"
    );

    // Reopening after auto-close must create a fresh drawer cleanly.
    let reopened = store
        .update(visual_cx, |store, cx| {
            store.toggle_chat_drawer(&chat.chat_id, cx)
        })
        .expect("reopen drawer");

    assert_ne!(reopened.id, drawer_term.id);
    assert!(reopened.is_drawer_open());
}

#[gpui::test]
async fn terminal_drawer_stays_open_on_abnormal_exit_and_standalone_tab_stays_open_on_clean_exit(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let workspace_view = view.read_with(visual_cx, |v, _| v.workspace_view().clone());

    let ws = store
        .update(visual_cx, |store, cx| {
            store.add_workspace(
                "/tmp/nmd-term-abnormal-exit".to_string(),
                Some("AbnormalExit".to_string()),
                cx,
            )
        })
        .expect("add workspace");

    // 1. Crash exit code (Windows NTSTATUS 0xC0000005 / access violation) keeps drawer open.
    let (chat_crash, drawer_crash) = store.update(visual_cx, |store, cx| {
        let chat = store
            .create_chat(Some(ws.id.clone()), None, Some("CrashChat".to_string()), cx)
            .expect("create crash chat");

        let drawer = store
            .toggle_chat_drawer(&chat.chat_id, cx)
            .expect("open crash drawer");

        (chat, drawer)
    });

    visual_cx.run_until_parked();

    let (_pane_crash, ctrl_crash, _session_crash) =
        attach_mock_terminal(&view, drawer_crash.id.clone(), visual_cx);

    let crash_code = -1_073_741_819; // 0xC0000005

    ctrl_crash.exit(Some(crash_code));

    assert!(
        wait_until_condition(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.terminal_by_id(&drawer_crash.id)
                    .is_some_and(|t| t.state == TerminalRuntimeState::Exited(Some(crash_code)))
            })
        }),
        "crash exit must record Exited(Some(crash_code)) without closing drawer"
    );

    let crash_summary = store
        .read_with(visual_cx, |s, _| {
            s.terminal_by_id(&drawer_crash.id).cloned()
        })
        .expect("crash drawer must remain in AppState");

    assert!(crash_summary.is_drawer_open());
    assert_eq!(crash_summary.drawer_chat_id(), Some(&chat_crash.chat_id));
    assert!(
        workspace_view.read_with(visual_cx, |w, _| {
            w.hosted_terminal_pane(&drawer_crash.id).is_some()
        }),
        "crashed drawer pane must remain hosted so the user can inspect output"
    );

    // 2. Non-zero exit (code 1) and unknown exit status (`None`) also keep the drawer open.
    for (label, exit_code) in [("ErrChat", Some(1)), ("UnknownChat", None)] {
        let drawer = store.update(visual_cx, |store, cx| {
            let chat = store
                .create_chat(Some(ws.id.clone()), None, Some(label.to_string()), cx)
                .expect("create chat");

            store
                .toggle_chat_drawer(&chat.chat_id, cx)
                .expect("open drawer")
        });

        visual_cx.run_until_parked();

        let (_pane, ctrl, _session) = attach_mock_terminal(&view, drawer.id.clone(), visual_cx);

        ctrl.exit(exit_code);

        assert!(
            wait_until_condition(visual_cx, |vcx| {
                store.read_with(vcx, |s, _| {
                    s.terminal_by_id(&drawer.id)
                        .is_some_and(|t| t.state == TerminalRuntimeState::Exited(exit_code))
                })
            }),
            "drawer must stay open with Exited({exit_code:?}) for {label}"
        );

        assert!(
            store
                .read_with(visual_cx, |s, _| s.terminal_by_id(&drawer.id).cloned())
                .is_some_and(|summary| summary.is_drawer_open()),
            "drawer must remain open on abnormal exit ({exit_code:?})"
        );
    }

    // 3. Standalone workspace terminal tabs must NOT auto-close even on exit code 0.
    let tab = store
        .update(visual_cx, |store, cx| {
            store.create_terminal_tab(Some(ws.id.clone()), None, None, cx)
        })
        .expect("create standalone terminal tab");

    visual_cx.run_until_parked();

    let (_tab_pane, tab_ctrl, _tab_session) =
        attach_mock_terminal(&view, tab.id.clone(), visual_cx);

    tab_ctrl.exit(Some(0));

    assert!(
        wait_until_condition(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.terminal_by_id(&tab.id)
                    .is_some_and(|t| t.state == TerminalRuntimeState::Exited(Some(0)))
            })
        }),
        "standalone terminal tab must stay open with Exited(Some(0))"
    );

    assert!(
        workspace_view.read_with(visual_cx, |w, _| w.hosted_terminal_pane(&tab.id).is_some()),
        "standalone terminal tab pane must remain hosted after exit 0"
    );
}

#[gpui::test]
async fn minimized_and_background_terminal_drawers_release_memory_on_clean_exit(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_terminal_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let workspace_view = view.read_with(visual_cx, |v, _| v.workspace_view().clone());

    let (chat_a, chat_b, drawer_a) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-term-bg-exit".to_string(),
                Some("BgExit".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat A".to_string()), cx)
            .expect("create chat A");

        let chat_b = store
            .create_chat(Some(ws.id), None, Some("Chat B".to_string()), cx)
            .expect("create chat B");

        store.select_chat(&chat_a.chat_id, cx);

        let drawer_a = store
            .toggle_chat_drawer(&chat_a.chat_id, cx)
            .expect("open drawer A");

        (chat_a, chat_b, drawer_a)
    });

    visual_cx.run_until_parked();

    // 1. Clean exit while minimized on the active chat releases TerminalPane even if collapse kept it mounted.
    let (pane_min, ctrl_min, session_min) =
        attach_mock_terminal(&view, drawer_a.id.clone(), visual_cx);

    let weak_min = pane_min.downgrade();

    drop(pane_min);
    drop(session_min);

    store.update(visual_cx, |store, cx| {
        store.minimize_chat_drawer(&chat_a.chat_id, cx);
    });

    visual_cx.run_until_parked();

    ctrl_min.exit(Some(0));

    assert!(
        wait_until_condition(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.terminal_by_id(&drawer_a.id).is_none())
        }),
        "minimized drawer must be removed on clean exit"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        weak_min.upgrade().is_none(),
        "minimized drawer TerminalPane must be dropped after clean exit"
    );

    // 2. Clean exit on a background chat's drawer releases memory without disturbing the active chat's focus.
    let drawer_bg = store
        .update(visual_cx, |store, cx| {
            store.toggle_chat_drawer(&chat_a.chat_id, cx)
        })
        .expect("reopen drawer A");

    visual_cx.run_until_parked();

    let (pane_bg, ctrl_bg, session_bg) =
        attach_mock_terminal(&view, drawer_bg.id.clone(), visual_cx);

    let weak_bg = pane_bg.downgrade();

    drop(pane_bg);
    drop(session_bg);

    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });

    visual_cx.run_until_parked();

    let composer_focus = workspace_view.read_with(visual_cx, |w, cx| w.composer_focus_handle(cx));

    visual_cx.update(|window, cx| {
        window.focus(&composer_focus, cx);
    });

    visual_cx.run_until_parked();

    ctrl_bg.exit(Some(0));

    assert!(
        wait_until_condition(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.terminal_by_id(&drawer_bg.id).is_none())
        }),
        "background chat drawer must be removed on clean exit"
    );

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        weak_bg.upgrade().is_none(),
        "background chat drawer TerminalPane must be dropped after clean exit"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id),
        "active chat must remain unchanged when a background drawer auto-closes"
    );
    assert!(
        visual_cx.update(|window, _| composer_focus.is_focused(window)),
        "active chat composer focus must stay intact"
    );
}
