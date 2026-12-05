use std::time::{Duration, Instant};

use gpui::{TestAppContext, WindowAppearance};
use nmt_protocol::chat::ChatPhase;
use nmt_protocol::id::ChatId;
use nmt_protocol::state::{LocalePreference, ResolvedLocale, ThemePreference};
use nmt_ui::{ActiveLocale, ActiveTheme, OverlayMotion};
use tempfile::TempDir;

use crate::app_store::{
    ActiveSurface, BackgroundViewLru, MAX_CACHED_BACKGROUND_VIEWS, SIDEBAR_MAX_WIDTH,
    SIDEBAR_MIN_WIDTH,
};
use crate::main_view::MainView;
use crate::main_view::settings_dialog::SettingsSection;
use crate::runtime_bridge::RuntimeBridge;
use crate::window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MACOS_TRAFFIC_LIGHT_X, MACOS_TRAFFIC_LIGHT_Y,
    MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, main_window_options,
};

#[gpui::test]
async fn main_view_mounts_switches_surfaces_and_persists_theme_and_locale(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });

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

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });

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
async fn background_chat_phase_update_isolates_topbar_and_active_workspace_pane(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_in_memory(temp_dir.path()).expect("open in-memory bridge");

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });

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

    let (topbar_before, workspace_before, sidebar_before) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.workspace_render_count(cx),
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

    let (topbar_after, workspace_after, sidebar_after) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.workspace_render_count(cx),
            v.sidebar_render_count(cx),
        )
    });

    assert_eq!(
        topbar_after, topbar_before,
        "TopbarPane must not rerender on background chat phase changes"
    );
    assert_eq!(
        workspace_after, workspace_before,
        "WorkspacePane must not rerender on background chat phase changes"
    );
    assert!(
        sidebar_after > sidebar_before,
        "SidebarPane should update its status dot for background chat phase changes"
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

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });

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

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });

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

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });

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

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });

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
