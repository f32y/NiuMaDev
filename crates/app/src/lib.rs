//! Desktop application entry point and root window view.

pub use crate::app_identity::AWAIT_EXIT_FLAG;
pub use crate::cli::{CliAction, parse_startup_cli_action};
pub use crate::ipc::{
    enqueue_cli_action, forward_cli_action_to_primary, try_become_primary_instance,
};
pub use crate::logging::init_logging;
pub use crate::runtime_bridge::resolve_data_dir;

pub(crate) mod utils;

mod app_identity;
mod app_store;
mod cli;
mod desktop_state;
mod ipc;
mod logging;
mod main_view;
mod memory;
mod menus;
mod notifications;
mod runtime_bridge;
mod shortcuts;
mod update;
mod window;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::env;
use std::time::Instant;

use gpui::{App, AssetSource, Result, SharedString, WindowAppearance, frame_stats};
use gpui_platform::application;
#[cfg(test)]
use mimalloc::MiMalloc;
use nmd_chat_ui::ProviderAssets;
#[cfg(test)]
use nmd_profiling::allocation::ProfilingAllocator;
use nmd_ui::UiAssets;
use tracing::error;

use crate::app_store::detect_os_system_locale;
use crate::window::open_main_window;

/// Embedded brand application icon rendered in the About & Onboarding panels.
pub(crate) const APP_ICON_ASSET_PATH: &str = "brand/app-icon.png";

const APP_ICON_ASSET_BYTES: &[u8] = include_bytes!("../../../assets/brand/app-icon.png");

struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == APP_ICON_ASSET_PATH {
            return Ok(Some(Cow::Borrowed(APP_ICON_ASSET_BYTES)));
        }

        if let Some(bytes) = UiAssets.load(path)? {
            return Ok(Some(bytes));
        }

        ProviderAssets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut results = UiAssets.list(path)?;

        if APP_ICON_ASSET_PATH.starts_with(path) {
            results.push(SharedString::from(APP_ICON_ASSET_PATH));
        }

        results.extend(ProviderAssets.list(path)?);

        Ok(results)
    }
}

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: ProfilingAllocator<MiMalloc> = ProfilingAllocator::new(MiMalloc);

/// Boots the GPUI desktop event loop, Tokio executor bridge, and main window.
pub fn run_application(started_at: Instant) {
    // Set the Windows AppUserModelID before GPUI creates any window so taskbar grouping and
    // native Toast notifications share the NiuMaDev identity and embedded icon.
    notifications::init_os_notifications();

    if env::var_os("NMT_FRAME_STATS").is_some() {
        frame_stats::set_enabled(true);
        nmd_profiling::set_enabled(true);
    }

    let app = application().with_assets(AppAssets);

    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            let task = open_main_window(Instant::now(), cx);

            cx.spawn(async move |cx| {
                if let Err(err) = task.await {
                    error!(?err, "failed to reopen main window");

                    return;
                }

                cx.update(|cx| cx.activate(true));
            })
            .detach();

            return;
        } else if let Some(window) = cx.windows().into_iter().next() {
            let _ = window.update(cx, |_, window, _| {
                window.activate_window();
            });
        }

        cx.activate(true);
    });

    app.run(move |cx: &mut App| {
        gpui_tokio::init(cx);
        install_desktop_blocking_pool(cx);
        notifications::warm_os_notification_identity(cx);
        ipc::spawn_ipc_server(cx);
        nmd_ui::init(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, detect_os_system_locale());
        app_store::sync_ui_labels(cx);
        menus::register_app_actions(cx);
        shortcuts::apply_keybindings(&BTreeMap::new(), cx);

        cx.set_smooth_wheel_scrolling(true);

        let task = open_main_window(started_at, cx);

        cx.spawn(async move |cx| {
            if let Err(err) = task.await {
                error!(?err, "failed to open main window");

                cx.update(|cx| cx.quit());

                return;
            }

            cx.update(|cx| cx.activate(true));
        })
        .detach();
    });
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn install_desktop_blocking_pool(cx: &App) {
    use std::sync::Arc;

    use gpui::{BackgroundExecutor, Priority};
    use nmd_platform::blocking::{BlockingPool, install_blocking_pool};

    struct GpuiBlockingPool(BackgroundExecutor);

    impl BlockingPool for GpuiBlockingPool {
        fn spawn_boxed(&self, job: Box<dyn FnOnce() + Send + 'static>) {
            // Schedule backend blocking tasks at low priority so UI syntax highlighting and
            // image decoding retain scheduling preference on OS-managed thread pools.
            self.0
                .spawn_with_priority(Priority::Low, async move { job() })
                .detach();
        }
    }

    install_blocking_pool(Arc::new(GpuiBlockingPool(cx.background_executor().clone())));
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn install_desktop_blocking_pool(_cx: &App) {
    // On Linux GPUI uses a fixed-size background worker pool; leave core blocking tasks on
    // Tokio's bounded blocking pool so heavy filesystem scans cannot starve UI background work.
}
