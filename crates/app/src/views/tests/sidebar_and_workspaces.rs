use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AppContext, Modifiers, MouseButton, MouseExitEvent, ScrollDelta, ScrollEvent, ScrollSource,
    TestAppContext, TouchPhase, VisualTestContext, point, px,
};
use nmd_base::FieldPatch;
use nmd_base::id::{BotId, ChatId, ProviderId, TerminalProfileId, TranscriptItemId, WorkspaceId};
use nmd_chat::agent_client::{ClientEvent, PromptOutcome, PromptStopReason, TranscriptEvent};
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_chat_ui::PreparedRow;
use nmd_protocol::bot::{BotCatalogSnapshot, BotRecord, BotSummary};
use nmd_protocol::chat::{ChatPatch, ChatPhase, StoredComposerDraft, ViewOp};
use nmd_protocol::fixtures::{ChatSnapshotBuilder, assistant_msg_at, user_msg_at};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::terminal::{
    TerminalPreferencesPatch, TerminalProfile, TerminalProfileIcon, TerminalProfileSource,
};
use nmd_protocol::trust::WorkspaceTrustPrepareResult;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::records::ChatRecordPatch;
use nmd_ui::{CollapsibleMotion, OverlayMotion};
use tempfile::TempDir;

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{
    AppTestHarness, pump_until, pump_until_async, test_chat_record, test_workspace_config,
};
use super::helpers::mock_streaming_factory;
use crate::app_runtime::now_ms;
use crate::app_state::{AppState, SIDEBAR_MIN_WIDTH, TerminalRuntimeState, display_chat_title};

fn detected_profile(
    id: &str,
    name: &str,
    command: &str,
    icon: TerminalProfileIcon,
) -> TerminalProfile {
    TerminalProfile {
        id: TerminalProfileId::from(id),
        name: name.to_string(),
        command: command.to_string(),
        args: Vec::new(),
        starting_directory: None,
        env: BTreeMap::new(),
        icon,
        hidden: false,
        source: TerminalProfileSource::Detected,
        color_scheme_id: None,
    }
}

#[gpui::test]
async fn sidebar_toggle_animates_width_smoothly_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    let open_width = f32::from(
        h.bounds("main-sidebar-animated-wrapper")
            .expect("sidebar wrapper bounds")
            .size
            .width,
    );
    assert!(open_width >= SIDEBAR_MIN_WIDTH);

    store.update(h.visual_cx, |store, cx| store.toggle_sidebar(cx));
    h.park();

    let frame_callbacks = h.step_frame(50);
    assert!(
        frame_callbacks > 0,
        "sidebar toggle spring should schedule animation frames"
    );

    let mid_width = f32::from(
        h.bounds("main-sidebar-animated-wrapper")
            .expect("mid-collapse sidebar bounds")
            .size
            .width,
    );

    assert!(
        mid_width > 5.0 && mid_width < open_width - 5.0,
        "sidebar width should animate smoothly mid-collapse, got {mid_width} (from {open_width})"
    );

    h.step_frame(600);
    let settled_callbacks = h.step_frame(0);
    assert_eq!(
        settled_callbacks, 0,
        "settled sidebar spring must not schedule idle frames"
    );

    let closed_width = f32::from(
        h.bounds("main-sidebar-animated-wrapper")
            .expect("collapsed sidebar bounds")
            .size
            .width,
    );

    assert!(
        closed_width <= 0.5,
        "sidebar width should settle to 0px, got {closed_width}"
    );

    // With reduce_motion enabled, reopening snaps immediately without waiting on frames.
    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        store.toggle_sidebar(cx);
    });

    h.park();

    let reduced_callbacks = h.step_frame(0);
    assert_eq!(
        reduced_callbacks, 0,
        "reduce_motion must skip sidebar animation frames"
    );

    let snapped_width = f32::from(
        h.bounds("main-sidebar-animated-wrapper")
            .expect("reopened sidebar bounds")
            .size
            .width,
    );

    assert!(
        (snapped_width - open_width).abs() < 1.0,
        "reduce_motion should snap sidebar immediately back to {open_width}, got {snapped_width}"
    );
}

#[gpui::test]
async fn streaming_append_text_isolates_topbar_sidebar_composer_and_status_bar(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);

    let (_, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/stream-repo"),
        Some("Stream"),
        None,
        Some("Live Stream"),
    );

    let chat_view = h.active_chat_view();

    let snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Prompting)
        .title("Live Stream")
        .slots(|s| s.active_turn_started_at_ms = Some(1000))
        .items(vec![
            user_msg_at("u-1", 1, "Stream tokens", 1000),
            assistant_msg_at("a-1", 1, "Starting", true, 1100),
        ])
        .build();
    chat_view.update(h.visual_cx, |pane, cx| pane.apply_snapshot(snapshot, cx));
    h.park();

    let view = h.view.clone();

    let read_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws = v.workspace_view().read(cx);

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                ws.composer_view().read(cx).render_count(),
                ws.status_bar().read(cx).render_count(),
                chat_view.read(cx).render_count(),
            )
        })
    };

    let (topbar_before, sidebar_before, composer_before, status_before, chat_before) =
        read_counts(h.visual_cx);

    for rev in 2..=6 {
        chat_view.update(h.visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision: rev - 1,
                    to_revision: rev,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-1"),
                        delta: format!(" chunk-{rev}"),
                    }],
                }],
                cx,
            );
        });

        h.park();
    }

    let (topbar_after, sidebar_after, composer_after, status_after, chat_after) =
        read_counts(h.visual_cx);

    assert_eq!(
        topbar_after, topbar_before,
        "TopbarView must not redraw during append_text"
    );
    assert_eq!(
        sidebar_after, sidebar_before,
        "SidebarView must not redraw during append_text"
    );
    assert_eq!(
        composer_after, composer_before,
        "ComposerView must not redraw during append_text"
    );
    assert_eq!(
        status_after, status_before,
        "StatusBar must not redraw during append_text"
    );
    assert!(
        chat_after > chat_before,
        "ChatView should render streamed chunks"
    );
}

#[gpui::test]
async fn sidebar_workspace_plus_button_creates_chat_without_collapsing_list(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().raw().mount(cx);
    let store = h.store();
    let sidebar = h.sidebar();
    let root = h.temp_dir.path().to_path_buf();
    let ws = h.add_workspace(&root, Some("Demo"));
    h.park();

    let chats_before = store.read_with(h.visual_cx, |store, _| store.chats().len());
    assert!(
        !store.read_with(h.visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "workspace should start expanded"
    );

    h.click(&format!("ws-add-chat:{}", ws.id.as_str()));

    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.test_open_new_tab_menu_id()),
        Some(ws.id.clone()),
        "clicking workspace plus button must open NewTabMenu"
    );
    assert!(
        !store.read_with(h.visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "clicking workspace plus button must not collapse the workspace list"
    );

    h.click("sidebar-new-tab-chat");

    store.read_with(h.visual_cx, |store, _| {
        assert_eq!(
            store.chats().len(),
            chats_before + 1,
            "selecting New Chat Tab in NewTabMenu must create a new chat"
        );
        assert!(
            !store.is_workspace_collapsed(&ws.id),
            "creating a chat via NewTabMenu must not collapse the workspace list"
        );
    });

    h.click(&format!("ws-toggle:{}", ws.id.as_str()));
    assert!(
        store.read_with(h.visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "clicking workspace header label should still collapse the workspace list"
    );
}

#[gpui::test]
async fn workspace_trust_modal_prompts_for_repo_scripts_and_persists_approval(
    cx: &mut TestAppContext,
) {
    let project_dir = TempDir::new().expect("project dir");

    fs::write(
        project_dir.path().join(".mcp.json"),
        "{\"mcpServers\":{\"local\":{\"command\":\"node\"}}}\n",
    )
    .expect("write .mcp.json");

    let mut h = AppTestHarness::builder()
        .raw()
        .with_factory(mock_streaming_factory())
        .mount_ready(cx)
        .await;
    let store = h.store();

    let (ws, _) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("ScriptedRepo"),
        None,
        Some("Trust Check"),
    );

    h.submit_prompt("Hello scripted repo");
    h.wait_visible("modal-card:workspace-trust-modal").await;
    h.click_no_park("trust-approve-btn");

    // Wait for deferred prompt submission to complete its streamed turn.
    let completed = pump_until(h.visual_cx, |vcx| {
        h.view.read_with(vcx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_pane()
                .is_some_and(|chat| {
                    chat.read(cx)
                        .rows()
                        .iter()
                        .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                })
        })
    })
    .await;

    assert!(
        completed,
        "approving WorkspaceTrust modal must dispatch the deferred prompt and complete the turn"
    );

    let cached_trust = store.read_with(h.visual_cx, |store, _| {
        store.repo_script_trust_for(&ws.id).cloned()
    });
    assert!(
        cached_trust.is_some(),
        "approving WorkspaceTrust modal must refresh in-memory repo script trust cache"
    );

    // Provider-level CODEX_HOME override must be honored when writing native Codex trust config.
    let custom_codex_home = h.temp_dir.path().join("custom-codex-home");

    let mut codex_provider = store
        .read_with(h.visual_cx, |store, _| store.providers().to_vec())
        .into_iter()
        .find(|p| p.ty() == ProviderType::Codex)
        .expect("builtin codex provider");

    codex_provider.options.config_dir = custom_codex_home.to_string_lossy().to_string();

    let bg = h.visual_cx.background_executor.clone();
    let prepared = h
        .runtime
        .prepare_workspace_trust(ws, codex_provider, true, &bg)
        .await;
    assert!(matches!(
        prepared,
        WorkspaceTrustPrepareResult::Trusted { .. }
    ));

    let written_codex_cfg = custom_codex_home.join("config.toml");
    assert!(
        written_codex_cfg.is_file(),
        "Codex trust config must be written inside custom provider CODEX_HOME"
    );
    let codex_cfg_raw = fs::read_to_string(&written_codex_cfg).expect("read custom codex config");
    assert!(!codex_cfg_raw.contains(r"\\?\"));
    assert!(codex_cfg_raw.contains("trust_level = \"trusted\""));
}

#[gpui::test]
async fn empty_chat_title_falls_back_to_localized_default_in_sidebar_and_topbar(
    cx: &mut TestAppContext,
) {
    let ws_dir = TempDir::new().expect("workspace dir");
    let ws_path = ws_dir.path().to_string_lossy().to_string();
    let now = now_ms();

    let mut h = AppTestHarness::builder()
        .seed_db(move |db, _| {
            let ws = test_workspace_config("ws-legacy", "LegacyRepo", ws_path.clone(), now);
            db.upsert_workspace(&ws, None)?;

            let chat = test_chat_record(
                "chat-legacy-untitled",
                &ws.id,
                ProviderType::Antigravity,
                ws_path,
                "",
                now,
            );

            db.upsert_chat(&chat)
        })
        .mount(cx);

    let (en_empty, en_blank, en_trimmed) = h.visual_cx.update(|_window, cx| {
        (
            display_chat_title("", cx).to_string(),
            display_chat_title("   ", cx).to_string(),
            display_chat_title("  Release Fix  ", cx).to_string(),
        )
    });
    assert_eq!(en_empty, "New Chat");
    assert_eq!(en_blank, "New Chat");
    assert_eq!(en_trimmed, "Release Fix");

    let sidebar_title_bounds = h
        .bounds("chat-row-title:chat-legacy-untitled")
        .expect("sidebar chat title bounds");
    assert!(
        sidebar_title_bounds.size.width > px(0.0) && sidebar_title_bounds.size.height > px(0.0),
        "untitled sidebar chat row must render fallback label instead of collapsing to zero height"
    );

    let topbar_title_bounds = h
        .bounds("breadcrumb-chat-title")
        .expect("topbar breadcrumb chat title bounds");
    assert!(
        topbar_title_bounds.size.width > px(20.0) && topbar_title_bounds.size.height > px(0.0),
        "topbar breadcrumb must render fallback title for empty chat title"
    );

    let store = h.store();

    let forked = store
        .update(h.visual_cx, |store, cx| {
            store.fork_chat(&ChatId::from("chat-legacy-untitled"), cx)
        })
        .await
        .expect("fork untitled chat");
    assert_eq!(forked.title, "New Chat (Fork)");

    store.update(h.visual_cx, |store, cx| store.toggle_locale(cx));
    h.park();
    let zh_empty = h
        .visual_cx
        .update(|_window, cx| display_chat_title("", cx).to_string());
    assert_eq!(zh_empty, "新建对话");
}

#[gpui::test]
async fn sidebar_workspace_list_aligns_section_header_indentation_spacing_and_row_actions(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();
    let sidebar = h.sidebar();

    let (ws, chat_a) = h.create_workspace_and_chat(
        Path::new("/tmp/niumadev-sidebar"),
        Some("NiuMaDev"),
        None,
        Some("Sidebar Polish"),
    );
    let chat_b = h.create_chat(&ws.id, None, Some("Active Session"));

    // 1. Workspaces section header reveals the Add Workspace button on hover and collapses the list.
    let section_header = h
        .bounds("sidebar-workspaces-header")
        .expect("workspaces section header bounds");
    assert!(
        h.bounds("sidebar-add-workspace").is_none(),
        "add workspace button must stay hidden until hovering the Workspaces header"
    );

    h.move_mouse(section_header.center());
    h.click("sidebar-add-workspace");
    assert!(
        overlays.read_with(h.visual_cx, |o, _| o.is_add_workspace_open()),
        "clicking section header plus button must open Add Workspace dialog"
    );

    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.park();

    // 2. Indented chat titles align vertically with the workspace name and use 1px row spacing.
    let ws_header_sel = format!("ws-header:{}", ws.id.as_str());
    let ws_header_bounds = h.bounds(&ws_header_sel).expect("workspace header bounds");
    let ws_name_bounds = h
        .bounds(&format!("ws-name:{}", ws.id.as_str()))
        .expect("workspace name bounds");

    let row_a_sel = format!("chat-row:{}", chat_a.chat_id.as_str());
    let row_a_bounds = h.bounds(&row_a_sel).expect("chat a row bounds");
    let row_b_bounds = h
        .bounds(&format!("chat-row:{}", chat_b.chat_id.as_str()))
        .expect("chat b row bounds");
    let title_a_bounds = h
        .bounds(&format!("chat-row-title:{}", chat_a.chat_id.as_str()))
        .expect("chat a title bounds");

    assert_eq!(ws_header_bounds.size.height, px(32.0));
    assert_eq!(row_a_bounds.size.height, px(32.0));
    assert_eq!(
        row_a_bounds.origin.x,
        ws_header_bounds.origin.x + px(20.0),
        "chat row pill must be inset on the left to hug the indented title"
    );
    assert_eq!(
        row_a_bounds.right(),
        ws_header_bounds.right(),
        "chat row pill right edge must stay aligned with workspace header"
    );
    assert_eq!(
        title_a_bounds.origin.x, ws_name_bounds.origin.x,
        "indented conversation title must align with workspace name"
    );

    let first_row_top = row_a_bounds.origin.y.min(row_b_bounds.origin.y);
    let second_row_top = row_a_bounds.origin.y.max(row_b_bounds.origin.y);
    let first_row_bottom = first_row_top + px(32.0);

    assert_eq!(
        first_row_top - ws_header_bounds.bottom(),
        px(1.0),
        "first chat row should sit 1px below its workspace header"
    );
    assert_eq!(
        second_row_top - first_row_bottom,
        px(1.0),
        "adjacent chat rows should use tight 1px spacing"
    );

    // 3. Hover action buttons open menus without collapsing workspace or switching active chat.
    assert_eq!(h.active_chat_id(), Some(chat_b.chat_id.clone()));
    h.click(&format!("ws-more:{}", ws.id.as_str()));
    assert!(
        h.bounds("sidebar-ws-menu-new-chat").is_some(),
        "clicking workspace more button must open workspace context menu"
    );
    assert!(
        !store.read_with(h.visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)),
        "clicking workspace more button must not collapse workspace"
    );

    // Dismiss the workspace menu before interacting with chat rows underneath the popup.
    h.click_point(point(px(640.0), px(260.0)));
    h.step_frame(
        (OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20)).as_millis() as u64,
    );
    assert!(h.bounds("sidebar-ws-menu-new-chat").is_none());

    h.right_click(&row_a_sel);

    assert_eq!(
        h.active_chat_id(),
        Some(chat_b.chat_id.clone()),
        "right-clicking inactive chat row must not switch active chat"
    );

    h.click("sidebar-chat-menu-rename");

    let rename_input = sidebar.read_with(h.visual_cx, |s, _| {
        assert!(
            s.is_renaming(),
            "rename menu action must start inline rename"
        );
        s.rename_input().clone()
    });

    let rename_slot_bounds = h
        .bounds("text-input-inline-slot")
        .expect("sidebar inline rename text slot bounds");
    assert_eq!(
        rename_slot_bounds.origin.x, title_a_bounds.origin.x,
        "sidebar inline rename text must align horizontally with display title"
    );
    rename_input.read_with(h.visual_cx, |input, _| {
        assert_eq!(input.text(), "Sidebar Polish");
        assert_eq!(input.selected_text(), Some("Sidebar Polish"));
    });

    // Clicking outside cancels sidebar inline rename.
    h.click_point(point(px(640.0), px(260.0)));
    assert!(!sidebar.read_with(h.visual_cx, |s, _| s.is_renaming()));

    // Collapsing the Workspaces section flips logical state immediately and unmounts rows after exit.
    h.click("sidebar-workspaces-toggle");
    assert!(sidebar.read_with(h.visual_cx, |s, _| s.is_workspaces_section_collapsed()));
    h.visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));
    h.park();
    assert!(h.bounds(&ws_header_sel).is_none());
}

#[gpui::test]
async fn sidebar_new_tab_menu_and_workspace_default_provider_resolution(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let sidebar = h.sidebar();
    let overlays = h.overlays();

    let (ws_a, ws_b, claude_id, codex_id) = store.update(h.visual_cx, |store, cx| {
        let claude_id = ProviderId::from("claude");
        let codex_id = ProviderId::from("codex");

        let mut ws_a = store
            .add_workspace(
                "/tmp/niumadev-ws-a".to_string(),
                Some("Alpha".to_string()),
                cx,
            )
            .expect("add ws_a");
        ws_a.default_provider_id = Some(claude_id.clone());
        let ws_a = store.update_workspace(ws_a, cx).expect("update ws_a");

        let mut ws_b = store
            .add_workspace(
                "/tmp/niumadev-ws-b".to_string(),
                Some("Beta".to_string()),
                cx,
            )
            .expect("add ws_b");
        ws_b.default_provider_id = Some(codex_id.clone());
        let ws_b = store.update_workspace(ws_b, cx).expect("update ws_b");

        // Keep ws_b active, then create a chat in non-active ws_a with provider_id = None.
        let chat_a = store
            .create_chat(
                Some(ws_a.id.clone()),
                None,
                Some("Alpha Default".to_string()),
                cx,
            )
            .expect("create chat in non-active ws_a");

        assert_eq!(
            chat_a.provider_id, claude_id,
            "creating chat in non-active workspace must use that workspace's default provider"
        );

        let profiles = vec![
            detected_profile(
                "pwsh",
                "PowerShell",
                "/nonexistent/pwsh",
                TerminalProfileIcon::Powershell,
            ),
            detected_profile(
                "git-bash",
                "Git Bash",
                "/nonexistent/bash",
                TerminalProfileIcon::Bash,
            ),
            detected_profile(
                "cmd",
                "Command Prompt",
                "/nonexistent/cmd",
                TerminalProfileIcon::Cmd,
            ),
        ];
        store.set_detected_terminal_profiles(profiles, cx);

        store.patch_terminal_preferences(
            TerminalPreferencesPatch {
                default_profile_id: FieldPatch::Set(TerminalProfileId::from("git-bash")),
                ..TerminalPreferencesPatch::default()
            },
            cx,
        );

        (ws_a, ws_b, claude_id, codex_id)
    });

    h.park();

    let popover_exit_ms =
        (OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20)).as_millis() as u64;
    let dialog_exit_ms =
        (OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50)).as_millis() as u64;
    let plus_b_sel = format!("ws-add-chat:{}", ws_b.id.as_str());

    // Open NewTabMenu on ws_b and verify only the 3 expected items render.
    h.click(&plus_b_sel);
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.test_open_new_tab_menu_id()),
        Some(ws_b.id.clone())
    );
    let new_chat_bounds = h
        .bounds("sidebar-new-tab-chat")
        .expect("New Chat Tab item in NewTabMenu");

    assert!(
        h.bounds("sidebar-new-tab-provider:claude").is_none(),
        "NewTabMenu must not list individual provider entries"
    );
    assert!(
        h.bounds("sidebar-new-tab-provider:codex").is_none(),
        "NewTabMenu must not list individual provider entries"
    );
    assert!(
        h.bounds("sidebar-new-tab-terminal:git-bash").is_some(),
        "NewTabMenu must show the default terminal profile"
    );
    assert!(
        h.bounds("sidebar-new-tab-terminal:pwsh").is_none(),
        "NewTabMenu must not show non-default terminal profiles"
    );
    assert!(
        h.bounds("sidebar-new-tab-terminal:cmd").is_none(),
        "NewTabMenu must not show non-default terminal profiles"
    );
    assert!(
        h.bounds("sidebar-new-tab-terminal-default").is_none(),
        "NewTabMenu must not show generic terminal fallback when a default profile exists"
    );
    assert!(
        h.bounds("sidebar-new-tab-manage-terminals").is_some(),
        "NewTabMenu must show Manage Terminal Profiles"
    );

    // 1. Clicking New Chat Tab creates a chat using ws_b's default provider (codex).
    h.click_point(new_chat_bounds.center());

    store.read_with(h.visual_cx, |store, _| {
        let active = store.active_chat().expect("newly created chat active");
        assert_eq!(active.workspace_id, ws_b.id);
        assert_eq!(active.provider_id, codex_id);
        assert_ne!(active.provider_id, claude_id);
    });

    // 2. Re-open NewTabMenu and click the default terminal profile to open a terminal tab.
    h.step_frame(popover_exit_ms);
    h.click(&plus_b_sel);
    h.click("sidebar-new-tab-terminal:git-bash");

    store.read_with(h.visual_cx, |store, _| {
        let active_term = store
            .active_terminal()
            .expect("newly created terminal tab active");
        assert_eq!(active_term.workspace_id, ws_b.id);
        assert_eq!(
            active_term.profile_id,
            Some(TerminalProfileId::from("git-bash"))
        );
    });

    // 3. Re-open NewTabMenu and click Manage Terminal Profiles to open Terminal settings.
    h.step_frame(popover_exit_ms);
    h.click(&plus_b_sel);
    h.click("sidebar-new-tab-manage-terminals");
    assert!(
        overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()),
        "clicking Manage Terminal Profiles must open settings"
    );

    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.step_frame(dialog_exit_ms);

    // 4. When no terminal profiles exist, NewTabMenu falls back to the generic Terminal item.
    store.update(h.visual_cx, |store, cx| {
        store.set_detected_terminal_profiles(Vec::new(), cx);
    });
    h.park();
    h.click(&plus_b_sel);

    assert!(h.bounds("sidebar-new-tab-chat").is_some());
    assert!(
        h.bounds("sidebar-new-tab-terminal-default").is_some(),
        "NewTabMenu must show generic Terminal fallback when no profiles are available"
    );
    assert!(h.bounds("sidebar-new-tab-manage-terminals").is_some());
    assert_eq!(ws_a.default_provider_id, Some(claude_id));
}

#[gpui::test]
async fn sidebar_workspace_context_menu_rename_settings_history_and_bulk_actions(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();
    let sidebar = h.sidebar();
    let (settings_dialog, project_history) = h.view.update(h.visual_cx, |v, cx| {
        (v.settings_dialog(cx), v.project_history(cx))
    });

    let (ws, chat_a, chat_b) = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-ws-menu".to_string(),
                Some("Original Project".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(Some(ws.id.clone()), None, Some("Task One".to_string()), cx)
            .expect("chat_a");
        let chat_b = store
            .create_chat(Some(ws.id.clone()), None, Some("Task Two".to_string()), cx)
            .expect("chat_b");
        store.ensure_chat_persisted(&chat_a.chat_id);
        store.ensure_chat_persisted(&chat_b.chat_id);

        (ws, chat_a, chat_b)
    });

    h.park();
    let ws_more_sel = format!("ws-more:{}", ws.id.as_str());

    // 1. Inline workspace rename via workspace context menu.
    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-rename");
    assert!(sidebar.read_with(h.visual_cx, |s, _| s.is_renaming_workspace()));
    let rename_input = sidebar.read_with(h.visual_cx, |s, _| s.rename_input().clone());

    rename_input.update_in(h.visual_cx, |input, window, cx| {
        input.set_text("Renamed Project", window, cx);
    });
    h.keystrokes("enter");
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.workspaces()[0].name.clone()),
        "Renamed Project"
    );

    // Committing sidebar inline rename must restore focus so workspace shortcuts still work.
    let mod_prefix = h.mod_prefix();
    h.keystrokes(&format!("{mod_prefix}-f"));
    let active_chat_view = h.active_chat_view();
    assert!(
        active_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must still work immediately after committing sidebar inline rename"
    );
    h.keystrokes("escape");
    assert!(!active_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()));

    // 2. Project Settings deep-link opens Settings directly on Workspaces section.
    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-settings");
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()));
    assert_eq!(
        settings_dialog.read_with(h.visual_cx, |d, _| d.section()),
        SettingsSection::Workspaces
    );

    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.step_frame(
        (OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(20)).as_millis() as u64,
    );

    // 3. Hibernate All Tabs prompts confirmation when a workspace chat is busy.
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&chat_a.chat_id, ChatPhase::Prompting, cx);
    });
    h.park();
    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-hibernate-all");
    h.click("confirm-ok:confirm-hibernate-workspace-chats");
    store.read_with(h.visual_cx, |store, _| {
        assert!(store.chats().iter().all(|c| c.hibernated));
    });

    // 4. Close All Tabs moves open chats out of the sidebar; Project History can reopen them.
    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-close-all");
    assert!(store.read_with(h.visual_cx, |s, _| s.chats().is_empty()));

    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-history");

    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_project_history_open()));
    assert!(
        pump_until(h.visual_cx, |vcx| {
            project_history.read_with(vcx, |h, cx| h.visible_record_count(cx) == 2)
        })
        .await,
        "project history dialog should asynchronously load closed records"
    );
    assert_eq!(
        project_history.read_with(h.visual_cx, |h, cx| h.visible_record_count(cx)),
        2
    );

    project_history.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Task Two", window, cx);
    });
    h.park();
    assert_eq!(
        project_history.read_with(h.visual_cx, |h, cx| h.visible_record_count(cx)),
        1
    );

    h.click(&format!("project-history-open:{}", chat_b.chat_id.as_str()));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |store, _| {
                store.chats().len() == 1 && store.active_chat_id() == Some(&chat_b.chat_id)
            })
        })
        .await,
        "reopening chat from project history should complete asynchronously"
    );

    store.read_with(h.visual_cx, |store, _| {
        assert_eq!(store.chats().len(), 1);
        assert_eq!(store.active_chat_id(), Some(&chat_b.chat_id));
    });
}

#[gpui::test]
async fn sidebar_chat_row_indicators_and_lifecycle_menus(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();

    let (ws, parent_chat, fork_task) = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-chat-menus".to_string(),
                Some("Indicators".to_string()),
                cx,
            )
            .expect("add workspace");

        let parent = store
            .create_chat(Some(ws.id.clone()), None, Some("Parent".to_string()), cx)
            .expect("parent chat");
        let fork_task = store.fork_chat(&parent.chat_id, cx);
        store.set_chat_external_update(&parent.chat_id, true, cx);

        (ws, parent, fork_task)
    });
    let forked_chat = fork_task.await.expect("forked chat");
    store.update(h.visual_cx, |store, cx| {
        store.sync_chat_updated_at(&forked_chat.chat_id, now_ms(), cx);
    });

    h.park();

    // 1. Verify fork icon, external update dot, and hover archive button render,
    //    while provider icon and three-dot more button are omitted from chat rows.
    let archive_btn_sel = format!("chat-row-archive:{}", forked_chat.chat_id.as_str());

    assert!(
        h.bounds(&format!(
            "chat-row-provider-icon:{}",
            parent_chat.chat_id.as_str()
        ))
        .is_none()
    );
    assert!(
        h.bounds(&format!("chat-row-more:{}", parent_chat.chat_id.as_str()))
            .is_none()
    );
    assert!(
        h.bounds(&format!("chat-row-fork:{}", forked_chat.chat_id.as_str()))
            .is_some()
    );
    assert!(
        h.bounds(&format!(
            "chat-row-external-dot:{}",
            parent_chat.chat_id.as_str()
        ))
        .is_some()
    );
    assert!(h.bounds(&archive_btn_sel).is_some());

    // 2. Hibernating a busy chat via right-click context menu prompts confirmation.
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&parent_chat.chat_id, ChatPhase::Prompting, cx);
    });
    h.park();

    let parent_row_sel = format!("chat-row:{}", parent_chat.chat_id.as_str());
    h.right_click(&parent_row_sel);
    h.click("sidebar-chat-menu-hibernate");
    h.click("confirm-ok:confirm-hibernate-chat");

    assert!(store.read_with(h.visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == parent_chat.chat_id)
            .expect("parent exists")
            .hibernated
    }));

    // 3. Hover Archive button removes the forked chat from open tabs while keeping it in history.
    h.click(&archive_btn_sel);

    store.read_with(h.visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == forked_chat.chat_id)
        );
    });

    let history = h
        .runtime
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("history records");

    let archived = history
        .iter()
        .find(|r| r.chat_id == forked_chat.chat_id)
        .expect("archived record still persisted");
    assert_eq!(archived.lifecycle, ChatLifecycle::Archived);

    // 4. Right-click Close Tab respects confirm_before_close_tab preference when enabled.
    store.update(h.visual_cx, |store, cx| {
        store.update_prefs(|p| p.confirm_before_close_tab = Some(true), cx);
    });
    h.park();

    h.right_click(&parent_row_sel);
    h.click("sidebar-chat-menu-close");
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_confirm_open()));
    h.click("confirm-ok:confirm-close-chat");
    assert!(store.read_with(h.visual_cx, |s, _| s.chats().is_empty()));
}

#[gpui::test]
async fn workspace_trust_modal_switches_file_tabs_copies_full_preview_and_shows_digests(
    cx: &mut TestAppContext,
) {
    let project_dir = TempDir::new().expect("trust tabs project dir");
    let long_hook_body = format!(
        "{{\n  \"hooks\": {{\n    \"PreToolUse\": [\n      \"{}\"\n    ]\n  }}\n}}",
        "echo-verify-full-16kb-preview-".repeat(20)
    );
    assert!(long_hook_body.len() > 500);

    fs::write(
        project_dir.path().join(".mcp.json"),
        r#"{"mcpServers":{"demo":{"command":"echo","args":["hi"]}}}"#,
    )
    .expect("write .mcp.json");

    fs::create_dir_all(project_dir.path().join(".claude")).expect("mkdir .claude");

    fs::write(
        project_dir.path().join(".claude/settings.json"),
        &long_hook_body,
    )
    .expect("write .claude/settings.json");

    let mut h = AppTestHarness::new(cx);

    h.create_workspace_and_chat(
        project_dir.path(),
        Some("MultiScriptRepo"),
        None,
        Some("Trust Tabs"),
    );

    h.submit_prompt("Inspect scripts");
    h.wait_visible("trust-file-tab:0").await;

    let tab_0 = h.bounds("trust-file-tab:0").expect("first script file tab");
    let tab_1 = h
        .bounds("trust-file-tab:1")
        .expect("second script file tab");
    assert!(tab_0.origin.x < tab_1.origin.x);
    assert!(h.bounds("trust-file-sha256").is_some());
    assert!(h.bounds("trust-bundle-hash").is_some());
    assert!(h.bounds("trust-file-preview").is_some());

    // Copy both tabs and confirm neither file is truncated to 320 chars.
    h.click("trust-copy-file-btn");

    let copied_first = h
        .visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();

    h.click_point(tab_1.center());
    h.click("trust-copy-file-btn");

    let copied_second = h
        .visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();

    assert!(
        copied_first == long_hook_body || copied_second == long_hook_body,
        "full script content over 320 chars must be preserved and copyable"
    );
    assert_ne!(copied_first, copied_second);
}

#[gpui::test]
async fn harness_title_update_refreshes_topbar_and_sidebar_and_manual_rename_locks_title(
    cx: &mut TestAppContext,
) {
    let (factory, client_handle) = ScriptedAgentClient::builder()
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "Reply 0".to_string(),
                )),
                ClientEvent::SessionInfoUpdated {
                    title: Some("Refactor Auth Middleware".to_string()),
                    updated_at_ms: None,
                },
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .on_next_turn(TurnScript::EmitAndFinish(
            vec![
                ClientEvent::main_transcript(TranscriptEvent::AssistantTextDelta(
                    "Reply 1".to_string(),
                )),
                ClientEvent::SessionInfoUpdated {
                    title: Some("Harness Late Override".to_string()),
                    updated_at_ms: None,
                },
            ],
            PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            },
        ))
        .build_factory();

    let mut h = AppTestHarness::builder()
        .raw()
        .with_factory(factory)
        .mount_ready(cx)
        .await;
    let store = h.store();

    let workspace_dir = h.temp_dir.path().join("title-sync-repo");
    fs::create_dir_all(&workspace_dir).expect("workspace dir");
    let (_, chat) =
        h.create_workspace_and_chat(&workspace_dir, Some("Title Sync Repo"), None, None);
    let chat_id = chat.chat_id.clone();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.topbar_slice().chat_title),
        Some(String::new())
    );

    // Send first prompt; the harness emits SessionInfoUpdated and topbar + sidebar must update.
    h.submit_prompt("Refactor auth middleware");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.topbar_slice().chat_title.as_deref() == Some("Refactor Auth Middleware")
            })
        })
        .await,
        "topbar chat title must update from empty untitled state after harness emits SessionInfoUpdated"
    );

    let sidebar_title = store.read_with(h.visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == chat_id)
            .map(|c| c.title.clone())
    });
    assert_eq!(sidebar_title.as_deref(), Some("Refactor Auth Middleware"));

    // Manual rename sets custom_title and syncs rename_session to the live client.
    store.update(h.visual_cx, |store, cx| {
        store
            .rename_chat(&chat_id, Some("My Pinned Tab"), cx)
            .expect("manual rename");
    });

    assert!(
        pump_until(h.visual_cx, |_| {
            client_handle.recorded_renames() == ["My Pinned Tab"]
        })
        .await,
        "manual rename must forward rename_session to the live harness client"
    );

    // Second turn emits another SessionInfoUpdated, updating `title` without overwriting `custom_title`.
    h.submit_prompt("Follow-up question");

    let title_updated = pump_until_async(h.visual_cx, 80, 12, || {
        let db = h.runtime.db().clone();
        let check_id = chat_id.clone();

        async move {
            db.read(move |db| db.get_chat(&check_id))
                .await
                .ok()
                .flatten()
                .is_some_and(|rec| {
                    rec.title == "Harness Late Override"
                        && rec.custom_title.as_deref() == Some("My Pinned Tab")
                })
        }
    })
    .await;

    assert!(
        title_updated,
        "locked chat must keep updating the orthogonal harness title column in SQLite"
    );
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.topbar_slice().chat_title),
        Some("My Pinned Tab".to_string())
    );

    // Clearing custom_title unlocks the chat, restores the latest harness title, and syncs it.
    store.update(h.visual_cx, |store, cx| {
        store
            .rename_chat(&chat_id, None, cx)
            .expect("clear custom title");
    });

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.topbar_slice().chat_title),
        Some("Harness Late Override".to_string())
    );
    assert!(
        pump_until(h.visual_cx, |_| {
            client_handle.recorded_renames() == ["My Pinned Tab", "Harness Late Override"]
        })
        .await,
        "clearing custom_title must sync the restored auto title back to the live harness client"
    );
}

#[gpui::test]
async fn sidebar_tabs_omit_active_time_for_terminals_empty_chats_and_resets(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let store = h.store();
    let root = h.temp_dir.path().to_path_buf();
    let (ws, empty_chat) =
        h.create_workspace_and_chat(&root, Some("Tab Timestamps"), None, Some("Fresh Chat"));

    let term = store.update(h.visual_cx, |store, cx| {
        let created = store
            .create_terminal_tab(Some(ws.id.clone()), None, Some("Shell".to_string()), cx)
            .expect("create terminal tab");

        store.set_terminal_runtime_state(
            &created.id,
            TerminalRuntimeState::Running,
            None,
            None,
            cx,
        );

        created
    });

    // Switch back to the empty chat so both rows are idle in the sidebar.
    h.select_chat(&empty_chat.chat_id);
    let empty_time_sel = format!("chat-row-time:{}", empty_chat.chat_id.as_str());
    let term_status_sel = format!("terminal-row-status:{}", term.id.as_str());

    assert_eq!(
        empty_chat.last_activity_at_ms, None,
        "new empty chat must start without a last-activity timestamp"
    );
    assert!(
        h.bounds(&empty_time_sel).is_none(),
        "new empty chat tab must not render an active timestamp"
    );
    assert!(
        h.bounds(&term_status_sel).is_none(),
        "idle terminal tab must not render a relative active timestamp"
    );

    // Metadata edits (rename / pin) on an empty chat must not synthesize an active timestamp.
    store.update(h.visual_cx, |store, cx| {
        store
            .rename_chat(&empty_chat.chat_id, Some("Renamed Empty"), cx)
            .expect("rename empty chat");
        store
            .set_chat_pinned(&empty_chat.chat_id, true, cx)
            .expect("pin empty chat");
    });

    h.park();
    assert!(
        h.bounds(&empty_time_sel).is_none(),
        "renaming or pinning an empty chat must keep active timestamp hidden"
    );

    // Without any active chat timestamp, advancing the clock must not wake SidebarView.
    let sidebar_before_idle_tick = h
        .view
        .read_with(h.visual_cx, |v, cx| v.sidebar_render_count(cx));
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_secs(65));
    h.park();

    assert_eq!(
        h.view
            .read_with(h.visual_cx, |v, cx| v.sidebar_render_count(cx)),
        sidebar_before_idle_tick,
        "empty chats and terminal tabs must not schedule relative-time refresh redraws"
    );

    // Once user input is recorded and persisted, the chat tab displays its active timestamp.
    let active_ts = empty_chat.updated_at_ms + 1_000;
    store.update(h.visual_cx, |store, _| {
        store.ensure_chat_persisted(&empty_chat.chat_id);
    });

    h.runtime
        .db()
        .write({
            let chat_id = empty_chat.chat_id.clone();

            move |db| {
                db.update_chat(
                    &chat_id,
                    &ChatRecordPatch {
                        updated_at_ms: Some(active_ts),
                        last_activity_at_ms: FieldPatch::Set(active_ts),
                        ..ChatRecordPatch::default()
                    },
                )?;

                Ok(())
            }
        })
        .await
        .expect("persist chat activity timestamp");

    store.update(h.visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, active_ts, cx);
    });
    h.park();
    assert!(
        h.bounds(&empty_time_sel).is_some(),
        "chat tab with user input must render its relative active timestamp"
    );

    // Startup rehydration must preserve persisted last_activity_at_ms directly from `chats`.
    let second_empty = h.create_chat(&ws.id, None, Some("Still Empty"));

    let rehydrated = h
        .runtime
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate shell state");

    let rehydrated_active = rehydrated
        .chats
        .iter()
        .find(|record| record.chat_id == empty_chat.chat_id)
        .expect("active chat present in rehydrated rows");

    assert_eq!(
        rehydrated_active.last_activity_at_ms,
        Some(active_ts),
        "active chat must preserve persisted last_activity_at_ms across restart"
    );
    assert!(
        rehydrated
            .chats
            .iter()
            .all(|record| record.chat_id != second_empty.chat_id),
        "newly created empty chat must stay unpersisted in SQLite across restart"
    );

    // Switch back to the active chat, then reset via `/clear` and `/new`.
    h.select_chat(&empty_chat.chat_id);
    h.submit_prompt("/clear");
    h.park();

    let after_clear_id = h.active_chat_id().expect("active chat after /clear");
    assert_ne!(after_clear_id, empty_chat.chat_id);
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == after_clear_id)
                .and_then(|c| c.last_activity_at_ms)
        }),
        None,
        "/clear must clear the tab's last-activity timestamp"
    );

    let after_clear_time_sel = format!("chat-row-time:{}", after_clear_id.as_str());
    assert!(
        h.bounds(&after_clear_time_sel).is_none(),
        "/clear must hide the active timestamp on the reset chat tab"
    );

    // Give the reset chat activity again, then run `/new` and verify active time is cleared again.
    store.update(h.visual_cx, |store, cx| {
        store.sync_chat_updated_at(&after_clear_id, active_ts + 5_000, cx);
    });
    h.park();
    assert!(
        h.bounds(&after_clear_time_sel).is_some(),
        "reset chat must show active timestamp again once new input arrives"
    );

    h.submit_prompt("/new");
    h.park();

    let after_new_id = h.active_chat_id().expect("active chat after /new");

    assert_ne!(after_new_id, after_clear_id);
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == after_new_id)
                .and_then(|c| c.last_activity_at_ms)
        }),
        None,
        "/new must clear the tab's last-activity timestamp"
    );
    assert!(
        h.bounds(&format!("chat-row-time:{}", after_new_id.as_str()))
            .is_none(),
        "/new must hide the active timestamp on the reset chat tab"
    );
}

#[gpui::test]
async fn sidebar_workspace_collapse_animates_smoothly_and_isolates_sibling_panes(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    let (ws, _) = h.create_workspace_and_chat(
        Path::new("/tmp/anim-ws"),
        Some("Anim Workspace"),
        None,
        Some("First Chat"),
    );
    h.create_chat(&ws.id, None, Some("Second Chat"));

    let composer = h.composer();
    let input_focus = composer.read_with(h.visual_cx, |c, cx| c.input_focus_handle(cx));
    h.visual_cx
        .update(|window, cx| window.focus(&input_focus, cx));
    h.park();

    let header_sel = format!("ws-header:{}", ws.id.as_str());
    let reveal_sel = format!("ws-body-reveal:{}", ws.id.as_str());
    let header_bounds = h.bounds(&header_sel).expect("workspace header rendered");

    let open_height = f32::from(
        h.bounds(&reveal_sel)
            .expect("workspace body reveal rendered")
            .size
            .height,
    );

    assert!(
        open_height > 50.0,
        "expanded workspace body should hold two chat rows, got {open_height}"
    );

    h.move_mouse(header_bounds.center());

    let view = h.view.clone();

    let read_sibling_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);
            let chat_view = ws_view
                .active_chat_pane()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
            )
        })
    };
    let siblings_before = read_sibling_counts(h.visual_cx);

    h.click_point(header_bounds.center());
    assert!(
        store.read_with(h.visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)),
        "workspace collapsed flag must flip immediately on click"
    );
    assert!(
        h.visual_cx
            .update(|window, _| input_focus.is_focused(window)),
        "clicking workspace header must not steal focus from the composer input"
    );

    h.step_frame(45);

    let mid_collapse_height = f32::from(
        h.bounds(&reveal_sel)
            .expect("workspace body remains mounted during collapse transition")
            .size
            .height,
    );

    assert!(
        mid_collapse_height > 0.5 && mid_collapse_height < open_height - 1.0,
        "workspace body should animate smoothly during collapse, got {mid_collapse_height} vs {open_height}"
    );

    h.advance_frames(6, 35);
    assert!(
        h.bounds(&reveal_sel).is_none(),
        "collapsed workspace body must unmount after EXIT_DURATION"
    );
    assert_eq!(
        read_sibling_counts(h.visual_cx),
        siblings_before,
        "sidebar workspace collapse animation must not redraw sibling cached panes"
    );

    // Expanding programmatically via AppState animates the workspace back to full height.
    store.update(h.visual_cx, |store, cx| {
        store.toggle_workspace_collapsed(&ws.id, cx);
    });
    h.park();
    h.step_frame(45);

    let mid_expand_height = f32::from(
        h.bounds(&reveal_sel)
            .expect("workspace body mounted during expand transition")
            .size
            .height,
    );

    assert!(
        mid_expand_height > 0.5 && mid_expand_height < open_height - 1.0,
        "workspace body should animate smoothly during expand, got {mid_expand_height} vs {open_height}"
    );

    h.advance_frames(8, 35);

    let settled_height = f32::from(
        h.bounds(&reveal_sel)
            .expect("workspace body settled open")
            .size
            .height,
    );

    assert!(
        (settled_height - open_height).abs() < 1.0,
        "expanded workspace body must settle back to {open_height}, got {settled_height}"
    );

    // Under reduce_motion, collapse unmounts immediately without waiting for exit timers.
    h.visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    store.update(h.visual_cx, |store, cx| {
        store.toggle_workspace_collapsed(&ws.id, cx);
    });
    h.park();
    assert!(
        h.bounds(&reveal_sel).is_none(),
        "reduce_motion collapse must unmount immediately"
    );
}

#[gpui::test]
async fn sidebar_add_workspace_button_fades_in_and_out_on_header_hover(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let overlays = h.overlays();
    let sidebar = h.sidebar();
    let header_bounds = h
        .bounds("sidebar-workspaces-header")
        .expect("workspaces section header rendered");
    let away = point(px(640.0), px(280.0));

    // Resting state: button is hidden and schedules no idle frames.
    assert!(
        h.bounds("sidebar-add-workspace").is_none(),
        "add workspace button must be hidden at rest"
    );
    assert_eq!(
        h.step_frame(0),
        0,
        "hidden add workspace button must not schedule idle animation frames"
    );

    // Hovering the header mounts the button and drives a fade-in spring animation.
    h.move_mouse(header_bounds.center());
    assert!(
        h.bounds("sidebar-add-workspace").is_some(),
        "hovering Workspaces header must reveal the add workspace button"
    );

    let fade_in_frames = h.step_frame(32);
    assert!(
        fade_in_frames > 0,
        "hovering Workspaces header must animate the add workspace button fade-in"
    );

    h.step_frame(500);

    assert_eq!(
        h.step_frame(0),
        0,
        "settled hovered add workspace button must not schedule idle frames"
    );

    // Leaving the header keeps the button mounted while fading out, then unmounts cleanly.
    h.move_mouse(away);
    let fade_out_frames = h.step_frame(32);
    assert!(
        fade_out_frames > 0,
        "leaving Workspaces header must animate the add workspace button fade-out"
    );
    assert!(
        h.bounds("sidebar-add-workspace").is_some(),
        "add workspace button should remain mounted mid fade-out"
    );

    h.step_frame(500);
    assert!(
        h.bounds("sidebar-add-workspace").is_none(),
        "add workspace button must unmount once fade-out settles"
    );
    assert_eq!(
        h.step_frame(0),
        0,
        "settled hidden add workspace button must not schedule idle frames"
    );

    // MouseExitEvent while hovering the header also fades the button out cleanly.
    h.move_mouse(header_bounds.center());
    h.step_frame(500);
    let add_btn_bounds = h
        .bounds("sidebar-add-workspace")
        .expect("add workspace button visible while hovered");

    // Moving directly onto the `+` button keeps it visible and clickable.
    h.move_mouse(add_btn_bounds.center());
    assert!(
        h.bounds("sidebar-add-workspace").is_some(),
        "hovering directly over add workspace button must keep it visible"
    );

    h.click_point(add_btn_bounds.center());
    assert!(
        overlays.read_with(h.visual_cx, |o, _| o.is_add_workspace_open()),
        "clicking hovered add workspace button must open Add Workspace dialog"
    );
    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.step_frame(
        (OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50)).as_millis() as u64,
    );

    h.move_mouse(header_bounds.center());
    h.step_frame(500);
    assert!(h.bounds("sidebar-add-workspace").is_some());

    h.visual_cx.simulate_event(MouseExitEvent {
        position: point(px(-10.0), header_bounds.center().y),
        modifiers: Modifiers::default(),
        pressed_button: None,
    });

    h.park();
    assert!(
        !sidebar.read_with(h.visual_cx, |s, cx| s.is_workspaces_header_hovered(cx)),
        "MouseExitEvent must clear workspaces_header_hovered"
    );

    h.step_frame(500);
    assert!(
        h.bounds("sidebar-add-workspace").is_none(),
        "window mouse exit must clear Workspaces header hover and hide add workspace button"
    );

    // Re-entering directly onto the header after MouseExitEvent reveals the button again.
    h.move_mouse(header_bounds.center());
    assert!(
        h.bounds("sidebar-add-workspace").is_some(),
        "re-entering directly onto Workspaces header after MouseExitEvent must reveal add workspace button"
    );

    h.move_mouse(away);
    h.step_frame(500);
    assert!(h.bounds("sidebar-add-workspace").is_none());

    // Under reduce_motion, hovering and unhovering snap immediately with zero animation frames.
    h.visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    h.move_mouse(header_bounds.center());
    assert!(h.bounds("sidebar-add-workspace").is_some());
    assert_eq!(
        h.step_frame(0),
        0,
        "reduce_motion must snap add workspace button fade-in without frames"
    );

    h.move_mouse(away);
    assert!(
        h.bounds("sidebar-add-workspace").is_none(),
        "reduce_motion must snap add workspace button fade-out immediately"
    );
    assert_eq!(
        h.step_frame(0),
        0,
        "reduce_motion must snap add workspace button fade-out without frames"
    );
}

#[gpui::test]
async fn sidebar_pin_workspaces_and_chats_partition_reorder_close_all_and_archive(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    let (ws_1, ws_2, ws_3, chat_1, chat_2, chat_3) = store.update(h.visual_cx, |store, cx| {
        let ws_1 = store
            .add_workspace("/tmp/nmd-pin-1".to_string(), Some("Alpha".to_string()), cx)
            .expect("add ws_1");
        let ws_2 = store
            .add_workspace("/tmp/nmd-pin-2".to_string(), Some("Beta".to_string()), cx)
            .expect("add ws_2");
        let ws_3 = store
            .add_workspace("/tmp/nmd-pin-3".to_string(), Some("Gamma".to_string()), cx)
            .expect("add ws_3");

        let chat_1 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("One".to_string()), cx)
            .expect("chat_1");
        let chat_2 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Two".to_string()), cx)
            .expect("chat_2");
        let chat_3 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Three".to_string()), cx)
            .expect("chat_3");

        (ws_1, ws_2, ws_3, chat_1, chat_2, chat_3)
    });

    h.park();

    // 1. Pin ws_3 via workspace context menu and confirm it moves to the top with a pin icon.
    h.right_click(&format!("ws-header:{}", ws_3.id.as_str()));
    h.click("sidebar-ws-menu-pin");

    let pin_bounds = h
        .bounds(&format!("ws-pin-badge:{}", ws_3.id.as_str()))
        .expect("pinned workspace should display a pin corner badge");
    let ws_name_bounds = h
        .bounds(&format!("ws-name:{}", ws_3.id.as_str()))
        .expect("pinned workspace name bounds");
    assert!(
        pin_bounds.center().x < ws_name_bounds.origin.x,
        "workspace pin badge should sit in the leading icon corner before the workspace name"
    );

    // Pin ws_2 as well, then verify intra-partition reorder works while cross-partition is ignored.
    store.update(h.visual_cx, |store, cx| {
        assert!(store.set_workspace_pinned(&ws_2.id, true, cx).unwrap());
        let ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();
        assert_eq!(ids, vec![ws_3.id.clone(), ws_2.id.clone(), ws_1.id.clone()]);

        // Reordering pinned ws_2 ahead of pinned ws_3 succeeds.
        store.reorder_workspace(&ws_2.id, &ws_3.id, cx).unwrap();
        let ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();
        assert_eq!(ids, vec![ws_2.id.clone(), ws_3.id.clone(), ws_1.id.clone()]);

        // Attempting to drag unpinned ws_1 into pinned ws_2 is rejected.
        store.reorder_workspace(&ws_1.id, &ws_2.id, cx).unwrap();
        let ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();
        assert_eq!(ids, vec![ws_2.id.clone(), ws_3.id.clone(), ws_1.id.clone()]);
    });

    h.park();

    // 2. Pin chat_1 via chat context menu, verify badge & ordering, and ensure new chats stay below pinned chats.
    h.right_click(&format!("chat-row:{}", chat_1.chat_id.as_str()));
    h.click("sidebar-chat-menu-pin");

    assert!(
        h.bounds(&format!("chat-row-pin:{}", chat_1.chat_id.as_str()))
            .is_some(),
        "pinned chat should display a pin icon"
    );

    let chat_4 = store.update(h.visual_cx, |store, cx| {
        assert!(store.set_chat_pinned(&chat_2.chat_id, true, cx).unwrap());

        // Reorder within pinned chats: [chat_1, chat_2] -> [chat_2, chat_1].
        store.reorder_chat_in_workspace(&ws_1.id, &chat_2.chat_id, &chat_1.chat_id, cx);

        // Cross-partition reorder (unpinned chat_3 -> pinned chat_2) is ignored.
        store.reorder_chat_in_workspace(&ws_1.id, &chat_3.chat_id, &chat_2.chat_id, cx);

        // Creating a new chat appends it to the tail of the workspace tab list (below pinned and existing chats).
        let chat_4 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Four".to_string()), cx)
            .expect("chat_4");
        store.ensure_chat_persisted(&chat_1.chat_id);
        store.ensure_chat_persisted(&chat_2.chat_id);
        store.ensure_chat_persisted(&chat_3.chat_id);
        store.ensure_chat_persisted(&chat_4.chat_id);

        chat_4
    });

    h.park();

    store.read_with(h.visual_cx, |store, _| {
        let ws1_chat_ids: Vec<ChatId> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(
            ws1_chat_ids,
            vec![
                chat_2.chat_id.clone(),
                chat_1.chat_id.clone(),
                chat_3.chat_id.clone(),
                chat_4.chat_id.clone(),
            ]
        );
    });

    // 3. Rehydrate from SQLite and verify pinned workspaces, pinned chats, and relative orders persist.
    let hydrated = h
        .runtime
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate state");

    let runtime = h.runtime.clone();
    let rehydrated_store = h.visual_cx.update(|window, cx| {
        let appearance = window.appearance();
        cx.new(|cx| AppState::hydrate(runtime, hydrated, appearance, cx))
    });

    rehydrated_store.read_with(h.visual_cx, |store, _| {
        let ws_state: Vec<(WorkspaceId, bool)> = store
            .workspaces()
            .iter()
            .map(|w| (w.id.clone(), w.pinned))
            .collect();

        assert_eq!(
            ws_state,
            vec![
                (ws_2.id.clone(), true),
                (ws_3.id.clone(), true),
                (ws_1.id.clone(), false),
            ]
        );

        let ws1_chats: Vec<(ChatId, bool)> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| (c.chat_id.clone(), c.pinned))
            .collect();

        assert_eq!(
            ws1_chats,
            vec![
                (chat_2.chat_id.clone(), true),
                (chat_1.chat_id.clone(), true),
                (chat_3.chat_id.clone(), false),
                (chat_4.chat_id.clone(), false),
            ]
        );
    });

    // 4. Close All Tabs silently skips pinned chats and only closes unpinned chats.
    let closed_count = store.update(h.visual_cx, |store, cx| {
        assert_eq!(store.closable_tab_count_in_workspace(&ws_1.id), 2);
        store
            .close_workspace_tabs(&ws_1.id, cx)
            .expect("close workspace tabs")
    });
    assert_eq!(closed_count, 2);

    store.read_with(h.visual_cx, |store, _| {
        let remaining: Vec<ChatId> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(
            remaining,
            vec![chat_2.chat_id.clone(), chat_1.chat_id.clone()]
        );
        assert_eq!(store.closable_tab_count_in_workspace(&ws_1.id), 0);
    });

    // 5. Archiving a pinned chat clears its pinned state in SQLite.
    store.update(h.visual_cx, |store, cx| {
        store
            .archive_chat(&chat_2.chat_id, cx)
            .expect("archive pinned chat");
    });

    let reopen_task = store.update(h.visual_cx, |store, cx| {
        store.reopen_chat_from_history(&chat_2.chat_id, cx)
    });
    let reopened = reopen_task.await.expect("reopen archived chat");
    assert!(
        !reopened.pinned,
        "archived chat must be unpinned on archive"
    );
}

#[gpui::test]
async fn empty_chat_tab_shows_close_button_disables_archive_menu_and_switches_on_content(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    let (ws, empty_chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-empty-chat-archive-guard"),
        Some("ArchiveGuard"),
        None,
        None,
    );
    let empty_to_close = h.create_chat(&ws.id, None, None);

    let empty_row_sel = format!("chat-row:{}", empty_chat.chat_id.as_str());
    let empty_close_sel = format!("chat-row-close:{}", empty_chat.chat_id.as_str());
    let empty_archive_sel = format!("chat-row-archive:{}", empty_chat.chat_id.as_str());
    let second_close_sel = format!("chat-row-close:{}", empty_to_close.chat_id.as_str());
    let second_archive_sel = format!("chat-row-archive:{}", empty_to_close.chat_id.as_str());

    // 1. Empty chat tabs render Close button instead of Archive button.
    assert!(
        h.bounds(&empty_close_sel).is_some(),
        "empty chat tab must show Close button"
    );
    assert!(
        h.bounds(&empty_archive_sel).is_none(),
        "empty chat tab must not show Archive button"
    );
    assert!(h.bounds(&second_close_sel).is_some());
    assert!(h.bounds(&second_archive_sel).is_none());

    // 2. Clicking the Close button on an empty chat tab closes it.
    h.click(&second_close_sel);

    store.read_with(h.visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_to_close.chat_id),
            "clicking Close on empty chat tab must close it"
        );
    });

    // 3. Right-click context menu on an empty chat tab renders Archive as disabled.
    h.right_click(&empty_row_sel);
    assert!(
        h.bounds("sidebar-chat-menu-archive").is_some(),
        "Archive item should still appear in context menu"
    );
    h.click("sidebar-chat-menu-archive");

    store.read_with(h.visual_cx, |store, _| {
        assert!(
            store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_chat.chat_id),
            "clicking disabled Archive menu item on an empty chat must not archive it"
        );
    });

    // Dismiss the open menu before updating content state.
    h.click_point(point(px(600.0), px(400.0)));

    // 4. Once the chat gains content, the tab button switches from Close to Archive.
    store.update(h.visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, now_ms(), cx);
    });
    h.park();
    assert!(
        h.bounds(&empty_archive_sel).is_some(),
        "chat with content must show Archive button"
    );
    assert!(
        h.bounds(&empty_close_sel).is_none(),
        "chat with content must replace Close button with Archive button"
    );

    // 5. Clearing activity back to empty reverts the tab button back to Close.
    store.update(h.visual_cx, |store, cx| {
        store.clear_chat_last_activity(&empty_chat.chat_id, cx);
    });
    h.park();
    assert!(
        h.bounds(&empty_close_sel).is_some(),
        "clearing chat activity back to empty must restore Close button"
    );
    assert!(
        h.bounds(&empty_archive_sel).is_none(),
        "clearing chat activity back to empty must hide Archive button"
    );

    // 6. Giving it content again enables the context menu Archive item and archives the chat.
    store.update(h.visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, now_ms(), cx);
    });
    h.park();
    h.right_click(&empty_row_sel);
    h.click("sidebar-chat-menu-archive");

    store.read_with(h.visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_chat.chat_id),
            "Archive menu item must archive chat once it has content"
        );
    });

    let history = h
        .runtime
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("history records");

    let archived = history
        .iter()
        .find(|r| r.chat_id == empty_chat.chat_id)
        .expect("archived chat persisted in SQLite");
    assert_eq!(archived.lifecycle, ChatLifecycle::Archived);
    assert!(
        history.iter().all(|r| r.chat_id != empty_to_close.chat_id),
        "closing an unpersisted empty chat tab must leave zero rows in SQLite history"
    );
}

#[gpui::test]
async fn sidebar_scrollbar_sits_clear_of_rows_reveals_only_on_scroll_and_isolates_sidebar_renders(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let sidebar = h.sidebar();

    let first_chat = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/sidebar-scrollbar-ws".to_string(),
                Some("Scrollbar Workspace".to_string()),
                cx,
            )
            .expect("add workspace");

        let mut first = None;

        for idx in 0..40 {
            let chat = store
                .create_chat(
                    Some(ws.id.clone()),
                    None,
                    Some(format!("Conversation Session {idx:02}")),
                    cx,
                )
                .expect("create sidebar chat");

            if first.is_none() {
                first = Some(chat);
            }
        }

        first.expect("first chat created")
    });

    h.park();

    let scroll_bounds = h
        .bounds("sidebar-workspace-scroll")
        .expect("sidebar scroll container bounds");
    let sb_host_bounds = h
        .bounds("sidebar-scrollbar-host")
        .expect("sidebar scrollbar host bounds");
    assert!(
        sb_host_bounds.size.height > px(50.0),
        "sidebar scrollbar host must fill scroll height, got {sb_host_bounds:?} (scroll={scroll_bounds:?})"
    );

    let row_bounds = h
        .bounds(&format!("chat-row:{}", first_chat.chat_id.as_str()))
        .expect("chat row bounds rendered");

    let find_sidebar_thumb = |vcx: &mut VisualTestContext| -> Option<(f32, f32, f32, f32)> {
        vcx.update(|window, _| {
            let scale = window.scale_factor();
            let expected_width = 6.0 * scale;
            let track_left = (f32::from(scroll_bounds.right()) - 12.0) * scale;
            let track_right = f32::from(scroll_bounds.right()) * scale + 0.5;
            let track_top = f32::from(scroll_bounds.origin.y) * scale - 0.5;
            let track_bottom = f32::from(scroll_bounds.bottom()) * scale + 0.5;

            window
                .painted_quads()
                .iter()
                .find(|q| {
                    (q.bounds.size.width.0 - expected_width).abs() < 1.0
                        && q.bounds.left().0 >= track_left
                        && q.bounds.right().0 <= track_right
                        && q.bounds.top().0 >= track_top
                        && q.bounds.bottom().0 <= track_bottom
                })
                .and_then(|q| {
                    q.background.as_solid().map(|color| {
                        (
                            q.bounds.left().0,
                            q.bounds.right().0,
                            q.bounds.top().0,
                            color.a,
                        )
                    })
                })
        })
    };

    let wheel_scroll = |vcx: &mut VisualTestContext, dy: f32| {
        vcx.simulate_event(ScrollEvent {
            position: scroll_bounds.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(dy))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::default(),
        });

        vcx.run_until_parked();
    };

    // 1. Scrollbar starts hidden with zero idle frames.
    assert_eq!(find_sidebar_thumb(h.visual_cx), None);
    assert_eq!(h.step_frame(0), 0);

    // 2. Sweeping cursor across the sidebar right edge must not pop out the scrollbar or redraw SidebarView.
    let renders_before_sweep = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    let right_edge_pos = point(scroll_bounds.right() - px(4.0), scroll_bounds.center().y);
    h.move_mouse(right_edge_pos);
    h.advance_frames(4, 50);

    assert_eq!(
        find_sidebar_thumb(h.visual_cx),
        None,
        "hovering hidden sidebar edge must not reveal the scrollbar"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        renders_before_sweep,
        "hovering hidden sidebar scrollbar track must not redraw SidebarView"
    );

    // Move cursor back inside the list before scrolling.
    h.move_mouse(scroll_bounds.center());

    // 3. Wheel scrolling fades the thumb in smoothly in the right gutter clear of row pills & text.
    wheel_scroll(h.visual_cx, -120.0);
    let renders_after_scroll_event = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    h.advance_frames(1, 50);
    let (_, _, _, mid_fade_in) =
        find_sidebar_thumb(h.visual_cx).expect("sidebar scrollbar should fade in while scrolling");
    h.advance_frames(4, 50);

    let (thumb_left, thumb_right, thumb_top_after_wheel, settled_alpha) =
        find_sidebar_thumb(h.visual_cx).expect("sidebar scrollbar should settle visible");
    let scale = h.visual_cx.update(|window, _| window.scale_factor());

    assert!(
        mid_fade_in > 0.0 && mid_fade_in < settled_alpha,
        "sidebar scrollbar should ease in smoothly ({mid_fade_in} vs {settled_alpha})"
    );
    assert!(
        thumb_left > f32::from(row_bounds.right()) * scale,
        "scrollbar thumb ({thumb_left}) must sit strictly to the right of sidebar row pill ({})",
        f32::from(row_bounds.right()) * scale
    );
    assert!(
        (thumb_right - (f32::from(scroll_bounds.right()) - 1.0) * scale).abs() < 1.0,
        "scrollbar thumb right edge ({thumb_right}) should hug sidebar right edge with 1px inset ({})",
        (f32::from(scroll_bounds.right()) - 1.0) * scale
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        renders_after_scroll_event,
        "scrollbar fade-in ticks must stay isolated from SidebarView::render"
    );

    // 4. Subsequent wheel scrolling while already visible moves the thumb downward immediately.
    wheel_scroll(h.visual_cx, -160.0);
    let (_, _, thumb_top_after_second_wheel, _) =
        find_sidebar_thumb(h.visual_cx).expect("thumb remains visible on continued scroll");
    assert!(
        thumb_top_after_second_wheel > thumb_top_after_wheel,
        "thumb should track scroll offset ({thumb_top_after_second_wheel} > {thumb_top_after_wheel})"
    );

    // 5. After 1s of inactivity, thumb smoothly fades out without re-rendering SidebarView.
    let renders_before_fade_out = sidebar.read_with(h.visual_cx, |s, _| s.render_count());
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(750));
    h.park();
    assert!(
        find_sidebar_thumb(h.visual_cx).is_some(),
        "sidebar scrollbar should remain visible before 1s hide delay"
    );

    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(350));
    h.park();
    h.advance_frames(1, 70);
    let (_, _, _, mid_fade_out) =
        find_sidebar_thumb(h.visual_cx).expect("sidebar scrollbar should fade out smoothly");
    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_alpha,
        "sidebar scrollbar should ease out smoothly ({mid_fade_out} vs {settled_alpha})"
    );
    h.advance_frames(6, 70);

    assert_eq!(
        find_sidebar_thumb(h.visual_cx),
        None,
        "sidebar scrollbar must hide completely after fade-out finishes"
    );
    assert_eq!(
        sidebar.read_with(h.visual_cx, |s, _| s.render_count()),
        renders_before_fade_out,
        "scrollbar fade-out ticks must not re-render SidebarView"
    );
    assert_eq!(h.step_frame(0), 0);

    // 6. While visible, hovering holds the scrollbar open and dragging scrolls the sidebar.
    wheel_scroll(h.visual_cx, 40.0);
    h.advance_frames(5, 45);

    let (_, _, visible_thumb_top, _) =
        find_sidebar_thumb(h.visual_cx).expect("scrollbar visible after wheel scroll");
    let thumb_grab_pos = point(
        scroll_bounds.right() - px(4.0),
        px(visible_thumb_top / scale + 8.0),
    );
    h.move_mouse(thumb_grab_pos);
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1500));
    h.park();

    assert!(
        find_sidebar_thumb(h.visual_cx).is_some(),
        "hovering visible sidebar scrollbar must hold it open past 1s"
    );

    let offset_before_drag = sidebar.read_with(h.visual_cx, |s, _| s.scroll_offset_y());
    h.visual_cx
        .simulate_mouse_down(thumb_grab_pos, MouseButton::Left, Modifiers::none());
    h.park();
    let drag_end = point(thumb_grab_pos.x, thumb_grab_pos.y + px(80.0));
    h.visual_cx
        .simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    h.park();
    h.visual_cx
        .simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    h.park();

    let offset_after_drag = sidebar.read_with(h.visual_cx, |s, _| s.scroll_offset_y());
    assert!(
        offset_after_drag < offset_before_drag - 10.0,
        "dragging visible sidebar scrollbar thumb must scroll sidebar ({offset_after_drag} < {offset_before_drag})"
    );

    // 7. Under reduce_motion, fade-in and fade-out snap immediately with zero fade frames.
    h.move_mouse(scroll_bounds.center());
    h.visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1100));
    h.park();

    assert_eq!(
        find_sidebar_thumb(h.visual_cx),
        None,
        "reduce_motion must snap sidebar scrollbar hidden once 1s delay expires"
    );

    wheel_scroll(h.visual_cx, -60.0);
    let (_, _, _, snapped_alpha) = find_sidebar_thumb(h.visual_cx)
        .expect("reduce_motion must snap sidebar scrollbar visible immediately on scroll");
    assert!(
        (snapped_alpha - settled_alpha).abs() < 0.01,
        "reduce_motion should snap straight to full alpha ({snapped_alpha} vs {settled_alpha})"
    );
    assert_eq!(h.step_frame(0), 0);
}

#[gpui::test]
async fn delete_workspace_dialog_offers_three_horizontal_actions_and_keep_data_restores_on_readd(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();

    let ws_path = h
        .temp_dir
        .path()
        .join("keep-data-ws")
        .to_string_lossy()
        .into_owned();

    let (ws, chat, term) = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace(ws_path.clone(), Some("Keep Data WS".to_string()), cx)
            .expect("add workspace");

        let chat = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Preserved Task".to_string()),
                cx,
            )
            .expect("create chat");
        store.ensure_chat_persisted(&chat.chat_id);

        store.save_chat_draft(
            &chat.chat_id,
            StoredComposerDraft {
                text: "keep this draft".to_string(),
                ..StoredComposerDraft::default()
            },
        );

        let term = store
            .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
            .expect("create workspace terminal");

        (ws, chat, term)
    });

    h.park();

    // 1. Open delete workspace dialog and verify all three action buttons align horizontally.
    overlays.update(h.visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    h.park();

    let with_data_bounds = h
        .bounds("confirm-ok:confirm-delete-workspace")
        .expect("Delete this workspace and its data button must render");
    let keep_data_bounds = h
        .bounds("confirm-keep-data:confirm-delete-workspace")
        .expect("Delete this workspace button must render");
    let cancel_bounds = h
        .bounds("confirm-cancel:confirm-delete-workspace")
        .expect("Cancel button must render");

    assert!(
        (f32::from(with_data_bounds.center().y) - f32::from(keep_data_bounds.center().y)).abs()
            <= 2.0
            && (f32::from(keep_data_bounds.center().y) - f32::from(cancel_bounds.center().y)).abs()
                <= 2.0,
        "three workspace delete actions must be laid out horizontally: with_data={with_data_bounds:?}, keep_data={keep_data_bounds:?}, cancel={cancel_bounds:?}"
    );

    let mut xs = [with_data_bounds, keep_data_bounds, cancel_bounds];
    xs.sort_by(|a, b| f32::from(a.origin.x).total_cmp(&f32::from(b.origin.x)));
    assert!(
        xs[0].right() <= xs[1].left() && xs[1].right() <= xs[2].left(),
        "horizontal delete dialog buttons must not overlap: {xs:?}"
    );

    // 2. Clicking Cancel keeps the workspace and its chat intact.
    h.click("confirm-cancel:confirm-delete-workspace");
    store.read_with(h.visual_cx, |s, _| {
        assert_eq!(s.workspaces().len(), 1);
        assert_eq!(s.chats().len(), 1);
    });

    // 3. Clicking "Delete this workspace" removes it from active views while preserving DB rows.
    overlays.update(h.visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    h.park();
    h.click("confirm-keep-data:confirm-delete-workspace");

    store.read_with(h.visual_cx, |s, _| {
        assert!(s.workspaces().is_empty());
        assert!(s.chats().is_empty());
        assert!(s.terminals().is_empty());
        assert!(s.draft_for_chat(&chat.chat_id).is_none());
    });

    let hydrated_removed = h
        .runtime
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate after keep-data remove");
    assert!(hydrated_removed.workspaces.is_empty());
    assert_eq!(hydrated_removed.removed_workspaces.len(), 1);
    assert_eq!(hydrated_removed.removed_workspaces[0].id, ws.id);
    assert!(hydrated_removed.chats.is_empty());
    assert!(hydrated_removed.terminals.is_empty());

    // 4. Re-adding the same folder restores the original workspace ID and rehydrates saved data.
    let restored_ws = store.update(h.visual_cx, |s, cx| {
        s.add_workspace(ws_path.clone(), None, cx)
            .expect("re-add previously removed workspace")
    });
    assert_eq!(
        restored_ws.id, ws.id,
        "re-adding a keep-data removed workspace must reuse its original ID"
    );

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats().iter().any(|c| c.chat_id == chat.chat_id)
                    && s.terminals().iter().any(|t| t.id == term.id)
                    && s.draft_for_chat(&chat.chat_id)
                        .is_some_and(|d| d.text == "keep this draft")
            })
        })
        .await,
        "re-adding workspace must restore preserved chats, terminals, and drafts"
    );

    // 5. Clicking "Delete this workspace and its data" permanently purges SQLite rows.
    overlays.update(h.visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    h.park();
    h.click("confirm-ok:confirm-delete-workspace");

    let hydrated_deleted = h
        .runtime
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate after delete with data");
    assert!(hydrated_deleted.workspaces.is_empty());
    assert!(hydrated_deleted.removed_workspaces.is_empty());
    assert!(hydrated_deleted.chats.is_empty());

    let fresh_ws = store.update(h.visual_cx, |s, cx| {
        s.add_workspace(ws_path, None, cx)
            .expect("add workspace after full delete")
    });
    assert_ne!(
        fresh_ws.id, ws.id,
        "re-adding after deleting with data must create a brand-new workspace ID"
    );
}

#[gpui::test]
async fn sidebar_bots_section_matches_workspaces_header_hover_collapse_and_context_menu(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();
    let overlays = h.overlays();
    let sidebar = h.sidebar();

    let bot_id = BotId::from("bot-sidebar-1");
    let bot_ws_id = WorkspaceId::from("ws-bot-sidebar-1");

    let ws_path = h
        .temp_dir
        .path()
        .join("sidebar-bots-ws")
        .to_string_lossy()
        .into_owned();

    store.update(h.visual_cx, |s, cx| {
        let _ = s
            .add_workspace(ws_path, Some("Sidebar Bots WS".to_string()), cx)
            .expect("add workspace");

        let now = now_ms();

        let summary = BotSummary {
            bot: BotRecord {
                id: bot_id.clone(),
                name: "Research Bot".to_string(),
                slug: "research-bot".to_string(),
                workspace_id: bot_ws_id,
                provider_id: ProviderId::from("claude"),
                model_override: None,
                thought_level_override: None,
                permission_mode: None,
                avatar_emoji: Some("🤖".to_string()),
                avatar_color: None,
                home_chat_id: None,
                first_run: false,
                paused: false,
                sort_order: 0,
                config: serde_json::json!({}),
                created_at_ms: now,
                updated_at_ms: now,
            },
            specialty_preview: Some("Deep research".to_string()),
            needs_you_count: 1,
            active_run_count: 0,
        };

        s.apply_bot_catalog(
            Arc::new(BotCatalogSnapshot {
                bots: vec![summary],
            }),
            cx,
        );
    });

    h.park();

    let scroll_bounds = h
        .bounds("sidebar-workspace-scroll")
        .expect("unified sidebar scroll area rendered");
    let bots_header = h
        .bounds("sidebar-bots-header")
        .expect("bots section header rendered");
    let ws_header = h
        .bounds("sidebar-workspaces-header")
        .expect("workspaces section header rendered");

    // 1. Bots and Workspaces headers share identical geometry inside the unified scroll area.
    assert!(
        bots_header.origin.y >= scroll_bounds.origin.y && ws_header.origin.y > bots_header.origin.y,
        "Bots header must sit inside the main scroll container above Workspaces header"
    );
    assert!(
        (f32::from(bots_header.origin.x) - f32::from(ws_header.origin.x)).abs() <= 1.0
            && (f32::from(bots_header.size.height) - f32::from(ws_header.size.height)).abs() <= 1.0,
        "Bots and Workspaces headers must share left alignment and height: bots={bots_header:?}, ws={ws_header:?}"
    );

    // 2. Resting state: create-bot `+` button is hidden and schedules no idle frames.
    let away = point(px(640.0), px(280.0));
    assert!(
        h.bounds("sidebar-create-bot").is_none(),
        "create bot button must be hidden at rest"
    );
    assert_eq!(
        h.step_frame(0),
        0,
        "hidden create bot button must not schedule idle animation frames"
    );

    // 3. Hovering Bots header fades in `+`, stays visible when hovered, and opens BotFormDialog.
    h.move_mouse(bots_header.center());
    assert!(
        h.bounds("sidebar-create-bot").is_some(),
        "hovering Bots header must reveal sidebar-create-bot"
    );
    assert!(
        h.step_frame(32) > 0,
        "hovering Bots header must drive spring fade-in"
    );
    h.step_frame(500);
    assert_eq!(h.step_frame(0), 0);

    let create_btn = h
        .bounds("sidebar-create-bot")
        .expect("create bot button visible while hovered");
    h.move_mouse(create_btn.center());
    assert!(h.bounds("sidebar-create-bot").is_some());

    h.click_point(create_btn.center());
    assert!(
        overlays.read_with(h.visual_cx, |o, _| o.is_bot_form_open()),
        "clicking hovered sidebar-create-bot must open BotFormDialog"
    );

    // Harness Select inside BotFormDialog must stack above the modal so items are clickable.
    let provider_trigger = h
        .bounds("bot-form-provider-select")
        .expect("harness select trigger inside BotFormDialog");

    h.visual_cx.simulate_mouse_down(
        provider_trigger.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    h.park();

    assert!(
        h.visual_cx
            .read(|cx| nmd_ui::is_select_open("bot-form-provider-select", cx)),
        "clicking harness trigger must open provider dropdown"
    );

    let second_item = h
        .bounds("select-item:bot-form-provider-select:1")
        .expect("second harness option rendered in dropdown menu");
    h.visual_cx
        .simulate_mouse_down(second_item.center(), MouseButton::Left, Modifiers::none());
    h.park();

    assert!(
        !h.visual_cx
            .read(|cx| nmd_ui::is_select_open("bot-form-provider-select", cx)),
        "clicking a dropdown option above the modal must select and close the dropdown"
    );
    assert!(
        overlays.read_with(h.visual_cx, |o, _| o.is_bot_form_open()),
        "selecting a harness option must keep BotFormDialog open"
    );

    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.step_frame(
        (OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50)).as_millis() as u64,
    );

    // 4. MouseExitEvent clears bots header hover and unmounts `+`.
    h.move_mouse(bots_header.center());
    h.step_frame(500);
    assert!(h.bounds("sidebar-create-bot").is_some());

    h.visual_cx.simulate_event(MouseExitEvent {
        position: point(px(-10.0), bots_header.center().y),
        modifiers: Modifiers::default(),
        pressed_button: None,
    });

    h.park();
    assert!(
        !sidebar.read_with(h.visual_cx, |s, cx| s.is_bots_header_hovered(cx)),
        "MouseExitEvent must clear bots header hover"
    );
    h.step_frame(500);
    assert!(
        h.bounds("sidebar-create-bot").is_none(),
        "window exit must hide sidebar-create-bot once fade-out settles"
    );

    // 5. Bot row aligns to 32px row height and opens right-click context menu.
    let bot_row_sel = format!("sidebar-bot-row:{}", bot_id.as_str());
    let bot_row_bounds = h
        .bounds(&bot_row_sel)
        .expect("bot row rendered inside Bots section");

    assert!(
        (f32::from(bot_row_bounds.size.height) - 32.0).abs() <= 1.0,
        "bot row height must align with workspace 32px rows, got {:?}",
        bot_row_bounds.size.height
    );

    h.right_click(&bot_row_sel);
    assert!(
        sidebar.read_with(h.visual_cx, |s, cx| s.is_bot_context_menu_open(cx)),
        "right-clicking a bot row must open the bot context menu"
    );
    assert!(
        h.bounds("sidebar-bot-menu-new-chat").is_some()
            && h.bounds("sidebar-bot-menu-edit").is_some()
            && h.bounds("sidebar-bot-menu-delete").is_some(),
        "bot context menu must expose New Chat, Edit, and Delete items"
    );

    // Dismiss context menu before testing section collapse.
    h.click_point(away);
    h.step_frame(
        (OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20)).as_millis() as u64,
    );
    assert!(!sidebar.read_with(h.visual_cx, |s, cx| s.is_bot_context_menu_open(cx)));

    // 6. Clicking Bots toggle collapses and unmounts the body after CollapsibleMotion::EXIT_DURATION.
    assert!(h.bounds("sidebar-bots-reveal").is_some());
    h.click("sidebar-bots-toggle");
    assert!(
        sidebar.read_with(h.visual_cx, |s, cx| s.is_bots_section_collapsed(cx)),
        "clicking sidebar-bots-toggle must mark Bots section collapsed"
    );

    h.visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));
    h.park();
    assert!(
        h.bounds("sidebar-bots-reveal").is_none(),
        "collapsed Bots body must unmount after EXIT_DURATION"
    );

    // Clicking Bots toggle again expands the section back open.
    h.click("sidebar-bots-toggle");
    assert!(!sidebar.read_with(h.visual_cx, |s, cx| s.is_bots_section_collapsed(cx)));
    assert!(h.bounds("sidebar-bots-reveal").is_some());
}
