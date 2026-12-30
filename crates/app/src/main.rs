//! Desktop application entry point and root window view.

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]

pub(crate) mod utils;

mod app_identity;
mod app_runtime;
mod app_state;
mod cli;
mod ipc;
mod logging;
mod memory;
mod memory_diagnostics;
mod menus;
mod notifications;
mod shortcuts;
#[cfg(target_os = "windows")]
mod thread_pool;
mod update;
mod views;
mod window;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::time::Instant;

use gpui::{App, AppContext, AssetSource, Result, SharedString, WindowAppearance, frame_stats};
#[cfg(not(target_os = "windows"))]
use gpui_platform::application;
#[cfg(target_os = "windows")]
use gpui_platform::application_with_background_dispatcher;
use mimalloc::MiMalloc;
use nmd_chat::mcp::{MCP_BRIDGE_TOKEN_ENV, parse_mcp_bridge_url_arg, run_mcp_stdio_bridge};
use nmd_platform::ipc::SingleInstanceSpec;
use nmd_profiling::allocation::ProfilingAllocator;
use nmd_ui::{ProviderAssets, UiAssets};
use nmd_updater::{cleanup_startup_update, wait_for_startup_predecessor};
use tokio::runtime::Builder;
#[cfg(target_os = "windows")]
use tracing::debug;
use tracing::{error, warn};

use crate::app_identity::{AWAIT_EXIT_FLAG, single_instance_spec};
use crate::app_runtime::resolve_data_dir;
use crate::app_state::detect_os_system_locale;
use crate::cli::{CliAction, parse_startup_cli_args};
use crate::ipc::{enqueue_cli_action, forward_cli_action_to_primary, try_become_primary_instance};
use crate::logging::init_logging;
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
    #[cfg(target_os = "windows")]
    let default_tp_stack_result = thread_pool::configure_default_thread_pool_stack();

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

    let startup_args = parse_startup_cli_args(env::args().skip(1));
    let argv_error = startup_args.action_error;

    let argv_action = if argv_error.is_some() {
        Some(CliAction::Activate)
    } else {
        startup_args.action
    };

    let single_instance_spec = single_instance_spec(startup_args.testing);

    let mut pipe_error = None;

    if !try_become_primary_instance(&single_instance_spec) {
        let action = argv_action.clone().unwrap_or(CliAction::Activate);

        match forward_cli_action_to_primary(&single_instance_spec, &action) {
            Ok(()) => return ExitCode::SUCCESS,
            Err(error) => pipe_error = Some(error),
        }
    }

    let data_dir = resolve_data_dir(startup_args.testing);
    let _log_guard = init_logging(&data_dir);

    #[cfg(target_os = "windows")]
    if let Err(error) = default_tp_stack_result {
        debug!(
            ?error,
            "failed to configure Windows default thread pool stack size"
        );
    }

    if let Some(error) = argv_error {
        warn!(error, "ignoring invalid startup CLI action");
    }

    if let Some(error) = pipe_error {
        warn!(
            ?error,
            "primary instance IPC pipe unreachable; starting fresh instance"
        );
    }

    if let Some(action) = argv_action {
        enqueue_cli_action(action);
    }

    run_application(started_at, data_dir, single_instance_spec);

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
fn run_application(
    started_at: Instant,
    data_dir: PathBuf,
    single_instance_spec: SingleInstanceSpec,
) {
    // Set the Windows AppUserModelID before GPUI creates any window so taskbar grouping and
    // native Toast notifications share the NiuMaDev identity and embedded icon.
    notifications::init_os_notifications();

    if env::var_os("NMD_FRAME_STATS").is_some() {
        frame_stats::set_enabled(true);
        nmd_profiling::set_enabled(true);
    }

    #[cfg(target_os = "windows")]
    let (app, mut desktop_tokio_runtime) = {
        gpui_tokio::install_blocking_pool(thread_pool::create_blocking_pool_adapter());
        let runtime =
            thread_pool::build_desktop_tokio_runtime().expect("Failed to initialize Tokio runtime");
        let app = application_with_background_dispatcher(
            thread_pool::create_gpui_background_dispatcher(),
        )
        .with_assets(AppAssets);

        (app, Some(runtime))
    };

    #[cfg(not(target_os = "windows"))]
    let app = application().with_assets(AppAssets);

    let reopen_data_dir = data_dir.clone();

    app.on_reopen(move |cx| {
        if cx.windows().is_empty() {
            let task = open_main_window(Instant::now(), reopen_data_dir.clone(), cx);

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
        #[cfg(target_os = "windows")]
        {
            let runtime = desktop_tokio_runtime
                .take()
                .expect("desktop Tokio runtime already initialized");
            gpui_tokio::init_with_runtime(cx, runtime);
        }

        #[cfg(not(target_os = "windows"))]
        {
            gpui_tokio::init(cx);
            install_desktop_blocking_pool(cx);
        }

        notifications::warm_os_notification_identity(cx);
        ipc::spawn_ipc_server(single_instance_spec, cx);
        nmd_ui::init(cx, WindowAppearance::Light);
        app_state::probe_platform_default_fonts_async(cx);
        nmd_i18n::UiLocale::set(cx, detect_os_system_locale());
        app_state::sync_ui_labels(cx);
        menus::register_app_actions(cx);
        shortcuts::apply_keybindings(&BTreeMap::new(), cx);
        let html_temp_dir = data_dir.join("Temp");

        // Stores lightweight host configuration only; never loads WebKit/WebView2 at startup.
        nmd_chat_ui::configure_html_webview_host(
            None,
            Some(html_temp_dir.clone()),
            Some(Rc::new(shortcuts::reserve_html_webview_actions)),
            cx,
        );

        let updates_dir = data_dir.join("updates");

        cx.background_spawn(async move {
            cleanup_startup_update(Some(&updates_dir));
            nmd_chat_ui::cleanup_stale_html_webview_temp_dirs(&html_temp_dir);
        })
        .detach();

        cx.set_smooth_wheel_scrolling(true);
        let task = open_main_window(started_at, data_dir, cx);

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

#[cfg(target_os = "macos")]
fn install_desktop_blocking_pool(cx: &App) {
    use gpui::Priority;
    use gpui_tokio::install_background_executor_blocking_pool;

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
