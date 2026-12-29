use gpui::TestAppContext;
use gpui_tokio::Tokio;
use nmd_i18n::{ActiveLocale, ResolvedLocale};
use nmd_storage::preferences::{LocalePreference, ThemePreference};
use nmd_ui::ActiveTheme;

use super::super::test_support::AppTestHarness;
use crate::app_runtime::AppRuntime;
use crate::app_state::ActiveSurface;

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
    let snapshot = reopened
        .take_initial_shell_state()
        .expect("reload initial shell state");
    assert_eq!(
        snapshot.persisted_app_state.preferences.locale,
        LocalePreference::ZhCn
    );
    assert_eq!(
        snapshot.persisted_app_state.preferences.theme,
        ThemePreference::Dark
    );
}
