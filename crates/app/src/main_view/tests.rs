use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    Keystroke, Modifiers, MouseButton, OperatingSystem, TestAppContext, VisualTestContext,
    WindowAppearance, point, px,
};
use gpui_tokio::Tokio;
use nmt_chat_ui::{MINIMAP_RESTING_MAX_BARS, PreparedRow};
use nmt_protocol::chat::{
    AssistantMessageItem, ChatConfigOption, ChatConfigOptionType, ChatPatch, ChatPhase,
    ChatSnapshot, ConfigSelectOption, ContextUsage, PermissionOption, PermissionOptionKind,
    PermissionPrompt, PlanStep, PlanStepStatus, QuestionField, QuestionFieldKind, QuestionOption,
    QuestionPrompt, QuestionPromptSource, SlashCommand, ToolCallKind, ToolCallStatus, ToolDiff,
    ToolDiffChangeKind, ToolLocation, TranscriptItem, UrlPrompt, UserMessageItem, ViewCursor,
    ViewOp, ViewSlotPatch, ViewSlots,
};
use nmt_protocol::id::{ChatId, ExternalChatId, ProviderId, ToolCallId, TranscriptItemId};
use nmt_protocol::mcp::McpServerConfig;
use nmt_protocol::provider::ProviderKind;
use nmt_protocol::state::{LocalePreference, ResolvedLocale, StatusBarItemId, ThemePreference};
use nmt_runtime::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, PermissionDecision, PromptOutcome, PromptStopReason, PromptSubmission,
    QuestionDecision, SharedAgentClient, ToolCallUpdateData, UrlDecision,
};
use nmt_runtime::app_runtime::{AgentClientFactory, ClientSpawnRequest};
use nmt_runtime::error::RuntimeError;
use nmt_ui::{ActiveLocale, ActiveTheme, CollapsibleMotion, OverlayMotion};
use parking_lot::Mutex;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;

use crate::app_store::{
    ActiveSurface, BackgroundViewLru, MAX_CACHED_BACKGROUND_VIEWS, SIDEBAR_MAX_WIDTH,
    SIDEBAR_MIN_WIDTH,
};
use crate::main_view::MainView;
use crate::main_view::completion_popup::{
    CompletionTrigger, detect_completion_trigger, filter_slash_commands,
};
use crate::main_view::composer_view::{ComposerEvent, ComposerSessionState};
use crate::main_view::settings_dialog::SettingsSection;
use crate::menus::build_app_menus;
use crate::runtime_bridge::RuntimeBridge;
use crate::shortcuts::{
    ACTION_APP_HIDE, ACTION_NAV_BACK, ACTION_NAV_OPEN_SETTINGS, ACTION_NAV_QUICK_SEARCH,
    apply_keybindings, format_shortcut_for_os, normalize_shortcut_spec, resolve_shortcut_for_os,
    shortcut_display_label,
};
use crate::window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MACOS_TRAFFIC_LIGHT_X, MACOS_TRAFFIC_LIGHT_Y,
    MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, main_window_options,
};

fn init_test_app(cx: &mut TestAppContext) {
    cx.background_executor.allow_parking();

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });
}

#[gpui::test]
async fn main_view_mounts_switches_surfaces_and_persists_theme_and_locale(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let tokio_ready = view.read_with(visual_cx, |main_view, cx| main_view.tokio_ready(cx));

    assert!(tokio_ready);

    let initial_surface = view.read_with(visual_cx, |main_view, cx| main_view.active_surface(cx));

    assert_eq!(initial_surface, ActiveSurface::Workspace);

    view.update(visual_cx, |main_view, cx| {
        main_view.set_surface(ActiveSurface::Gallery, cx);
        main_view.toggle_quick_appearance(cx);
        main_view.toggle_locale(cx);
    });

    visual_cx.run_until_parked();

    let updated_surface = view.read_with(visual_cx, |main_view, cx| main_view.active_surface(cx));

    assert_eq!(updated_surface, ActiveSurface::Gallery);

    let (is_dark, locale) = visual_cx.update(|_window, cx| (cx.theme().is_dark(), cx.ui_locale()));

    assert!(is_dark);
    assert_eq!(locale, ResolvedLocale::ZhCn);

    // Reopen SQLite from disk and verify preferences survived restart.
    let reopened = RuntimeBridge::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");

    assert_eq!(
        hydrated.persisted_app_state.preferences.locale,
        LocalePreference::ZhCn
    );
    assert_eq!(
        hydrated.persisted_app_state.preferences.theme,
        ThemePreference::Dark
    );
}

#[gpui::test]
async fn workspace_chat_lifecycle_persistence_and_nav_history(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let store = view.read_with(visual_cx, |main_view, _| main_view.store().clone());

    let (ws_alpha, chat_1, chat_2, forked) = store.update(visual_cx, |store, cx| {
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
            .rename_chat(&c1.chat_id, "Renamed Alpha Task".to_string(), cx)
            .expect("rename chat 1");

        let fork = store.fork_chat(&c1.chat_id, cx).expect("fork chat 1");

        assert!(fork.title.contains("Renamed Alpha Task"));

        (ws_a, c1, c2, fork)
    });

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
            store.topbar_slice(cx).chat_title.as_deref(),
            Some("Renamed Alpha Task")
        );
        assert_eq!(
            store.topbar_slice(cx).workspace_name.as_deref(),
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

    let reopened = RuntimeBridge::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");

    assert_eq!(hydrated.workspaces.len(), 2);
    assert_eq!(hydrated.workspaces[0].id, ws_alpha.id);
    assert_eq!(hydrated.chats.len(), 2);
    assert!(
        hydrated
            .chats
            .iter()
            .any(|chat| chat.chat_id == chat_1.chat_id && chat.title == "Renamed Alpha Task")
    );
    assert_eq!(hydrated.persisted_app_state.desktop_ui.sidebar_width, 312);
}

#[gpui::test]
async fn background_chat_phase_update_isolates_topbar_and_active_workspace_view(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let store = view.read_with(visual_cx, |main_view, _| main_view.store().clone());

    let (bg_chat, active_chat) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace("/tmp/iso-repo".to_string(), Some("Iso".to_string()), cx)
            .expect("add workspace");

        let c_bg = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Background".to_string()),
                cx,
            )
            .expect("create bg chat");

        let c_active = store
            .create_chat(Some(ws.id), None, Some("Active".to_string()), cx)
            .expect("create active chat");

        (c_bg, c_active)
    });

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(active_chat.chat_id)
    );

    let (topbar_before, chat_before, composer_before, status_before, sidebar_before) = view
        .read_with(visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            let chat_view = ws_view
                .active_chat_view()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
                v.sidebar_render_count(cx),
            )
        });

    // Mutate only the background chat's status multiple times.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
    });

    visual_cx.run_until_parked();

    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&bg_chat.chat_id, ChatPhase::AwaitingPermission, cx);
    });

    visual_cx.run_until_parked();

    let (topbar_after, chat_after, composer_after, status_after, sidebar_after) =
        view.read_with(visual_cx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);

            let chat_view = ws_view
                .active_chat_view()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
                v.sidebar_render_count(cx),
            )
        });

    assert_eq!(
        topbar_after, topbar_before,
        "TopbarView must not rerender on background chat phase changes"
    );
    assert_eq!(
        chat_after, chat_before,
        "Active ChatView must not rerender on background chat phase changes"
    );
    assert_eq!(
        composer_after, composer_before,
        "ComposerView must not rerender on background chat phase changes"
    );
    assert_eq!(
        status_after, status_before,
        "StatusBar must not rerender on background chat phase changes"
    );
    assert!(
        sidebar_after > sidebar_before,
        "SidebarView should update its status dot for background chat phase changes"
    );
}

#[test]
fn background_view_lru_evicts_oldest_beyond_capacity() {
    let mut lru = BackgroundViewLru::new(MAX_CACHED_BACKGROUND_VIEWS);

    let ids: Vec<_> = (0..7).map(|i| ChatId::from(format!("chat-{i}"))).collect();

    for id in &ids[..5] {
        assert_eq!(lru.touch(id.clone()), None);
    }

    assert_eq!(lru.len(), 5);

    // Touching chat-0 refreshes it so chat-1 becomes the oldest candidate for eviction.
    assert_eq!(lru.touch(ids[0].clone()), None);
    assert_eq!(lru.touch(ids[5].clone()), Some(ids[1].clone()));
    assert_eq!(lru.touch(ids[6].clone()), Some(ids[2].clone()));
    assert!(lru.contains(&ids[0]));
    assert!(!lru.contains(&ids[1]));
    assert!(!lru.contains(&ids[2]));
    assert_eq!(lru.len(), 5);
}

#[gpui::test]
fn main_window_options_use_expected_geometry(cx: &mut TestAppContext) {
    let options = cx.read(main_window_options);
    let min_size = options.window_min_size.expect("min size configured");
    let titlebar = options.titlebar.expect("titlebar configured");

    let traffic_light = titlebar
        .traffic_light_position
        .expect("traffic light position configured");

    let bounds = options
        .window_bounds
        .expect("window bounds configured")
        .get_bounds();

    assert_eq!(f32::from(bounds.size.width), DEFAULT_WINDOW_WIDTH);
    assert_eq!(f32::from(bounds.size.height), DEFAULT_WINDOW_HEIGHT);
    assert_eq!(f32::from(min_size.width), MIN_WINDOW_WIDTH);
    assert_eq!(f32::from(min_size.height), MIN_WINDOW_HEIGHT);
    assert!(titlebar.appears_transparent);
    assert_eq!(f32::from(traffic_light.x), MACOS_TRAFFIC_LIGHT_X);
    assert_eq!(f32::from(traffic_light.y), MACOS_TRAFFIC_LIGHT_Y);
}

#[gpui::test]
async fn quick_search_dialog_renders_centered_filters_and_selects_match(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let (store, overlays, quick_search) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.store().clone(),
            main_view.overlays().clone(),
            main_view.quick_search().clone(),
        )
    });

    let (chat_alpha, _chat_beta) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/search-repo".to_string(),
                Some("SearchRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        let c1 = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Refactor Renderer".to_string()),
                cx,
            )
            .expect("create alpha chat");

        let c2 = store
            .create_chat(Some(ws.id), None, Some("Audit Storage".to_string()), cx)
            .expect("create beta chat");

        (c1, c2)
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_quick_search(cx);
    });

    visual_cx.run_until_parked();

    let modal_bounds = visual_cx
        .debug_bounds("modal-card:quick-search-modal")
        .expect("quick search modal should render");

    assert!(
        f32::from(modal_bounds.size.width) >= 500.0,
        "quick search modal must render at full width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.origin.x) > 100.0,
        "quick search modal must be centered, got {modal_bounds:?}"
    );

    quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Renderer", window, cx);

        assert_eq!(dialog.match_count(cx), 1);

        dialog.activate_selected(cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(chat_alpha.chat_id)
    );
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_open()));
    assert!(overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_mounted()));

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "unmounted SettingsDialog must not leave pending animation frames"
    );

    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_mounted()));
}

#[gpui::test]
async fn sidebar_toggle_animates_width_smoothly_and_respects_reduce_motion(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let store = view.read_with(visual_cx, |main_view, _| main_view.store().clone());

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
        store.set_reduce_motion(true, cx);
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
async fn settings_dialog_opens_as_modal_and_persists_preferences(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.store().clone(),
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    // Opening Settings as a modal must not replace the workspace surface or pollute nav history.
    assert_eq!(
        view.read_with(visual_cx, |main_view, cx| main_view.active_surface(cx)),
        ActiveSurface::Workspace
    );
    assert!(!store.read_with(visual_cx, |store, _| store.can_go_back()));

    let modal_bounds = visual_cx
        .debug_bounds("modal-card:settings-modal")
        .expect("settings modal card should render");

    assert!(
        f32::from(modal_bounds.size.width) >= 740.0,
        "settings modal should render at full two-column width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.size.height) >= 520.0,
        "settings modal should render at full modal height, got {modal_bounds:?}"
    );

    settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Appearance, cx);
    });

    visual_cx.run_until_parked();

    let accent_row_bounds = visual_cx
        .debug_bounds("settings-accent-row")
        .expect("accent row should render in Appearance");

    let swatches_bounds = visual_cx
        .debug_bounds("settings-accent-swatches")
        .expect("accent swatches should render in Appearance");

    assert!(
        f32::from(accent_row_bounds.size.height) <= 120.0,
        "accent row must stay compact without vertical label collapse, got {accent_row_bounds:?}"
    );
    assert!(
        swatches_bounds.origin.x >= modal_bounds.origin.x
            && swatches_bounds.origin.x + swatches_bounds.size.width
                <= modal_bounds.origin.x + modal_bounds.size.width,
        "accent swatches must fit inside modal card width: swatches={swatches_bounds:?}, modal={modal_bounds:?}"
    );

    let swatches_y_before = f32::from(swatches_bounds.origin.y);

    store.update(visual_cx, |store, cx| {
        store.set_accent_color(Some("#8B5CF6"), cx);
    });

    visual_cx.run_until_parked();

    let swatches_y_after = f32::from(
        visual_cx
            .debug_bounds("settings-accent-swatches")
            .expect("accent swatches after custom accent")
            .origin
            .y,
    );

    assert!(
        (swatches_y_after - swatches_y_before).abs() < 0.01,
        "showing Reset button must not shift accent swatches vertically: before={swatches_y_before}, after={swatches_y_after}"
    );

    store.update(visual_cx, |store, cx| {
        store.set_auto_pre_trust_workspaces(false, cx);
        store.set_notify_on_turn_complete(true, cx);
        store.set_notify_on_approval(false, cx);
        store.set_reduce_motion(true, cx);
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    visual_cx.run_until_parked();

    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_open()));
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()));

    let reopened = RuntimeBridge::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");
    let prefs = hydrated.persisted_app_state.preferences;

    assert!(!prefs.auto_pre_trust_workspaces);
    assert!(prefs.notify_on_turn_complete);
    assert!(!prefs.notify_on_approval);
    assert!(prefs.reduce_motion);
}

#[gpui::test]
async fn settings_dialog_exit_transition_respects_reduce_motion(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let (store, overlays) = view.read_with(visual_cx, |main_view, _| {
        (main_view.store().clone(), main_view.overlays().clone())
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let enter_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        enter_frames > 0,
        "opening SettingsDialog should animate entrance frames"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(450));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    visual_cx.run_until_parked();

    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_open()));
    assert!(
        overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "SettingsDialog should remain mounted during shrink-fade exit"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let exit_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(
        exit_frames > 0,
        "dismissing SettingsDialog should animate exit frames"
    );

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "unmounted SettingsDialog must not leave pending animation frames"
    );

    assert!(
        !overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "SettingsDialog must unmount after exit duration"
    );
    assert!(
        visual_cx
            .debug_bounds("modal-card:settings-modal")
            .is_none()
    );

    store.update(visual_cx, |store, cx| {
        store.set_reduce_motion(true, cx);
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must skip SettingsDialog enter frames"
    );

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        !overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "reduce_motion must unmount SettingsDialog immediately on dismiss"
    );
}

#[test]
fn shortcut_registry_normalizes_resolves_and_formats_across_platforms() {
    assert_eq!(normalize_shortcut_spec("mod+k"), "secondary-k");
    assert_eq!(normalize_shortcut_spec("mod+shift+o"), "secondary-shift-o");
    assert_eq!(normalize_shortcut_spec("mod+-"), "secondary--");
    assert_eq!(normalize_shortcut_spec("secondary-,"), "secondary-,");

    assert_eq!(
        format_shortcut_for_os("secondary-k", OperatingSystem::Mac).as_deref(),
        Some("⌘K")
    );
    assert_eq!(
        format_shortcut_for_os("secondary-shift-o", OperatingSystem::Mac).as_deref(),
        Some("⇧⌘O")
    );
    assert_eq!(
        format_shortcut_for_os("ctrl-cmd-f", OperatingSystem::Mac).as_deref(),
        Some("⌃⌘F")
    );
    assert_eq!(
        format_shortcut_for_os("secondary-enter", OperatingSystem::Mac).as_deref(),
        Some("⌘↩")
    );
    assert_eq!(
        format_shortcut_for_os("secondary-k", OperatingSystem::Windows).as_deref(),
        Some("Ctrl+K")
    );
    assert_eq!(
        format_shortcut_for_os("secondary-shift-o", OperatingSystem::Windows).as_deref(),
        Some("Ctrl+Shift+O")
    );
    assert_eq!(
        format_shortcut_for_os("alt-left", OperatingSystem::Windows).as_deref(),
        Some("Alt+Left")
    );
    assert_eq!(
        format_shortcut_for_os("f11", OperatingSystem::Windows).as_deref(),
        Some("F11")
    );

    let defaults = BTreeMap::new();

    assert_eq!(
        resolve_shortcut_for_os(ACTION_NAV_BACK, &defaults, OperatingSystem::Mac).as_deref(),
        Some("cmd-[")
    );
    assert_eq!(
        resolve_shortcut_for_os(ACTION_NAV_BACK, &defaults, OperatingSystem::Windows).as_deref(),
        Some("alt-left")
    );
    assert_eq!(
        resolve_shortcut_for_os(ACTION_APP_HIDE, &defaults, OperatingSystem::Mac).as_deref(),
        Some("cmd-h")
    );
    assert_eq!(
        resolve_shortcut_for_os(ACTION_APP_HIDE, &defaults, OperatingSystem::Windows),
        None
    );

    let mut overrides = BTreeMap::new();

    overrides.insert(
        ACTION_NAV_QUICK_SEARCH.to_string(),
        Some("mod+p".to_string()),
    );

    overrides.insert(ACTION_NAV_OPEN_SETTINGS.to_string(), None);

    assert_eq!(
        resolve_shortcut_for_os(
            ACTION_NAV_QUICK_SEARCH,
            &overrides,
            OperatingSystem::Windows
        )
        .as_deref(),
        Some("secondary-p")
    );
    assert_eq!(
        resolve_shortcut_for_os(ACTION_NAV_OPEN_SETTINGS, &overrides, OperatingSystem::Mac),
        None
    );
}

#[gpui::test]
async fn keyboard_shortcuts_and_localized_menus_drive_main_view_actions(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let (store, overlays) = view.read_with(visual_cx, |main_view, _| {
        (main_view.store().clone(), main_view.overlays().clone())
    });

    let en_menu_titles: Vec<String> = visual_cx.update(|_window, cx| {
        build_app_menus(cx)
            .into_iter()
            .map(|menu| menu.name.to_string())
            .collect()
    });

    assert_eq!(
        en_menu_titles,
        vec!["NiumaTerm", "File", "Edit", "View", "Window"]
    );

    let dispatch = |visual_cx: &mut VisualTestContext, spec: &str| {
        let handled = visual_cx.update(|window, cx| {
            let keystroke =
                Keystroke::parse_with_os(spec, cx.platform_info().os).expect("parse keystroke");

            window.dispatch_keystroke(keystroke, cx)
        });

        visual_cx.run_until_parked();

        handled
    };

    assert!(dispatch(visual_cx, "secondary-k"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));

    assert!(dispatch(visual_cx, "secondary-k"));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));

    assert!(dispatch(visual_cx, "secondary-,"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    assert!(dispatch(visual_cx, "secondary-,"));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    assert!(store.read_with(visual_cx, |s, _| s.sidebar_open()));
    assert!(dispatch(visual_cx, "secondary-b"));
    assert!(!store.read_with(visual_cx, |s, _| s.sidebar_open()));
    assert!(dispatch(visual_cx, "secondary-b"));
    assert!(store.read_with(visual_cx, |s, _| s.sidebar_open()));

    // With no workspace added yet, New Chat opens Add Workspace modal.
    assert!(dispatch(visual_cx, "secondary-n"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_add_workspace_open()));

    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));

    visual_cx.run_until_parked();

    // Switching locale updates menu titles cleanly.
    store.update(visual_cx, |s, cx| s.toggle_locale(cx));

    visual_cx.run_until_parked();

    let zh_menu_titles: Vec<String> = visual_cx.update(|_window, cx| {
        build_app_menus(cx)
            .into_iter()
            .map(|menu| menu.name.to_string())
            .collect()
    });

    assert_eq!(
        zh_menu_titles,
        vec!["NiumaTerm", "文件", "编辑", "视图", "窗口"]
    );

    // Applying a user override updates both live keymap dispatch and formatted UI labels.
    let mut overrides = BTreeMap::new();

    overrides.insert(
        ACTION_NAV_QUICK_SEARCH.to_string(),
        Some("mod+p".to_string()),
    );

    visual_cx.update(|_window, cx| {
        apply_keybindings(&overrides, cx);
    });

    let label = visual_cx.update(|_window, cx| shortcut_display_label(ACTION_NAV_QUICK_SEARCH, cx));

    assert!(
        matches!(label.as_deref(), Some("⌘P" | "Ctrl+P")),
        "expected formatted shortcut label for override, got {label:?}"
    );

    assert!(dispatch(visual_cx, "secondary-p"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));
}

#[gpui::test]
async fn streaming_append_text_isolates_topbar_sidebar_composer_and_status_bar(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let store = view.read_with(visual_cx, |main_view, _| main_view.store().clone());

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

struct MockStreamingClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
}

impl AgentClient for MockStreamingClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
        Box::pin(async {
            Ok(InitializeOutcome {
                agent_name: Some("MockAgent".to_string()),
                agent_version: Some("1.0".to_string()),
                capabilities: ClientCapabilities::default(),
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async {
            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from("mock-ext-1"),
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn fork_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn list_chats(
        &self,
        _cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
        let tx = self.events_tx.clone();

        Box::pin(async move {
            let _ = tx.send(ClientEvent::ThoughtTextDelta {
                delta: "Analyzing repository layout".to_string(),
            });

            let tool_id = ToolCallId::from("tc-edit-1");

            let _ = tx.send(ClientEvent::ToolCallStarted {
                tool_call_id: tool_id.clone(),
                name: "edit_file".to_string(),
                title: "Edit src/lib.rs".to_string(),
                tool_kind: ToolCallKind::Edit,
                status: ToolCallStatus::InProgress,
                locations: vec![ToolLocation {
                    path: "src/lib.rs".to_string(),
                    line: Some(1),
                }],
            });

            let _ = tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: tool_id,
                name: None,
                title: None,
                tool_kind: None,
                status: Some(ToolCallStatus::Completed),
                locations: Vec::new(),
                diffs: vec![ToolDiff {
                    path: "src/lib.rs".to_string(),
                    old_text: Some("pub fn old() {}\n".to_string()),
                    new_text: "pub fn updated() {}\npub fn added() {}\n".to_string(),
                    change_kind: Some(ToolDiffChangeKind::Edited),
                    truncated: None,
                }],
                output_text: Some("Applied edit".to_string()),
                exit_code: Some(0),
            }));

            let _ = tx.send(ClientEvent::AssistantTextDelta {
                delta: "Done updating `src/lib.rs`.".to_string(),
            });

            sleep(Duration::from_millis(15)).await;

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_mode(
        &self,
        _external_chat_id: ExternalChatId,
        _mode_id: String,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_config_option(
        &self,
        _external_chat_id: ExternalChatId,
        _config_id: String,
        _value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct MockStreamingFactory;

impl AgentClientFactory for MockStreamingFactory {
    fn spawn_client(
        &self,
        _request: ClientSpawnRequest,
    ) -> BoxFuture<
        '_,
        Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>,
    > {
        Box::pin(async {
            let (tx, rx) = mpsc::unbounded_channel();

            Ok((
                Arc::new(MockStreamingClient { events_tx: tx }) as SharedAgentClient,
                rx,
            ))
        })
    }
}

#[gpui::test]
async fn live_runtime_streaming_turn_and_lru_view_eviction(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");

    let bridge = RuntimeBridge::open_in_memory_with_factory(
        temp_dir.path(),
        Some(Arc::new(MockStreamingFactory)),
    )
    .expect("open mock runtime bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    // Wait for Tokio AppRuntime boot to settle on real wall time.
    for _ in 0..40 {
        visual_cx.run_until_parked();

        if view.read_with(visual_cx, |v, cx| v.store().read(cx).runtime_ready()) {
            break;
        }

        let wait = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(10)).await;
            })
        });

        let _ = wait.await;
    }

    let store = view.read_with(visual_cx, |v, _| v.store().clone());

    assert!(store.read_with(visual_cx, |s, _| s.runtime_ready()));

    let ws_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace("/tmp/e2e-repo".to_string(), Some("E2E".to_string()), cx)
            .expect("add workspace");

        store
            .create_chat(Some(ws.id.clone()), None, Some("Live Turn".to_string()), cx)
            .expect("create chat");

        ws.id
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    visual_cx.update(|window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_draft_text("Please update lib.rs", window, cx);
            composer.submit_current(window, cx);
        });
    });

    // Wait for mock turn stream + TurnFooter diff summary to arrive in ChatView.
    for _ in 0..50 {
        visual_cx.run_until_parked();

        let settled = view.read_with(visual_cx, |v, cx| {
            let Some(pane) = v.workspace_view().read(cx).active_chat_view() else {
                return false;
            };

            pane.read(cx)
                .rows()
                .iter()
                .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
        });

        if settled {
            break;
        }

        let wait = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(15)).await;
            })
        });

        let _ = wait.await;
    }

    let has_expected_rows = view.read_with(visual_cx, |v, cx| {
        let pane = v
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("chat pane");

        let rows = pane.read(cx).rows();

        let has_user = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::UserMessage(_)));

        let has_work = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(_)));

        let has_assistant = rows
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::AssistantMarkdown(_)));

        let has_diff_footer = rows.iter().any(|row| {
            matches!(
                row.as_ref(),
                PreparedRow::TurnFooter(footer) if footer.diff_files.len() == 1 && footer.total_added == 2
            )
        });

        has_user && has_work && has_assistant && has_diff_footer
    });

    assert!(
        has_expected_rows,
        "expected UserMessage, WorkGroup, AssistantMarkdown, and TurnFooter with diff counts"
    );

    // Toggle status bar preference item and verify store state updates cleanly.
    store.update(visual_cx, |store, cx| {
        store.toggle_status_bar_item(StatusBarItemId::Ttft, cx);

        let ttft_visible = store
            .preferences()
            .status_bar_items
            .iter()
            .find(|item| item.id == StatusBarItemId::Ttft)
            .is_some_and(|item| item.visible);

        assert!(!ttft_visible);
    });

    // Creating more than MAX_CACHED_BACKGROUND_VIEWS chats evicts oldest cached panes.
    for idx in 0..8 {
        store.update(visual_cx, |store, cx| {
            store
                .create_chat(
                    Some(ws_id.clone()),
                    None,
                    Some(format!("Extra Chat {idx}")),
                    cx,
                )
                .expect("create extra chat");
        });

        visual_cx.run_until_parked();
    }

    let cached_count = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).cached_chat_count()
    });

    assert!(
        cached_count <= MAX_CACHED_BACKGROUND_VIEWS,
        "cached chat panes ({cached_count}) must not exceed MAX_CACHED_BACKGROUND_VIEWS"
    );
}

#[gpui::test]
async fn sidebar_workspace_plus_button_creates_chat_without_collapsing_list(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let bridge = RuntimeBridge::open_in_memory(dir.path()).expect("open in-memory runtime");

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    let store = view.read_with(visual_cx, |v, _| v.store().clone());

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

    let plus_bounds = visual_cx
        .debug_bounds(plus_selector)
        .expect("workspace plus button should be laid out");

    visual_cx.simulate_click(plus_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |store, _| {
        assert_eq!(
            store.chats().len(),
            chats_before + 1,
            "clicking workspace plus button must create a new chat"
        );
        assert!(
            !store.is_workspace_collapsed(&ws.id),
            "clicking workspace plus button must not collapse the workspace list"
        );
    });

    let toggle_selector: &'static str =
        Box::leak(format!("ws-toggle:{}", ws.id.as_str()).into_boxed_str());

    let toggle_bounds = visual_cx
        .debug_bounds(toggle_selector)
        .expect("workspace toggle header should be laid out");

    visual_cx.simulate_click(toggle_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        store.read_with(visual_cx, |store, _| store.is_workspace_collapsed(&ws.id)),
        "clicking workspace header label should still collapse the workspace list"
    );
}

#[derive(Default)]
struct InteractiveOutcomes {
    permission: Option<PermissionDecision>,
    question: Option<QuestionDecision>,
    url: Option<UrlDecision>,
    prompt_count: usize,
}

struct MockInteractiveClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    outcomes: Arc<Mutex<InteractiveOutcomes>>,
}

impl AgentClient for MockInteractiveClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
        Box::pin(async {
            Ok(InitializeOutcome {
                agent_name: Some("InteractiveMock".to_string()),
                agent_version: Some("1.0".to_string()),
                capabilities: ClientCapabilities::default(),
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async {
            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from("ext-interactive-1"),
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn fork_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn list_chats(
        &self,
        _cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
        let tx = self.events_tx.clone();
        let outcomes = Arc::clone(&self.outcomes);

        Box::pin(async move {
            outcomes.lock().prompt_count += 1;

            let _ = tx.send(ClientEvent::PlanUpdated(vec![
                PlanStep {
                    content: "Inspect command".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
                PlanStep {
                    content: "Await confirmation".to_string(),
                    status: PlanStepStatus::InProgress,
                    priority: None,
                },
            ]));

            let _ = tx.send(ClientEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from("tc-perm-1"),
                name: "run_command".to_string(),
                title: "ls -la".to_string(),
                tool_kind: ToolCallKind::Execute,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
            });

            // 1. Permission approval roundtrip.
            let (perm_tx, perm_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::PermissionRequested {
                prompt: PermissionPrompt {
                    permission_request_id: "perm-req-1".to_string(),
                    tool_call_id: ToolCallId::from("tc-perm-1"),
                    title: "Run ls -la".to_string(),
                    tool_kind: ToolCallKind::Execute,
                    is_question: false,
                    raw_input_preview: Some("ls -la".to_string()),
                    options: vec![
                        PermissionOption {
                            option_id: "allow_once".to_string(),
                            name: "Allow once".to_string(),
                            kind: PermissionOptionKind::AllowOnce,
                            warning: None,
                        },
                        PermissionOption {
                            option_id: "reject_once".to_string(),
                            name: "Deny".to_string(),
                            kind: PermissionOptionKind::RejectOnce,
                            warning: None,
                        },
                    ],
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: perm_tx,
            });

            let perm_decision = perm_rx.await.unwrap_or(PermissionDecision::Cancelled);

            outcomes.lock().permission = Some(perm_decision);

            // 2. Question form roundtrip.
            let (q_tx, q_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::QuestionRequested {
                prompt: QuestionPrompt {
                    question_request_id: "q-req-1".to_string(),
                    source: QuestionPromptSource::ElicitationForm,
                    tool_call_id: None,
                    message: Some("Choose deployment target".to_string()),
                    questions: vec![QuestionField {
                        id: "target".to_string(),
                        header: Some("Target".to_string()),
                        prompt: "Select environment".to_string(),
                        input_kind: QuestionFieldKind::SingleSelect,
                        options: vec![
                            QuestionOption {
                                id: "staging".to_string(),
                                label: "Staging".to_string(),
                                description: Some("Safe preview".to_string()),
                                recommended: Some(true),
                            },
                            QuestionOption {
                                id: "prod".to_string(),
                                label: "Production".to_string(),
                                description: None,
                                recommended: None,
                            },
                        ],
                        required: true,
                        allow_other: false,
                        other_placeholder: None,
                        default_value: None,
                        min_length: None,
                        min_items: None,
                        max_items: None,
                    }],
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: q_tx,
            });

            let q_decision = q_rx.await.unwrap_or(QuestionDecision::Cancelled);

            outcomes.lock().question = Some(q_decision);

            // 3. URL elicitation roundtrip.
            let (url_tx, url_rx) = oneshot::channel();

            let _ = tx.send(ClientEvent::UrlRequested {
                prompt: UrlPrompt {
                    elicitation_request_id: "url-req-1".to_string(),
                    elicitation_id: "elicit-1".to_string(),
                    tool_call_id: None,
                    message: "Authorize OAuth sign-in".to_string(),
                    url: "https://example.com/oauth".to_string(),
                    display_host: "example.com".to_string(),
                    subagent_id: None,
                    subagent_label: None,
                },
                responder: url_tx,
            });

            let url_decision = url_rx.await.unwrap_or(UrlDecision::Cancelled);

            outcomes.lock().url = Some(url_decision);

            let _ = tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from("tc-perm-1"),
                name: None,
                title: None,
                tool_kind: None,
                status: Some(ToolCallStatus::Completed),
                locations: Vec::new(),
                diffs: Vec::new(),
                output_text: Some("ok".to_string()),
                exit_code: Some(0),
            }));

            let long_reply = (0..50)
                .map(|idx| {
                    format!(
                        "All interactive prompts handled: detailed summary paragraph {idx}.\n\n"
                    )
                })
                .collect::<String>();

            let _ = tx.send(ClientEvent::AssistantTextDelta { delta: long_reply });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_mode(
        &self,
        _external_chat_id: ExternalChatId,
        _mode_id: String,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_config_option(
        &self,
        _external_chat_id: ExternalChatId,
        _config_id: String,
        _value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct MockInteractiveFactory {
    outcomes: Arc<Mutex<InteractiveOutcomes>>,
}

impl AgentClientFactory for MockInteractiveFactory {
    fn spawn_client(
        &self,
        _request: ClientSpawnRequest,
    ) -> BoxFuture<
        '_,
        Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>,
    > {
        let outcomes = Arc::clone(&self.outcomes);

        Box::pin(async move {
            let (events_tx, events_rx) = mpsc::unbounded_channel();

            let client: SharedAgentClient = Arc::new(MockInteractiveClient {
                events_tx,
                outcomes,
            });

            Ok((client, events_rx))
        })
    }
}

#[gpui::test]
async fn interactive_permission_question_url_cards_and_plan_bar_roundtrip(cx: &mut TestAppContext) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let outcomes = Arc::new(Mutex::new(InteractiveOutcomes::default()));

    let bridge = RuntimeBridge::open_in_memory_with_factory(
        dir.path(),
        Some(Arc::new(MockInteractiveFactory {
            outcomes: Arc::clone(&outcomes),
        })),
    )
    .expect("open interactive runtime");

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge.clone(), window, cx)
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if bridge.runtime().is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert!(bridge.runtime().is_some());

    let store = view.read_with(visual_cx, |v, _| v.store().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("Interactive".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Prompts".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Run interactive flow", window, cx);
        composer.submit_current(window, cx);
    });

    // Wait for PermissionPrompt card + PlanBar to render.
    for _ in 0..100 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("permission-prompt-card").is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("permission-prompt-card").is_some(),
        "PermissionPromptCard must appear when AwaitingPermission"
    );
    assert!(
        visual_cx.debug_bounds("inline-plan-card").is_some(),
        "inline PlanCard must appear directly in ChatView once PlanUpdated arrives"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_none(),
        "sticky PlanBar must stay hidden while inline PlanCard is visible in viewport"
    );

    // Verify WorkGroup reports waiting_approval while permission is pending.
    let waiting_flag = view.read_with(visual_cx, |v, cx| {
        let chat = v
            .workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat");

        chat.read(cx)
            .rows()
            .iter()
            .any(|row| matches!(row.as_ref(), PreparedRow::WorkGroup(wg) if wg.waiting_approval))
    });

    assert!(
        waiting_flag,
        "WorkGroup must show waiting_approval while permission is pending"
    );

    // Approve permission via the Allow once button.
    let allow_bounds = visual_cx
        .debug_bounds("permission-opt:allow_once")
        .expect("allow_once button bounds");

    visual_cx.simulate_click(allow_bounds.center(), Modifiers::none());

    // Wait for QuestionPrompt card to appear.
    for _ in 0..100 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("question-prompt-card").is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(visual_cx.debug_bounds("question-prompt-card").is_some());

    assert_eq!(
        outcomes.lock().permission,
        Some(PermissionDecision::Selected {
            option_id: "allow_once".to_string(),
        })
    );

    // Select Production option and submit.
    let prod_bounds = visual_cx
        .debug_bounds("question-opt:target:prod")
        .expect("prod radio bounds");

    visual_cx.simulate_click(prod_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let submit_bounds = visual_cx
        .debug_bounds("question-submit-btn")
        .expect("question submit bounds");

    visual_cx.simulate_click(submit_bounds.center(), Modifiers::none());

    // Wait for UrlPrompt card to appear.
    for _ in 0..100 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("url-prompt-card").is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(visual_cx.debug_bounds("url-prompt-card").is_some());

    let mut expected_answers = BTreeMap::new();

    expected_answers.insert("target".to_string(), Value::String("prod".to_string()));

    assert_eq!(
        outcomes.lock().question,
        Some(QuestionDecision::Accepted {
            answers: expected_answers,
        })
    );

    // Decline URL prompt and verify turn completes cleanly.
    let decline_bounds = visual_cx
        .debug_bounds("url-decline-btn")
        .expect("url decline bounds");

    visual_cx.simulate_click(decline_bounds.center(), Modifiers::none());

    for _ in 0..100 {
        visual_cx.run_until_parked();

        let done = view.read_with(visual_cx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_view()
                .is_some_and(|chat| chat.read(cx).slots().phase == ChatPhase::Ready)
        });

        if done && outcomes.lock().url.is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(outcomes.lock().url, Some(UrlDecision::Declined));

    // Wait for long reply to push the inline PlanCard above the viewport and dock PlanBar.
    for _ in 0..100 {
        visual_cx.run_until_parked();

        if visual_cx.debug_bounds("composer-plan-bar").is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_some(),
        "sticky PlanBar must dock above composer once inline PlanCard scrolls out of view"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-steps").is_none(),
        "PlanBar step list must be unmounted while collapsed"
    );

    // Toggle docked PlanBar open and closed with spring reveal transition.
    let plan_toggle = visual_cx
        .debug_bounds("composer-plan-toggle")
        .expect("plan toggle bounds");

    visual_cx.simulate_click(plan_toggle.center(), Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();
    }

    assert!(visual_cx.debug_bounds("composer-plan-steps").is_some());

    let plan_toggle_open = visual_cx
        .debug_bounds("composer-plan-toggle")
        .expect("plan toggle open bounds");

    visual_cx.simulate_click(plan_toggle_open.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("composer-plan-reveal").is_some(),
        "PlanBar step list should remain mounted while its collapse transition plays"
    );

    visual_cx
        .background_executor
        .advance_clock(CollapsibleMotion::EXIT_DURATION + Duration::from_millis(60));

    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("composer-plan-steps").is_none());

    // Scrolling back to the inline PlanCard must undock PlanBar.
    let active_chat = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat")
    });

    active_chat.update(visual_cx, |chat, cx| {
        chat.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("inline-plan-card").is_some(),
        "inline PlanCard must reappear when scrolled back to top"
    );
    assert!(
        visual_cx.debug_bounds("composer-plan-bar").is_none(),
        "sticky PlanBar must hide again once inline PlanCard is back in view"
    );
    assert!(visual_cx.debug_bounds("url-prompt-card").is_none());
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

    let bridge = RuntimeBridge::open_in_memory_with_factory(
        data_dir.path(),
        Some(Arc::new(MockStreamingFactory)),
    )
    .expect("open runtime");

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge.clone(), window, cx)
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if bridge.runtime().is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    let store = view.read_with(visual_cx, |v, _| v.store().clone());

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

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("modal-card:workspace-trust-modal")
            .is_some(),
        "WorkspaceTrust modal must open when repo contains unapproved .mcp.json"
    );

    let approve_bounds = visual_cx
        .debug_bounds("trust-approve-btn")
        .expect("approve trust button bounds");

    visual_cx.simulate_click(approve_bounds.center(), Modifiers::none());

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
}

#[test]
fn completion_trigger_detection_and_slash_filtering_handle_boundaries() {
    assert_eq!(
        detect_completion_trigger("/rev", 4),
        Some(CompletionTrigger::Slash {
            range: 0..4,
            query: "rev".to_string(),
        })
    );

    assert_eq!(detect_completion_trigger("/rev arg", 8), None);
    assert_eq!(detect_completion_trigger("hello\n/rev", 10), None);
    assert_eq!(detect_completion_trigger("user@example.com", 16), None);

    assert_eq!(
        detect_completion_trigger("check (@src/ma", 14),
        Some(CompletionTrigger::Mention {
            range: 7..14,
            query: "src/ma".to_string(),
        })
    );

    assert_eq!(
        detect_completion_trigger("first line\n@Cargo", 17),
        Some(CompletionTrigger::Mention {
            range: 11..17,
            query: "Cargo".to_string(),
        })
    );

    let commands = vec![
        SlashCommand {
            name: "compact".to_string(),
            description: "Compress conversation history".to_string(),
        },
        SlashCommand {
            name: "review".to_string(),
            description: "Review git diff changes".to_string(),
        },
        SlashCommand {
            name: "context-review".to_string(),
            description: "Inspect context".to_string(),
        },
    ];

    let filtered = filter_slash_commands(&commands, "rev", 8);

    assert_eq!(filtered.len(), 2);
    assert_eq!(filtered[0].name, "review");
    assert_eq!(filtered[1].name, "context-review");
}

struct MockCaptureClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    captured: Arc<Mutex<Vec<PromptSubmission>>>,
}

impl AgentClient for MockCaptureClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>> {
        Box::pin(async {
            Ok(InitializeOutcome {
                agent_name: Some("CaptureMock".to_string()),
                agent_version: Some("1.0".to_string()),
                capabilities: ClientCapabilities {
                    supports_images: true,
                    ..ClientCapabilities::default()
                },
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async {
            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from("ext-capture-1"),
                config_options: Vec::new(),
                commands: vec![
                    SlashCommand {
                        name: "review".to_string(),
                        description: "Review current changes".to_string(),
                    },
                    SlashCommand {
                        name: "compact".to_string(),
                        description: "Summarize conversation context".to_string(),
                    },
                ],
            })
        })
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn fork_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>> {
        Box::pin(async move {
            Ok(ChatSessionStart {
                external_chat_id,
                config_options: Vec::new(),
                commands: Vec::new(),
            })
        })
    }

    fn list_chats(
        &self,
        _cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>> {
        let tx = self.events_tx.clone();
        let captured = Arc::clone(&self.captured);

        Box::pin(async move {
            captured.lock().push(submission);

            let _ = tx.send(ClientEvent::AssistantTextDelta {
                delta: "Received attachment and reference.".to_string(),
            });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_mode(
        &self,
        _external_chat_id: ExternalChatId,
        _mode_id: String,
    ) -> BoxFuture<'_, Result<(), RuntimeError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_config_option(
        &self,
        _external_chat_id: ExternalChatId,
        _config_id: String,
        _value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct MockCaptureFactory {
    captured: Arc<Mutex<Vec<PromptSubmission>>>,
}

impl AgentClientFactory for MockCaptureFactory {
    fn spawn_client(
        &self,
        _request: ClientSpawnRequest,
    ) -> BoxFuture<
        '_,
        Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>,
    > {
        let captured = Arc::clone(&self.captured);

        Box::pin(async move {
            let (events_tx, events_rx) = mpsc::unbounded_channel();

            let client: SharedAgentClient = Arc::new(MockCaptureClient {
                events_tx,
                captured,
            });

            Ok((client, events_rx))
        })
    }
}

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

#[gpui::test]
async fn composer_at_mention_slash_completion_and_image_attachments_roundtrip(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    fs::create_dir_all(project_dir.path().join("src")).expect("create src");

    fs::write(
        project_dir.path().join("src/alpha.rs"),
        "pub fn alpha() {}\n",
    )
    .expect("alpha.rs");

    fs::write(project_dir.path().join("src/beta.rs"), "pub fn beta() {}\n").expect("beta.rs");
    fs::write(project_dir.path().join("shot.png"), TINY_PNG).expect("shot.png");

    let captured = Arc::new(Mutex::new(Vec::new()));

    let bridge = RuntimeBridge::open_in_memory_with_factory(
        data_dir.path(),
        Some(Arc::new(MockCaptureFactory {
            captured: Arc::clone(&captured),
        })),
    )
    .expect("open runtime");

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge.clone(), window, cx)
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if bridge.runtime().is_some() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    let store = view.read_with(visual_cx, |v, _| v.store().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("RichComposer".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Composer Test".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);

        (
            ws_view.active_chat_view().expect("chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // Inject slash commands into ChatView slots to exercise `/` completion immediately.
    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Commands(vec![
                        SlashCommand {
                            name: "review".to_string(),
                            description: "Review current changes".to_string(),
                        },
                        SlashCommand {
                            name: "compact".to_string(),
                            description: "Summarize conversation context".to_string(),
                        },
                    ]),
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Slash command completion (`/`, arrow down -> `/compact`, confirm).
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_some()
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        2
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.move_completion_for_test(1, cx);
        composer.confirm_completion_for_test(window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/compact "
    );
    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    // 2. `@` file fuzzy search & chip insertion.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("inspect @alp", window, cx);
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if composer.read_with(visual_cx, |c, _| c.completion_item_count()) > 0 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_some()
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "inspect "
    );
    assert!(visual_cx.debug_bounds("composer-ref-chip:0").is_some());

    let refs = composer.read_with(visual_cx, |c, _| c.references().to_vec());

    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "src/alpha.rs");

    // 3. Image attachment via file drop/picker + thumbnail removal + direct BlobStore attachment.
    composer.update(visual_cx, |composer, cx| {
        composer.attach_paths_for_test(vec![project_dir.path().join("shot.png")], cx);
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();

        if composer.read_with(visual_cx, |c, _| c.attachments_len()) == 1 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 1);
    assert!(visual_cx.debug_bounds("composer-att-thumb:0").is_some());

    let remove_btn = visual_cx
        .debug_bounds("composer-remove-att:0")
        .expect("remove attachment button");

    visual_cx.simulate_click(remove_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);

    // Re-attach PNG bytes directly and submit the prompt.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
        composer.submit_current(window, cx);
    });

    for _ in 0..120 {
        visual_cx.run_until_parked();

        if !captured.lock().is_empty() {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    let submissions = captured.lock().clone();

    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0].text, "inspect");
    assert_eq!(submissions[0].images.len(), 1);
    assert_eq!(submissions[0].images[0].media_type, "image/png");
    assert!(!submissions[0].images[0].base64_data.is_empty());
    assert_eq!(submissions[0].references.len(), 1);
    assert_eq!(submissions[0].references[0].relative_path, "src/alpha.rs");

    // Draft and attachment strip must be cleared after submit.
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert!(composer.read_with(visual_cx, |c, _| c.references().is_empty()));
}

#[gpui::test]
async fn composer_toolbar_positions_mode_left_and_model_with_effort_radio_group_right(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);

    let dir = TempDir::new().expect("temp dir");
    let bridge = RuntimeBridge::open_in_memory(dir.path()).expect("open bridge");

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge.clone(), window, cx)
    });

    let store = view.read_with(visual_cx, |v, _| v.store().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("ToolbarTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Selectors".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let config_events = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let events_sink = Arc::clone(&config_events);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event: &ComposerEvent, _cx| {
            if let ComposerEvent::SetConfigOption { config_id, value } = event {
                events_sink.lock().push((config_id.clone(), value.clone()));
            }
        })
        .detach();
    });

    let mode_option = ChatConfigOption {
        id: "mode".to_string(),
        name: "Mode".to_string(),
        category: Some("mode".to_string()),
        description: None,
        option_type: ChatConfigOptionType::Select,
        current_value: "default".to_string(),
        options: vec![
            ConfigSelectOption {
                value: "default".to_string(),
                name: "Default".to_string(),
                description: None,
                is_custom: None,
                is_favorite: None,
            },
            ConfigSelectOption {
                value: "auto".to_string(),
                name: "Auto".to_string(),
                description: None,
                is_custom: None,
                is_favorite: None,
            },
        ],
    };

    let model_option = ChatConfigOption {
        id: "model".to_string(),
        name: "Model".to_string(),
        category: Some("model".to_string()),
        description: None,
        option_type: ChatConfigOptionType::Select,
        current_value: "gemini-4".to_string(),
        options: vec![
            ConfigSelectOption {
                value: "gemini-4".to_string(),
                name: "Gemini 4 Neon".to_string(),
                description: Some("Flagship reasoning model".to_string()),
                is_custom: None,
                is_favorite: None,
            },
            ConfigSelectOption {
                value: "gemini-4-flash".to_string(),
                name: "Gemini 4 Flash".to_string(),
                description: Some("Fast iteration model".to_string()),
                is_custom: None,
                is_favorite: None,
            },
        ],
    };

    let effort_option = ChatConfigOption {
        id: "thought_level".to_string(),
        name: "Reasoning".to_string(),
        category: Some("thought_level".to_string()),
        description: None,
        option_type: ChatConfigOptionType::Select,
        current_value: "medium".to_string(),
        options: vec![
            ConfigSelectOption {
                value: "low".to_string(),
                name: "Low".to_string(),
                description: None,
                is_custom: None,
                is_favorite: None,
            },
            ConfigSelectOption {
                value: "medium".to_string(),
                name: "Medium".to_string(),
                description: None,
                is_custom: None,
                is_favorite: None,
            },
            ConfigSelectOption {
                value: "high".to_string(),
                name: "High".to_string(),
                description: None,
                is_custom: None,
                is_favorite: None,
            },
        ],
    };

    let base_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![mode_option.clone(), model_option.clone(), effort_option],
        usage: Some(ContextUsage {
            used_tokens: 24_000,
            window_tokens: 1_000_000,
        }),
        ..ViewSlots::default()
    };

    let provider_id = ProviderId::from("antigravity");

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderKind::Antigravity,
                true,
                &base_slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();

    // Verify toolbar order: mode on left, model on right immediately left of context usage ring,
    // and no standalone effort dropdown in the toolbar.
    let mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("mode selector bounds");

    let model_bounds = visual_cx
        .debug_bounds("composer-model-select")
        .expect("model selector bounds");

    let usage_bounds = visual_cx
        .debug_bounds("composer-context-usage")
        .expect("context usage bounds");

    assert!(
        mode_bounds.origin.x < model_bounds.origin.x,
        "permission mode selector must sit left of model selector: mode={:?}, model={:?}",
        mode_bounds.origin.x,
        model_bounds.origin.x
    );
    assert!(
        model_bounds.right() <= usage_bounds.left() + px(2.0),
        "model selector must sit left of context usage indicator: model_right={:?}, usage_left={:?}",
        model_bounds.right(),
        usage_bounds.left()
    );
    assert!(
        visual_cx
            .debug_bounds("composer-cfg-thought_level")
            .is_none(),
        "standalone effort selector must be removed from the toolbar"
    );

    // Open model popover and verify model list + horizontal reasoning radio group in footer.
    visual_cx.simulate_click(model_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("composer-model-popover").is_some());
    assert!(
        visual_cx
            .debug_bounds("composer-model-options-footer")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("segmented-pill:composer-extra-thought_level")
            .is_some(),
        "reasoning effort footer must render nmt_ui SegmentedControl with animated pill"
    );

    let low_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:0")
        .expect("low effort segment bounds");

    let med_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:1")
        .expect("medium effort segment bounds");

    let high_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:2")
        .expect("high effort segment bounds");

    assert!(
        low_bounds.origin.x < med_bounds.origin.x && med_bounds.origin.x < high_bounds.origin.x,
        "reasoning effort radio group must be laid out horizontally"
    );
    assert!(
        (f32::from(low_bounds.origin.y) - f32::from(high_bounds.origin.y)).abs() < 2.0,
        "reasoning effort radio options must align on a single horizontal row"
    );

    // Clicking an effort radio emits SetConfigOption and keeps the popover open.
    visual_cx.simulate_click(high_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        config_events.lock().as_slice(),
        &[("thought_level".to_string(), "high".to_string())]
    );
    assert!(
        visual_cx.debug_bounds("composer-model-popover").is_some(),
        "selecting a reasoning effort option must keep the model popover open"
    );

    // Clicking a model option while extra options exist also keeps the popover open.
    let flash_bounds = visual_cx
        .debug_bounds("composer-model-opt:gemini-4-flash")
        .expect("flash model row bounds");

    visual_cx.simulate_click(flash_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        config_events.lock().as_slice(),
        &[
            ("thought_level".to_string(), "high".to_string()),
            ("model".to_string(), "gemini-4-flash".to_string()),
        ]
    );
    assert!(
        visual_cx.debug_bounds("composer-model-popover").is_some(),
        "selecting a model with footer options present keeps popover open"
    );

    // Without extra options, the footer disappears and clicking a model closes the popover.
    let no_effort_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![mode_option, model_option],
        usage: base_slots.usage,
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws),
                provider_id,
                ProviderKind::Antigravity,
                true,
                &no_effort_slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-model-options-footer")
            .is_none(),
        "footer must hide when no extra options are present"
    );
}

fn build_multi_turn_snapshot(chat_id: &ChatId, turn_count: usize) -> ChatSnapshot {
    let mut items = Vec::with_capacity(turn_count * 2);

    for turn_idx in 0..turn_count {
        let turn_num = (turn_idx + 1) as u32;
        let base_ts = 1_700_000_000_000 + (turn_idx as u64) * 5_000;

        items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(format!("u-{turn_num}")),
            turn: turn_num,
            text: format!(
                "Question for turn {turn_num}: explain layout bounds and scroll behavior"
            ),
            attachments: Vec::new(),
            references: None,
            created_at_ms: base_ts,
        })));

        items.push(TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from(format!("a-{turn_num}")),
                turn: turn_num,
                text: format!(
                    "Answer for turn {turn_num}.\n\n\
                     Paragraph one detailing virtual list behavior, item bounds, and frame probes.\n\n\
                     Paragraph two verifying vertical spacing so multiple turns span several screens.\n\n\
                     Paragraph three rounding out turn {turn_num} height cleanly."
                ),
                streaming: false,
                images: None,
                created_at_ms: base_ts + 500,
            },
        )));
    }

    let total_items = items.len();

    ChatSnapshot {
        chat_id: chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: total_items,
            total_items,
        },
        items,
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            title: "Minimap Test".to_string(),
            ..ViewSlots::default()
        },
    }
}

#[gpui::test]
async fn minimap_caps_resting_bars_expands_on_hover_and_stretches_fisheye(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let store = view.read_with(visual_cx, |main_view, _| main_view.store().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/minimap-repo".to_string(),
                Some("Minimap".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Minimap Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, minimap_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);

        (
            ws.active_chat_view().expect("active chat view"),
            ws.minimap_view().clone(),
        )
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(build_multi_turn_snapshot(&chat.chat_id, 24), cx);
    });

    visual_cx.run_until_parked();

    let minimap_bounds = visual_cx
        .debug_bounds("transcript-minimap")
        .expect("minimap rail bounds must render for >= 2 turns");

    let resting = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(resting.turn_count, 24);
    assert_eq!(
        resting.visible_bar_count, MINIMAP_RESTING_MAX_BARS,
        "at rest minimap must display at most 15 horizontal bars"
    );
    assert_eq!(
        resting.active_bar_count, 1,
        "strictly one horizontal bar must be highlighted at rest"
    );
    assert_eq!(resting.active_turn_index, Some(23));
    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_none(),
        "preview card must stay hidden when not hovered"
    );

    // Reset ChatView render count to prove hovering & animating MinimapView causes 0 ChatView re-renders.
    chat_view.read_with(visual_cx, |pane, _| pane.reset_render_count());

    // Hover over the center of the minimap rail to trigger spring expansion + fisheye stretch.
    visual_cx.simulate_mouse_move(minimap_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    // Advance one frame and verify smooth fade-in expansion is in motion.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(24));

    let scheduled = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert!(scheduled > 0, "hover expansion must schedule spring frames");

    visual_cx.run_until_parked();

    let mid = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert!(
        mid.expand_progress > 0.0 && mid.expand_progress < 1.0,
        "intermediate frame must smoothly animate fade-in: expand={}",
        mid.expand_progress
    );
    assert_eq!(
        mid.active_bar_count, 1,
        "strictly one bar must remain highlighted mid-animation"
    );

    // Pump frames until spring settles.
    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let expanded = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(
        expanded.visible_bar_count, 24,
        "hovering must fade in additional bars beyond 15"
    );
    assert_eq!(
        expanded.active_bar_count, 1,
        "strictly one bar must be highlighted when expanded"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_some(),
        "hovering a bar must display the turn preview card"
    );

    // Verify dynamic fisheye stretch: hovered bar must be wider than distant resting bars.
    let hovered_bar = expanded
        .bars
        .iter()
        .find(|bar| bar.is_hovered)
        .expect("one bar must be hovered");

    let distant_bar = expanded.bars.first().expect("first bar exists");

    assert!(
        hovered_bar.width > distant_bar.width + 6.0,
        "pointed bar must stretch noticeably wider than distant bars: hovered={}, distant={}",
        hovered_bar.width,
        distant_bar.width
    );

    // Hovering and animating MinimapView must cause 0 re-renders of ChatView.
    let chat_renders_during_hover = chat_view.read_with(visual_cx, |pane, _| pane.render_count());

    assert_eq!(
        chat_renders_during_hover, 0,
        "MinimapView hover/spring frames must not re-render ChatView"
    );

    // Move cursor away and verify smooth fade-out collapse back to 15 bars.
    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let collapsed = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(collapsed.visible_bar_count, MINIMAP_RESTING_MAX_BARS);
    assert_eq!(collapsed.active_bar_count, 1);
    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_none()
    );

    // Under reduce_motion, hovering snaps immediately to expanded bars with 0 scheduled frames.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));

    let minimap_bounds = visual_cx
        .debug_bounds("transcript-minimap")
        .expect("minimap bounds");

    visual_cx.simulate_mouse_move(minimap_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    let snapped = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(snapped.visible_bar_count, 24);
    assert!((snapped.expand_progress - 1.0).abs() < 0.001);

    let frames_under_reduce_motion = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(frames_under_reduce_motion, 0);
}

#[gpui::test]
async fn minimap_tracks_exact_scroll_position_jumps_and_isolates_streaming(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let store = view.read_with(visual_cx, |main_view, _| main_view.store().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/minimap-scroll-repo".to_string(),
                Some("Scroll".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Scroll Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, minimap_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);

        (
            ws.active_chat_view().expect("active chat view"),
            ws.minimap_view().clone(),
        )
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(build_multi_turn_snapshot(&chat.chat_id, 16), cx);
    });

    visual_cx.run_until_parked();

    // Initially at bottom: turn 15 active, strictly 1 bar highlighted.
    let at_bottom = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(at_bottom.active_turn_index, Some(15));
    assert_eq!(at_bottom.active_bar_count, 1);

    // Scroll to top: turn 0 active, strictly 1 bar highlighted.
    chat_view.update(visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });

    visual_cx.run_until_parked();

    let at_top = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(at_top.active_turn_index, Some(0));
    assert_eq!(at_top.active_bar_count, 1);

    // Click the center of the minimap rail -> jumps cleanly to a middle turn and stays accurate.
    let minimap_bounds = visual_cx
        .debug_bounds("transcript-minimap")
        .expect("minimap bounds");

    visual_cx.simulate_click(minimap_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..20 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let at_mid = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    let mid_active = at_mid
        .active_turn_index
        .expect("middle jump must highlight an active turn");

    assert!(
        (6..=9).contains(&mid_active),
        "clicking center of 16-turn minimap must jump to middle turn, got {mid_active}"
    );
    assert_eq!(at_mid.active_bar_count, 1);

    // Move cursor off minimap, scroll back to bottom, and verify streaming append_text causes
    // 0 MinimapView re-renders.
    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());

    chat_view.update(visual_cx, |pane, cx| {
        pane.scroll_to_bottom(cx);
    });

    visual_cx.run_until_parked();

    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));

        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    minimap_view.read_with(visual_cx, |minimap, _| minimap.reset_render_count());

    for (offset, chunk) in [" alpha", " beta", " gamma", " delta", " epsilon"]
        .into_iter()
        .enumerate()
    {
        let from_revision = 1 + offset as u64;
        let to_revision = from_revision + 1;

        chat_view.update(visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision,
                    to_revision,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-16"),
                        delta: chunk.to_string(),
                    }],
                }],
                cx,
            );
        });

        visual_cx.run_until_parked();
    }

    let minimap_renders = minimap_view.read_with(visual_cx, |minimap, _| minimap.render_count());

    assert_eq!(
        minimap_renders, 0,
        "streaming append_text frames must not re-render MinimapView"
    );
}

#[gpui::test]
async fn transcript_cross_block_selection_menus_quote_copy_and_links_roundtrip(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("sel-repo");

    fs::create_dir_all(workspace_dir.join("src")).expect("create workspace src dir");
    fs::write(workspace_dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");

    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), bridge, window, cx)
    });

    visual_cx.run_until_parked();

    let store = view.read_with(visual_cx, |main_view, _| main_view.store().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                workspace_dir.to_string_lossy().to_string(),
                Some("SelRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Selection Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);

        (
            ws.active_chat_view().expect("active chat view"),
            ws.composer_view().clone(),
        )
    });

    let md = concat!(
        "Intro paragraph with [src/main.rs](src/main.rs) and [Zed](https://zed.dev).\n\n",
        "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n",
        "Closing paragraph text.\n\n",
        "src/main.rs\n\n",
        "https://zed.dev/docs"
    );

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
                        id: TranscriptItemId::from("u-sel-1"),
                        turn: 1,
                        text: "Review the code".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-sel-1"),
                        turn: 1,
                        text: md.to_string(),
                        streaming: false,
                        images: None,
                        created_at_ms: 1500,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Selection Chat".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Drag across paragraph 0 -> code block 1 -> paragraph 2 inside row 1.
    let p0_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("paragraph 0 bounds");

    let p2_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 2))
        .expect("paragraph 2 bounds");

    let drag_start = point(p0_bounds.left() + px(4.0), p0_bounds.center().y);
    let drag_end = point(p2_bounds.right() - px(4.0), p2_bounds.center().y);

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let cross_text = chat_view.read_with(visual_cx, |pane, _| pane.selected_text());

    assert!(
        cross_text.contains("Intro paragraph")
            && cross_text.contains("fn main()")
            && cross_text.contains("Closing"),
        "cross-block selection must span paragraph, code block, and closing paragraph: got {cross_text:?}"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_some(),
        "SelectionMenu must open on mouse up"
    );
    assert!(visual_cx.debug_bounds("selection-menu-copy").is_some());
    assert!(visual_cx.debug_bounds("selection-menu-quote").is_some());
    assert!(visual_cx.debug_bounds("selection-menu-open-file").is_none());

    // Keyboard Cmd+C / Ctrl+C copies selection directly to clipboard.
    let copy_stroke = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };

    visual_cx.simulate_keystrokes(copy_stroke);
    visual_cx.run_until_parked();

    let clip_text = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard must contain copied selection");

    assert_eq!(clip_text, cross_text);

    // Drag again and click Quote -> inserts formatted blockquote into Composer.
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let quote_btn = visual_cx
        .debug_bounds("selection-menu-quote")
        .expect("quote button bounds");

    visual_cx.simulate_click(quote_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let draft_after_quote = composer_view.read_with(visual_cx, |c, cx| c.draft_text_for_test(cx));

    assert!(
        draft_after_quote.starts_with("> ") && draft_after_quote.contains("fn main()"),
        "Quote must insert Markdown blockquote into Composer: got {draft_after_quote:?}"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_none(),
        "Quote must dismiss SelectionMenu"
    );

    // 2. Selecting a local file path shows Open File + Add @Ref and adds a workspace reference.
    let path_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 3))
        .expect("local path paragraph bounds");

    let path_start = point(path_bounds.left() + px(1.0), path_bounds.center().y);
    let path_end = point(path_bounds.right() - px(1.0), path_bounds.center().y);

    visual_cx.simulate_mouse_down(path_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(path_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(path_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("selection-menu-open-file").is_some(),
        "local file selection must expose Open File"
    );

    let add_ref_btn = visual_cx
        .debug_bounds("selection-menu-add-ref")
        .expect("local file selection must expose Add @Ref");

    visual_cx.simulate_click(add_ref_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    // Poll briefly for background Tokio file resolution to deliver the @Ref chip.
    for _ in 0..20 {
        let count = composer_view.read_with(visual_cx, |c, _| c.references_for_test().len());

        if count > 0 {
            break;
        }

        sleep(Duration::from_millis(10)).await;

        visual_cx.run_until_parked();
    }

    let refs = composer_view.read_with(visual_cx, |c, _| c.references_for_test().to_vec());

    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "src/main.rs");

    // 3. Selecting an external URL shows Open Link.
    let url_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 4))
        .expect("url paragraph bounds");

    let url_start = point(url_bounds.left() + px(1.0), url_bounds.center().y);
    let url_end = point(url_bounds.right() - px(1.0), url_bounds.center().y);

    visual_cx.simulate_mouse_down(url_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(url_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(url_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("selection-menu-open-link").is_some(),
        "URL selection must expose Open Link"
    );

    // 4. Left-clicking an inline local Markdown link opens LinkMenu with local file actions.
    let local_link_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.link_bounds("src/main.rs"))
        .expect("local link bounds");

    visual_cx.simulate_click(local_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-file").is_some());
    assert!(visual_cx.debug_bounds("link-menu-reveal").is_some());
    assert!(visual_cx.debug_bounds("link-menu-add-ref").is_some());
    assert!(visual_cx.debug_bounds("link-menu-copy-path").is_some());

    let copy_rel_btn = visual_cx
        .debug_bounds("link-menu-copy-relative")
        .expect("local link inside workspace must show Copy relative path");

    visual_cx.simulate_click(copy_rel_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());

    let copied_rel = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard must contain relative path");

    assert_eq!(copied_rel, "src/main.rs");

    // 5. Left-clicking an inline external Markdown link opens external LinkMenu; Escape dismisses.
    let ext_link_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.link_bounds("https://zed.dev"))
        .expect("external link bounds");

    visual_cx.simulate_click(ext_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-external").is_some());
    assert!(visual_cx.debug_bounds("link-menu-copy-url").is_some());

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_none(),
        "Escape must dismiss LinkMenu"
    );
}
