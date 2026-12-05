//! Desktop application entry point and root window view.

pub use crate::main_view::MainView;
pub use crate::window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MACOS_TITLEBAR_LEFT_INSET, MACOS_TRAFFIC_LIGHT_X,
    MACOS_TRAFFIC_LIGHT_Y, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, TITLEBAR_HEIGHT,
    main_window_options, open_main_window,
};

mod main_view;
mod memory;
mod window;

use std::env;
use std::time::Instant;

use gpui::{App, frame_stats};
use gpui_platform::application;
#[cfg(test)]
use mimalloc::MiMalloc;
#[cfg(test)]
use nmt_profiling::allocation::ProfilingAllocator;
use tracing::error;

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: ProfilingAllocator<MiMalloc> = ProfilingAllocator::new(MiMalloc);

/// Boots the GPUI desktop event loop, Tokio executor bridge, and main window.
pub fn run_application(started_at: Instant) {
    if env::var_os("NMT_FRAME_STATS").is_some() {
        frame_stats::set_enabled(true);
        nmt_profiling::set_enabled(true);
    }

    application().run(move |cx: &mut App| {
        gpui_tokio::init(cx);

        cx.set_smooth_wheel_scrolling(true);

        if let Err(err) = open_main_window(started_at, cx) {
            error!(?err, "failed to open main window");

            cx.quit();

            return;
        }

        cx.activate(true);
    });
}
