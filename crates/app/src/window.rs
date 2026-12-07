//! Main window geometry, titlebar layout, and platform chrome configuration.

use std::time::Instant;

use anyhow::Result;
use gpui::{
    App, AppContext, Bounds, TitlebarOptions, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use nmt_ui::Theme;

use crate::main_view::MainView;

pub const DEFAULT_WINDOW_WIDTH: f32 = 1180.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 760.0;
pub const MIN_WINDOW_WIDTH: f32 = 720.0;
pub const MIN_WINDOW_HEIGHT: f32 = 480.0;
pub const TITLEBAR_HEIGHT: f32 = 44.0;
pub const MACOS_TRAFFIC_LIGHT_X: f32 = 14.0;
pub const MACOS_TRAFFIC_LIGHT_Y: f32 = 15.0;
pub const MACOS_TITLEBAR_LEFT_INSET: f32 = 78.0;
pub const WINDOWS_CAPTION_BUTTON_WIDTH: f32 = 46.0;

/// Builds the platform window options matching the desktop layout geometry.
pub fn main_window_options(cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(
        None,
        size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
        cx,
    );

    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("NiumaTerm".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(
                px(MACOS_TRAFFIC_LIGHT_X),
                px(MACOS_TRAFFIC_LIGHT_Y),
            )),
        }),
        window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
        window_background: WindowBackgroundAppearance::Opaque,
        app_id: Some("io.f32.NiumaTerm".to_string()),
        ..WindowOptions::default()
    }
}

/// Opens the primary application window and constructs the root view.
pub fn open_main_window(started_at: Instant, cx: &mut App) -> Result<WindowHandle<MainView>> {
    let options = main_window_options(cx);

    cx.open_window(options, move |window, cx| {
        Theme::init(cx, window.appearance());

        cx.new(|cx| MainView::new(started_at, window, cx))
    })
}
