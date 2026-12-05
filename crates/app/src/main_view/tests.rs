use std::time::Instant;

use gpui::{TestAppContext, WindowAppearance};
use nmt_protocol::state::ResolvedLocale;
use nmt_ui::{ActiveLocale, ActiveTheme};

use crate::main_view::{MainView, PreviewSection};
use crate::window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MACOS_TRAFFIC_LIGHT_X, MACOS_TRAFFIC_LIGHT_Y,
    MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, main_window_options,
};

#[gpui::test]
async fn main_view_mounts_and_switches_sections_and_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmt_ui::init(cx, WindowAppearance::Light, ResolvedLocale::En);
    });

    let (view, visual_cx) =
        cx.add_window_view(|window, cx| MainView::new(Instant::now(), window, cx));

    visual_cx.run_until_parked();

    let tokio_ready = view.read_with(visual_cx, |main_view, cx| main_view.tokio_ready(cx));

    assert!(tokio_ready);

    let initial_section = view.read_with(visual_cx, |main_view, cx| main_view.active_section(cx));

    assert_eq!(initial_section, PreviewSection::Gallery);

    view.update(visual_cx, |main_view, cx| {
        main_view.set_section(PreviewSection::Settings, cx);
        main_view.toggle_quick_appearance(cx);
        main_view.toggle_locale(cx);
    });

    visual_cx.run_until_parked();

    let updated_section = view.read_with(visual_cx, |main_view, cx| main_view.active_section(cx));

    assert_eq!(updated_section, PreviewSection::Settings);

    let (is_dark, locale) = visual_cx.update(|_window, cx| (cx.theme().is_dark(), cx.ui_locale()));

    assert!(is_dark);
    assert_eq!(locale, ResolvedLocale::ZhCn);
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
