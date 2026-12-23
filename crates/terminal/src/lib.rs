pub use crate::activity::{
    ActivityTracker, OUTPUT_BUSY_MIN_SPAN, OUTPUT_CONTINUATION_WINDOW, OUTPUT_IDLE_TIMEOUT,
    RESIZE_SUPPRESS_WINDOW, STARTUP_GRACE, TYPING_ECHO_WINDOW,
};
pub use crate::block_list::{
    BlockListMeasureKey, BlockListMirror, ITEM_PAD_ROWS, ListOp, ListReconcile, RemeasureScope,
    block_item_px, format_block_header_text, plan_list_reconcile, plan_remeasure, truncate_command,
    visible_rows,
};
pub use crate::blocks::{BlockEntry, BlockMeta, BlockSnapshot};
pub use crate::controller::{
    AutoScrollDir, FindState, KeyGuardDecision, PaneController, SearchMatchIndex,
    SelectionDragState, WheelOutcome, build_search_match_index,
};
pub use crate::format::{
    find_terminal_profile, format_terminal_context_for_agent, resolve_terminal_display_title,
};
pub use crate::frame::{FrameStore, PublishedFrame};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use crate::ghostty::GhosttyTerminal;
pub use crate::ghostty::{
    BlockHandle, BlockPlacement, BlockReader, BlockRef, CellFlags, CellStyle, CellText, CellWide,
    ClipboardKind, ColorsSnapshot, CursorShape, CursorSnapshot, GraphicData, GraphicId,
    HyperlinkSpan, ImageDelta, IncompletePlacement, KeyAction, KeyEncoder, KeyInput,
    LiveScrollbackSnapshot, MouseAction, MouseButton, MouseEncoder, MouseEventInput, OptionAsAlt,
    PLACEHOLDER, PasteOutcome, PixelFormat, PlaceholderRun, ProgressReport, ProgressState,
    RawPalette, Rgb, RowMeta, RunGeometry, ScrollbarInfo, SnapshotPlacement, SnapshotRow,
    TerminalCell, TerminalInitConfig, TerminalKey, TerminalModes, TerminalModifiers,
    TerminalPalette, UnderlineStyle, VtError, VtResult, compute_run_geometry, encode_focus,
    encode_paste, format_shell_command_for_input, is_paste_safe,
};
pub use crate::links::{
    LinkCandidate, LinkTarget, ResolvedLink, RowLinkInput, RowSegment, parse_link_candidate,
    resolve_existing_file, resolve_link,
};
pub use crate::osc133::{
    CommandCapture, CommandStart, PromptRegion, PromptSniffer, SnifferMark, render_command_echo,
};
pub use crate::profiles::{
    TargetPlatform, detect_terminal_profiles, detect_terminal_profiles_with, escape_path_for_shell,
    format_args, merge_profiles, parse_args, resolve_effective_default_profile,
    resolve_profile_cwd,
};
pub use crate::pty::{
    AsyncPty, LocalPty, MockPty, MockPtyController, ProcessTree, PtySize, PtySpawnOptions,
    resolve_cwd, resolve_cwd_with_fallback, resolve_default_shell, spawn_pty,
};
pub use crate::search::{SearchCache, SearchMatch, SearchMatchLocation, SearchOptions};
pub use crate::selection::{
    LiveBlockSurface, SelectionLine, SelectionMode, SelectionPoint, SelectionRange,
    SelectionSurface, UnifiedSurface, expand_logical_line, expand_word, extract_selected_text,
    selection_expand_needs_async,
};
pub use crate::session::{
    SessionConfig, TerminalEventReceiver, TerminalMemoryStats, TerminalRuntimeRegistry,
    TerminalSession,
};
pub use crate::shell_integration::{
    ShellIntegrationLaunch, resolve_shell_integration, resolve_shell_integration_for_platform,
};
pub use crate::termio::{TerminalEvent, WakeHook};
pub use crate::viewport::{
    HoveredLink, ViewportMode, bottom_slack, resolve_viewport_mode, used_live_rows,
};
pub use crate::wake::{WakeReceiver, WakeSignal, wake_channel};

mod activity;
mod block_list;
mod blocks;
mod controller;
mod format;
mod frame;
mod ghostty;
mod links;
mod osc133;
mod profiles;
mod pty;
mod search;
mod selection;
mod session;
mod shell_integration;
mod termio;
mod viewport;
mod wake;
