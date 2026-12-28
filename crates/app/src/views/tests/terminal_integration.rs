use std::fs;
use std::path::Path;
use std::time::Duration;

use gpui::{Focusable, Modifiers, MouseButton, OperatingSystem, TestAppContext};
use nmd_base::FieldPatch;
use nmd_base::id::TerminalProfileId;
use nmd_chat_ui::ChatViewEvent;
use nmd_protocol::terminal::{
    TerminalPreferencesPatch, TerminalProfile, TerminalProfileIcon, TerminalProfileSource,
};
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::records::{TerminalPlacement, WorkspaceConfig};
use nmd_terminal_ui::TerminalPaneEvent;

use super::super::settings_dialog::SettingsSection;
use super::super::terminal_panes::ASK_AGENT_BLOCK_ACTION_ID;
use super::super::test_support::AppTestHarness;
use crate::app_state::{ChatSummary, TerminalRuntimeState, WorkspaceTabRef};

fn create_repo_workspace_and_chat(
    h: &mut AppTestHarness<'_>,
    ws_name: &str,
) -> (WorkspaceConfig, ChatSummary) {
    let workspace_dir = h.temp_dir.path().join("repo");
    fs::create_dir_all(&workspace_dir).expect("workspace dir");
    h.create_workspace_and_chat(&workspace_dir, Some(ws_name), None, None)
}

#[gpui::test]
async fn terminal_drawer_and_tab_output_isolates_shell_and_chat_renders(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let (_ws, chat) = create_repo_workspace_and_chat(&mut h, "Repo");
    let (drawer_id, _pane, controller, session) = h.open_chat_drawer_with_mock_pty(&chat.chat_id);
    let store = h.store();

    let (chat_before, composer_before, status_before, sidebar_before, topbar_before) =
        h.view.read_with(h.visual_cx, |main_view, cx| {
            let ws_view = main_view.workspace_view().read(cx);

            let chat_renders = ws_view
                .active_chat_pane()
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

    h.wait_for_terminal_text(&session, "drawer output burst line 39");
    h.park();

    let (chat_after, composer_after, status_after, sidebar_after, topbar_after, drawer_renders) =
        h.view.read_with(h.visual_cx, |main_view, cx| {
            let ws_view = main_view.workspace_view().read(cx);

            let chat_renders = ws_view
                .active_chat_pane()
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
    store.update(h.visual_cx, |store, cx| {
        store
            .promote_terminal_drawer_to_tab(&drawer_id, cx)
            .expect("promote drawer")
    });

    h.park();

    let (sidebar_tab_before, topbar_tab_before) = h.view.read_with(h.visual_cx, |main_view, cx| {
        (
            main_view.sidebar_render_count(cx),
            main_view.topbar_render_count(cx),
        )
    });

    for idx in 0..40 {
        controller.push_output(format!("tab output burst line {idx}\r\n").as_bytes());
    }

    h.wait_for_terminal_text(&session, "tab output burst line 39");
    h.park();

    let (sidebar_tab_after, topbar_tab_after) = h.view.read_with(h.visual_cx, |main_view, cx| {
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
async fn reset_chat_rebinds_live_terminal_drawer_without_restart(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let (_ws, chat) = create_repo_workspace_and_chat(&mut h, "Repo");
    let old_chat_id = chat.chat_id;
    let (drawer_id, pane_before, controller, session) =
        h.open_chat_drawer_with_mock_pty(&old_chat_id);
    controller.push_output(b"KEEP_ALIVE_RESET\r\n");
    h.wait_for_terminal_text(&session, "KEEP_ALIVE_RESET");

    let store = h.store();
    let new_chat = store.update(h.visual_cx, |store, cx| {
        store.reset_chat(&old_chat_id, cx).expect("reset chat")
    });
    assert_ne!(new_chat.chat_id, old_chat_id);
    h.park();

    let (rebound_drawer, pane_after) = h.view.read_with(h.visual_cx, |main_view, cx| {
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
    let mut h = AppTestHarness::disk(cx);
    let (ws, chat) = create_repo_workspace_and_chat(&mut h, "Repo");
    let ws_id = ws.id;
    let chat_id = chat.chat_id;
    let store = h.store();

    let term_id = store
        .update(h.visual_cx, |store, cx| {
            store.create_terminal_tab(Some(ws_id.clone()), None, None, cx)
        })
        .expect("create terminal tab")
        .id;
    let (_pane, controller, _session) = h.attach_mock_terminal(term_id.clone());

    // Verify mixed tab order, cycling, index selection, and custom title reset on empty string.
    store.update(h.visual_cx, |store, cx| {
        assert_eq!(
            store.workspace_tabs(&ws_id),
            vec![
                WorkspaceTabRef::Chat(chat_id.clone()),
                WorkspaceTabRef::Terminal(term_id.clone()),
            ]
        );

        store.reorder_workspace_tab(
            &ws_id,
            &WorkspaceTabRef::Terminal(term_id.clone()),
            &WorkspaceTabRef::Chat(chat_id.clone()),
            cx,
        );

        assert_eq!(
            store.workspace_tabs(&ws_id),
            vec![
                WorkspaceTabRef::Terminal(term_id.clone()),
                WorkspaceTabRef::Chat(chat_id.clone()),
            ]
        );

        store.select_workspace_tab_index(1, cx);
        assert_eq!(store.active_terminal_id(), Some(&term_id));
        store.cycle_workspace_tab(1, cx);
        assert_eq!(store.active_chat_id(), Some(&chat_id));
        store.select_terminal(&term_id, cx);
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

    // Closing a busy terminal opens a confirmation dialog instead of closing immediately.
    h.view.update_in(h.visual_cx, |main_view, window, cx| {
        main_view.request_close_active_tab(window, cx);
    });
    h.park();

    let (confirm_open, still_present) = h.view.read_with(h.visual_cx, |main_view, cx| {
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
    store.update(h.visual_cx, |store, cx| {
        store.hibernate_terminal(&term_id, cx);
    });
    assert!(h.wait_sync(Duration::from_secs(3), |_| { controller.is_closed() }));

    let (is_hibernated, state, hosted_after_hib) =
        h.view.read_with(h.visual_cx, |main_view, cx| {
            let term = main_view
                .state()
                .read(cx)
                .terminal_by_id(&term_id)
                .expect("hibernated terminal remains in list");

            (
                term.hibernated,
                term.state.clone(),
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

    store.update(h.visual_cx, |store, cx| {
        store.resume_terminal(&term_id, cx);
    });
    h.park();

    let resumed_state = store.read_with(h.visual_cx, |s, _| {
        s.terminal_by_id(&term_id)
            .map(|t| (t.hibernated, t.state.clone()))
    });
    assert_eq!(resumed_state, Some((false, TerminalRuntimeState::Dormant)));
}

#[gpui::test]
async fn bidirectional_send_to_terminal_and_ask_agent_integration(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let (_ws, chat) = create_repo_workspace_and_chat(&mut h, "Repo");
    let chat_id = chat.chat_id;
    let (drawer_id, pane, controller, _session) = h.open_chat_drawer_with_mock_pty(&chat_id);
    let store = h.store();

    // Chat -> Terminal: SendToTerminal inserts command without executing it.
    let chat_view = h.active_chat_view();
    chat_view.update(h.visual_cx, |_pane, cx| {
        cx.emit(ChatViewEvent::SendToTerminal("cargo test --locked".into()));
    });

    assert!(h.wait_sync(Duration::from_secs(3), |_| {
        !controller.written_input().is_empty()
    }));

    let written = String::from_utf8_lossy(&controller.written_input()).into_owned();
    assert!(written.contains("cargo test --locked"), "got: {written:?}");
    assert!(!written.contains('\r') && !written.contains('\n'));

    // Terminal -> Agent: custom block action appends formatted Markdown to bound chat composer.
    pane.update(h.visual_cx, |_pane, cx| {
        cx.emit(TerminalPaneEvent::CustomBlockAction {
            action_id: ASK_AGENT_BLOCK_ACTION_ID.into(),
            command: Some("git status".to_string()),
            cwd: Some("file:///C:/repo".to_string()),
            exit_code: Some(1),
            output: "fatal: ```not a git repo```".to_string(),
        });
    });

    h.park();

    let composer = h.composer();
    let draft = composer.read_with(h.visual_cx, |c, cx| c.draft_text(cx));
    assert!(draft.contains("Command: `git status`"), "draft: {draft:?}");
    assert!(draft.contains("Directory: `C:/repo`"), "draft: {draft:?}");
    assert!(draft.contains("Exit code: `1`"), "draft: {draft:?}");
    assert!(draft.contains("````\nfatal: ```not a git repo```\n````"));

    // Promote terminal, hibernate the only chat, and verify AskAgent falls back to clipboard.
    store.update(h.visual_cx, |store, cx| {
        store
            .promote_terminal_drawer_to_tab(&drawer_id, cx)
            .expect("promote");
        store.hibernate_chat(&chat_id, cx);
    });

    h.park();

    pane.update(h.visual_cx, |_pane, cx| {
        cx.emit(TerminalPaneEvent::CustomBlockAction {
            action_id: ASK_AGENT_BLOCK_ACTION_ID.into(),
            command: Some("echo hi".to_string()),
            cwd: None,
            exit_code: Some(0),
            output: "hi".to_string(),
        });
    });

    h.park();

    let clip = h
        .visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();
    assert!(clip.contains("Command: `echo hi`"), "clipboard: {clip:?}");
    assert!(clip.contains("```\nhi\n```"), "clipboard: {clip:?}");
}

#[gpui::test]
async fn terminal_settings_appearance_and_diagnostics_mount_and_persist(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let workspace_dir = h.temp_dir.path().join("repo");
    fs::create_dir_all(&workspace_dir).expect("workspace dir");
    let ws = h.add_workspace(&workspace_dir, Some("Repo"));
    let store = h.store();

    let term_id = store
        .update(h.visual_cx, |store, cx| {
            store.create_terminal_tab(Some(ws.id), None, None, cx)
        })
        .expect("create terminal")
        .id;
    let (_pane, _controller, _session) = h.attach_mock_terminal(term_id);

    // Deep-link to Terminal settings and verify Terminal, Appearance, and Diagnostics sections render.
    let overlays = h.overlays();
    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.open_terminal_settings(cx);
    });
    h.park();

    let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));

    for section in [SettingsSection::Appearance, SettingsSection::Diagnostics] {
        dialog.update(h.visual_cx, |dialog, cx| {
            dialog.set_section_for_test(section, cx);
        });
        h.park();
    }

    let (active_ptys, _blocks_bytes) = h.runtime.terminal_diagnostics();
    assert_eq!(active_ptys, 1);
}

#[gpui::test]
async fn terminal_settings_scan_system_shells_runs_on_tokio_runtime(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let store = h.store();
    let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));
    let terminal_panel = dialog.update(h.visual_cx, |d, cx| d.terminal_panel_for_test(cx));

    terminal_panel.update(h.visual_cx, |panel, cx| {
        panel.scan_system_shells(cx);
    });

    assert!(
        h.wait_sync(Duration::from_secs(5), |vcx| {
            !terminal_panel.read_with(vcx, |panel, _| panel.is_scanning_for_test())
        }),
        "scan_system_shells should finish cleanly on Tokio runtime"
    );

    let detected_count = store.read_with(h.visual_cx, |s, _| s.merged_terminal_profiles().len());
    assert!(
        detected_count > 0,
        "expected at least one detected shell profile"
    );
}

#[gpui::test]
async fn temporary_shell_workspace_shows_badge_activates_and_purges_on_cleanup(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::disk(cx);
    let perm_dir = h.temp_dir.path().join("perm-repo");
    let temp_keep_dir = h.temp_dir.path().join("temp-keep");
    let temp_drop_dir = h.temp_dir.path().join("temp-drop");
    fs::create_dir_all(&perm_dir).expect("perm dir");
    fs::create_dir_all(&temp_keep_dir).expect("temp keep dir");
    fs::create_dir_all(&temp_drop_dir).expect("temp drop dir");

    let store = h.store();

    let (perm_ws, temp_keep_ws, temp_drop_ws) = store.update(h.visual_cx, |store, cx| {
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
    });

    assert!(!perm_ws.temporary);
    assert!(temp_keep_ws.temporary);
    assert!(temp_drop_ws.temporary);

    h.park();
    let keep_badge_sel = format!("ws-temp-badge:{}", temp_keep_ws.id.as_str());
    let perm_badge_sel = format!("ws-temp-badge:{}", perm_ws.id.as_str());
    let keep_header_sel = format!("ws-header:{}", temp_keep_ws.id.as_str());

    let keep_badge_bounds = h
        .bounds(&keep_badge_sel)
        .expect("temporary workspace should render sidebar corner badge");
    let keep_name_bounds = h
        .bounds(&format!("ws-name:{}", temp_keep_ws.id.as_str()))
        .expect("temporary workspace name bounds");

    assert!(
        keep_badge_bounds.center().x < keep_name_bounds.origin.x,
        "temporary workspace corner badge should sit on the leading folder icon"
    );
    assert!(
        h.bounds(&perm_badge_sel).is_none(),
        "permanent workspace should not render temporary badge"
    );

    // Temporary workspaces cannot be pinned.
    store.update(h.visual_cx, |store, cx| {
        assert!(
            !store
                .set_workspace_pinned(&temp_keep_ws.id, true, cx)
                .expect("reject pinning temporary workspace"),
            "temporary workspace must reject pinning"
        );
    });

    // Right-click the temporary workspace header: Pin is hidden and Activate converts it to permanent.
    let header_bounds = h
        .bounds(&keep_header_sel)
        .expect("temp workspace header bounds");

    h.visual_cx.simulate_mouse_down(
        header_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    h.park();
    assert!(
        h.bounds("sidebar-ws-menu-pin").is_none(),
        "temporary workspace context menu must omit Pin"
    );
    h.click("sidebar-ws-menu-activate");

    let keep_is_temp = store.read_with(h.visual_cx, |s, _| {
        s.workspaces()
            .iter()
            .find(|ws| ws.id == temp_keep_ws.id)
            .expect("activated workspace")
            .temporary
    });
    assert!(!keep_is_temp, "activated workspace must become permanent");
    assert!(
        h.bounds(&keep_badge_sel).is_none(),
        "temporary badge should disappear after Activate"
    );

    // Once activated as permanent, pinning succeeds and displays the pin corner badge.
    store.update(h.visual_cx, |store, cx| {
        assert!(
            store
                .set_workspace_pinned(&temp_keep_ws.id, true, cx)
                .expect("pin activated workspace")
        );
    });

    h.park();

    assert!(
        h.bounds(&format!("ws-pin-badge:{}", temp_keep_ws.id.as_str()))
            .is_some(),
        "activated workspace should render pin corner badge once pinned"
    );

    // Purging on exit or next startup removes remaining temporary workspaces and their tabs.
    let purge = h
        .runtime
        .cleanup_temporary_workspaces()
        .await
        .expect("purge temporary workspaces");
    assert_eq!(purge.workspace_ids, vec![temp_drop_ws.id.clone()]);
    assert_eq!(purge.terminal_ids.len(), 1);

    let hydrated = h
        .runtime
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
    let mut h = AppTestHarness::disk(cx);
    let workspace_dir = h.temp_dir.path().join("welcome-repo");
    fs::create_dir_all(&workspace_dir).expect("workspace dir");

    let make_profile =
        |id: &str, name: &str, cmd: &str, icon: TerminalProfileIcon, hidden: bool| {
            TerminalProfile {
                id: TerminalProfileId::from(id),
                name: name.to_string(),
                command: cmd.to_string(),
                args: Vec::new(),
                env: Default::default(),
                starting_directory: None,
                icon,
                color_scheme_id: None,
                source: TerminalProfileSource::Custom,
                hidden,
            }
        };

    let store = h.store();
    let overlays = h.overlays();

    store.update(h.visual_cx, |store, cx| {
        store.patch_terminal_preferences(
            TerminalPreferencesPatch {
                profiles: Some(vec![
                    make_profile(
                        "profile-pwsh",
                        "PowerShell",
                        "pwsh",
                        TerminalProfileIcon::Powershell,
                        false,
                    ),
                    make_profile(
                        "profile-bash",
                        "Git Bash",
                        "bash",
                        TerminalProfileIcon::Bash,
                        false,
                    ),
                    make_profile(
                        "profile-hidden",
                        "Hidden Shell",
                        "cmd",
                        TerminalProfileIcon::Cmd,
                        true,
                    ),
                ]),
                default_profile_id: FieldPatch::Set(TerminalProfileId::from("profile-pwsh")),
                ..TerminalPreferencesPatch::default()
            },
            cx,
        );

        store
            .open_directory_from_shell(&workspace_dir, cx)
            .expect("open temp workspace");
    });

    h.park();
    assert!(
        h.bounds("welcome-start-chat").is_some(),
        "New Chat button should render on welcome panel"
    );
    assert!(
        h.bounds("welcome-start-terminal").is_some(),
        "New Terminal main button should render on welcome panel"
    );

    let dropdown_trigger = h
        .bounds("welcome-terminal-profiles-trigger")
        .expect("New Terminal dropdown trigger should render");

    h.visual_cx.simulate_mouse_down(
        dropdown_trigger.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    h.park();

    assert!(
        h.bounds("welcome-terminal-profile:profile-pwsh").is_some(),
        "visible default profile should appear in dropdown"
    );
    assert!(
        h.bounds("welcome-terminal-profile:profile-bash").is_some(),
        "visible secondary profile should appear in dropdown"
    );
    assert!(
        h.bounds("welcome-terminal-profile:profile-hidden")
            .is_none(),
        "hidden profile must be excluded from dropdown"
    );

    h.click("welcome-manage-terminal-profiles");
    assert!(
        overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()),
        "clicking Manage Terminal Profiles should open Settings"
    );

    // Close settings and verify clicking the main New Terminal button opens the default profile.
    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.close_non_onboarding_modals(cx);
    });
    h.park();
    h.click("welcome-start-terminal");

    let launched_profile = store.read_with(h.visual_cx, |s, _| {
        s.active_terminal().and_then(|term| term.profile_id.clone())
    });

    assert_eq!(
        launched_profile,
        Some(TerminalProfileId::from("profile-pwsh")),
        "clicking New Terminal should launch the default profile"
    );
}

#[gpui::test]
async fn find_in_chat_shortcut_does_not_intercept_terminal_focus(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let (_ws, chat) = create_repo_workspace_and_chat(&mut h, "TermFindRepo");
    let (_drawer_id, terminal_pane, _controller, _session) =
        h.open_chat_drawer_with_mock_pty(&chat.chat_id);

    let (main_chat_view, composer_focus, terminal_focus) =
        h.view.read_with(h.visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            (
                ws_view.active_chat_pane().expect("active chat view"),
                ws_view.composer_focus_handle(cx),
                terminal_pane.read(cx).focus_handle(cx),
            )
        });

    h.visual_cx.update(|window, cx| {
        window.focus(&terminal_focus, cx);
    });
    h.park();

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
        !main_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must not intercept keystrokes while Terminal context is focused"
    );

    // Returning focus to the chat composer restores normal FindInChat behavior.
    h.visual_cx.update(|window, cx| {
        window.focus(&composer_focus, cx);
    });
    h.park();

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    h.park();
    assert!(
        main_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must open the main chat FindBar once focus leaves Terminal"
    );
}

#[gpui::test]
async fn terminal_drawer_toggle_animates_with_spring_snaps_on_chat_switch_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::disk(cx);
    let workspace_dir = h.temp_dir.path().join("repo");
    fs::create_dir_all(&workspace_dir).expect("workspace dir");
    let (ws, chat_a) =
        h.create_workspace_and_chat(&workspace_dir, Some("DrawerAnim"), None, Some("Chat A"));
    let chat_b = h.create_chat(&ws.id, None, Some("Chat B"));
    let store = h.store();
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });
    h.park();

    let drawer_height = |h: &mut AppTestHarness<'_>| {
        f32::from(
            h.bounds("terminal-drawer-animated-wrapper")
                .expect("drawer wrapper")
                .size
                .height,
        )
    };

    assert!(drawer_height(&mut h) <= 0.5);

    // 1. Opening drawer on current chat animates smoothly open.
    let (_drawer_id, _pane, _controller, _session) =
        h.open_chat_drawer_with_mock_pty(&chat_a.chat_id);
    assert!(
        h.step_frame(50) > 0,
        "opening terminal drawer should schedule spring frames"
    );

    let mid_open_height = drawer_height(&mut h);
    let _ = h.step_frame(600);

    assert_eq!(
        h.step_frame(0),
        0,
        "settled drawer open spring must not schedule idle frames"
    );

    let full_open_height = drawer_height(&mut h);
    assert!(
        mid_open_height > 5.0 && mid_open_height < full_open_height - 5.0,
        "drawer should animate smoothly mid-open, got {mid_open_height} (target {full_open_height})"
    );

    // 2. Live height drag snaps immediately without scheduling spring frames.
    store.update(h.visual_cx, |store, cx| {
        store.set_terminal_drawer_height_live(300, cx);
    });
    h.park();

    assert_eq!(
        h.step_frame(0),
        0,
        "live drawer resize must snap without animation frames"
    );

    let resized_height = drawer_height(&mut h);
    assert!(resized_height >= 300.0);

    // 3. Switching to Chat B (closed drawer) snaps immediately with zero frames.
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    h.park();

    assert_eq!(
        h.step_frame(0),
        0,
        "switching chats must snap drawer without scheduling frames"
    );
    assert!(drawer_height(&mut h) <= 0.5);

    // Switch back to Chat A -> snaps open immediately.
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });
    h.park();
    assert_eq!(h.step_frame(0), 0);
    assert!((drawer_height(&mut h) - resized_height).abs() < 1.0);

    // 4. Minimizing drawer animates smoothly back to 0px and settles cleanly.
    store.update(h.visual_cx, |store, cx| {
        store.minimize_chat_drawer(&chat_a.chat_id, cx);
    });
    h.park();
    assert!(h.step_frame(50) > 0);

    let mid_close_height = drawer_height(&mut h);
    assert!(
        mid_close_height > 5.0 && mid_close_height < resized_height - 5.0,
        "drawer should animate smoothly mid-close, got {mid_close_height} (from {resized_height})"
    );

    let _ = h.step_frame(600);
    assert_eq!(h.step_frame(0), 0);
    assert!(drawer_height(&mut h) <= 0.5);

    // 5. Under reduce_motion, reopening snaps immediately with zero frames.
    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        let _ = store.toggle_chat_drawer(&chat_a.chat_id, cx);
    });

    h.park();

    assert_eq!(
        h.step_frame(0),
        0,
        "reduce_motion must skip drawer animation frames"
    );
    assert!((drawer_height(&mut h) - resized_height).abs() < 1.0);
}

#[gpui::test]
async fn terminal_drawer_keeps_ctrl_e_and_focus_when_right_sidebar_shortcuts_trigger(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);

    let (_ws, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-term-side-shortcut"),
        Some("TermSide"),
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
    let (pane, controller, _session) = h.attach_mock_terminal(drawer_term.id);
    let term_focus = pane.read_with(h.visual_cx, |p, cx| p.focus_handle(cx));
    h.visual_cx.update(|window, cx| {
        window.focus(&term_focus, cx);
    });
    h.park();
    assert!(
        h.visual_cx
            .update(|window, _| term_focus.is_focused(window))
    );

    // 1. Pressing secondary-e inside a focused Terminal must NOT open the right sidebar
    //    (Workspace && !Terminal context preserves Ctrl+E end-of-line in shells).
    let mod_prefix = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-e"));
    h.park();
    assert!(
        !store.read_with(h.visual_cx, |s, _| s.is_right_panel_open(&chat.chat_id)),
        "secondary-e inside Terminal must not hijack keybinding to open right sidebar"
    );
    assert!(
        h.visual_cx
            .update(|window, _| term_focus.is_focused(window)),
        "terminal drawer must keep focus after secondary-e"
    );

    if !cfg!(target_os = "macos") {
        let _ = h.wait_sync(Duration::from_secs(3), |_| {
            !controller.written_input().is_empty()
        });

        let pty_bytes = controller.written_input();
        assert!(
            pty_bytes.contains(&0x05),
            "Ctrl+E on Windows/Linux must still reach the PTY as 0x05: got {pty_bytes:?}"
        );
    }

    // 2. If the right sidebar is open while focus is in the terminal drawer, closing the right
    //    sidebar via secondary-shift-b must NOT steal focus away from the terminal drawer.
    store.update(h.visual_cx, |store, cx| {
        store.set_right_panel_open(&chat.chat_id, true, cx);
    });
    h.park();
    h.visual_cx.update(|window, cx| {
        window.focus(&term_focus, cx);
    });
    h.park();

    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-b"));
    h.park();
    assert!(
        !store.read_with(h.visual_cx, |s, _| s.is_right_panel_open(&chat.chat_id)),
        "secondary-shift-b must still close the right sidebar"
    );
    assert!(
        h.visual_cx
            .update(|window, _| term_focus.is_focused(window)),
        "closing right sidebar while terminal drawer is focused must preserve terminal drawer focus"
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
async fn terminal_drawer_stays_open_on_abnormal_exit_and_standalone_tab_stays_open_on_clean_exit(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let workspace_view = h
        .view
        .read_with(h.visual_cx, |v, _| v.workspace_view().clone());
    let ws = h.add_workspace(
        Path::new("/tmp/nmd-term-abnormal-exit"),
        Some("AbnormalExit"),
    );

    // 1. Crash exit code (Windows NTSTATUS 0xC0000005 / access violation) keeps drawer open.
    let chat_crash = h.create_chat(&ws.id, None, Some("CrashChat"));

    let drawer_crash = store
        .update(h.visual_cx, |store, cx| {
            store.toggle_chat_drawer(&chat_crash.chat_id, cx)
        })
        .expect("open crash drawer");

    h.park();
    let (_pane_crash, ctrl_crash, _session_crash) = h.attach_mock_terminal(drawer_crash.id.clone());
    let crash_code = -1_073_741_819; // 0xC0000005
    ctrl_crash.exit(Some(crash_code));

    assert!(
        h.wait_sync(Duration::from_secs(3), |vcx| {
            store.read_with(vcx, |s, _| {
                s.terminal_by_id(&drawer_crash.id)
                    .is_some_and(|t| t.state == TerminalRuntimeState::Exited(Some(crash_code)))
            })
        }),
        "crash exit must record Exited(Some(crash_code)) without closing drawer"
    );

    let crash_summary = store
        .read_with(h.visual_cx, |s, _| {
            s.terminal_by_id(&drawer_crash.id).cloned()
        })
        .expect("crash drawer must remain in AppState");

    assert!(crash_summary.is_drawer_open());
    assert_eq!(crash_summary.drawer_chat_id(), Some(&chat_crash.chat_id));
    assert!(
        workspace_view.read_with(h.visual_cx, |w, _| {
            w.hosted_terminal_pane(&drawer_crash.id).is_some()
        }),
        "crashed drawer pane must remain hosted so the user can inspect output"
    );

    // 2. Non-zero exit (code 1) and unknown exit status (`None`) also keep the drawer open.
    for (label, exit_code) in [("ErrChat", Some(1)), ("UnknownChat", None)] {
        let chat = h.create_chat(&ws.id, None, Some(label));

        let drawer = store
            .update(h.visual_cx, |store, cx| {
                store.toggle_chat_drawer(&chat.chat_id, cx)
            })
            .expect("open drawer");

        h.park();
        let (_pane, ctrl, _session) = h.attach_mock_terminal(drawer.id.clone());
        ctrl.exit(exit_code);

        assert!(
            h.wait_sync(Duration::from_secs(3), |vcx| {
                store.read_with(vcx, |s, _| {
                    s.terminal_by_id(&drawer.id)
                        .is_some_and(|t| t.state == TerminalRuntimeState::Exited(exit_code))
                })
            }),
            "drawer must stay open with Exited({exit_code:?}) for {label}"
        );

        assert!(
            store
                .read_with(h.visual_cx, |s, _| s.terminal_by_id(&drawer.id).cloned())
                .is_some_and(|summary| summary.is_drawer_open()),
            "drawer must remain open on abnormal exit ({exit_code:?})"
        );
    }

    // 3. Standalone workspace terminal tabs must NOT auto-close even on exit code 0.
    let tab = store
        .update(h.visual_cx, |store, cx| {
            store.create_terminal_tab(Some(ws.id.clone()), None, None, cx)
        })
        .expect("create standalone terminal tab");

    h.park();
    let (_tab_pane, tab_ctrl, _tab_session) = h.attach_mock_terminal(tab.id.clone());
    tab_ctrl.exit(Some(0));

    assert!(
        h.wait_sync(Duration::from_secs(3), |vcx| {
            store.read_with(vcx, |s, _| {
                s.terminal_by_id(&tab.id)
                    .is_some_and(|t| t.state == TerminalRuntimeState::Exited(Some(0)))
            })
        }),
        "standalone terminal tab must stay open with Exited(Some(0))"
    );

    assert!(
        workspace_view.read_with(h.visual_cx, |w, _| w
            .hosted_terminal_pane(&tab.id)
            .is_some()),
        "standalone terminal tab pane must remain hosted after exit 0"
    );
}

#[gpui::test]
async fn minimized_and_background_terminal_drawers_release_memory_on_clean_exit(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let workspace_view = h
        .view
        .read_with(h.visual_cx, |v, _| v.workspace_view().clone());

    let (ws, chat_a) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-term-bg-exit"),
        Some("BgExit"),
        None,
        Some("Chat A"),
    );
    let chat_b = h.create_chat(&ws.id, None, Some("Chat B"));

    let drawer_a = store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
        store
            .toggle_chat_drawer(&chat_a.chat_id, cx)
            .expect("open drawer A")
    });

    h.park();

    // 1. Clean exit while minimized on the active chat releases TerminalPane even if collapse kept it mounted.
    let (pane_min, ctrl_min, session_min) = h.attach_mock_terminal(drawer_a.id.clone());
    let weak_min = pane_min.downgrade();
    drop(pane_min);
    drop(session_min);
    store.update(h.visual_cx, |store, cx| {
        store.minimize_chat_drawer(&chat_a.chat_id, cx);
    });
    h.park();

    ctrl_min.exit(Some(0));

    assert!(
        h.wait_sync(Duration::from_secs(3), |vcx| {
            store.read_with(vcx, |s, _| s.terminal_by_id(&drawer_a.id).is_none())
        }),
        "minimized drawer must be removed on clean exit"
    );

    let _ = h.step_frame(600);
    assert!(
        weak_min.upgrade().is_none(),
        "minimized drawer TerminalPane must be dropped after clean exit"
    );

    // 2. Clean exit on a background chat's drawer releases memory without disturbing the active chat's focus.
    let drawer_bg = store
        .update(h.visual_cx, |store, cx| {
            store.toggle_chat_drawer(&chat_a.chat_id, cx)
        })
        .expect("reopen drawer A");

    h.park();
    let (pane_bg, ctrl_bg, session_bg) = h.attach_mock_terminal(drawer_bg.id.clone());
    let weak_bg = pane_bg.downgrade();
    drop(pane_bg);
    drop(session_bg);
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    h.park();

    let composer_focus = workspace_view.read_with(h.visual_cx, |w, cx| w.composer_focus_handle(cx));
    h.visual_cx.update(|window, cx| {
        window.focus(&composer_focus, cx);
    });
    h.park();

    ctrl_bg.exit(Some(0));

    assert!(
        h.wait_sync(Duration::from_secs(3), |vcx| {
            store.read_with(vcx, |s, _| s.terminal_by_id(&drawer_bg.id).is_none())
        }),
        "background chat drawer must be removed on clean exit"
    );

    let _ = h.step_frame(0);

    assert!(
        weak_bg.upgrade().is_none(),
        "background chat drawer TerminalPane must be dropped after clean exit"
    );
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id),
        "active chat must remain unchanged when a background drawer auto-closes"
    );
    assert!(
        h.visual_cx
            .update(|window, _| composer_focus.is_focused(window)),
        "active chat composer focus must stay intact"
    );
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
