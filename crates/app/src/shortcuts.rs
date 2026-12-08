//! Single declarative cross-platform shortcut registry driving GPUI keymaps, native menus,
//! and platform-formatted UI hints from one source of truth.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use gpui::{
    Action, App, Global, KeyBinding, KeyBindingContextPredicate, Keystroke, OperatingSystem,
    SharedString, actions,
};
use nmt_protocol::state::SendShortcut;
use nmt_terminal_ui::bind_terminal_keys;
use nmt_ui::bind_input_keys;

use crate::menus::refresh_app_menus;

actions!(
    niumaterm,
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
        ToggleSidebar,
        ToggleAppearance,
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
pub const ACTION_TERMINAL_NEW: &str = "terminal.new";
pub const ACTION_TERMINAL_TOGGLE_DRAWER: &str = "terminal.toggleDrawer";
pub const ACTION_WORKSPACE_ADD: &str = "workspace.add";
pub const ACTION_NAV_QUICK_SEARCH: &str = "nav.quickSearch";
pub const ACTION_NAV_TOGGLE_SIDEBAR: &str = "nav.toggleSidebar";
pub const ACTION_NAV_OPEN_SETTINGS: &str = "nav.openSettings";
pub const ACTION_NAV_IMPORT_SESSIONS: &str = "nav.importSessions";
pub const ACTION_NAV_BACK: &str = "nav.back";
pub const ACTION_NAV_FORWARD: &str = "nav.forward";
pub const ACTION_NAV_PREV_TAB: &str = "nav.prevTab";
pub const ACTION_NAV_NEXT_TAB: &str = "nav.nextTab";
pub const ACTION_VIEW_TOGGLE_APPEARANCE: &str = "view.toggleAppearance";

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

        let mut bindings = Vec::with_capacity(SHORTCUT_SPECS.len() + 9);

        for spec in SHORTCUT_SPECS {
            let Some(keystrokes) = resolve_shortcut_for_os(spec.id, overrides, os) else {
                continue;
            };

            let predicate = spec
                .context
                .and_then(|ctx| KeyBindingContextPredicate::parse(ctx).ok())
                .map(Rc::new);

            if let Ok(binding) = KeyBinding::load(
                &keystrokes,
                (spec.build_action)(),
                predicate,
                false,
                None,
                cx,
            ) {
                bindings.push(binding);
            }
        }

        type ActionFactory = fn() -> Box<dyn Action>;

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

/// Formats the active shortcut for `action_id` for tooltips and `Kbd` pills on the host OS.
pub fn shortcut_display_label(action_id: &str, cx: &App) -> Option<SharedString> {
    let overrides = cx
        .try_global::<ActiveShortcuts>()
        .map(ActiveShortcuts::overrides);

    let empty = BTreeMap::new();

    let effective = resolve_shortcut_for_os(
        action_id,
        overrides.unwrap_or(&empty),
        cx.platform_info().os,
    )?;

    format_shortcut_for_os(&effective, cx.platform_info().os).map(SharedString::from)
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

/// Normalizes persisted shortcuts (`mod+shift+o`, `secondary-k`, `mod+-`) to GPUI's syntax.
pub fn normalize_shortcut_spec(raw: &str) -> String {
    raw.split_whitespace()
        .filter_map(normalize_single_chord)
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_single_chord(chord: &str) -> Option<String> {
    let trimmed = chord.trim();

    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();

    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0usize;

    let bytes = lower.as_bytes();

    for (index, &byte) in bytes.iter().enumerate() {
        if (byte == b'+' || byte == b'-') && index > start && index + 1 < bytes.len() {
            parts.push(&lower[start..index]);

            start = index + 1;
        }
    }

    if start < lower.len() {
        parts.push(&lower[start..]);
    }

    if parts.is_empty() {
        return None;
    }

    let key = *parts.last()?;

    let mut normalized = Vec::with_capacity(parts.len());

    for &modifier in &parts[..parts.len() - 1] {
        let mapped = match modifier {
            "mod" | "secondary" => "secondary",
            "cmd" | "meta" | "super" | "win" => "cmd",
            "ctrl" | "control" => "ctrl",
            "alt" | "option" | "opt" => "alt",
            "shift" => "shift",
            "fn" => "fn",
            other => other,
        };

        normalized.push(mapped);
    }

    normalized.push(key);

    Some(normalized.join("-"))
}

/// Formats a normalized GPUI keystroke spec using native macOS symbols or Windows/Linux labels.
pub fn format_shortcut_for_os(spec: &str, os: OperatingSystem) -> Option<String> {
    let normalized = normalize_shortcut_spec(spec);

    if normalized.is_empty() {
        return None;
    }

    let mut formatted_chords = Vec::new();

    for chord in normalized.split_whitespace() {
        let keystroke = Keystroke::parse_with_os(chord, os).ok()?;

        formatted_chords.push(format_single_keystroke(&keystroke, os));
    }

    (!formatted_chords.is_empty()).then(|| formatted_chords.join(" "))
}

fn format_single_keystroke(keystroke: &Keystroke, os: OperatingSystem) -> String {
    if os == OperatingSystem::Mac {
        let mut out = String::new();

        if keystroke.modifiers.function {
            out.push_str("fn");
        }

        if keystroke.modifiers.control {
            out.push('⌃');
        }

        if keystroke.modifiers.alt {
            out.push('⌥');
        }

        if keystroke.modifiers.shift {
            out.push('⇧');
        }

        if keystroke.modifiers.platform {
            out.push('⌘');
        }

        out.push_str(&format_mac_key(&keystroke.key));

        return out;
    }

    let mut parts: Vec<String> = Vec::new();

    if keystroke.modifiers.control {
        parts.push("Ctrl".to_string());
    }

    if keystroke.modifiers.alt {
        parts.push("Alt".to_string());
    }

    if keystroke.modifiers.shift {
        parts.push("Shift".to_string());
    }

    if keystroke.modifiers.platform {
        parts.push(if os == OperatingSystem::Windows {
            "Win".to_string()
        } else {
            "Super".to_string()
        });
    }

    parts.push(format_standard_key(&keystroke.key));

    parts.join("+")
}

fn format_mac_key(key: &str) -> String {
    match key {
        "enter" => "↩".to_string(),
        "backspace" => "⌫".to_string(),
        "delete" => "⌦".to_string(),
        "escape" => "⎋".to_string(),
        "tab" => "⇥".to_string(),
        "space" => "␣".to_string(),
        "left" => "←".to_string(),
        "right" => "→".to_string(),
        "up" => "↑".to_string(),
        "down" => "↓".to_string(),
        other if other.len() == 1 => other.to_ascii_uppercase(),
        other if is_function_key(other) => other.to_ascii_uppercase(),
        other => other.to_string(),
    }
}

fn format_standard_key(key: &str) -> String {
    match key {
        "enter" => "Enter".to_string(),
        "backspace" => "Backspace".to_string(),
        "delete" => "Delete".to_string(),
        "escape" => "Esc".to_string(),
        "tab" => "Tab".to_string(),
        "space" => "Space".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        other if other.len() == 1 => other.to_ascii_uppercase(),
        other if is_function_key(other) => other.to_ascii_uppercase(),
        other => other.to_string(),
    }
}

/// Converts a captured GPUI `Keystroke` into a persisted portable shortcut spec (or `None` for bare modifiers).
pub fn keystroke_to_shortcut_spec(keystroke: &Keystroke, os: OperatingSystem) -> Option<String> {
    let key = keystroke.key.trim().to_ascii_lowercase();

    if key.is_empty()
        || matches!(
            key.as_str(),
            "shift" | "control" | "ctrl" | "alt" | "option" | "platform" | "cmd" | "meta" | "super"
        )
    {
        return None;
    }

    let is_mac = os == OperatingSystem::Mac;

    let has_secondary = if is_mac {
        keystroke.modifiers.platform
    } else {
        keystroke.modifiers.control
    };

    let has_other_mod = keystroke.modifiers.alt
        || if is_mac {
            keystroke.modifiers.control
        } else {
            keystroke.modifiers.platform
        };

    // Require at least one primary modifier unless it is a function key (F1..F24).
    if !has_secondary && !has_other_mod && !is_function_key(&key) {
        return None;
    }

    let mut parts: Vec<&str> = Vec::with_capacity(5);

    if keystroke.modifiers.function {
        parts.push("fn");
    }

    if has_secondary {
        parts.push("secondary");
    }

    if is_mac && keystroke.modifiers.control {
        parts.push("ctrl");
    } else if !is_mac && keystroke.modifiers.platform {
        parts.push("cmd");
    }

    if keystroke.modifiers.alt {
        parts.push("alt");
    }

    if keystroke.modifiers.shift {
        parts.push("shift");
    }

    parts.push(&key);

    let spec = parts.join("-");

    Keystroke::parse_with_os(&spec, os).ok()?;

    Some(spec)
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
            .map(|ks| format_single_keystroke(&ks, os))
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

fn is_function_key(key: &str) -> bool {
    key.strip_prefix('f')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}
