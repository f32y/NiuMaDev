use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui::{
    Modifiers, MouseButton, MouseExitEvent, OperatingSystem, ScrollDelta, ScrollEvent,
    ScrollSource, TestAppContext, TouchPhase, VisualTestContext, point, px,
};
use gpui_tokio::Tokio;
use nmd_base::FieldPatch;
use nmd_base::id::{
    ChatId, ExternalChatId, ProviderId, TerminalProfileId, TranscriptItemId, WorkspaceId,
};
use nmd_chat::agent_client::{
    BoxFuture, ClientEvent, PromptOutcome, PromptStopReason, PromptSubmission,
};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{TestAgentClient, simple_client_factory};
use nmd_chat_ui::PreparedRow;
use nmd_protocol::chat::{
    AssistantMessageItem, ChatBackendMeta, ChatPatch, ChatPhase, ChatSnapshot, TranscriptItem,
    UserMessageItem, ViewCursor, ViewOp, ViewSlots,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::terminal::{
    TerminalPreferencesPatch, TerminalProfile, TerminalProfileIcon, TerminalProfileSource,
};
use nmd_protocol::trust::WorkspaceTrustPrepareResult;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::Database;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::provider::ProviderOptions;
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use nmd_ui::{CollapsibleMotion, OverlayMotion};
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::time::sleep;

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view, mount_main_view_raw,
    pump_until, wait_for_runtime,
};
use super::helpers::mock_streaming_factory;
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::{AppState, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH, display_chat_title};

#[gpui::test]
async fn workspace_chat_lifecycle_persistence_and_nav_history(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let (ws_alpha, chat_1, chat_2, fork_task) = store.update(visual_cx, |store, cx| {
        assert!(!store.providers().is_empty(), "default providers seeded");
        let ws_a = store
            .add_workspace("/tmp/alpha-repo".to_string(), Some("Alpha".to_string()), cx)
            .expect("add alpha workspace");
        let ws_b = store
            .add_workspace("/tmp/beta-repo".to_string(), None, cx)
            .expect("add beta workspace");
        assert_eq!(ws_b.name, "beta-repo");

        let c1 = store
            .create_chat(
                Some(ws_a.id.clone()),
                None,
                Some("First Task".to_string()),
                cx,
            )
            .expect("create chat 1");

        let c2 = store
            .create_chat(
                Some(ws_b.id.clone()),
                None,
                Some("Second Task".to_string()),
                cx,
            )
            .expect("create chat 2");

        store
            .rename_chat(&c1.chat_id, Some("Renamed Alpha Task"), cx)
            .expect("rename chat 1");
        store.ensure_chat_persisted(&c2.chat_id);
        let fork_task = store.fork_chat(&c1.chat_id, cx);
        (ws_a, c1, c2, fork_task)
    });
    let forked = fork_task.await.expect("fork chat 1");
    assert!(forked.title.contains("Renamed Alpha Task"));

    visual_cx.run_until_parked();

    // Back/forward history navigation walks fork -> chat_2 -> chat_1 and forward again.
    store.update(visual_cx, |store, cx| {
        assert_eq!(store.active_chat_id(), Some(&forked.chat_id));
        assert!(store.can_go_back());
        assert!(!store.can_go_forward());

        assert!(store.go_back(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_2.chat_id));
        assert!(store.can_go_forward());

        assert!(store.go_back(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_1.chat_id));
        assert_eq!(
            store.topbar_slice().chat_title.as_deref(),
            Some("Renamed Alpha Task")
        );
        assert_eq!(
            store.topbar_slice().workspace_name.as_deref(),
            Some("Alpha")
        );

        assert!(store.go_forward(cx));
        assert_eq!(store.active_chat_id(), Some(&chat_2.chat_id));
    });

    // Hibernate and resume roundtrip updates state and LRU membership.
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_2.chat_id, cx);
        let active = store.active_chat().expect("active chat present");
        assert!(active.hibernated);
        assert!(!store.background_views().contains(&chat_2.chat_id));
        store.resume_chat(&chat_2.chat_id, cx);
        let resumed = store.active_chat().expect("resumed chat present");
        assert!(!resumed.hibernated);
        assert!(store.background_views().contains(&chat_2.chat_id));
    });

    // Sidebar width clamping and persistence.
    store.update(visual_cx, |store, cx| {
        store.set_sidebar_width_live(90.0, cx);
        assert_eq!(store.sidebar_width(), SIDEBAR_MIN_WIDTH);
        store.commit_sidebar_width(900.0, cx);
        assert_eq!(store.sidebar_width(), SIDEBAR_MAX_WIDTH);
        store.commit_sidebar_width(312.0, cx);
        assert_eq!(store.sidebar_width(), 312.0);
    });

    // Delete forked chat and verify persistence on reopen.
    store.update(visual_cx, |store, cx| {
        store.delete_chat(&forked.chat_id, cx).expect("delete fork");

        assert!(
            !store
                .chats()
                .iter()
                .any(|chat| chat.chat_id == forked.chat_id)
        );
    });

    visual_cx.run_until_parked();
    store
        .read_with(visual_cx, |s, _| s.runtime().clone())
        .flush_db()
        .await;

    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");
    assert_eq!(hydrated.workspaces.len(), 2);
    assert_eq!(hydrated.workspaces[0].id, ws_alpha.id);
    assert_eq!(hydrated.chats.len(), 2);
    assert!(hydrated.chats.iter().any(|chat| {
        chat.chat_id == chat_1.chat_id && chat.effective_title() == "Renamed Alpha Task"
    }));
    assert_eq!(hydrated.persisted_app_state.desktop_ui.sidebar_width, 312);
}

#[gpui::test]
async fn sidebar_toggle_animates_width_smoothly_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let open_width = f32::from(
        visual_cx
            .debug_bounds("main-sidebar-animated-wrapper")
            .expect("sidebar wrapper bounds")
            .size
            .width,
    );
    assert!(open_width >= SIDEBAR_MIN_WIDTH);

    store.update(visual_cx, |store, cx| {
        store.toggle_sidebar(cx);
    });
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(50));

    let frame_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        frame_callbacks > 0,
        "sidebar toggle spring should schedule animation frames"
    );

    let mid_width = f32::from(
        visual_cx
            .debug_bounds("main-sidebar-animated-wrapper")
            .expect("mid-collapse sidebar bounds")
            .size
            .width,
    );

    assert!(
        mid_width > 5.0 && mid_width < open_width - 5.0,
        "sidebar width should animate smoothly mid-collapse, got {mid_width} (from {open_width})"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(600));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    let settled_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        settled_callbacks, 0,
        "settled sidebar spring must not schedule idle frames"
    );

    let closed_width = f32::from(
        visual_cx
            .debug_bounds("main-sidebar-animated-wrapper")
            .expect("collapsed sidebar bounds")
            .size
            .width,
    );

    assert!(
        closed_width <= 0.5,
        "sidebar width should settle to 0px, got {closed_width}"
    );

    // With reduce_motion enabled, reopening snaps immediately without waiting on frames.
    store.update(visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        store.toggle_sidebar(cx);
    });

    visual_cx.run_until_parked();
    let reduced_callbacks = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        reduced_callbacks, 0,
        "reduce_motion must skip sidebar animation frames"
    );

    let snapped_width = f32::from(
        visual_cx
            .debug_bounds("main-sidebar-animated-wrapper")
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
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/stream-repo".to_string(),
                Some("Stream".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Live Stream".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat pane exists")
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-1"),
                        turn: 1,
                        text: "Stream tokens".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-1"),
                        turn: 1,
                        text: "Starting".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: true,
                        created_at_ms: 1100,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Prompting,
                    title: "Live Stream".to_string(),
                    active_turn_started_at_ms: Some(1000),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let (topbar_before, sidebar_before, composer_before, status_before, chat_before) = view
        .read_with(visual_cx, |v, cx| {
            let ws = v.workspace_view().read(cx);

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                ws.composer_view().read(cx).render_count(),
                ws.status_bar().read(cx).render_count(),
                chat_view.read(cx).render_count(),
            )
        });

    for rev in 2..=6 {
        chat_view.update(visual_cx, |pane, cx| {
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

        visual_cx.run_until_parked();
    }

    let (topbar_after, sidebar_after, composer_after, status_after, chat_after) =
        view.read_with(visual_cx, |v, cx| {
            let ws = v.workspace_view().read(cx);

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                ws.composer_view().read(cx).render_count(),
                ws.status_bar().read(cx).render_count(),
                chat_view.read(cx).render_count(),
            )
        });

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
    init_test_app(cx);
    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open in-memory runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge, cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Demo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    visual_cx.run_until_parked();
    let chats_before = store.read_with(visual_cx, |store, _| store.chats().len());
    assert!(
        !store.read_with(visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "workspace should start expanded"
    );
    let plus_selector: &'static str =
        Box::leak(format!("ws-add-chat:{}", ws.id.as_str()).into_boxed_str());
    click_debug(visual_cx, plus_selector);
    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());

    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_new_tab_menu_id()),
        Some(ws.id.clone()),
        "clicking workspace plus button must open NewTabMenu"
    );
    assert!(
        !store.read_with(visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "clicking workspace plus button must not collapse the workspace list"
    );
    click_debug(visual_cx, "sidebar-new-tab-chat");

    store.read_with(visual_cx, |store, _| {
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

    let toggle_selector: &'static str =
        Box::leak(format!("ws-toggle:{}", ws.id.as_str()).into_boxed_str());
    click_debug(visual_cx, toggle_selector);
    assert!(
        store.read_with(visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "clicking workspace header label should still collapse the workspace list"
    );
}

#[gpui::test]
async fn workspace_trust_modal_prompts_for_repo_scripts_and_persists_approval(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::write(
        project_dir.path().join(".mcp.json"),
        "{\"mcpServers\":{\"local\":{\"command\":\"node\"}}}\n",
    )
    .expect("write .mcp.json");

    let bridge =
        AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(mock_streaming_factory()))
            .expect("open runtime");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("ScriptedRepo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Trust Check".to_string()),
                cx,
            )
            .expect("create chat");
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Hello scripted repo", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("modal-card:workspace-trust-modal")
                .is_some()
        })
        .await,
        "WorkspaceTrust modal must open when repo contains unapproved .mcp.json"
    );

    click_debug_no_park(visual_cx, "trust-approve-btn");

    // Wait for deferred prompt submission to complete its streamed turn.
    let mut completed = false;

    for _ in 0..120 {
        visual_cx.run_until_parked();

        completed = view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|chat| {
                    chat.read(cx)
                        .rows()
                        .iter()
                        .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                })
        });

        if completed {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        completed,
        "approving WorkspaceTrust modal must dispatch the deferred prompt and complete the turn"
    );
    let cached_trust = store.read_with(visual_cx, |store, _| {
        store.repo_script_trust_for(&ws.id).cloned()
    });
    assert!(
        cached_trust.is_some(),
        "approving WorkspaceTrust modal must refresh in-memory repo script trust cache"
    );

    // Provider-level CODEX_HOME override must be honored when writing native Codex trust config.
    let custom_codex_home = data_dir.path().join("custom-codex-home");

    let mut codex_provider = store
        .read_with(visual_cx, |store, _| store.providers().to_vec())
        .into_iter()
        .find(|p| p.ty() == ProviderType::Codex)
        .expect("builtin codex provider");

    if let ProviderOptions::Codex(ref mut opts) = codex_provider.options {
        opts.home_path = custom_codex_home.to_string_lossy().to_string();
    }

    let prepared = bridge
        .prepare_workspace_trust(&ws, &codex_provider, true)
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
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");
    let ws_path = ws_dir.path().to_string_lossy().to_string();

    {
        let now = now_ms();
        let ws_path_seed = ws_path.clone();

        let (db, ()) = Database::open_and_hydrate(temp_dir.path().join("nmd.sqlite"), move |db| {
            let ws = WorkspaceConfig {
                id: WorkspaceId::from("ws-legacy"),
                name: "LegacyRepo".to_string(),
                root_path: ws_path_seed.clone(),
                additional_dirs: Vec::new(),
                trust_policy: None,
                default_provider_id: None,
                workspace_type: WorkspaceType::Standard,
                bot_id: None,
                temporary: false,
                pinned: false,
                created_at_ms: now,
                updated_at_ms: now,
            };
            db.upsert_workspace(&ws, None)?;

            let untitled_chat = ChatRecord {
                chat_id: ChatId::from("chat-legacy-untitled"),
                workspace_id: ws.id.clone(),
                provider_id: None,
                provider_type: ProviderType::Antigravity,
                external_chat_id: ExternalChatId::from("ext-legacy-untitled"),
                cwd: ws_path_seed,
                title: String::new(),
                custom_title: None,
                lifecycle: ChatLifecycle::Open,
                hibernated: false,
                pinned: false,
                chat_type: ChatType::Main,
                parent_chat_id: None,
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order: 0,
                last_mode_id: None,
                last_model_id: None,
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: ChatBackendMeta::default(),
                created_at_ms: now,
                updated_at_ms: now,
                last_activity_at_ms: None,
                archived_at_ms: None,
            };

            db.upsert_chat(&untitled_chat)
        })
        .expect("open sqlite");
        drop(db);
    }

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (en_empty, en_blank, en_trimmed) = visual_cx.update(|_window, cx| {
        (
            display_chat_title("", cx).to_string(),
            display_chat_title("   ", cx).to_string(),
            display_chat_title("  Release Fix  ", cx).to_string(),
        )
    });
    assert_eq!(en_empty, "New Chat");
    assert_eq!(en_blank, "New Chat");
    assert_eq!(en_trimmed, "Release Fix");

    let sidebar_title_bounds = visual_cx
        .debug_bounds("chat-row-title:chat-legacy-untitled")
        .expect("sidebar chat title bounds");
    assert!(
        sidebar_title_bounds.size.width > px(0.0) && sidebar_title_bounds.size.height > px(0.0),
        "untitled sidebar chat row must render fallback label instead of collapsing to zero height"
    );

    let topbar_title_bounds = visual_cx
        .debug_bounds("breadcrumb-chat-title")
        .expect("topbar breadcrumb chat title bounds");
    assert!(
        topbar_title_bounds.size.width > px(20.0) && topbar_title_bounds.size.height > px(0.0),
        "topbar breadcrumb must render fallback title for empty chat title"
    );
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let forked = store
        .update(visual_cx, |store, cx| {
            store.fork_chat(&ChatId::from("chat-legacy-untitled"), cx)
        })
        .await
        .expect("fork untitled chat");
    assert_eq!(forked.title, "New Chat (Fork)");

    store.update(visual_cx, |store, cx| {
        store.toggle_locale(cx);
    });
    visual_cx.run_until_parked();
    let zh_empty = visual_cx.update(|_window, cx| display_chat_title("", cx).to_string());
    assert_eq!(zh_empty, "新建对话");
}

#[gpui::test]
async fn sidebar_workspace_list_aligns_section_header_indentation_spacing_and_row_actions(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (store, overlays, sidebar) = view.read_with(visual_cx, |v, _| {
        (v.state().clone(), v.overlays().clone(), v.sidebar().clone())
    });

    let (ws, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-sidebar".to_string(),
                Some("NiuMaDev".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Sidebar Polish".to_string()),
                cx,
            )
            .expect("create chat a");

        let chat_b = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Active Session".to_string()),
                cx,
            )
            .expect("create chat b");

        (ws, chat_a, chat_b)
    });

    visual_cx.run_until_parked();

    // 1. Workspaces section header reveals the Add Workspace button on hover and collapses the list.
    let section_header = visual_cx
        .debug_bounds("sidebar-workspaces-header")
        .expect("workspaces section header bounds");
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "add workspace button must stay hidden until hovering the Workspaces header"
    );

    visual_cx.simulate_mouse_move(section_header.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-add-workspace");
    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_add_workspace_open()),
        "clicking section header plus button must open Add Workspace dialog"
    );

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx.run_until_parked();

    // 2. Indented chat titles align vertically with the workspace name and use 1px row spacing.
    let ws_header_sel: &'static str =
        Box::leak(format!("ws-header:{}", ws.id.as_str()).into_boxed_str());
    let ws_name_sel: &'static str =
        Box::leak(format!("ws-name:{}", ws.id.as_str()).into_boxed_str());
    let row_a_sel: &'static str =
        Box::leak(format!("chat-row:{}", chat_a.chat_id.as_str()).into_boxed_str());

    let row_b_sel: &'static str =
        Box::leak(format!("chat-row:{}", chat_b.chat_id.as_str()).into_boxed_str());
    let title_a_sel: &'static str =
        Box::leak(format!("chat-row-title:{}", chat_a.chat_id.as_str()).into_boxed_str());
    let ws_header_bounds = visual_cx
        .debug_bounds(ws_header_sel)
        .expect("workspace header bounds");

    let ws_name_bounds = visual_cx
        .debug_bounds(ws_name_sel)
        .expect("workspace name bounds");
    let row_a_bounds = visual_cx
        .debug_bounds(row_a_sel)
        .expect("chat a row bounds");
    let row_b_bounds = visual_cx
        .debug_bounds(row_b_sel)
        .expect("chat b row bounds");
    let title_a_bounds = visual_cx
        .debug_bounds(title_a_sel)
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
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id.clone())
    );
    let ws_more_sel: &'static str =
        Box::leak(format!("ws-more:{}", ws.id.as_str()).into_boxed_str());
    click_debug(visual_cx, ws_more_sel);

    assert!(
        visual_cx.debug_bounds("sidebar-ws-menu-new-chat").is_some(),
        "clicking workspace more button must open workspace context menu"
    );
    assert!(
        !store.read_with(visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)),
        "clicking workspace more button must not collapse workspace"
    );

    // Dismiss the workspace menu before interacting with chat rows underneath the popup.
    visual_cx.simulate_click(point(px(640.0), px(260.0)), Modifiers::none());
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("sidebar-ws-menu-new-chat").is_none());
    let chat_a_row_sel: &'static str =
        Box::leak(format!("chat-row:{}", chat_a.chat_id.as_str()).into_boxed_str());
    let chat_a_row_bounds = visual_cx
        .debug_bounds(chat_a_row_sel)
        .expect("chat row bounds");

    visual_cx.simulate_mouse_down(
        chat_a_row_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        chat_a_row_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id.clone()),
        "right-clicking inactive chat row must not switch active chat"
    );

    click_debug(visual_cx, "sidebar-chat-menu-rename");

    let rename_input = sidebar.read_with(visual_cx, |s, _| {
        assert!(
            s.is_renaming(),
            "rename menu action must start inline rename"
        );
        s.rename_input().clone()
    });

    let rename_slot_bounds = visual_cx
        .debug_bounds("text-input-inline-slot")
        .expect("sidebar inline rename text slot bounds");
    assert_eq!(
        rename_slot_bounds.origin.x, title_a_bounds.origin.x,
        "sidebar inline rename text must align horizontally with display title"
    );
    rename_input.read_with(visual_cx, |input, _| {
        assert_eq!(input.text(), "Sidebar Polish");
        assert_eq!(input.selected_text(), Some("Sidebar Polish"));
    });

    // Clicking outside cancels sidebar inline rename.
    visual_cx.simulate_click(point(px(640.0), px(260.0)), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(!sidebar.read_with(visual_cx, |s, _| s.is_renaming()));

    // Collapsing the Workspaces section flips logical state immediately and unmounts rows after exit.
    click_debug(visual_cx, "sidebar-workspaces-toggle");
    assert!(sidebar.read_with(visual_cx, |s, _| s.is_workspaces_section_collapsed()));
    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds(ws_header_sel).is_none());
}

#[gpui::test]
async fn sidebar_new_tab_menu_and_workspace_default_provider_resolution(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (store, sidebar, overlays) = view.read_with(visual_cx, |v, _| {
        (v.state().clone(), v.sidebar().clone(), v.overlays().clone())
    });

    let (ws_a, ws_b, claude_id, codex_id) = store.update(visual_cx, |store, cx| {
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
        // Bug 9.2 regression check: ws_a must inherit ws_a's default provider (claude), not ws_b's.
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
            TerminalProfile {
                id: TerminalProfileId::from("pwsh"),
                name: "PowerShell".to_string(),
                command: "/nonexistent/pwsh".to_string(),
                args: Vec::new(),
                starting_directory: None,
                env: BTreeMap::new(),
                icon: TerminalProfileIcon::Powershell,
                hidden: false,
                source: TerminalProfileSource::Detected,
                color_scheme_id: None,
            },
            TerminalProfile {
                id: TerminalProfileId::from("git-bash"),
                name: "Git Bash".to_string(),
                command: "/nonexistent/bash".to_string(),
                args: Vec::new(),
                starting_directory: None,
                env: BTreeMap::new(),
                icon: TerminalProfileIcon::Bash,
                hidden: false,
                source: TerminalProfileSource::Detected,
                color_scheme_id: None,
            },
            TerminalProfile {
                id: TerminalProfileId::from("cmd"),
                name: "Command Prompt".to_string(),
                command: "/nonexistent/cmd".to_string(),
                args: Vec::new(),
                starting_directory: None,
                env: BTreeMap::new(),
                icon: TerminalProfileIcon::Cmd,
                hidden: false,
                source: TerminalProfileSource::Detected,
                color_scheme_id: None,
            },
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

    visual_cx.run_until_parked();

    // Open NewTabMenu on ws_b and verify only the 3 expected items render:
    // New Chat Tab, the default terminal profile, and Manage Terminal Profiles.
    let plus_b_sel: &'static str =
        Box::leak(format!("ws-add-chat:{}", ws_b.id.as_str()).into_boxed_str());
    let plus_b_bounds = visual_cx
        .debug_bounds(plus_b_sel)
        .expect("ws_b plus button bounds");
    visual_cx.simulate_click(plus_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.test_open_new_tab_menu_id()),
        Some(ws_b.id.clone())
    );

    let new_chat_bounds = visual_cx
        .debug_bounds("sidebar-new-tab-chat")
        .expect("New Chat Tab item in NewTabMenu");

    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-provider:claude")
            .is_none(),
        "NewTabMenu must not list individual provider entries"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-provider:codex")
            .is_none(),
        "NewTabMenu must not list individual provider entries"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal:git-bash")
            .is_some(),
        "NewTabMenu must show the default terminal profile"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal:pwsh")
            .is_none(),
        "NewTabMenu must not show non-default terminal profiles"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal:cmd")
            .is_none(),
        "NewTabMenu must not show non-default terminal profiles"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal-default")
            .is_none(),
        "NewTabMenu must not show generic terminal fallback when a default profile exists"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-manage-terminals")
            .is_some(),
        "NewTabMenu must show Manage Terminal Profiles"
    );

    // 1. Clicking New Chat Tab creates a chat using ws_b's default provider (codex).
    visual_cx.simulate_click(new_chat_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |store, _| {
        let active = store.active_chat().expect("newly created chat active");
        assert_eq!(active.workspace_id, ws_b.id);
        assert_eq!(active.provider_id, codex_id);
        assert_ne!(active.provider_id, claude_id);
    });

    // 2. Re-open NewTabMenu and click the default terminal profile to open a terminal tab.
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    let plus_b_bounds = visual_cx
        .debug_bounds(plus_b_sel)
        .expect("ws_b plus button bounds");
    visual_cx.simulate_click(plus_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-new-tab-terminal:git-bash");

    store.read_with(visual_cx, |store, _| {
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
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::POPOVER_EXIT_DURATION + Duration::from_millis(20));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    click_debug_no_park(visual_cx, plus_b_sel);
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-new-tab-manage-terminals");
    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_settings_open()),
        "clicking Manage Terminal Profiles must open settings"
    );

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    // 4. When no terminal profiles exist, NewTabMenu falls back to the generic Terminal item.
    store.update(visual_cx, |store, cx| {
        store.set_detected_terminal_profiles(Vec::new(), cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, plus_b_sel);

    assert!(visual_cx.debug_bounds("sidebar-new-tab-chat").is_some());
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-terminal-default")
            .is_some(),
        "NewTabMenu must show generic Terminal fallback when no profiles are available"
    );
    assert!(
        visual_cx
            .debug_bounds("sidebar-new-tab-manage-terminals")
            .is_some()
    );

    assert_eq!(ws_a.default_provider_id, Some(claude_id));
}

#[gpui::test]
async fn sidebar_workspace_and_chat_reorder_persists_across_rehydration(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws_1, ws_2, chat_1, chat_2, chat_3) = store.update(visual_cx, |store, cx| {
        let ws_1 = store
            .add_workspace(
                "/tmp/niumadev-order-1".to_string(),
                Some("One".to_string()),
                cx,
            )
            .expect("add ws_1");

        let ws_2 = store
            .add_workspace(
                "/tmp/niumadev-order-2".to_string(),
                Some("Two".to_string()),
                cx,
            )
            .expect("add ws_2");

        let chat_1 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("First".to_string()), cx)
            .expect("chat_1");
        let chat_2 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Second".to_string()), cx)
            .expect("chat_2");
        let chat_3 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Third".to_string()), cx)
            .expect("chat_3");
        store.ensure_chat_persisted(&chat_1.chat_id);
        store.ensure_chat_persisted(&chat_2.chat_id);
        store.ensure_chat_persisted(&chat_3.chat_id);

        // Initial order in ws_1 is newest-first: [chat_3, chat_2, chat_1].
        store
            .reorder_workspace(&ws_2.id, &ws_1.id, cx)
            .expect("reorder workspaces");
        store.reorder_chat_in_workspace(&ws_1.id, &chat_1.chat_id, &chat_3.chat_id, cx);

        (ws_1, ws_2, chat_1, chat_2, chat_3)
    });

    visual_cx.run_until_parked();

    store.read_with(visual_cx, |store, _| {
        let ws_ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();

        let ws1_chat_ids: Vec<ChatId> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(ws_ids, vec![ws_2.id.clone(), ws_1.id.clone()]);
        assert_eq!(
            ws1_chat_ids,
            vec![
                chat_1.chat_id.clone(),
                chat_3.chat_id.clone(),
                chat_2.chat_id.clone(),
            ]
        );
    });

    // Rehydrate a fresh AppState from the same SQLite bridge and confirm both orders persist.
    let hydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate shell state");

    let rehydrated_store = visual_cx.update(|window, cx| {
        use gpui::AppContext as _;

        let appearance = window.appearance();
        cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, appearance, cx))
    });

    rehydrated_store.read_with(visual_cx, |store, _| {
        let ws_ids: Vec<WorkspaceId> = store.workspaces().iter().map(|w| w.id.clone()).collect();

        let ws1_chat_ids: Vec<ChatId> = store
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws_1.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(ws_ids, vec![ws_2.id.clone(), ws_1.id.clone()]);
        assert_eq!(
            ws1_chat_ids,
            vec![
                chat_1.chat_id.clone(),
                chat_3.chat_id.clone(),
                chat_2.chat_id.clone(),
            ]
        );
    });
}

#[gpui::test]
async fn sidebar_workspace_context_menu_rename_settings_history_and_bulk_actions(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, sidebar, settings_dialog, project_history) =
        view.read_with(visual_cx, |v, _| {
            (
                v.state().clone(),
                v.overlays().clone(),
                v.sidebar().clone(),
                v.settings_dialog().clone(),
                v.project_history().clone(),
            )
        });

    let (ws, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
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

    visual_cx.run_until_parked();
    let ws_more_sel: &'static str =
        Box::leak(format!("ws-more:{}", ws.id.as_str()).into_boxed_str());

    // 1. Inline workspace rename via workspace context menu.
    let ws_more_bounds = visual_cx
        .debug_bounds(ws_more_sel)
        .expect("workspace more button");
    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-ws-menu-rename");
    assert!(sidebar.read_with(visual_cx, |s, _| s.is_renaming_workspace()));
    let rename_input = sidebar.read_with(visual_cx, |s, _| s.rename_input().clone());

    visual_cx.update(|window, cx| {
        rename_input.update(cx, |input, cx| {
            input.set_text("Renamed Project", window, cx);
        });
    });

    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.workspaces()[0].name.clone()),
        "Renamed Project"
    );

    // Committing sidebar inline rename must restore focus so workspace shortcuts still work.
    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    let active_chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view()
        })
        .expect("active chat view after sidebar rename");

    assert!(
        active_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must still work immediately after committing sidebar inline rename"
    );
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(!active_chat_view.read_with(visual_cx, |p, _| p.is_find_open()));

    // 2. Project Settings deep-link opens Settings directly on Workspaces section.
    let ws_more_bounds = visual_cx
        .debug_bounds(ws_more_sel)
        .expect("workspace more button after rename");
    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-ws-menu-settings");
    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));
    assert_eq!(
        settings_dialog.read_with(visual_cx, |d, _| d.section()),
        SettingsSection::Workspaces
    );

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(20));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    // 3. Hibernate All Tabs prompts confirmation when a workspace chat is busy.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&chat_a.chat_id, ChatPhase::Prompting, cx);
    });
    visual_cx.run_until_parked();
    let ws_more_bounds = visual_cx
        .debug_bounds(ws_more_sel)
        .expect("workspace more button for hibernate all");
    visual_cx.simulate_click(ws_more_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-ws-menu-hibernate-all");

    click_debug(visual_cx, "confirm-ok:confirm-hibernate-workspace-chats");
    store.read_with(visual_cx, |store, _| {
        assert!(store.chats().iter().all(|c| c.hibernated));
    });

    // 4. Close All Tabs moves open chats out of the sidebar; Project History can reopen them.
    click_debug_no_park(visual_cx, ws_more_sel);
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-ws-menu-close-all");
    assert!(store.read_with(visual_cx, |s, _| s.chats().is_empty()));
    click_debug(visual_cx, ws_more_sel);

    click_debug(visual_cx, "sidebar-ws-menu-history");

    assert!(overlays.read_with(visual_cx, |o, _| o.is_project_history_open()));
    assert!(
        pump_until(visual_cx, |vcx| {
            project_history.read_with(vcx, |h, cx| h.visible_record_count(cx) == 2)
        })
        .await,
        "project history dialog should asynchronously load closed records"
    );
    assert_eq!(
        project_history.read_with(visual_cx, |h, cx| h.visible_record_count(cx)),
        2
    );

    visual_cx.update(|window, cx| {
        project_history.update(cx, |dialog, cx| {
            dialog.set_query_for_test("Task Two", window, cx);
        });
    });

    visual_cx.run_until_parked();
    assert_eq!(
        project_history.read_with(visual_cx, |h, cx| h.visible_record_count(cx)),
        1
    );
    let reopen_sel: &'static str =
        Box::leak(format!("project-history-open:{}", chat_b.chat_id.as_str()).into_boxed_str());
    click_debug(visual_cx, reopen_sel);

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |store, _| {
                store.chats().len() == 1 && store.active_chat_id() == Some(&chat_b.chat_id)
            })
        })
        .await,
        "reopening chat from project history should complete asynchronously"
    );

    store.read_with(visual_cx, |store, _| {
        assert_eq!(store.chats().len(), 1);
        assert_eq!(store.active_chat_id(), Some(&chat_b.chat_id));
    });
}

#[gpui::test]
async fn sidebar_chat_row_indicators_and_lifecycle_menus(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (store, overlays) =
        view.read_with(visual_cx, |v, _| (v.state().clone(), v.overlays().clone()));

    let (ws, parent_chat, fork_task) = store.update(visual_cx, |store, cx| {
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
    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&forked_chat.chat_id, now_ms(), cx);
    });

    visual_cx.run_until_parked();

    // 1. Verify fork icon, external update dot, and hover archive button render,
    //    while provider icon and three-dot more button are omitted from chat rows.
    let provider_icon_sel: &'static str = Box::leak(
        format!("chat-row-provider-icon:{}", parent_chat.chat_id.as_str()).into_boxed_str(),
    );
    let more_btn_sel: &'static str =
        Box::leak(format!("chat-row-more:{}", parent_chat.chat_id.as_str()).into_boxed_str());
    let fork_icon_sel: &'static str =
        Box::leak(format!("chat-row-fork:{}", forked_chat.chat_id.as_str()).into_boxed_str());
    let ext_dot_sel: &'static str = Box::leak(
        format!("chat-row-external-dot:{}", parent_chat.chat_id.as_str()).into_boxed_str(),
    );
    let archive_btn_sel: &'static str =
        Box::leak(format!("chat-row-archive:{}", forked_chat.chat_id.as_str()).into_boxed_str());

    assert!(visual_cx.debug_bounds(provider_icon_sel).is_none());
    assert!(visual_cx.debug_bounds(more_btn_sel).is_none());
    assert!(visual_cx.debug_bounds(fork_icon_sel).is_some());
    assert!(visual_cx.debug_bounds(ext_dot_sel).is_some());
    assert!(visual_cx.debug_bounds(archive_btn_sel).is_some());

    // 2. Hibernating a busy chat via right-click context menu prompts confirmation.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&parent_chat.chat_id, ChatPhase::Prompting, cx);
    });
    visual_cx.run_until_parked();

    let parent_row_sel: &'static str =
        Box::leak(format!("chat-row:{}", parent_chat.chat_id.as_str()).into_boxed_str());
    let parent_row = visual_cx
        .debug_bounds(parent_row_sel)
        .expect("parent chat row");
    visual_cx.simulate_mouse_down(parent_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(parent_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-chat-menu-hibernate");

    click_debug(visual_cx, "confirm-ok:confirm-hibernate-chat");

    assert!(store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == parent_chat.chat_id)
            .expect("parent exists")
            .hibernated
    }));

    // 3. Hover Archive button removes the forked chat from open tabs while keeping it in history.
    click_debug(visual_cx, archive_btn_sel);

    let archive_bridge = store.read_with(visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == forked_chat.chat_id)
        );

        store.runtime().clone()
    });

    let history = archive_bridge
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("history records");
    let archived = history
        .iter()
        .find(|r| r.chat_id == forked_chat.chat_id)
        .expect("archived record still persisted");
    assert_eq!(archived.lifecycle, ChatLifecycle::Archived);

    // 4. Right-click Close Tab respects confirm_before_close_tab preference when enabled.
    store.update(visual_cx, |store, cx| {
        store.update_prefs(|p| p.confirm_before_close_tab = Some(true), cx);
    });
    visual_cx.run_until_parked();
    let parent_row = visual_cx
        .debug_bounds(parent_row_sel)
        .expect("parent chat row for close tab");
    visual_cx.simulate_mouse_down(parent_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(parent_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-chat-menu-close");
    assert!(overlays.read_with(visual_cx, |o, _| o.is_confirm_open()));

    click_debug(visual_cx, "confirm-ok:confirm-close-chat");
    assert!(store.read_with(visual_cx, |s, _| s.chats().is_empty()));
}

#[gpui::test]
async fn workspace_trust_modal_switches_file_tabs_copies_full_preview_and_shows_digests(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("trust tabs data dir");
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

    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("MultiScriptRepo".to_string()),
            cx,
        )
        .expect("add workspace")
    });

    store.update(visual_cx, |s, cx| {
        s.create_chat(Some(ws.id), None, Some("Trust Tabs".to_string()), cx)
            .expect("create chat");
    });
    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Inspect scripts", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| vcx
            .debug_bounds("trust-file-tab:0")
            .is_some())
        .await,
        "workspace trust modal script tabs should render once background scan completes"
    );

    let tab_0 = visual_cx
        .debug_bounds("trust-file-tab:0")
        .expect("first script file tab");
    let tab_1 = visual_cx
        .debug_bounds("trust-file-tab:1")
        .expect("second script file tab");
    assert!(tab_0.origin.x < tab_1.origin.x);
    assert!(visual_cx.debug_bounds("trust-file-sha256").is_some());
    assert!(visual_cx.debug_bounds("trust-bundle-hash").is_some());
    assert!(visual_cx.debug_bounds("trust-file-preview").is_some());

    // Copy both tabs and confirm neither file is truncated to 320 chars.
    click_debug(visual_cx, "trust-copy-file-btn");
    let copied_first = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap_or_default();

    visual_cx.simulate_click(tab_1.center(), Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "trust-copy-file-btn");
    let copied_second = visual_cx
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
    struct AutoTitleClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        turn_count: AtomicUsize,
        renamed_titles: Arc<Mutex<Vec<String>>>,
    }

    impl TestAgentClient for AutoTitleClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let events_tx = self.events_tx.clone();
            let turn = self.turn_count.fetch_add(1, Ordering::SeqCst);

            Box::pin(async move {
                let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Reply {turn}"),
                });

                let next_title = if turn == 0 {
                    "Refactor Auth Middleware"
                } else {
                    "Harness Late Override"
                };

                let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                    title: Some(next_title.to_string()),
                    updated_at_ms: None,
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn rename_session(
            &self,
            _external_chat_id: ExternalChatId,
            title: String,
        ) -> BoxFuture<'_, ()> {
            let renamed = Arc::clone(&self.renamed_titles);
            Box::pin(async move {
                renamed.lock().push(title);
            })
        }
    }

    let data_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = data_dir.path().join("title-sync-repo");
    fs::create_dir_all(&workspace_dir).expect("workspace dir");
    let renamed_titles = Arc::new(Mutex::new(Vec::new()));
    let renamed_for_factory = Arc::clone(&renamed_titles);

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(simple_client_factory(move |events_tx| AutoTitleClient {
            events_tx,
            turn_count: AtomicUsize::new(0),
            renamed_titles: Arc::clone(&renamed_for_factory),
        })),
    )
    .expect("open bridge");

    init_test_app(cx);
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                workspace_dir.to_string_lossy().to_string(),
                Some("Title Sync Repo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create new chat")
    });
    let chat_id = chat.chat_id.clone();
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.topbar_slice().chat_title),
        Some(String::new())
    );

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Send first prompt; the harness emits SessionInfoUpdated and topbar + sidebar must update.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Refactor auth middleware", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.topbar_slice().chat_title.as_deref() == Some("Refactor Auth Middleware")
            })
        })
        .await,
        "topbar chat title must update from empty untitled state after harness emits SessionInfoUpdated"
    );

    let sidebar_title = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == chat_id)
            .map(|c| c.title.clone())
    });
    assert_eq!(sidebar_title.as_deref(), Some("Refactor Auth Middleware"));

    // Manual rename sets custom_title and syncs rename_session to the live client.
    store.update(visual_cx, |store, cx| {
        store
            .rename_chat(&chat_id, Some("My Pinned Tab"), cx)
            .expect("manual rename");
    });

    assert!(
        pump_until(visual_cx, |_| {
            renamed_titles.lock().as_slice() == ["My Pinned Tab"]
        })
        .await,
        "manual rename must forward rename_session to the live harness client"
    );

    // Second turn emits another SessionInfoUpdated, updating `title` without overwriting `custom_title`.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Follow-up question", window, cx);
        composer.submit_current(window, cx);
    });
    let mut title_updated = false;

    for _ in 0..80 {
        visual_cx.run_until_parked();
        let check_id = chat_id.clone();

        if bridge
            .db_for_test()
            .read(move |db| db.get_chat(&check_id))
            .await
            .ok()
            .flatten()
            .is_some_and(|rec| {
                rec.title == "Harness Late Override"
                    && rec.custom_title.as_deref() == Some("My Pinned Tab")
            })
        {
            title_updated = true;
            break;
        }

        let real_yield = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(12)).await;
            })
        });
        let _ = real_yield.await;
    }

    assert!(
        title_updated,
        "locked chat must keep updating the orthogonal harness title column in SQLite"
    );

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.topbar_slice().chat_title),
        Some("My Pinned Tab".to_string())
    );

    // Clearing custom_title unlocks the chat, restores the latest harness title, and syncs it.
    store.update(visual_cx, |store, cx| {
        store
            .rename_chat(&chat_id, None, cx)
            .expect("clear custom title");
    });

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.topbar_slice().chat_title),
        Some("Harness Late Override".to_string())
    );

    assert!(
        pump_until(visual_cx, |_| {
            renamed_titles.lock().as_slice() == ["My Pinned Tab", "Harness Late Override"]
        })
        .await,
        "clearing custom_title must sync the restored auto title back to the live harness client"
    );
}

#[gpui::test]
async fn sidebar_tabs_omit_active_time_for_terminals_empty_chats_and_resets(
    cx: &mut TestAppContext,
) {
    use nmd_storage::records::ChatRecordPatch;

    use crate::app_state::TerminalRuntimeState;

    init_test_app(cx);
    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open in-memory db");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Tab Timestamps".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let empty_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Fresh Chat".to_string()),
                cx,
            )
            .expect("create empty chat")
    });

    let term = store.update(visual_cx, |store, cx| {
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
    store.update(visual_cx, |store, cx| {
        store.select_chat(&empty_chat.chat_id, cx);
    });
    visual_cx.run_until_parked();
    let empty_time_selector: &'static str =
        Box::leak(format!("chat-row-time:{}", empty_chat.chat_id.as_str()).into_boxed_str());
    let term_status_selector: &'static str =
        Box::leak(format!("terminal-row-status:{}", term.id.as_str()).into_boxed_str());

    assert_eq!(
        empty_chat.last_activity_at_ms, None,
        "new empty chat must start without a last-activity timestamp"
    );
    assert!(
        visual_cx.debug_bounds(empty_time_selector).is_none(),
        "new empty chat tab must not render an active timestamp"
    );
    assert!(
        visual_cx.debug_bounds(term_status_selector).is_none(),
        "idle terminal tab must not render a relative active timestamp"
    );

    // Metadata edits (rename / pin) on an empty chat must not synthesize an active timestamp.
    store.update(visual_cx, |store, cx| {
        store
            .rename_chat(&empty_chat.chat_id, Some("Renamed Empty"), cx)
            .expect("rename empty chat");
        store
            .set_chat_pinned(&empty_chat.chat_id, true, cx)
            .expect("pin empty chat");
    });

    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds(empty_time_selector).is_none(),
        "renaming or pinning an empty chat must keep active timestamp hidden"
    );

    // Without any active chat timestamp, advancing the clock must not wake SidebarView.
    let sidebar_before_idle_tick = view.read_with(visual_cx, |v, cx| v.sidebar_render_count(cx));
    visual_cx
        .background_executor
        .advance_clock(Duration::from_secs(65));
    visual_cx.run_until_parked();

    assert_eq!(
        view.read_with(visual_cx, |v, cx| v.sidebar_render_count(cx)),
        sidebar_before_idle_tick,
        "empty chats and terminal tabs must not schedule relative-time refresh redraws"
    );

    // Once user input is recorded and persisted, the chat tab displays its active timestamp.
    let active_ts = empty_chat.updated_at_ms + 1_000;
    store.update(visual_cx, |store, _| {
        store.ensure_chat_persisted(&empty_chat.chat_id);
    });

    bridge
        .db_for_test()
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

    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, active_ts, cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds(empty_time_selector).is_some(),
        "chat tab with user input must render its relative active timestamp"
    );

    // Startup rehydration must preserve persisted last_activity_at_ms directly from `chats`.
    let second_empty = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Still Empty".to_string()),
                cx,
            )
            .expect("create second empty chat")
    });

    visual_cx.run_until_parked();
    let rehydrated = bridge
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
    store.update(visual_cx, |store, cx| {
        store.select_chat(&empty_chat.chat_id, cx);
    });
    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/clear", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();

    let after_clear_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active chat after /clear");
    assert_ne!(after_clear_id, empty_chat.chat_id);
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == after_clear_id)
                .and_then(|c| c.last_activity_at_ms)
        }),
        None,
        "/clear must clear the tab's last-activity timestamp"
    );

    let after_clear_time_selector: &'static str =
        Box::leak(format!("chat-row-time:{}", after_clear_id.as_str()).into_boxed_str());
    assert!(
        visual_cx.debug_bounds(after_clear_time_selector).is_none(),
        "/clear must hide the active timestamp on the reset chat tab"
    );

    // Give the reset chat activity again, then run `/new` and verify active time is cleared again.
    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&after_clear_id, active_ts + 5_000, cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds(after_clear_time_selector).is_some(),
        "reset chat must show active timestamp again once new input arrives"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/new", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();

    let after_new_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active chat after /new");
    assert_ne!(after_new_id, after_clear_id);
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .find(|c| c.chat_id == after_new_id)
                .and_then(|c| c.last_activity_at_ms)
        }),
        None,
        "/new must clear the tab's last-activity timestamp"
    );

    let after_new_time_selector: &'static str =
        Box::leak(format!("chat-row-time:{}", after_new_id.as_str()).into_boxed_str());
    assert!(
        visual_cx.debug_bounds(after_new_time_selector).is_none(),
        "/new must hide the active timestamp on the reset chat tab"
    );
}

#[gpui::test]
async fn sidebar_workspace_collapse_animates_smoothly_and_isolates_sibling_panes(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/anim-ws".to_string(),
                Some("Anim Workspace".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("First Chat".to_string()),
                cx,
            )
            .expect("create first chat");

        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Second Chat".to_string()),
                cx,
            )
            .expect("create second chat");

        ws
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let input_focus = composer.read_with(visual_cx, |c, cx| c.input_focus_handle(cx));
    visual_cx.update(|window, cx| {
        window.focus(&input_focus, cx);
    });
    visual_cx.run_until_parked();

    let header_sel: &'static str =
        Box::leak(format!("ws-header:{}", ws.id.as_str()).into_boxed_str());
    let reveal_sel: &'static str =
        Box::leak(format!("ws-body-reveal:{}", ws.id.as_str()).into_boxed_str());
    let header_bounds = visual_cx
        .debug_bounds(header_sel)
        .expect("workspace header rendered");

    let open_height = f32::from(
        visual_cx
            .debug_bounds(reveal_sel)
            .expect("workspace body reveal rendered")
            .size
            .height,
    );

    assert!(
        open_height > 50.0,
        "expanded workspace body should hold two chat rows, got {open_height}"
    );
    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    let read_sibling_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);
            let chat_view = ws_view
                .active_chat_view()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
            )
        })
    };
    let siblings_before = read_sibling_counts(visual_cx);

    visual_cx.simulate_click(header_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |s, _| s.is_workspace_collapsed(&ws.id)),
        "workspace collapsed flag must flip immediately on click"
    );
    assert!(
        visual_cx.update(|window, _| input_focus.is_focused(window)),
        "clicking workspace header must not steal focus from the composer input"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let mid_collapse_height = f32::from(
        visual_cx
            .debug_bounds(reveal_sel)
            .expect("workspace body remains mounted during collapse transition")
            .size
            .height,
    );

    assert!(
        mid_collapse_height > 0.5 && mid_collapse_height < open_height - 1.0,
        "workspace body should animate smoothly during collapse, got {mid_collapse_height} vs {open_height}"
    );

    for _ in 0..6 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(35));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    assert!(
        visual_cx.debug_bounds(reveal_sel).is_none(),
        "collapsed workspace body must unmount after EXIT_DURATION"
    );
    assert_eq!(
        read_sibling_counts(visual_cx),
        siblings_before,
        "sidebar workspace collapse animation must not redraw sibling cached panes"
    );

    // Expanding programmatically via AppState animates the workspace back to full height.
    store.update(visual_cx, |store, cx| {
        store.toggle_workspace_collapsed(&ws.id, cx);
    });
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let mid_expand_height = f32::from(
        visual_cx
            .debug_bounds(reveal_sel)
            .expect("workspace body mounted during expand transition")
            .size
            .height,
    );

    assert!(
        mid_expand_height > 0.5 && mid_expand_height < open_height - 1.0,
        "workspace body should animate smoothly during expand, got {mid_expand_height} vs {open_height}"
    );

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(35));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    let settled_height = f32::from(
        visual_cx
            .debug_bounds(reveal_sel)
            .expect("workspace body settled open")
            .size
            .height,
    );

    assert!(
        (settled_height - open_height).abs() < 1.0,
        "expanded workspace body must settle back to {open_height}, got {settled_height}"
    );

    // Under reduce_motion, collapse unmounts immediately without waiting for exit timers.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    store.update(visual_cx, |store, cx| {
        store.toggle_workspace_collapsed(&ws.id, cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds(reveal_sel).is_none(),
        "reduce_motion collapse must unmount immediately"
    );
}

#[gpui::test]
async fn sidebar_add_workspace_button_fades_in_and_out_on_header_hover(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());
    let sidebar = view.read_with(visual_cx, |v, _| v.sidebar().clone());
    let header_bounds = visual_cx
        .debug_bounds("sidebar-workspaces-header")
        .expect("workspaces section header rendered");

    // Resting state: button is hidden and schedules no idle frames.
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "add workspace button must be hidden at rest"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "hidden add workspace button must not schedule idle animation frames"
    );

    // Hovering the header mounts the button and drives a fade-in spring animation.
    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_some(),
        "hovering Workspaces header must reveal the add workspace button"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));
    let fade_in_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        fade_in_frames > 0,
        "hovering Workspaces header must animate the add workspace button fade-in"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled hovered add workspace button must not schedule idle frames"
    );

    // Leaving the header keeps the button mounted while fading out, then unmounts cleanly.
    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let fade_out_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        fade_out_frames > 0,
        "leaving Workspaces header must animate the add workspace button fade-out"
    );
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_some(),
        "add workspace button should remain mounted mid fade-out"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "add workspace button must unmount once fade-out settles"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "settled hidden add workspace button must not schedule idle frames"
    );

    // MouseExitEvent while hovering the header also fades the button out cleanly.
    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    let add_btn_bounds = visual_cx
        .debug_bounds("sidebar-add-workspace")
        .expect("add workspace button visible while hovered");

    // Moving directly onto the `+` button keeps it visible and clickable.
    visual_cx.simulate_mouse_move(add_btn_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_some(),
        "hovering directly over add workspace button must keep it visible"
    );

    visual_cx.simulate_click(add_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_add_workspace_open()),
        "clicking hovered add workspace button must open Add Workspace dialog"
    );
    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("sidebar-add-workspace").is_some());

    visual_cx.simulate_event(MouseExitEvent {
        position: point(px(-10.0), header_bounds.center().y),
        modifiers: Modifiers::default(),
        pressed_button: None,
    });

    visual_cx.run_until_parked();
    assert!(
        !sidebar.read_with(visual_cx, |s, cx| s.is_workspaces_header_hovered(cx)),
        "MouseExitEvent must clear workspaces_header_hovered"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "window mouse exit must clear Workspaces header hover and hide add workspace button"
    );

    // Re-entering directly onto the header after MouseExitEvent reveals the button again.
    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_some(),
        "re-entering directly onto Workspaces header after MouseExitEvent must reveal add workspace button"
    );

    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(500));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("sidebar-add-workspace").is_none());

    // Under reduce_motion, hovering and unhovering snap immediately with zero animation frames.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    visual_cx.simulate_mouse_move(header_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("sidebar-add-workspace").is_some());
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must snap add workspace button fade-in without frames"
    );

    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("sidebar-add-workspace").is_none(),
        "reduce_motion must snap add workspace button fade-out immediately"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must snap add workspace button fade-out without frames"
    );
}

#[gpui::test]
async fn sidebar_pin_workspaces_and_chats_partition_reorder_close_all_and_archive(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws_1, ws_2, ws_3, chat_1, chat_2, chat_3) = store.update(visual_cx, |store, cx| {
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

    visual_cx.run_until_parked();

    // 1. Pin ws_3 via workspace context menu and confirm it moves to the top with a pin icon.
    let ws3_selector: &'static str =
        Box::leak(format!("ws-header:{}", ws_3.id.as_str()).into_boxed_str());
    let ws3_bounds = visual_cx
        .debug_bounds(ws3_selector)
        .expect("ws_3 header bounds");
    visual_cx.simulate_mouse_down(ws3_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(ws3_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    let ws_pin_btn = visual_cx
        .debug_bounds("sidebar-ws-menu-pin")
        .expect("workspace pin menu item");
    visual_cx.simulate_mouse_down(ws_pin_btn.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(ws_pin_btn.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    let ws3_pin_selector: &'static str =
        Box::leak(format!("ws-pin-badge:{}", ws_3.id.as_str()).into_boxed_str());
    assert!(
        visual_cx.debug_bounds(ws3_pin_selector).is_some(),
        "pinned workspace should display a pin icon"
    );

    // Pin ws_2 as well, then verify intra-partition reorder works while cross-partition is ignored.
    store.update(visual_cx, |store, cx| {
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

    visual_cx.run_until_parked();

    // 2. Pin chat_1 via chat context menu, verify badge & ordering, and ensure new chats stay below pinned chats.
    let chat1_selector: &'static str =
        Box::leak(format!("chat-row:{}", chat_1.chat_id.as_str()).into_boxed_str());
    let chat1_bounds = visual_cx
        .debug_bounds(chat1_selector)
        .expect("chat_1 row bounds");
    visual_cx.simulate_mouse_down(chat1_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(chat1_bounds.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    let chat_pin_btn = visual_cx
        .debug_bounds("sidebar-chat-menu-pin")
        .expect("chat pin menu item");
    visual_cx.simulate_mouse_down(chat_pin_btn.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(chat_pin_btn.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    let chat1_pin_selector: &'static str =
        Box::leak(format!("chat-row-pin:{}", chat_1.chat_id.as_str()).into_boxed_str());
    assert!(
        visual_cx.debug_bounds(chat1_pin_selector).is_some(),
        "pinned chat should display a pin icon"
    );

    let chat_4 = store.update(visual_cx, |store, cx| {
        assert!(store.set_chat_pinned(&chat_2.chat_id, true, cx).unwrap());

        // Reorder within pinned chats: [chat_1, chat_2] -> [chat_2, chat_1].
        store.reorder_chat_in_workspace(&ws_1.id, &chat_2.chat_id, &chat_1.chat_id, cx);

        // Cross-partition reorder (unpinned chat_3 -> pinned chat_2) is ignored.
        store.reorder_chat_in_workspace(&ws_1.id, &chat_3.chat_id, &chat_2.chat_id, cx);

        // Creating a new chat inserts it right after the pinned chats, not at index 0.
        let chat_4 = store
            .create_chat(Some(ws_1.id.clone()), None, Some("Four".to_string()), cx)
            .expect("chat_4");
        store.ensure_chat_persisted(&chat_1.chat_id);
        store.ensure_chat_persisted(&chat_2.chat_id);
        store.ensure_chat_persisted(&chat_3.chat_id);
        store.ensure_chat_persisted(&chat_4.chat_id);

        chat_4
    });

    visual_cx.run_until_parked();

    store.read_with(visual_cx, |store, _| {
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
                chat_4.chat_id.clone(),
                chat_3.chat_id.clone(),
            ]
        );
    });

    // 3. Rehydrate from SQLite and verify pinned workspaces, pinned chats, and relative orders persist.
    let hydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate state");

    let rehydrated_store = visual_cx.update(|window, cx| {
        use gpui::AppContext as _;

        let appearance = window.appearance();
        cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, appearance, cx))
    });

    rehydrated_store.read_with(visual_cx, |store, _| {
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
                (chat_4.chat_id.clone(), false),
                (chat_3.chat_id.clone(), false),
            ]
        );
    });

    // 4. Close All Tabs silently skips pinned chats and only closes unpinned chats.
    let closed_count = store.update(visual_cx, |store, cx| {
        assert_eq!(store.closable_tab_count_in_workspace(&ws_1.id), 2);
        store
            .close_workspace_tabs(&ws_1.id, cx)
            .expect("close workspace tabs")
    });
    assert_eq!(closed_count, 2);

    store.read_with(visual_cx, |store, _| {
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
    store.update(visual_cx, |store, cx| {
        store
            .archive_chat(&chat_2.chat_id, cx)
            .expect("archive pinned chat");
    });

    let reopen_task = store.update(visual_cx, |store, cx| {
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
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws, empty_chat, empty_to_close) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-empty-chat-archive-guard".to_string(),
                Some("ArchiveGuard".to_string()),
                cx,
            )
            .expect("add workspace");

        let empty_chat = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create empty chat");
        let empty_to_close = store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create second empty chat");

        (ws, empty_chat, empty_to_close)
    });

    visual_cx.run_until_parked();
    let empty_row_sel: &'static str =
        Box::leak(format!("chat-row:{}", empty_chat.chat_id.as_str()).into_boxed_str());
    let empty_close_sel: &'static str =
        Box::leak(format!("chat-row-close:{}", empty_chat.chat_id.as_str()).into_boxed_str());
    let empty_archive_sel: &'static str =
        Box::leak(format!("chat-row-archive:{}", empty_chat.chat_id.as_str()).into_boxed_str());
    let second_close_sel: &'static str =
        Box::leak(format!("chat-row-close:{}", empty_to_close.chat_id.as_str()).into_boxed_str());
    let second_archive_sel: &'static str =
        Box::leak(format!("chat-row-archive:{}", empty_to_close.chat_id.as_str()).into_boxed_str());

    // 1. Empty chat tabs render Close button instead of Archive button.
    assert!(
        visual_cx.debug_bounds(empty_close_sel).is_some(),
        "empty chat tab must show Close button"
    );
    assert!(
        visual_cx.debug_bounds(empty_archive_sel).is_none(),
        "empty chat tab must not show Archive button"
    );
    assert!(visual_cx.debug_bounds(second_close_sel).is_some());
    assert!(visual_cx.debug_bounds(second_archive_sel).is_none());

    // 2. Clicking the Close button on an empty chat tab closes it.
    click_debug(visual_cx, second_close_sel);

    store.read_with(visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_to_close.chat_id),
            "clicking Close on empty chat tab must close it"
        );
    });

    // 3. Right-click context menu on an empty chat tab renders Archive as disabled.
    let empty_row = visual_cx
        .debug_bounds(empty_row_sel)
        .expect("empty chat row");
    visual_cx.simulate_mouse_down(empty_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(empty_row.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("sidebar-chat-menu-archive")
            .is_some(),
        "Archive item should still appear in context menu"
    );

    click_debug(visual_cx, "sidebar-chat-menu-archive");

    store.read_with(visual_cx, |store, _| {
        assert!(
            store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_chat.chat_id),
            "clicking disabled Archive menu item on an empty chat must not archive it"
        );
    });

    // Dismiss the open menu before updating content state.
    visual_cx.simulate_mouse_down(
        point(px(600.0), px(400.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        point(px(600.0), px(400.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    // 4. Once the chat gains content, the tab button switches from Close to Archive.
    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, now_ms(), cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds(empty_archive_sel).is_some(),
        "chat with content must show Archive button"
    );
    assert!(
        visual_cx.debug_bounds(empty_close_sel).is_none(),
        "chat with content must replace Close button with Archive button"
    );

    // 5. Clearing activity back to empty reverts the tab button back to Close.
    store.update(visual_cx, |store, cx| {
        store.clear_chat_last_activity(&empty_chat.chat_id, cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds(empty_close_sel).is_some(),
        "clearing chat activity back to empty must restore Close button"
    );
    assert!(
        visual_cx.debug_bounds(empty_archive_sel).is_none(),
        "clearing chat activity back to empty must hide Archive button"
    );

    // 6. Giving it content again enables the context menu Archive item and archives the chat.
    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&empty_chat.chat_id, now_ms(), cx);
    });
    visual_cx.run_until_parked();
    let populated_row = visual_cx
        .debug_bounds(empty_row_sel)
        .expect("populated chat row");

    visual_cx.simulate_mouse_down(
        populated_row.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        populated_row.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    click_debug(visual_cx, "sidebar-chat-menu-archive");

    store.read_with(visual_cx, |store, _| {
        assert!(
            !store
                .chats()
                .iter()
                .any(|c| c.chat_id == empty_chat.chat_id),
            "Archive menu item must archive chat once it has content"
        );
    });

    let history = bridge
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
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (store, sidebar) =
        view.read_with(visual_cx, |v, _| (v.state().clone(), v.sidebar().clone()));

    let first_chat = store.update(visual_cx, |store, cx| {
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

    visual_cx.run_until_parked();
    let scroll_bounds = visual_cx
        .debug_bounds("sidebar-workspace-scroll")
        .expect("sidebar scroll container bounds");
    let sb_host_bounds = visual_cx
        .debug_bounds("sidebar-scrollbar-host")
        .expect("sidebar scrollbar host bounds");
    assert!(
        sb_host_bounds.size.height > px(50.0),
        "sidebar scrollbar host must fill scroll height, got {sb_host_bounds:?} (scroll={scroll_bounds:?})"
    );

    let row_sel: &'static str =
        Box::leak(format!("chat-row:{}", first_chat.chat_id.as_str()).into_boxed_str());
    let row_bounds = visual_cx
        .debug_bounds(row_sel)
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

    let advance_frames = |vcx: &mut VisualTestContext, count: usize, step_ms: u64| {
        for _ in 0..count {
            vcx.background_executor
                .advance_clock(Duration::from_millis(step_ms));
            let _ = vcx.update(|window, cx| window.simulate_next_frame(cx));
            vcx.run_until_parked();
        }
    };

    // 1. Scrollbar starts hidden with zero idle frames.
    assert_eq!(find_sidebar_thumb(visual_cx), None);
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // 2. Sweeping cursor across the sidebar right edge must not pop out the scrollbar or redraw SidebarView.
    let renders_before_sweep = sidebar.read_with(visual_cx, |s, _| s.render_count());
    let right_edge_pos = point(scroll_bounds.right() - px(4.0), scroll_bounds.center().y);
    visual_cx.simulate_mouse_move(right_edge_pos, None, Modifiers::none());
    visual_cx.run_until_parked();
    advance_frames(visual_cx, 4, 50);

    assert_eq!(
        find_sidebar_thumb(visual_cx),
        None,
        "hovering hidden sidebar edge must not reveal the scrollbar"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        renders_before_sweep,
        "hovering hidden sidebar scrollbar track must not redraw SidebarView"
    );

    // Move cursor back inside the list before scrolling.
    visual_cx.simulate_mouse_move(scroll_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    // 3. Wheel scrolling fades the thumb in smoothly in the right gutter clear of row pills & text.
    visual_cx.simulate_event(ScrollEvent {
        position: scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-120.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();
    let renders_after_scroll_event = sidebar.read_with(visual_cx, |s, _| s.render_count());
    advance_frames(visual_cx, 1, 50);
    let (_, _, _, mid_fade_in) =
        find_sidebar_thumb(visual_cx).expect("sidebar scrollbar should fade in while scrolling");
    advance_frames(visual_cx, 4, 50);

    let (thumb_left, thumb_right, thumb_top_after_wheel, settled_alpha) =
        find_sidebar_thumb(visual_cx).expect("sidebar scrollbar should settle visible");
    let scale = visual_cx.update(|window, _| window.scale_factor());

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
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        renders_after_scroll_event,
        "scrollbar fade-in ticks must stay isolated from SidebarView::render"
    );

    // 4. Subsequent wheel scrolling while already visible moves the thumb downward immediately.
    visual_cx.simulate_event(ScrollEvent {
        position: scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-160.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();
    let (_, _, thumb_top_after_second_wheel, _) =
        find_sidebar_thumb(visual_cx).expect("thumb remains visible on continued scroll");
    assert!(
        thumb_top_after_second_wheel > thumb_top_after_wheel,
        "thumb should track scroll offset ({thumb_top_after_second_wheel} > {thumb_top_after_wheel})"
    );

    // 5. After 1s of inactivity, thumb smoothly fades out without re-rendering SidebarView.
    let renders_before_fade_out = sidebar.read_with(visual_cx, |s, _| s.render_count());
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(750));
    visual_cx.run_until_parked();
    assert!(
        find_sidebar_thumb(visual_cx).is_some(),
        "sidebar scrollbar should remain visible before 1s hide delay"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(350));
    visual_cx.run_until_parked();
    advance_frames(visual_cx, 1, 70);
    let (_, _, _, mid_fade_out) =
        find_sidebar_thumb(visual_cx).expect("sidebar scrollbar should fade out smoothly");
    assert!(
        mid_fade_out > 0.0 && mid_fade_out < settled_alpha,
        "sidebar scrollbar should ease out smoothly ({mid_fade_out} vs {settled_alpha})"
    );
    advance_frames(visual_cx, 6, 70);

    assert_eq!(
        find_sidebar_thumb(visual_cx),
        None,
        "sidebar scrollbar must hide completely after fade-out finishes"
    );
    assert_eq!(
        sidebar.read_with(visual_cx, |s, _| s.render_count()),
        renders_before_fade_out,
        "scrollbar fade-out ticks must not re-render SidebarView"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );

    // 6. While visible, hovering holds the scrollbar open and dragging scrolls the sidebar.
    visual_cx.simulate_event(ScrollEvent {
        position: scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(40.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();
    advance_frames(visual_cx, 5, 45);

    let (_, _, visible_thumb_top, _) =
        find_sidebar_thumb(visual_cx).expect("scrollbar visible after wheel scroll");
    let thumb_grab_pos = point(
        scroll_bounds.right() - px(4.0),
        px(visible_thumb_top / scale + 8.0),
    );
    visual_cx.simulate_mouse_move(thumb_grab_pos, None, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1500));
    visual_cx.run_until_parked();

    assert!(
        find_sidebar_thumb(visual_cx).is_some(),
        "hovering visible sidebar scrollbar must hold it open past 1s"
    );

    let offset_before_drag = sidebar.read_with(visual_cx, |s, _| s.scroll_offset_y());
    visual_cx.simulate_mouse_down(thumb_grab_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_move(
        point(thumb_grab_pos.x, thumb_grab_pos.y + px(80.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_up(
        point(thumb_grab_pos.x, thumb_grab_pos.y + px(80.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    let offset_after_drag = sidebar.read_with(visual_cx, |s, _| s.scroll_offset_y());
    assert!(
        offset_after_drag < offset_before_drag - 10.0,
        "dragging visible sidebar scrollbar thumb must scroll sidebar ({offset_after_drag} < {offset_before_drag})"
    );

    // 7. Under reduce_motion, fade-in and fade-out snap immediately with zero fade frames.
    visual_cx.simulate_mouse_move(scroll_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(1100));
    visual_cx.run_until_parked();

    assert_eq!(
        find_sidebar_thumb(visual_cx),
        None,
        "reduce_motion must snap sidebar scrollbar hidden once 1s delay expires"
    );

    visual_cx.simulate_event(ScrollEvent {
        position: scroll_bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-60.0))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::default(),
    });

    visual_cx.run_until_parked();
    let (_, _, _, snapped_alpha) = find_sidebar_thumb(visual_cx)
        .expect("reduce_motion must snap sidebar scrollbar visible immediately on scroll");
    assert!(
        (snapped_alpha - settled_alpha).abs() < 0.01,
        "reduce_motion should snap straight to full alpha ({snapped_alpha} vs {settled_alpha})"
    );
    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0
    );
}

#[gpui::test]
async fn delete_workspace_dialog_offers_three_horizontal_actions_and_keep_data_restores_on_readd(
    cx: &mut TestAppContext,
) {
    use nmd_protocol::chat::StoredComposerDraft;

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    let (store, overlays) =
        view.read_with(visual_cx, |v, _| (v.state().clone(), v.overlays().clone()));

    let ws_path = temp_dir
        .path()
        .join("keep-data-ws")
        .to_string_lossy()
        .into_owned();

    let (ws, chat, term) = store.update(visual_cx, |store, cx| {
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

    visual_cx.run_until_parked();

    // 1. Open delete workspace dialog and verify all three action buttons align horizontally.
    overlays.update(visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    visual_cx.run_until_parked();

    let with_data_bounds = visual_cx
        .debug_bounds("confirm-ok:confirm-delete-workspace")
        .expect("Delete this workspace and its data button must render");
    let keep_data_bounds = visual_cx
        .debug_bounds("confirm-keep-data:confirm-delete-workspace")
        .expect("Delete this workspace button must render");
    let cancel_bounds = visual_cx
        .debug_bounds("confirm-cancel:confirm-delete-workspace")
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
    click_debug(visual_cx, "confirm-cancel:confirm-delete-workspace");
    store.read_with(visual_cx, |s, _| {
        assert_eq!(s.workspaces().len(), 1);
        assert_eq!(s.chats().len(), 1);
    });

    // 3. Clicking "Delete this workspace" removes it from active views while preserving DB rows.
    overlays.update(visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "confirm-keep-data:confirm-delete-workspace");

    store.read_with(visual_cx, |s, _| {
        assert!(s.workspaces().is_empty());
        assert!(s.chats().is_empty());
        assert!(s.terminals().is_empty());
        assert!(s.draft_for_chat(&chat.chat_id).is_none());
    });

    let hydrated_removed = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate after keep-data remove");
    assert!(hydrated_removed.workspaces.is_empty());
    assert_eq!(hydrated_removed.removed_workspaces.len(), 1);
    assert_eq!(hydrated_removed.removed_workspaces[0].id, ws.id);
    assert!(hydrated_removed.chats.is_empty());
    assert!(hydrated_removed.terminals.is_empty());

    // 4. Re-adding the same folder restores the original workspace ID and rehydrates saved data.
    let restored_ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(ws_path.clone(), None, cx)
            .expect("re-add previously removed workspace")
    });
    assert_eq!(
        restored_ws.id, ws.id,
        "re-adding a keep-data removed workspace must reuse its original ID"
    );

    assert!(
        pump_until(visual_cx, |vcx| {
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
    overlays.update(visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "confirm-ok:confirm-delete-workspace");
    let hydrated_deleted = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate after delete with data");
    assert!(hydrated_deleted.workspaces.is_empty());
    assert!(hydrated_deleted.removed_workspaces.is_empty());
    assert!(hydrated_deleted.chats.is_empty());

    let fresh_ws = store.update(visual_cx, |s, cx| {
        s.add_workspace(ws_path, None, cx)
            .expect("add workspace after full delete")
    });
    assert_ne!(
        fresh_ws.id, ws.id,
        "re-adding after deleting with data must create a brand-new workspace ID"
    );
}
