pub use crate::agent_status::{
    AgentStatusIcon, AgentVisualStatus, ContextUsageRing, resolve_agent_visual_status,
};
pub use crate::artifact_card::{
    ArtifactActionHandler, ArtifactCardVariant, PlanArtifactCard, PlanArtifactCardData,
};
pub use crate::background_task_card::{
    BackgroundTaskActionHandler, BackgroundTaskCardRenderContext, BackgroundTaskCopyHandler,
    BackgroundTaskToggleHandler, background_task_status_icon, background_task_status_label,
    format_background_task_elapsed, is_background_task_active, render_background_task_group_row,
};
pub use crate::chat_view::{
    ChatView, ChatViewEvent, HISTORY_PREFETCH_THRESHOLD_PX, MessageActionTarget, PatchApplySummary,
};
pub use crate::diff_body::{
    DIFF_BODY_PADDING_Y_PX, DIFF_ROW_HEIGHT_PX, DIFF_SHAPED_LINE_CACHE_CAPACITY, DiffBodyElement,
    clear_diff_shaped_line_cache, compute_diff_body_height, compute_gutter_width,
    compute_visible_row_range, diff_shaped_line_cache_len,
};
pub use crate::diff_card::{DiffCardRenderContext, DiffCardToggleHandler, render_diff_card};
pub use crate::diff_stats::{
    DIFF_CACHE_CAPACITY, DiffCacheStats, DiffLineKind, DiffPreviewLine, FileBadgeTone,
    FileDiffSummary, FileExtBadge, INITIAL_VISIBLE_DIFF_LINES, clear_diff_cache,
    compute_tool_diff_summary, diff_cache_stats, short_display_path, split_display_file_path,
};
pub use crate::diff_summary::{INITIAL_VISIBLE_DIFF_FILES, format_exact_timestamp};
pub use crate::feed_card::{
    FEED_CARD_COMPLETE_UNDO_MS, FeedBlockerPreview, FeedCardAction, FeedCardData, FeedCardStatus,
    FeedPlanPreview, FeedTaskCard, FeedWorkingProgress,
};
pub use crate::grouper::{
    ArtifactRow, AssistantRow, BackgroundTaskEntry, BackgroundTaskGroupRow, ForkBannerInfo,
    ForkBannerRow, ForkBoundaryRow, GrouperUpdate, NoticeRow, PendingStatusInput, PendingStatusRow,
    PlanCardRow, PlanChipRow, PreparedRow, QuestionAnswerRow, SemanticWorkGroup, SubagentEntry,
    SubagentGroupRow, TranscriptGrouper, TurnFooterRow, TurnInterruptedRow, UserRow, WorkGroupRow,
    WorkStep, format_elapsed_duration,
};
pub use crate::highlight::{
    CURATED_CODE_THEMES, DIFF_HIGHLIGHT_CHUNK_LINES, HighlightCacheStats, HighlightRequest,
    MAX_HIGHLIGHT_BLOCK_BYTES, MAX_HIGHLIGHT_CACHE_BYTES, MAX_HIGHLIGHT_CACHE_ENTRIES,
    MAX_HIGHLIGHT_LINE_BYTES, clear_highlight_cache, highlight_cache_stats,
    highlight_code_blocking, is_highlight_engine_loaded, peek_or_queue_code_highlight,
    peek_or_queue_diff_chunk_highlight, peek_or_queue_diff_highlight, resolve_syntax_theme,
};
pub use crate::image_cache::{
    DecodedImageAsset, FULL_LIGHTBOX_MAX_EDGE_PX, INLINE_MAX_EDGE_PX, ImageByteLoader,
    ImageCacheEntry, ImageCacheKey, ImageCacheStats, ImageDecodeRequest, ImageGalleryItem,
    ImageLightboxRequest, ImageLoadTier, ImageOpenHandler, ImageSourceRef, LoadedImageBytes,
    MAX_IMAGE_CACHE_BYTES, MAX_IMAGE_CACHE_ENTRIES, MAX_IMAGE_EDGE_PX, MAX_IMAGE_TOTAL_PIXELS,
    MAX_LOCAL_IMAGE_FILE_BYTES, MarkdownImageTarget, THUMBNAIL_MAX_EDGE_PX,
    classify_markdown_image_src, clear_image_cache, compute_downsampled_dimensions,
    compute_image_cache_key, compute_inline_display_size, decode_image_bytes_for_tier,
    decode_image_for_lightbox, dispatch_image_requests, flush_pending_image_gpu_drops,
    image_cache_stats, is_previewable_image_path, load_gpui_image_for_clipboard,
    peek_or_queue_image, read_local_image_file, render_image_thumbnail_strip,
    render_inline_image_gallery, resolve_local_image_gallery_item, validate_image_dimensions,
};
pub use crate::lightbox::{
    ImageLightboxEvent, ImageLightboxView, LIGHTBOX_MAX_SCALE, LIGHTBOX_MIN_SCALE, LightboxPayload,
    MERMAID_LIGHTBOX_MAX_SCALE, compute_cursor_centered_offset, desired_mermaid_raster_tier,
};
pub use crate::markdown::{
    FootnoteItem, INITIAL_VISIBLE_CODE_LINES, InlineSpanKind, InlineStyleRun, ListItemBlock,
    MarkdownBlock, MarkdownPendingRequests, MarkdownRenderContext, StyledSpans, TableAlignment,
    find_stable_markdown_split, parse_markdown_blocks, render_markdown_blocks,
};
pub use crate::mermaid::{
    MAX_CONCURRENT_MERMAID_JOBS, MAX_MERMAID_CACHE_BYTES, MAX_MERMAID_CACHE_ENTRIES,
    MAX_MERMAID_SOURCE_BYTES, MAX_QUEUED_MERMAID_JOBS, MermaidCacheEntry, MermaidCacheKey,
    MermaidCacheStats, MermaidLightboxRequest, MermaidOpenHandler, MermaidRenderRequest,
    MermaidThemeSnapshot, RenderedMermaidDiagram, clear_mermaid_cache, compute_mermaid_cache_key,
    dispatch_mermaid_requests, flush_pending_mermaid_gpu_drops, is_mermaid_language,
    mermaid_cache_stats, peek_or_queue_mermaid, rasterize_mermaid_at_scale,
    rasterize_mermaid_png_for_clipboard, render_mermaid_blocking,
};
pub use crate::minimap::{
    ActiveTurnQuery, ComputedMinimapBar, MINIMAP_EXPANDED_MAX_BARS, MINIMAP_MIN_TURNS,
    MINIMAP_OVERLAY_WIDTH_PX, MINIMAP_RESTING_MAX_BARS, MinimapDebugSnapshot, MinimapEvent,
    MinimapRailLayout, MinimapSyncState, MinimapTurn, MinimapView, compute_minimap_bars,
    derive_loaded_minimap_turns, map_turn_to_slot, merge_outline_with_loaded_turns,
    resolve_active_turn_index, resolve_expanded_bar_count, resolve_rail_heights,
    resolve_turn_from_pointer,
};
pub use crate::plan_card::{
    PLAN_CARD_PADDING_X_PX, PLAN_CARD_PADDING_Y_PX, PLAN_CARD_RADIUS_PX, PLAN_STEP_FONT_SIZE_PX,
    PLAN_STEP_ICON_SIZE_PX, PLAN_STEP_LINE_HEIGHT_PX, PLAN_STEP_LIST_GAP_PX, PLAN_STEP_ROW_GAP_PX,
    PlanChipToggleHandler, render_plan_card, render_plan_dots_indicator, render_plan_progress_chip,
    render_plan_step_row, render_plan_steps_card, render_standalone_plan_chip,
};
pub use crate::provider_assets::{APP_ICON_ASSET_PATH, ProviderAssets, ProviderIcon, ProviderLogo};
pub use crate::selection::{
    DetectedTarget, RegisteredTextSegment, SelectableTextElement, SelectionPoint,
    SelectionRegistry, SelectionRenderContext, TextSegmentId, TranscriptSelection,
    classify_markdown_href, compute_range_rects, detect_target_from_selection, expand_line_range,
    expand_word_range, extract_selected_text, format_quote_block, is_shell_code_language,
};
pub use crate::selection_menu::{
    LinkMenuCallbacks, LinkMenuState, SelectionMenuAction, SelectionMenuCallbacks,
    render_link_menu, render_selection_context_menu, render_selection_menu,
};
pub use crate::stream_fade::{
    INITIAL_FADE_MAX_BYTES, MAX_STREAM_FADE_CHUNKS, STREAM_FADE_SETTLE_GRACE_MS, StreamFadeConfig,
    StreamFadeElementState, StreamFadeFrame, StreamFadeItemState, StreamFadeLookup,
    StreamFadeParams, StreamFadeSpec, apply_stream_fade_to_highlights,
};
pub use crate::subagent_card::{
    SubagentActionHandler, SubagentCardRenderContext, SubagentTextHandler, SubagentToggleHandler,
    format_compact_tokens, format_subagent_elapsed, render_subagent_group_row,
    subagent_status_colors, subagent_status_icon_for, subagent_status_label,
};

pub mod agent_status;
pub mod artifact_card;
pub mod background_task_card;
pub(crate) mod cache_util;
pub mod chat_view;
pub mod diff_body;
pub mod diff_card;
pub mod diff_stats;
pub mod diff_summary;
pub mod feed_card;
pub mod grouper;
pub mod highlight;
pub mod image_cache;
pub mod lightbox;
pub mod markdown;
pub mod mermaid;
pub mod minimap;
pub mod plan_card;
pub mod provider_assets;
pub mod selection;
pub mod selection_menu;
pub mod stream_fade;
pub mod subagent_card;
pub mod user_bubble;
pub mod work_group;
