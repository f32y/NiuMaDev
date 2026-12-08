pub use crate::block_list::{
    BlockChrome, BlockListMeasureKey, BlockListMirror, ITEM_PAD_ROWS, ListOp, ListPosition,
    ListReconcile, RemeasureScope, block_item_px, format_block_header, format_duration,
    frozen_item_accent, live_item_px, plan_list_reconcile, plan_remeasure, truncate_command,
    visible_rows,
};
pub use crate::config::{TerminalActionLabels, TerminalConfig, TerminalTheme};
pub use crate::controller::{
    AutoScrollDir, FindState, KeyGuardDecision, PaneController, SelectionDragState, WheelOutcome,
};
pub use crate::display_line::{
    BgCell, DecorationSpan, DisplayLine, ShapedLineCache, StyleRun, VectorGlyph,
    build_display_line, is_vector_glyph,
};
pub use crate::elements::{
    BlockListElement, TerminalGridElement, TerminalPaintInput, TerminalRenderState,
};
pub use crate::frame_cache::TerminalFrameCache;
pub use crate::graphics::{
    FrozenImageCache, GenerationStore, ImageGeneration, ImageReleases, ReleaseQueue,
    decode_graphic_to_render_image, expanded_full_bounds,
};
pub use crate::overlays::{BlockPillAction, ScrollbarGeometry};
pub use crate::pane::{TerminalPane, TerminalPaneEvent, create_wake_hook};
pub use crate::viewport::{
    BLOCK_ACCENT_WIDTH_PX, CellMetrics, FrozenHitMap, FrozenHitRow, HitTestResult, HoveredLink,
    TERMINAL_PADDING_X, TERMINAL_PADDING_Y, ViewportMode, bottom_slack, resolve_viewport_mode,
    terminal_font, used_live_rows,
};
pub use crate::wake::{WakeKind, WakeReceiver, WakeSignal, wake_channel};

pub mod block_list;
pub mod config;
pub mod controller;
pub mod display_line;
pub mod elements;
pub mod frame_cache;
pub mod graphics;
pub mod overlays;
pub mod paint;
pub mod pane;
pub mod viewport;
pub mod wake;

use gpui::{App, KeyBinding, actions};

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
    #[cfg(target_os = "macos")]
    let bindings = [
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
    ];

    #[cfg(not(target_os = "macos"))]
    let bindings = [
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
    ];

    cx.bind_keys(bindings);
}
