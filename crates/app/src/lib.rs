//! Desktop application entry point and root window view.

pub use crate::app_store::{
    ActiveSurface, AppStore, BackgroundViewLru, ChatActivitySummary, ChatSummary,
    MAX_CACHED_BACKGROUND_VIEWS, NavHistory, NavTarget, SIDEBAR_DEFAULT_WIDTH, SIDEBAR_MAX_WIDTH,
    SIDEBAR_MIN_WIDTH, TerminalRuntimeState, TerminalSummary, WorkspaceTabRef,
    detect_os_system_locale, parse_locale_tag,
};
pub use crate::cli::{CliAction, format_action_url, parse_action_url, parse_startup_cli_action};
pub use crate::ipc::{
    enqueue_cli_action, forward_cli_action_to_primary, spawn_ipc_server, subscribe_cli_actions,
    try_become_primary_instance,
};
pub use crate::logging::{
    ACTIVE_LOG_FILE_NAME, LOG_FILTER_ENV, LOGS_DIR_NAME, LogGuard, MAX_LOG_FILES, init_logging,
    logs_dir_for, prev_log_file_name, rotate_and_open_log_file,
};
pub use crate::main_view::MainView;
pub use crate::markdown_export::{
    ChatExportMetadata, format_chat_as_markdown, sanitize_export_filename,
};
pub use crate::menus::{build_app_menus, refresh_app_menus, register_app_actions};
pub use crate::notifications::{
    APP_NOTIFICATION_IDENTITY, DesktopNotification, DesktopNotificationKind,
    DesktopNotificationSink, deliver_os_notification, dismiss_os_notification,
    init_os_notifications, submit_os_notification,
};
pub use crate::runtime_bridge::{DEFAULT_HISTORY_TAIL_SIZE, RuntimeBridge, resolve_data_dir};
pub use crate::shell_integration::{
    SHELL_EXTENSION_CLSID, SHELL_EXTENSION_DLL_NAME, dll_path_matches,
    is_shell_integration_registered, register_shell_integration, shell_extension_path,
    unregister_shell_integration,
};
pub use crate::shortcuts::{
    ACTION_APP_HIDE, ACTION_APP_HIDE_OTHERS, ACTION_APP_QUIT, ACTION_CHAT_NEW, ACTION_NAV_BACK,
    ACTION_NAV_FORWARD, ACTION_NAV_NEXT_TAB, ACTION_NAV_OPEN_SETTINGS, ACTION_NAV_PREV_TAB,
    ACTION_NAV_QUICK_SEARCH, ACTION_NAV_TOGGLE_SIDEBAR, ACTION_TAB_CLOSE, ACTION_TERMINAL_NEW,
    ACTION_TERMINAL_TOGGLE_DRAWER, ACTION_VIEW_TOGGLE_APPEARANCE, ACTION_WINDOW_CLOSE,
    ACTION_WINDOW_MINIMIZE, ACTION_WINDOW_TOGGLE_FULL_SCREEN, ACTION_WORKSPACE_ADD,
    ActiveShortcuts, AddWorkspace, CloseTab, CloseWindow, Hide, HideOthers, Minimize, NavigateBack,
    NavigateForward, NewChat, NewTerminal, NextTab, OpenSettings, PlatformShortcut, PrevTab,
    QuickSearch, Quit, SHORTCUT_SPECS, SelectTab1, SelectTab2, SelectTab3, SelectTab4, SelectTab5,
    SelectTab6, SelectTab7, SelectTab8, SelectTab9, ShortcutCategory, ShortcutSpec, ShowAll,
    ToggleAppearance, ToggleFullScreen, ToggleSidebar, ToggleTerminalDrawer, Zoom,
    apply_keybindings, format_shortcut_for_os, normalize_shortcut_spec, resolve_shortcut_for_os,
    send_shortcut_label, shortcut_display_label,
};
pub use crate::update::{UpdateErrorKind, UpdaterController, UpdaterRuntimeConfig};
pub use crate::window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MACOS_TITLEBAR_LEFT_INSET, MACOS_TRAFFIC_LIGHT_X,
    MACOS_TRAFFIC_LIGHT_Y, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, TITLEBAR_HEIGHT,
    WINDOWS_CAPTION_BUTTON_WIDTH, capture_window_bounds, main_window_options,
    main_window_options_with_saved_bounds, open_main_window, resolve_window_bounds,
};

pub mod update;

mod app_store;
mod cli;
mod ipc;
mod logging;
mod main_view;
mod markdown_export;
mod memory;
mod menus;
mod notifications;
mod runtime_bridge;
mod shell_integration;
mod shortcuts;
mod terminal_format;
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

struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = UiAssets.load(path)? {
            return Ok(Some(bytes));
        }

        ProviderAssets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut results = UiAssets.list(path)?;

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
