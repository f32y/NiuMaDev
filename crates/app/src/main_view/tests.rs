use std::time::Instant;

use gpui::TestAppContext;

use crate::main_view::MainView;
use crate::window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MACOS_TRAFFIC_LIGHT_X, MACOS_TRAFFIC_LIGHT_Y,
    MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, main_window_options,
};

#[gpui::test]
async fn main_view_mounts_and_probes_tokio_runtime(cx: &mut TestAppContext) {
    cx.update(gpui_tokio::init);

    let (view, visual_cx) =
        cx.add_window_view(|window, cx| MainView::new(Instant::now(), window, cx));

    visual_cx.run_until_parked();

    let tokio_ready = view.read_with(visual_cx, |main_view, _| main_view.tokio_ready());

    assert!(tokio_ready);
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
