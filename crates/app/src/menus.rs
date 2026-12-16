//! Native application menu bar construction and app-level window/lifecycle action handlers.

use gpui::{App, Menu, MenuItem, OperatingSystem, OsAction, SystemMenuType};
use nmd_i18n::tr;
use nmd_ui::{EditCopy, EditCut, EditPaste, EditRedo, EditSelectAll, EditUndo};

use crate::shortcuts::{
    AddWorkspace, ArchiveCurrentChat, CloseTab, CloseWindow, FindInChat, FocusOrQuoteComposer,
    FocusOrQuoteSideChat, Hide, HideOthers, Minimize, NavigateBack, NavigateForward, NewChat,
    NewTerminal, NextTab, OpenSettings, PrevTab, QuickSearch, Quit, ShowAll, StopGeneration,
    ToggleAppearance, ToggleFullScreen, ToggleModelPicker, ToggleRightSidebar, ToggleSidebar,
    ToggleTerminalDrawer, Zoom, ZoomIn, ZoomOut, ZoomReset,
};
use crate::views::MainView;

/// Registers global application and window chrome action handlers that remain reachable
/// regardless of focus state.
pub fn register_app_actions(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| {
        let target = cx
            .active_window()
            .and_then(|handle| handle.downcast::<MainView>())
            .or_else(|| {
                cx.windows()
                    .into_iter()
                    .find_map(|handle| handle.downcast::<MainView>())
            });

        if let Some(handle) = target {
            let _ = handle.update(cx, |main_view, window, cx| {
                main_view.request_window_close(true, window, cx);
            });

            return;
        }

        cx.quit();
    });

    cx.on_action(|_: &Hide, cx| {
        cx.hide();
    });

    cx.on_action(|_: &HideOthers, cx| {
        cx.hide_other_apps();
    });

    cx.on_action(|_: &ShowAll, cx| {
        cx.unhide_other_apps();
    });

    cx.on_action(|_: &CloseWindow, cx| {
        if let Some(window) = cx.active_window() {
            if let Some(handle) = window.downcast::<MainView>() {
                let _ = handle.update(cx, |main_view, window, cx| {
                    main_view.request_window_close(false, window, cx);
                });

                return;
            }

            let _ = window.update(cx, |_, window, _| {
                window.remove_window();
            });
        }

        if cx.platform_info().os != OperatingSystem::Mac && cx.windows().is_empty() {
            cx.quit();
        }
    });

    cx.on_action(|_: &Minimize, cx| {
        if let Some(window) = cx.active_window() {
            let _ = window.update(cx, |_, window, _| {
                window.minimize_window();
            });
        }
    });

    cx.on_action(|_: &Zoom, cx| {
        if let Some(window) = cx.active_window() {
            let _ = window.update(cx, |_, window, _| {
                window.zoom_window();
            });
        }
    });

    cx.on_action(|_: &ToggleFullScreen, cx| {
        if let Some(window) = cx.active_window() {
            let _ = window.update(cx, |_, window, _| {
                window.toggle_fullscreen();
            });
        }
    });
}

/// Builds the localized native menu bar tree backed by GPUI's keymap and action validation.
pub fn build_app_menus(cx: &App) -> Vec<Menu> {
    vec![
        Menu::new("NiuMaDev").items([
            MenuItem::action(tr!(cx, "menu.settings_ellipsis"), OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu(tr!(cx, "menu.services"), SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action(tr!(cx, "menu.hide"), Hide),
            MenuItem::action(tr!(cx, "menu.hide_others"), HideOthers),
            MenuItem::action(tr!(cx, "menu.show_all"), ShowAll),
            MenuItem::separator(),
            MenuItem::action(tr!(cx, "menu.quit"), Quit),
        ]),
        Menu::new(tr!(cx, "menu.file")).items([
            MenuItem::action(tr!(cx, "menu.new_chat"), NewChat),
            MenuItem::action(tr!(cx, "menu.new_terminal"), NewTerminal),
            MenuItem::action(tr!(cx, "menu.add_workspace"), AddWorkspace),
            MenuItem::separator(),
            MenuItem::action(tr!(cx, "menu.focus_or_quote_input"), FocusOrQuoteComposer),
            MenuItem::action(
                tr!(cx, "menu.focus_or_quote_side_chat"),
                FocusOrQuoteSideChat,
            ),
            MenuItem::action(tr!(cx, "menu.toggle_model_picker"), ToggleModelPicker),
            MenuItem::action(tr!(cx, "menu.archive_chat"), ArchiveCurrentChat),
            MenuItem::action(tr!(cx, "menu.stop_generation"), StopGeneration),
            MenuItem::separator(),
            MenuItem::action(tr!(cx, "menu.close_tab"), CloseTab),
            MenuItem::action(tr!(cx, "menu.close_window"), CloseWindow),
        ]),
        Menu::new(tr!(cx, "menu.edit")).items([
            MenuItem::os_action(tr!(cx, "menu.undo"), EditUndo, OsAction::Undo),
            MenuItem::os_action(tr!(cx, "menu.redo"), EditRedo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action(tr!(cx, "menu.cut"), EditCut, OsAction::Cut),
            MenuItem::os_action(tr!(cx, "menu.copy"), EditCopy, OsAction::Copy),
            MenuItem::os_action(tr!(cx, "menu.paste"), EditPaste, OsAction::Paste),
            MenuItem::os_action(
                tr!(cx, "menu.select_all"),
                EditSelectAll,
                OsAction::SelectAll,
            ),
            MenuItem::separator(),
            MenuItem::action(tr!(cx, "menu.find_in_chat"), FindInChat),
        ]),
        Menu::new(tr!(cx, "menu.view")).items([
            MenuItem::action(tr!(cx, "menu.quick_search"), QuickSearch),
            MenuItem::action(tr!(cx, "menu.toggle_sidebar"), ToggleSidebar),
            MenuItem::action(tr!(cx, "menu.toggle_right_sidebar"), ToggleRightSidebar),
            MenuItem::action(tr!(cx, "menu.toggle_terminal_drawer"), ToggleTerminalDrawer),
            MenuItem::action(tr!(cx, "menu.toggle_appearance"), ToggleAppearance),
            MenuItem::separator(),
            MenuItem::action(tr!(cx, "menu.zoom_in"), ZoomIn),
            MenuItem::action(tr!(cx, "menu.zoom_out"), ZoomOut),
            MenuItem::action(tr!(cx, "menu.zoom_reset"), ZoomReset),
            MenuItem::separator(),
            MenuItem::action(tr!(cx, "menu.back"), NavigateBack),
            MenuItem::action(tr!(cx, "menu.forward"), NavigateForward),
            MenuItem::action(tr!(cx, "menu.prev_tab"), PrevTab),
            MenuItem::action(tr!(cx, "menu.next_tab"), NextTab),
            MenuItem::separator(),
            MenuItem::action(tr!(cx, "menu.toggle_full_screen"), ToggleFullScreen),
        ]),
        Menu::new(tr!(cx, "menu.window")).items([
            MenuItem::action(tr!(cx, "menu.minimize"), Minimize),
            MenuItem::action(tr!(cx, "menu.zoom"), Zoom),
        ]),
    ]
}

/// Synchronizes the native menu bar on platforms that host a global system menu bar.
pub fn refresh_app_menus(cx: &mut App) {
    if cx.platform_info().os == OperatingSystem::Mac {
        cx.set_menus(build_app_menus(cx));
    }
}
