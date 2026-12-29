use gpui::TestAppContext;
use gpui_tokio::Tokio;
use nmd_i18n::{ActiveLocale, ResolvedLocale};
use nmd_protocol::chat::ChatPhase;
use nmd_storage::preferences::{LocalePreference, ThemePreference};
use nmd_ui::ActiveTheme;

use super::super::test_support::AppTestHarness;
use crate::app_runtime::AppRuntime;
use crate::app_state::ActiveSurface;
use crate::window::PersistedWindowBounds;

#[gpui::test]
async fn main_view_mounts_switches_surfaces_and_persists_theme_and_locale(cx: &mut TestAppContext) {
    let h = AppTestHarness::disk(cx);

    let tokio_probe = h
        .visual_cx
        .update(|_window, cx| Tokio::spawn(cx, async { true }));
    assert!(tokio_probe.await.expect("tokio bridge ready"));
    let initial_surface = h
        .view
        .read_with(h.visual_cx, |main_view, cx| main_view.active_surface(cx));
    assert_eq!(initial_surface, ActiveSurface::Workspace);

    h.view.update(h.visual_cx, |main_view, cx| {
        main_view.set_surface(ActiveSurface::Feed, cx);
        main_view.toggle_quick_appearance(cx);
        main_view.toggle_locale(cx);
    });

    h.visual_cx.run_until_parked();
    let updated_surface = h
        .view
        .read_with(h.visual_cx, |main_view, cx| main_view.active_surface(cx));
    assert_eq!(updated_surface, ActiveSurface::Feed);
    let (is_dark, locale) = h
        .visual_cx
        .update(|_window, cx| (cx.theme().is_dark(), cx.ui_locale()));
    assert!(is_dark);
    assert_eq!(locale, ResolvedLocale::ZhCn);

    // Reopen SQLite from disk and verify preferences survived restart.
    h.runtime.flush_db().await;

    let reopened = AppRuntime::open_at(h.temp_dir.path().to_path_buf()).expect("reopen bridge");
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
async fn window_bounds_close_guard_and_dont_ask_again_roundtrip(cx: &mut TestAppContext) {
    // Persistent window bounds, "Don't ask again", and window close guard.
    let mut h = AppTestHarness::disk(cx);
    let store = h.store();
    let overlays = h.overlays();

    let saved = PersistedWindowBounds {
        x: 160,
        y: 90,
        width: 1320,
        height: 840,
        maximized: false,
    };

    store.update(h.visual_cx, |s, _| {
        s.set_window_bounds(saved);
    });
    h.runtime.flush_db().await;
    let reopened = AppRuntime::open_at(h.temp_dir.path().to_path_buf()).expect("reopen bridge");
    assert_eq!(reopened.load_saved_window_bounds(), Some(saved));

    let chat = store.update(h.visual_cx, |s, cx| {
        let ws = s
            .add_workspace(
                "/tmp/niumadev-close-guard".to_string(),
                Some("GuardWs".to_string()),
                cx,
            )
            .expect("add workspace");

        s.create_chat(Some(ws.id), None, Some("Guarded".to_string()), cx)
            .expect("create chat")
    });

    h.visual_cx.run_until_parked();

    // Busy chat blocks window close/quit with a Warning confirm dialog and no "Don't ask again" checkbox.
    store.update(h.visual_cx, |s, cx| {
        s.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);
    });
    h.visual_cx.run_until_parked();
    h.view.update_in(h.visual_cx, |main_view, window, cx| {
        main_view.request_window_close(true, window, cx);
    });
    h.visual_cx.run_until_parked();

    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_confirm_open()));
    assert!(h.bounds("confirm-tone-icon:confirm-close-window").is_some());
    assert!(
        h.bounds("confirm-checkbox:confirm-close-window").is_none(),
        "busy close-window prompt must not offer Don't ask again"
    );

    h.click("confirm-cancel:confirm-close-window");

    // Idle chat with confirm_before_close_window enabled offers "Don't ask again".
    store.update(h.visual_cx, |s, cx| {
        s.update_chat_phase(&chat.chat_id, ChatPhase::Ready, cx);
        s.update_prefs(|p| p.confirm_before_close_window = Some(true), cx);
    });
    h.visual_cx.run_until_parked();
    h.view.update_in(h.visual_cx, |main_view, window, cx| {
        main_view.request_window_close(false, window, cx);
    });
    h.visual_cx.run_until_parked();

    assert!(
        h.bounds("confirm-checkbox:confirm-close-window").is_some(),
        "idle close-window prompt must offer Don't ask again"
    );

    h.click("confirm-cancel:confirm-close-window");

    // Close Tab with "Don't ask again" checked disables confirm_before_close_tab upon confirmation.
    store.update(h.visual_cx, |s, cx| {
        s.update_prefs(|p| p.confirm_before_close_tab = Some(true), cx);
    });
    h.visual_cx.run_until_parked();
    overlays.update(h.visual_cx, |o, cx| {
        o.confirm_close_chat(chat.chat_id.clone(), "Guarded".to_string(), false, cx);
    });
    h.visual_cx.run_until_parked();
    h.click("confirm-checkbox:confirm-close-chat");
    h.click("confirm-ok:confirm-close-chat");

    store.read_with(h.visual_cx, |s, _| {
        assert!(s.chats().is_empty());
        assert!(
            !s.preferences().confirm_before_close_tab,
            "checking Don't ask again on Close Tab must disable future tab close prompts"
        );
    });
}
