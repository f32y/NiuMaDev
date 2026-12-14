pub use nmd_terminal::{WakeReceiver, WakeSignal};

pub use crate::config::{
    TerminalActionLabels, TerminalConfig, TerminalCustomAction, TerminalDrawerLabels,
    TerminalTheme, build_terminal_config, build_terminal_theme, resolve_terminal_color_scheme,
    terminal_profile_icon,
};
pub use crate::drawer::{
    TERMINAL_DRAWER_HEADER_HEIGHT, TerminalDrawerAction, TerminalDrawerPane, TerminalHeaderState,
    TerminalHeaderStatus, render_terminal_spawning_placeholder, render_terminal_status_badges,
};
pub use crate::pane::{TerminalPane, TerminalPaneEvent, TerminalPaneMemoryStats, create_wake_hook};

pub mod terminal_theme;

mod block_list;
mod config;
mod display_line;
mod drawer;
mod elements;
mod frame_cache;
mod graphics;
mod overlays;
mod paint;
mod pane;
mod viewport;

use gpui::{App, KeyBinding, OperatingSystem, actions};

actions!(
    terminal,
    [
        Copy,
        Paste,
        Clear,
        Find,
        SelectAll,
        PrevBlock,
        NextBlock,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        SendTab,
        SendShiftTab,
    ]
);

/// Registers context-scoped (`"Terminal"`) keybindings for copy, paste, clear,
/// find, block jumping, font zoom, and focus-preserving Tab pass-through.
pub fn bind_terminal_keys(cx: &mut App) {
    let bindings = if cx.platform_info().os == OperatingSystem::Mac {
        [
            KeyBinding::new("cmd-c", Copy, Some("Terminal")),
            KeyBinding::new("cmd-v", Paste, Some("Terminal")),
            KeyBinding::new("cmd-k", Clear, Some("Terminal")),
            KeyBinding::new("cmd-f", Find, Some("Terminal")),
            KeyBinding::new("cmd-a", SelectAll, Some("Terminal")),
            KeyBinding::new("cmd-up", PrevBlock, Some("Terminal")),
            KeyBinding::new("cmd-down", NextBlock, Some("Terminal")),
            KeyBinding::new("cmd-=", ZoomIn, Some("Terminal")),
            KeyBinding::new("cmd--", ZoomOut, Some("Terminal")),
            KeyBinding::new("cmd-0", ZoomReset, Some("Terminal")),
            KeyBinding::new("tab", SendTab, Some("Terminal")),
            KeyBinding::new("shift-tab", SendShiftTab, Some("Terminal")),
        ]
    } else {
        [
            KeyBinding::new("ctrl-shift-c", Copy, Some("Terminal")),
            KeyBinding::new("ctrl-shift-v", Paste, Some("Terminal")),
            KeyBinding::new("ctrl-shift-k", Clear, Some("Terminal")),
            KeyBinding::new("ctrl-shift-f", Find, Some("Terminal")),
            KeyBinding::new("ctrl-shift-a", SelectAll, Some("Terminal")),
            KeyBinding::new("ctrl-shift-up", PrevBlock, Some("Terminal")),
            KeyBinding::new("ctrl-shift-down", NextBlock, Some("Terminal")),
            KeyBinding::new("ctrl-=", ZoomIn, Some("Terminal")),
            KeyBinding::new("ctrl--", ZoomOut, Some("Terminal")),
            KeyBinding::new("ctrl-0", ZoomReset, Some("Terminal")),
            KeyBinding::new("tab", SendTab, Some("Terminal")),
            KeyBinding::new("shift-tab", SendShiftTab, Some("Terminal")),
        ]
    };

    cx.bind_keys(bindings);
}
