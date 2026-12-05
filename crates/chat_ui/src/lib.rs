pub use crate::chat_view::{
    ChatView, ChatViewEvent, HISTORY_PREFETCH_THRESHOLD_PX, MessageActionTarget, PatchApplySummary,
};
pub use crate::diff_card::{
    DiffCardRenderContext, DiffCardTextHandler, DiffCardToggleHandler, render_diff_card,
};
pub use crate::diff_stats::{
    DIFF_CACHE_CAPACITY, DiffCacheStats, DiffLineKind, DiffPreviewLine, FileBadgeTone,
    FileDiffSummary, FileExtBadge, INITIAL_VISIBLE_DIFF_LINES, clear_diff_cache,
    compute_tool_diff_summary, diff_cache_stats, short_display_path,
};
pub use crate::diff_summary::format_exact_timestamp;
pub use crate::grouper::{
    AssistantRow, BackgroundTaskEntry, BackgroundTaskGroupRow, GrouperUpdate, NoticeRow,
    PendingStatusInput, PendingStatusRow, PlanCardRow, PreparedRow, QuestionAnswerRow,
    SemanticWorkGroup, SubagentEntry, SubagentGroupRow, TranscriptGrouper, TurnFooterRow,
    TurnInterruptedRow, UserRow, WorkGroupRow, WorkPreviewLine, WorkStep, format_elapsed_duration,
};
pub use crate::highlight::{
    HighlightCacheStats, HighlightRequest, MAX_HIGHLIGHT_BLOCK_BYTES, MAX_HIGHLIGHT_CACHE_BYTES,
    MAX_HIGHLIGHT_CACHE_ENTRIES, MAX_HIGHLIGHT_LINE_BYTES, clear_highlight_cache,
    highlight_cache_stats, highlight_code_blocking, is_highlight_engine_loaded,
    peek_or_queue_code_highlight, peek_or_queue_diff_highlight, resolve_syntax_theme,
};
pub use crate::markdown::{
    INITIAL_VISIBLE_CODE_LINES, InlineSpanKind, InlineStyleRun, ListItemBlock, MarkdownBlock,
    MarkdownRenderContext, StyledSpans, find_stable_markdown_split, parse_markdown_blocks,
    render_markdown_blocks,
};
pub use crate::minimap::{
    ActiveTurnQuery, ComputedMinimapBar, MINIMAP_EXPANDED_MAX_BARS, MINIMAP_MIN_TURNS,
    MINIMAP_OVERLAY_WIDTH_PX, MINIMAP_RESTING_MAX_BARS, MinimapDebugSnapshot, MinimapEvent,
    MinimapRailLayout, MinimapSyncState, MinimapTurn, MinimapView, compute_minimap_bars,
    derive_loaded_minimap_turns, map_turn_to_slot, merge_outline_with_loaded_turns,
    resolve_active_turn_index, resolve_expanded_bar_count, resolve_rail_heights,
    resolve_turn_from_pointer,
};
pub use crate::plan_card::{render_plan_card, render_plan_dots_indicator};
pub use crate::selection::{
    DetectedTarget, RegisteredTextSegment, SelectableTextElement, SelectionPoint,
    SelectionRegistry, SelectionRenderContext, TextSegmentId, TranscriptSelection,
    classify_markdown_href, compute_range_rects, detect_target_from_selection, expand_line_range,
    expand_word_range, extract_selected_text, format_quote_block,
};
pub use crate::selection_menu::{
    LinkMenuCallbacks, LinkMenuState, SelectionMenuAction, SelectionMenuCallbacks,
    render_link_menu, render_selection_menu,
};

pub mod chat_view;
pub mod diff_card;
pub mod diff_stats;
pub mod diff_summary;
pub mod grouper;
pub mod highlight;
pub mod markdown;
pub mod minimap;
pub mod plan_card;
pub mod selection;
pub mod selection_menu;
pub mod user_bubble;
pub mod work_group;
