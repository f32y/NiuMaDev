//! Single declarative cross-platform shortcut registry driving GPUI keymaps, native menus,
//! and platform-formatted UI hints from one source of truth.

/// Normalizes persisted shortcuts (`mod+shift+o`, `secondary-k`, `mod+-`) to GPUI's syntax.
pub use nmd_ui::{format_shortcut_for_os, keystroke_to_shortcut_spec, normalize_shortcut_spec};

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use gpui::{
    Action, AnyView, App, AppContext, Global, KeyBinding, KeyBindingContextPredicate, Keystroke,
    NativeView, OperatingSystem, SharedString, Window, actions,
};
use nmd_storage::preferences::SendShortcut;
use nmd_terminal_ui::bind_terminal_keys;
use nmd_ui::{TooltipView, bind_input_keys};

use crate::menus::refresh_app_menus;

actions!(
    niumadev,
    [
        Quit,
        Hide,
        HideOthers,
        ShowAll,
        CloseWindow,
        Minimize,
        Zoom,
        ToggleFullScreen,
        OpenSettings,
        ImportSessions,
        QuickSearch,
        FindInChat,
        FocusOrQuoteComposer,
        FocusOrQuoteSideChat,
        ToggleModelPicker,
        ArchiveCurrentChat,
        StopGeneration,
        ToggleSidebar,
        ToggleRightSidebar,
        ToggleAppearance,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        NewChat,
        NewTerminal,
        ToggleTerminalDrawer,
        CloseTab,
        PrevTab,
        NextTab,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectTab9,
        AddWorkspace,
        NavigateBack,
        NavigateForward,
    ]
);

pub const ACTION_APP_QUIT: &str = "app.quit";
pub const ACTION_APP_HIDE: &str = "app.hide";
pub const ACTION_APP_HIDE_OTHERS: &str = "app.hideOthers";
pub const ACTION_WINDOW_CLOSE: &str = "window.close";
pub const ACTION_TAB_CLOSE: &str = "tab.close";
pub const ACTION_WINDOW_MINIMIZE: &str = "window.minimize";
pub const ACTION_WINDOW_TOGGLE_FULL_SCREEN: &str = "window.toggleFullScreen";
pub const ACTION_CHAT_NEW: &str = "chat.new";
pub const ACTION_CHAT_FIND: &str = "chat.find";
pub const ACTION_CHAT_FOCUS_OR_QUOTE: &str = "chat.focusOrQuote";
pub const ACTION_CHAT_FOCUS_OR_QUOTE_SIDE: &str = "chat.focusOrQuoteSideChat";
pub const ACTION_CHAT_MODEL_PICKER: &str = "chat.toggleModelPicker";
pub const ACTION_CHAT_ARCHIVE: &str = "chat.archive";
pub const ACTION_CHAT_STOP: &str = "chat.stopGeneration";
pub const ACTION_TERMINAL_NEW: &str = "terminal.new";
pub const ACTION_TERMINAL_TOGGLE_DRAWER: &str = "terminal.toggleDrawer";
pub const ACTION_WORKSPACE_ADD: &str = "workspace.add";
pub const ACTION_NAV_QUICK_SEARCH: &str = "nav.quickSearch";
pub const ACTION_NAV_TOGGLE_SIDEBAR: &str = "nav.toggleSidebar";
pub const ACTION_NAV_TOGGLE_RIGHT_SIDEBAR: &str = "nav.toggleRightSidebar";
pub const ACTION_NAV_OPEN_SETTINGS: &str = "nav.openSettings";
pub const ACTION_NAV_IMPORT_SESSIONS: &str = "nav.importSessions";
pub const ACTION_NAV_BACK: &str = "nav.back";
pub const ACTION_NAV_FORWARD: &str = "nav.forward";
pub const ACTION_NAV_PREV_TAB: &str = "nav.prevTab";
pub const ACTION_NAV_NEXT_TAB: &str = "nav.nextTab";
pub const ACTION_VIEW_TOGGLE_APPEARANCE: &str = "view.toggleAppearance";
pub const ACTION_VIEW_ZOOM_IN: &str = "view.zoomIn";
pub const ACTION_VIEW_ZOOM_OUT: &str = "view.zoomOut";
pub const ACTION_VIEW_ZOOM_RESET: &str = "view.zoomReset";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShortcutCategory {
    Chat,
    Navigation,
    View,
    Window,
}

impl ShortcutCategory {
    pub const ALL: [Self; 4] = [Self::Chat, Self::Navigation, Self::View, Self::Window];

    pub const fn label_key(self) -> &'static str {
        match self {
            Self::Chat => "shortcuts.cat_chat",
            Self::Navigation => "shortcuts.cat_navigation",
            Self::View => "shortcuts.cat_view",
            Self::Window => "shortcuts.cat_window",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformShortcut {
    /// Platform-neutral spec where `secondary-` resolves to `cmd-` on macOS and `ctrl-` elsewhere.
    Unified(&'static str),
    /// Native per-platform defaults for commands whose conventions differ across OSes.
    PerPlatform {
        macos: Option<&'static str>,
        windows: Option<&'static str>,
        linux: Option<&'static str>,
    },
}

impl PlatformShortcut {
    pub const fn for_os(self, os: OperatingSystem) -> Option<&'static str> {
        match self {
            Self::Unified(spec) => Some(spec),
            Self::PerPlatform {
                macos,
                windows,
                linux,
            } => match os {
                OperatingSystem::Mac => macos,
                OperatingSystem::Windows => windows,
                _ => linux,
            },
        }
    }
}

pub struct ShortcutSpec {
    pub id: &'static str,
    pub category: ShortcutCategory,
    pub label_key: &'static str,
    pub default: PlatformShortcut,
    pub context: Option<&'static str>,
    pub build_action: fn() -> Box<dyn Action>,
}

pub const SHORTCUT_SPECS: &[ShortcutSpec] = &[
    ShortcutSpec {
        id: ACTION_CHAT_NEW,
        category: ShortcutCategory::Chat,
        label_key: "menu.new_chat",
        default: PlatformShortcut::Unified("secondary-n"),
        context: None,
        build_action: || Box::new(NewChat),
    },
    ShortcutSpec {
        id: ACTION_CHAT_FIND,
        category: ShortcutCategory::Chat,
        label_key: "menu.find_in_chat",
        default: PlatformShortcut::Unified("secondary-f"),
        context: Some("Workspace && !Terminal"),
        build_action: || Box::new(FindInChat),
    },
    ShortcutSpec {
        id: ACTION_CHAT_FOCUS_OR_QUOTE,
        category: ShortcutCategory::Chat,
        label_key: "menu.focus_or_quote_input",
        default: PlatformShortcut::Unified("secondary-l"),
        context: None,
        build_action: || Box::new(FocusOrQuoteComposer),
    },
    ShortcutSpec {
        id: ACTION_CHAT_FOCUS_OR_QUOTE_SIDE,
        category: ShortcutCategory::Chat,
        label_key: "menu.focus_or_quote_side_chat",
        default: PlatformShortcut::Unified("secondary-e"),
        context: Some("Workspace && !Terminal"),
        build_action: || Box::new(FocusOrQuoteSideChat),
    },
    ShortcutSpec {
        id: ACTION_CHAT_MODEL_PICKER,
        category: ShortcutCategory::Chat,
        label_key: "menu.toggle_model_picker",
        default: PlatformShortcut::Unified("secondary-shift-m"),
        context: None,
        build_action: || Box::new(ToggleModelPicker),
    },
    ShortcutSpec {
        id: ACTION_CHAT_ARCHIVE,
        category: ShortcutCategory::Chat,
        label_key: "menu.archive_chat",
        default: PlatformShortcut::Unified("secondary-shift-a"),
        context: None,
        build_action: || Box::new(ArchiveCurrentChat),
    },
    ShortcutSpec {
        id: ACTION_CHAT_STOP,
        category: ShortcutCategory::Chat,
        label_key: "menu.stop_generation",
        default: PlatformShortcut::Unified("escape"),
        context: None,
        build_action: || Box::new(StopGeneration),
    },
    ShortcutSpec {
        id: ACTION_TERMINAL_NEW,
        category: ShortcutCategory::Chat,
        label_key: "menu.new_terminal",
        default: PlatformShortcut::Unified("secondary-shift-t"),
        context: None,
        build_action: || Box::new(NewTerminal),
    },
    ShortcutSpec {
        id: ACTION_TERMINAL_TOGGLE_DRAWER,
        category: ShortcutCategory::View,
        label_key: "menu.toggle_terminal_drawer",
        default: PlatformShortcut::Unified("ctrl-`"),
        context: None,
        build_action: || Box::new(ToggleTerminalDrawer),
    },
    ShortcutSpec {
        id: ACTION_WORKSPACE_ADD,
        category: ShortcutCategory::Chat,
        label_key: "menu.add_workspace",
        default: PlatformShortcut::Unified("secondary-shift-o"),
        context: None,
        build_action: || Box::new(AddWorkspace),
    },
    ShortcutSpec {
        id: ACTION_NAV_QUICK_SEARCH,
        category: ShortcutCategory::Navigation,
        label_key: "menu.quick_search",
        default: PlatformShortcut::Unified("secondary-k"),
        context: None,
        build_action: || Box::new(QuickSearch),
    },
    ShortcutSpec {
        id: ACTION_NAV_TOGGLE_SIDEBAR,
        category: ShortcutCategory::Navigation,
        label_key: "menu.toggle_sidebar",
        default: PlatformShortcut::Unified("secondary-b"),
        context: None,
        build_action: || Box::new(ToggleSidebar),
    },
    ShortcutSpec {
        id: ACTION_NAV_TOGGLE_RIGHT_SIDEBAR,
        category: ShortcutCategory::Navigation,
        label_key: "menu.toggle_right_sidebar",
        default: PlatformShortcut::Unified("secondary-shift-b"),
        context: None,
        build_action: || Box::new(ToggleRightSidebar),
    },
    ShortcutSpec {
        id: ACTION_NAV_OPEN_SETTINGS,
        category: ShortcutCategory::Navigation,
        label_key: "menu.settings_ellipsis",
        default: PlatformShortcut::Unified("secondary-,"),
        context: None,
        build_action: || Box::new(OpenSettings),
    },
    ShortcutSpec {
        id: ACTION_NAV_IMPORT_SESSIONS,
        category: ShortcutCategory::Navigation,
        label_key: "menu.import_sessions",
        default: PlatformShortcut::PerPlatform {
            macos: None,
            windows: None,
            linux: None,
        },
        context: None,
        build_action: || Box::new(ImportSessions),
    },
    ShortcutSpec {
        id: ACTION_NAV_BACK,
        category: ShortcutCategory::Navigation,
        label_key: "menu.back",
        default: PlatformShortcut::PerPlatform {
            macos: Some("cmd-["),
            windows: Some("alt-left"),
            linux: Some("alt-left"),
        },
        context: None,
        build_action: || Box::new(NavigateBack),
    },
    ShortcutSpec {
        id: ACTION_NAV_FORWARD,
        category: ShortcutCategory::Navigation,
        label_key: "menu.forward",
        default: PlatformShortcut::PerPlatform {
            macos: Some("cmd-]"),
            windows: Some("alt-right"),
            linux: Some("alt-right"),
        },
        context: None,
        build_action: || Box::new(NavigateForward),
    },
    ShortcutSpec {
        id: ACTION_NAV_PREV_TAB,
        category: ShortcutCategory::Navigation,
        label_key: "menu.prev_tab",
        default: PlatformShortcut::Unified("secondary-shift-["),
        context: None,
        build_action: || Box::new(PrevTab),
    },
    ShortcutSpec {
        id: ACTION_NAV_NEXT_TAB,
        category: ShortcutCategory::Navigation,
        label_key: "menu.next_tab",
        default: PlatformShortcut::Unified("secondary-shift-]"),
        context: None,
        build_action: || Box::new(NextTab),
    },
    ShortcutSpec {
        id: ACTION_VIEW_TOGGLE_APPEARANCE,
        category: ShortcutCategory::View,
        label_key: "menu.toggle_appearance",
        default: PlatformShortcut::PerPlatform {
            macos: None,
            windows: None,
            linux: None,
        },
        context: None,
        build_action: || Box::new(ToggleAppearance),
    },
    ShortcutSpec {
        id: ACTION_VIEW_ZOOM_IN,
        category: ShortcutCategory::View,
        label_key: "menu.zoom_in",
        default: PlatformShortcut::Unified("secondary-="),
        context: None,
        build_action: || Box::new(ZoomIn),
    },
    ShortcutSpec {
        id: ACTION_VIEW_ZOOM_OUT,
        category: ShortcutCategory::View,
        label_key: "menu.zoom_out",
        default: PlatformShortcut::Unified("secondary--"),
        context: None,
        build_action: || Box::new(ZoomOut),
    },
    ShortcutSpec {
        id: ACTION_VIEW_ZOOM_RESET,
        category: ShortcutCategory::View,
        label_key: "menu.zoom_reset",
        default: PlatformShortcut::Unified("secondary-0"),
        context: None,
        build_action: || Box::new(ZoomReset),
    },
    ShortcutSpec {
        id: ACTION_WINDOW_TOGGLE_FULL_SCREEN,
        category: ShortcutCategory::Window,
        label_key: "menu.toggle_full_screen",
        default: PlatformShortcut::PerPlatform {
            macos: Some("ctrl-cmd-f"),
            windows: Some("f11"),
            linux: Some("f11"),
        },
        context: None,
        build_action: || Box::new(ToggleFullScreen),
    },
    ShortcutSpec {
        id: ACTION_WINDOW_MINIMIZE,
        category: ShortcutCategory::Window,
        label_key: "menu.minimize",
        default: PlatformShortcut::PerPlatform {
            macos: Some("cmd-m"),
            windows: None,
            linux: None,
        },
        context: None,
        build_action: || Box::new(Minimize),
    },
    ShortcutSpec {
        id: ACTION_TAB_CLOSE,
        category: ShortcutCategory::Window,
        label_key: "menu.close_tab",
        default: PlatformShortcut::Unified("secondary-w"),
        context: None,
        build_action: || Box::new(CloseTab),
    },
    ShortcutSpec {
        id: ACTION_WINDOW_CLOSE,
        category: ShortcutCategory::Window,
        label_key: "menu.close_window",
        default: PlatformShortcut::Unified("secondary-shift-w"),
        context: None,
        build_action: || Box::new(CloseWindow),
    },
    ShortcutSpec {
        id: ACTION_APP_HIDE,
        category: ShortcutCategory::Window,
        label_key: "menu.hide",
        default: PlatformShortcut::PerPlatform {
            macos: Some("cmd-h"),
            windows: None,
            linux: None,
        },
        context: None,
        build_action: || Box::new(Hide),
    },
    ShortcutSpec {
        id: ACTION_APP_HIDE_OTHERS,
        category: ShortcutCategory::Window,
        label_key: "menu.hide_others",
        default: PlatformShortcut::PerPlatform {
            macos: Some("alt-cmd-h"),
            windows: None,
            linux: None,
        },
        context: None,
        build_action: || Box::new(HideOthers),
    },
    ShortcutSpec {
        id: ACTION_APP_QUIT,
        category: ShortcutCategory::Window,
        label_key: "menu.quit",
        default: PlatformShortcut::PerPlatform {
            macos: Some("cmd-q"),
            windows: Some("alt-f4"),
            linux: Some("ctrl-q"),
        },
        context: None,
        build_action: || Box::new(Quit),
    },
];

/// Active user shortcut overrides stored as a GPUI global so UI tooltips and keycaps stay in sync.
#[derive(Clone, Debug, Default)]
pub struct ActiveShortcuts {
    overrides: BTreeMap<String, Option<String>>,
    paused: bool,
}

impl Global for ActiveShortcuts {}

impl ActiveShortcuts {
    pub fn overrides(&self) -> &BTreeMap<String, Option<String>> {
        &self.overrides
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }
}

/// Applies default and overridden shortcuts to GPUI's keymap and refreshes native app menus.
pub fn apply_keybindings(overrides: &BTreeMap<String, Option<String>>, cx: &mut App) {
    let paused = cx
        .try_global::<ActiveShortcuts>()
        .is_some_and(ActiveShortcuts::is_paused);
    rebuild_keymap(overrides, paused, cx);
}

/// Temporarily suspends or restores active keybindings while keeping `ActiveShortcuts::overrides`
/// intact for UI badges and tooltips. GPUI dispatches keybindings ahead of element key listeners,
/// so shortcut recording pauses the keymap to prevent existing chords from executing mid-capture.
pub fn set_global_shortcuts_paused(paused: bool, cx: &mut App) {
    let (overrides, currently_paused) = cx
        .try_global::<ActiveShortcuts>()
        .map(|active| (active.overrides.clone(), active.paused))
        .unwrap_or_default();

    if currently_paused == paused {
        return;
    }

    rebuild_keymap(&overrides, paused, cx);
}

fn rebuild_keymap(overrides: &BTreeMap<String, Option<String>>, paused: bool, cx: &mut App) {
    cx.set_global(ActiveShortcuts {
        overrides: overrides.clone(),
        paused,
    });
    cx.clear_key_bindings();

    if !paused {
        bind_input_keys(cx);
        bind_terminal_keys(cx);
        let os = cx.platform_info().os;
        let mut bindings = Vec::with_capacity(SHORTCUT_SPECS.len() + 13);

        type ActionFactory = fn() -> Box<dyn Action>;

        // Register supplemental tab-switching chords ahead of SHORTCUT_SPECS so any explicit
        // user override in SHORTCUT_SPECS always takes precedence.
        let supplemental_bindings: [(&str, ActionFactory); 2] = [
            ("ctrl-tab", || Box::new(NextTab)),
            ("ctrl-shift-tab", || Box::new(PrevTab)),
        ];

        for (spec, build) in supplemental_bindings {
            if let Ok(binding) = KeyBinding::load(spec, build(), None, false, None, cx) {
                bindings.push(binding);
            }
        }

        for spec in SHORTCUT_SPECS {
            let Some(keystrokes) = resolve_shortcut_for_os(spec.id, overrides, os) else {
                continue;
            };

            // Bare `escape` is dispatched via bubbling key handlers so modals, sheets,
            // dropdowns, text inputs, and terminals always take precedence before stopping a turn.
            if spec.id == ACTION_CHAT_STOP && keystrokes == "escape" {
                continue;
            }

            let predicate = spec
                .context
                .and_then(|ctx| KeyBindingContextPredicate::parse(ctx).ok())
                .map(Rc::new);

            if let Ok(binding) = KeyBinding::load(
                &keystrokes,
                (spec.build_action)(),
                predicate.clone(),
                false,
                None,
                cx,
            ) {
                bindings.push(binding);
            }

            if spec.id == ACTION_VIEW_ZOOM_IN && keystrokes == "secondary-=" {
                for alias in ["secondary-+", "secondary-shift-="] {
                    if let Ok(binding) = KeyBinding::load(
                        alias,
                        (spec.build_action)(),
                        predicate.clone(),
                        false,
                        None,
                        cx,
                    ) {
                        bindings.push(binding);
                    }
                }
            }
        }

        let tab_bindings: [(&str, ActionFactory); 9] = [
            ("secondary-1", || Box::new(SelectTab1)),
            ("secondary-2", || Box::new(SelectTab2)),
            ("secondary-3", || Box::new(SelectTab3)),
            ("secondary-4", || Box::new(SelectTab4)),
            ("secondary-5", || Box::new(SelectTab5)),
            ("secondary-6", || Box::new(SelectTab6)),
            ("secondary-7", || Box::new(SelectTab7)),
            ("secondary-8", || Box::new(SelectTab8)),
            ("secondary-9", || Box::new(SelectTab9)),
        ];

        for (spec, build) in tab_bindings {
            if let Ok(binding) = KeyBinding::load(spec, build(), None, false, None, cx) {
                bindings.push(binding);
            }
        }

        cx.bind_keys(bindings);
    }

    refresh_app_menus(cx);
}

/// Resolves the normalized GPUI keybinding string for `action_id` on `os`.
pub fn resolve_shortcut_for_os(
    action_id: &str,
    overrides: &BTreeMap<String, Option<String>>,
    os: OperatingSystem,
) -> Option<String> {
    if let Some(override_entry) = overrides.get(action_id) {
        return override_entry
            .as_deref()
            .map(normalize_shortcut_spec)
            .filter(|spec| !spec.is_empty());
    }

    let spec = SHORTCUT_SPECS.iter().find(|entry| entry.id == action_id)?;
    spec.default.for_os(os).map(normalize_shortcut_spec)
}

fn resolve_active_shortcut(action_id: &str, cx: &App) -> Option<String> {
    let overrides = cx
        .try_global::<ActiveShortcuts>()
        .map(ActiveShortcuts::overrides);
    let empty = BTreeMap::new();

    resolve_shortcut_for_os(
        action_id,
        overrides.unwrap_or(&empty),
        cx.platform_info().os,
    )
}

/// Returns whether bare `Escape` is currently bound to `StopGeneration`.
pub fn is_escape_bound_to_stop_generation(cx: &App) -> bool {
    resolve_active_shortcut(ACTION_CHAT_STOP, cx).as_deref() == Some("escape")
}

/// Formats the active shortcut for `action_id` for tooltips and `Kbd` pills on the host OS.
pub fn shortcut_display_label(action_id: &str, cx: &App) -> Option<SharedString> {
    let effective = resolve_active_shortcut(action_id, cx)?;
    format_shortcut_for_os(&effective, cx.platform_info().os).map(SharedString::from)
}

/// Builds a tooltip factory that resolves the current active shortcut for `action_id` on demand,
/// keeping cached chrome views from redrawing when shortcut overrides change.
pub fn tooltip_for_action(
    label: SharedString,
    action_id: &'static str,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_window, cx| {
        let mut view = TooltipView::new(label.clone());
        if let Some(key) = shortcut_display_label(action_id, cx) {
            view = view.shortcut(key);
        }
        cx.new(|_| view).into()
    }
}

/// Formats the send-message shortcut choice (`Enter` vs `⌘↩` / `Ctrl+Enter`) for the host OS.
pub fn send_shortcut_label(shortcut: SendShortcut, cx: &App) -> SharedString {
    match shortcut {
        SendShortcut::Enter => SharedString::new_static("Enter"),
        SendShortcut::ModEnter => format_shortcut_for_os("secondary-enter", cx.platform_info().os)
            .map(SharedString::from)
            .unwrap_or_else(|| SharedString::new_static("Ctrl+Enter")),
    }
}

/// Finds actions whose effective resolved shortcut matches at least one other action on `os`.
pub fn find_shortcut_conflicts(
    overrides: &BTreeMap<String, Option<String>>,
    os: OperatingSystem,
) -> HashMap<&'static str, Vec<&'static str>> {
    let mut by_binding: HashMap<String, Vec<&'static str>> = HashMap::new();

    for spec in SHORTCUT_SPECS {
        let Some(effective) = resolve_shortcut_for_os(spec.id, overrides, os) else {
            continue;
        };

        let canonical = Keystroke::parse_with_os(&effective, os)
            .map(|ks| nmd_ui::format_single_keystroke(&ks, os))
            .unwrap_or(effective);
        by_binding.entry(canonical).or_default().push(spec.id);
    }

    let mut conflicts: HashMap<&'static str, Vec<&'static str>> = HashMap::new();

    for group in by_binding.into_values() {
        if group.len() < 2 {
            continue;
        }

        for &action_id in &group {
            let others: Vec<&'static str> = group
                .iter()
                .copied()
                .filter(|&other| other != action_id)
                .collect();
            conflicts.insert(action_id, others);
        }
    }

    conflicts
}

/// Reserves shell-level navigation and window actions on an embedded HTML `NativeView` so a
/// focused WebView never swallows critical host shortcuts (closing/switching tabs, quick search,
/// find in chat, sidebar toggles, zoom, or quit).
pub fn reserve_html_webview_actions(view: &NativeView) {
    view.reserve_action::<Quit>();
    view.reserve_action::<Hide>();
    view.reserve_action::<CloseWindow>();
    view.reserve_action::<Minimize>();
    view.reserve_action::<ToggleFullScreen>();
    view.reserve_action::<CloseTab>();
    view.reserve_action::<PrevTab>();
    view.reserve_action::<NextTab>();
    view.reserve_action::<SelectTab1>();
    view.reserve_action::<SelectTab2>();
    view.reserve_action::<SelectTab3>();
    view.reserve_action::<SelectTab4>();
    view.reserve_action::<SelectTab5>();
    view.reserve_action::<SelectTab6>();
    view.reserve_action::<SelectTab7>();
    view.reserve_action::<SelectTab8>();
    view.reserve_action::<SelectTab9>();
    view.reserve_action::<QuickSearch>();
    view.reserve_action::<FindInChat>();
    view.reserve_action::<OpenSettings>();
    view.reserve_action::<NewChat>();
    view.reserve_action::<NewTerminal>();
    view.reserve_action::<ToggleSidebar>();
    view.reserve_action::<ToggleRightSidebar>();
    view.reserve_action::<ToggleTerminalDrawer>();
    view.reserve_action::<ZoomIn>();
    view.reserve_action::<ZoomOut>();
    view.reserve_action::<ZoomReset>();
    view.reserve_action::<NavigateBack>();
    view.reserve_action::<NavigateForward>();
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use gpui::OperatingSystem;

    use super::{
        ACTION_APP_HIDE, ACTION_NAV_BACK, ACTION_NAV_OPEN_SETTINGS, ACTION_NAV_QUICK_SEARCH,
        format_shortcut_for_os, normalize_shortcut_spec, resolve_shortcut_for_os,
    };

    #[test]
    fn shortcut_registry_normalizes_resolves_and_formats_across_platforms() {
        assert_eq!(normalize_shortcut_spec("mod+k"), "secondary-k");
        assert_eq!(normalize_shortcut_spec("mod+shift+o"), "secondary-shift-o");
        assert_eq!(normalize_shortcut_spec("mod+-"), "secondary--");
        assert_eq!(normalize_shortcut_spec("secondary-,"), "secondary-,");

        assert_eq!(
            format_shortcut_for_os("secondary-k", OperatingSystem::Mac).as_deref(),
            Some("⌘K")
        );
        assert_eq!(
            format_shortcut_for_os("secondary-shift-o", OperatingSystem::Mac).as_deref(),
            Some("⇧⌘O")
        );
        assert_eq!(
            format_shortcut_for_os("ctrl-cmd-f", OperatingSystem::Mac).as_deref(),
            Some("⌃⌘F")
        );
        assert_eq!(
            format_shortcut_for_os("secondary-enter", OperatingSystem::Mac).as_deref(),
            Some("⌘↩")
        );
        assert_eq!(
            format_shortcut_for_os("secondary-k", OperatingSystem::Windows).as_deref(),
            Some("Ctrl+K")
        );
        assert_eq!(
            format_shortcut_for_os("secondary-shift-o", OperatingSystem::Windows).as_deref(),
            Some("Ctrl+Shift+O")
        );
        assert_eq!(
            format_shortcut_for_os("alt-left", OperatingSystem::Windows).as_deref(),
            Some("Alt+Left")
        );
        assert_eq!(
            format_shortcut_for_os("f11", OperatingSystem::Windows).as_deref(),
            Some("F11")
        );

        let defaults = BTreeMap::new();

        assert_eq!(
            resolve_shortcut_for_os(ACTION_NAV_BACK, &defaults, OperatingSystem::Mac).as_deref(),
            Some("cmd-[")
        );
        assert_eq!(
            resolve_shortcut_for_os(ACTION_NAV_BACK, &defaults, OperatingSystem::Windows)
                .as_deref(),
            Some("alt-left")
        );
        assert_eq!(
            resolve_shortcut_for_os(ACTION_APP_HIDE, &defaults, OperatingSystem::Mac).as_deref(),
            Some("cmd-h")
        );
        assert_eq!(
            resolve_shortcut_for_os(ACTION_APP_HIDE, &defaults, OperatingSystem::Windows),
            None
        );

        let mut overrides = BTreeMap::new();
        overrides.insert(
            ACTION_NAV_QUICK_SEARCH.to_string(),
            Some("mod+p".to_string()),
        );
        overrides.insert(ACTION_NAV_OPEN_SETTINGS.to_string(), None);

        assert_eq!(
            resolve_shortcut_for_os(
                ACTION_NAV_QUICK_SEARCH,
                &overrides,
                OperatingSystem::Windows
            )
            .as_deref(),
            Some("secondary-p")
        );
        assert_eq!(
            resolve_shortcut_for_os(ACTION_NAV_OPEN_SETTINGS, &overrides, OperatingSystem::Mac),
            None
        );
    }
}
