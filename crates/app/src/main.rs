//! Desktop application entry point and root window view.

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]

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
use std::process::ExitCode;
use std::time::Instant;

use gpui::{App, AssetSource, Result, SharedString, WindowAppearance, frame_stats};
use gpui_platform::application;
use mimalloc::MiMalloc;
use nmd_chat_ui::ProviderAssets;
use nmd_profiling::allocation::ProfilingAllocator;
use nmd_runtime::builtin_mcp::{
    MCP_BRIDGE_TOKEN_ENV, parse_mcp_bridge_url_arg, run_mcp_stdio_bridge,
};
use nmd_ui::UiAssets;
use nmd_updater::{cleanup_startup_update, wait_for_startup_predecessor};
use tokio::runtime::Builder;
use tracing::{error, warn};

use crate::app_identity::AWAIT_EXIT_FLAG;
use crate::app_store::detect_os_system_locale;
use crate::cli::{CliAction, parse_startup_cli_action};
use crate::ipc::{enqueue_cli_action, forward_cli_action_to_primary, try_become_primary_instance};
use crate::logging::init_logging;
use crate::runtime_bridge::resolve_data_dir;
use crate::window::open_main_window;

#[global_allocator]
static GLOBAL_ALLOCATOR: ProfilingAllocator<MiMalloc> = ProfilingAllocator::new(MiMalloc);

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

fn main() -> ExitCode {
    if let Some(endpoint_url) = parse_mcp_bridge_url_arg(env::args().skip(1))
        && let Ok(bearer_token) = env::var(MCP_BRIDGE_TOKEN_ENV)
        && !bearer_token.trim().is_empty()
    {
        return run_inline_mcp_stdio_bridge(endpoint_url, bearer_token);
    }

    let started_at = Instant::now();

    // Wait for a relaunching predecessor to exit before competing for the single-instance mutex,
    // so an updated build does not forward to the outgoing process and terminate.
    wait_for_startup_predecessor(env::args().skip(1), AWAIT_EXIT_FLAG);

    let (argv_action, argv_error) = match parse_startup_cli_action(env::args().skip(1)) {
        Some(Ok(action)) => (Some(action), None),
        Some(Err(error)) => (Some(CliAction::Activate), Some(error)),
        None => (None, None),
    };

    let mut pipe_error = None;

    if !try_become_primary_instance() {
        let action = argv_action.clone().unwrap_or(CliAction::Activate);

        match forward_cli_action_to_primary(&action) {
            Ok(()) => return ExitCode::SUCCESS,
            Err(error) => pipe_error = Some(error),
        }
    }

    let data_dir = resolve_data_dir();
    let _log_guard = init_logging(&data_dir);

    if let Some(error) = argv_error {
        warn!(error, "ignoring invalid startup CLI action");
    }

    if let Some(error) = pipe_error {
        warn!(
            ?error,
            "primary instance IPC pipe unreachable; starting fresh instance"
        );
    }

    cleanup_startup_update(Some(&data_dir.join("updates")));

    if let Some(action) = argv_action {
        enqueue_cli_action(action);
    }

    run_application(started_at);

    ExitCode::SUCCESS
}

fn run_inline_mcp_stdio_bridge(endpoint_url: String, bearer_token: String) -> ExitCode {
    let runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("NiuMaDev MCP stdio bridge: failed to build Tokio runtime: {error}");

            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run_mcp_stdio_bridge(endpoint_url, bearer_token)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("NiuMaDev MCP stdio bridge: {error}");

            ExitCode::FAILURE
        }
    }
}

/// Boots the GPUI desktop event loop, Tokio executor bridge, and main window.
fn run_application(started_at: Instant) {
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
    use gpui::Priority;
    use nmd_platform::blocking::install_background_executor_blocking_pool;

    // Schedule backend blocking tasks at low priority so UI syntax highlighting and
    // image decoding retain scheduling preference on OS-managed thread pools.
    install_background_executor_blocking_pool(
        cx.background_executor().scheduler_executor(),
        Priority::Low,
    );
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn install_desktop_blocking_pool(_cx: &App) {
    // On Linux GPUI uses a fixed-size background worker pool; leave core blocking tasks on
    // Tokio's bounded blocking pool so heavy filesystem scans cannot starve UI background work.
}
