//! Main window geometry, bounds persistence, titlebar layout, and platform chrome configuration.

pub use nmd_app_core::PersistedWindowBounds;

use std::env;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Result, anyhow};
use gpui::{
    App, AppContext, BorrowAppContext, Bounds, Pixels, Task, TitlebarOptions, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowOptions, point, px, size,
};
use nmd_platform::capabilities::capabilities;
use nmd_ui::Theme;
use tracing::error;

use crate::app_runtime::{AppRuntime, GlobalAppRuntime, ShellStateSnapshot};
use crate::views::MainView;

pub const DEFAULT_WINDOW_WIDTH: f32 = 1180.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 760.0;
pub const MIN_WINDOW_WIDTH: f32 = 720.0;
pub const MIN_WINDOW_HEIGHT: f32 = 480.0;
pub const TITLEBAR_HEIGHT: f32 = 44.0;
pub const MACOS_TRAFFIC_LIGHT_X: f32 = 14.0;
pub const MACOS_TRAFFIC_LIGHT_Y: f32 = 15.0;
pub const MACOS_TITLEBAR_LEFT_INSET: f32 = 78.0;
pub const WINDOWS_CAPTION_BUTTON_WIDTH: f32 = 46.0;

const MIN_VISIBLE_OVERLAP_WIDTH: f32 = 120.0;
const MIN_VISIBLE_OVERLAP_HEIGHT: f32 = 60.0;
const TITLEBAR_TOP_MARGIN: f32 = 16.0;
const TITLEBAR_BOTTOM_MARGIN: f32 = 48.0;

/// Resolves persisted window bounds against active display rectangles, falling back to `fallback`
/// when the saved rectangle no longer sits visibly on any connected monitor.
pub fn resolve_window_bounds(
    saved: Option<PersistedWindowBounds>,
    displays: &[Bounds<Pixels>],
    fallback: Bounds<Pixels>,
) -> WindowBounds {
    let Some(saved) = saved else {
        return WindowBounds::Windowed(fallback);
    };

    let width = (saved.width as f32).max(MIN_WINDOW_WIDTH);
    let height = (saved.height as f32).max(MIN_WINDOW_HEIGHT);
    let candidate = Bounds::new(
        point(px(saved.x as f32), px(saved.y as f32)),
        size(px(width), px(height)),
    );
    let on_screen = displays.is_empty()
        || displays
            .iter()
            .any(|display| is_bounds_visible_on_display(candidate, *display));

    if !on_screen {
        return WindowBounds::Windowed(fallback);
    }

    if saved.maximized {
        WindowBounds::Maximized(candidate)
    } else {
        WindowBounds::Windowed(candidate)
    }
}

fn is_bounds_visible_on_display(candidate: Bounds<Pixels>, display: Bounds<Pixels>) -> bool {
    let overlap_left = candidate.left().max(display.left());
    let overlap_right = candidate.right().min(display.right());
    let overlap_top = candidate.top().max(display.top());
    let overlap_bottom = candidate.bottom().min(display.bottom());

    let overlap_w = overlap_right - overlap_left;
    let overlap_h = overlap_bottom - overlap_top;
    let titlebar_reachable = candidate.top() >= display.top() - px(TITLEBAR_TOP_MARGIN)
        && candidate.top() <= display.bottom() - px(TITLEBAR_BOTTOM_MARGIN);
    overlap_w >= px(MIN_VISIBLE_OVERLAP_WIDTH)
        && overlap_h >= px(MIN_VISIBLE_OVERLAP_HEIGHT)
        && titlebar_reachable
}

/// Captures the current window bounds for persistence, skipping fullscreen transitions.
pub fn capture_window_bounds(window: &Window) -> Option<PersistedWindowBounds> {
    if window.is_fullscreen() {
        return None;
    }

    let (bounds, maximized) = match window.window_bounds() {
        WindowBounds::Windowed(bounds) => (bounds, false),
        WindowBounds::Maximized(bounds) => (bounds, true),
        WindowBounds::Fullscreen(_) => return None,
    };

    let width = f32::from(bounds.size.width).round().max(MIN_WINDOW_WIDTH) as u32;
    let height = f32::from(bounds.size.height).round().max(MIN_WINDOW_HEIGHT) as u32;

    Some(PersistedWindowBounds {
        x: f32::from(bounds.origin.x).round() as i32,
        y: f32::from(bounds.origin.y).round() as i32,
        width,
        height,
        maximized,
    })
}

/// Builds platform window options restoring `saved` bounds when visible on an active display.
pub fn main_window_options_with_saved_bounds(
    saved: Option<PersistedWindowBounds>,
    cx: &App,
) -> WindowOptions {
    let fallback = Bounds::centered(
        None,
        size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
        cx,
    );

    let display_bounds: Vec<Bounds<Pixels>> = cx
        .displays()
        .into_iter()
        .map(|display| display.bounds())
        .collect();
    let window_bounds = resolve_window_bounds(saved, &display_bounds, fallback);

    WindowOptions {
        window_bounds: Some(window_bounds),
        titlebar: Some(TitlebarOptions {
            title: Some("NiuMaDev".into()),
            appears_transparent: capabilities().uses_custom_titlebar_chrome,
            traffic_light_position: if capabilities().has_macos_traffic_lights {
                Some(point(px(MACOS_TRAFFIC_LIGHT_X), px(MACOS_TRAFFIC_LIGHT_Y)))
            } else {
                None
            },
        }),
        window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
        window_background: WindowBackgroundAppearance::Opaque,
        app_id: Some("io.f32.NiuMaDev".to_string()),
        ..WindowOptions::default()
    }
}

/// Opens the primary application window without blocking the main thread on Keychain/SQLite
/// initialization. Reuses the running `GlobalAppRuntime` on macOS `on_reopen`.
pub fn open_main_window(
    started_at: Instant,
    data_dir: PathBuf,
    cx: &mut App,
) -> Task<Result<WindowHandle<MainView>>> {
    if !cx.has_global::<GlobalAppRuntime>() {
        cx.set_global(GlobalAppRuntime::default());
    }

    let existing_runtime = cx.update_global::<GlobalAppRuntime, _>(|global, _cx| {
        if global.opening {
            return Err(anyhow!("main window is already opening"));
        }
        global.opening = true;
        Ok(global.runtime.clone())
    });

    let existing_runtime = match existing_runtime {
        Ok(existing) => existing,
        Err(err) => return Task::ready(Err(err)),
    };

    cx.spawn(async move |cx| {
        let opened: Result<(
            AppRuntime,
            ShellStateSnapshot,
            Option<PersistedWindowBounds>,
        )> = if let Some(bridge) = existing_runtime {
            match bridge.reload_shell_state(cx.background_executor()).await {
                Ok(snapshot) => {
                    let bounds = snapshot.persisted_app_state.desktop_ui.window_bounds;
                    Ok((bridge, snapshot, bounds))
                }
                Err(err) => Err(err),
            }
        } else {
            let bridge = cx
                .background_spawn(async move {
                    AppRuntime::open_at(data_dir).unwrap_or_else(|err| {
                        error!(
                            ?err,
                            "failed to open persistent app runtime; falling back to in-memory storage"
                        );
                        let fallback = env::temp_dir().join("niumadev-fallback");
                        AppRuntime::open_in_memory(&fallback)
                            .expect("in-memory fallback storage should open")
                    })
                })
                .await;
            let saved_bounds = bridge.load_saved_window_bounds();

            match bridge.take_initial_shell_state() {
                Ok(snapshot) => Ok((bridge, snapshot, saved_bounds)),
                Err(err) => Err(err),
            }
        };

        let (bridge, snapshot, saved_bounds) = match opened {
            Ok(tuple) => tuple,
            Err(err) => {
                cx.update_global::<GlobalAppRuntime, _>(|global, _cx| {
                    global.opening = false;
                });
                return Err(err);
            }
        };

        let open_task = cx.update(|cx| {
            cx.update_global::<GlobalAppRuntime, _>(|global, _cx| {
                global.runtime = Some(bridge.clone());
                global.opening = false;
            });
            let options = main_window_options_with_saved_bounds(saved_bounds, cx);

            cx.open_window(options, move |window, cx| {
                Theme::init(cx, window.appearance());
                cx.new(|cx| {
                    MainView::new_with_shell_state(started_at, bridge, snapshot, window, cx)
                })
            })
        });

        open_task.await
    })
}
