pub use nmd_ui::{ProviderAssets, ProviderIcon, ProviderLogo};

pub use crate::agent_status::{
    AgentStatusIcon, AgentVisualStatus, CONTEXT_USAGE_DANGER_THRESHOLD,
    CONTEXT_USAGE_WARN_THRESHOLD, ContextUsageRing, context_usage_tone,
    resolve_agent_visual_status,
};
pub use crate::artifact_card::{ArtifactCardVariant, PlanArtifactCard, PlanArtifactCardData};
pub use crate::attachment_strip::{
    AttachmentIndexFn, AttachmentStripHandlers, AttachmentThumbnailRef, render_attachment_strip,
};
pub use crate::background_task_card::{
    PreformattedInlineOutput, background_task_display_title, background_task_status_icon,
    background_task_status_label, background_task_status_tone, format_background_task_elapsed,
    is_background_task_active,
};
pub use crate::background_task_sheet::{
    BackgroundTaskOutputLoader, BackgroundTaskSheet, BackgroundTaskSheetEvent,
};
pub use crate::cache_util::{
    OFF_SCREEN_MEDIA_EVICT_GRACE, SVG_FONT_CACHE_IDLE_TIMEOUT, release_owner_media_pins,
};
pub use crate::chat_find::{ChatFindMatch, FindSegmentKey, find_substring_ranges};
pub use crate::chat_lifecycle::{
    chat_lifecycle_badge_label, chat_lifecycle_badge_tone, chat_lifecycle_sort_rank,
};
pub use crate::chat_view::{
    ChatTranscriptHost, ChatView, ChatViewEvent, LoadedItemDetail, MessageActionTarget,
    PreparsedHistoryPage,
};
pub use crate::client_commands::{
    ClientCommandCapabilities, ClientCommandDescriptions, ClientSlashCommand, MergedSlashCommand,
    ResetCommandType, SideCommandType, is_immediate_builtin_command, merge_slash_commands,
    parse_client_command,
};
pub use crate::completion_popup::{
    CompletionDismissFn, CompletionHoverFn, CompletionItem, CompletionPopupState,
    CompletionSelectFn, CompletionTrigger, IndexedMergedSlashCommand, IndexedSkillCommand,
    MAX_COMPLETION_ITEMS, detect_completion_trigger, filter_indexed_skill_commands,
    filter_indexed_slash_commands, filter_merged_slash_commands, filter_skill_commands,
    format_mention_replacement, format_mention_token, format_skill_replacement,
    index_merged_slash_commands, index_skill_commands, render_completion_popup,
};
pub use crate::composer_chrome::{ComposerActionButton, ComposerCardShell};
pub use crate::diff_body::{clear_diff_shaped_line_cache, diff_shaped_line_cache_len};
pub use crate::diff_stats::{
    DIFF_CACHE_CAPACITY, DiffLineType, INITIAL_VISIBLE_DIFF_LINES, clear_diff_cache,
    compute_tool_diff_summary, diff_cache_stats,
};
pub use crate::diff_summary::format_exact_timestamp;
pub use crate::diff_theme::{ActiveDiffTheme, DiffPalette, DiffThemeColors, ThemeDiffSpec};
pub use crate::external_sync_banner::{
    ExternalSyncActionFn, ExternalSyncBannerHandlers, format_byte_delta,
    render_external_sync_banner,
};
pub use crate::feed_card::{
    FEED_CARD_COMPLETE_UNDO_MS, FeedBlockerPreview, FeedCardAction, FeedCardData, FeedCardLayout,
    FeedCardStatus, FeedPlanPreview, FeedTaskCard, FeedWorkingProgress,
};
pub use crate::grouper::{
    ForkBannerInfo, GrouperUpdate, PreparedRow, PreparsedChatSnapshot, PreparsedHistoryItems,
    PreparsedTranscriptMarkdown, TranscriptGrouper, WorkGroupRow, WorkGroupViewedImage,
    WorkGroupViewedImageSource, WorkStep, preparse_transcript_markdown,
};
pub use crate::highlight::{
    CURATED_CODE_THEMES, HIGHLIGHT_ENGINE_IDLE_TIMEOUT, MAX_HIGHLIGHT_BLOCK_BYTES,
    MAX_HIGHLIGHT_CACHE_BYTES, MAX_HIGHLIGHT_CACHE_ENTRIES, MAX_HIGHLIGHT_LINE_BYTES,
    clear_highlight_cache, highlight_cache_stats, highlight_code_blocking,
    is_highlight_engine_loaded, peek_or_queue_code_highlight, resolve_syntax_theme,
};
#[doc(hidden)]
pub use crate::html_frame::configure_html_webview_mock_backend;
pub use crate::html_frame::{
    DEFAULT_HTML_WEBVIEW_IDLE_GRACE, HtmlDocumentLoader, HtmlFramePhase, HtmlFrameSnapshot,
    HtmlFrameSource, HtmlPreviewAction, HtmlPreviewActionHandler, HtmlThemeSnapshot,
    MARKDOWN_HTML_INITIAL_HEIGHT, MAX_ACTIVE_HTML_WEBVIEWS, NativeViewReserveHook,
    active_html_webview_count, cleanup_stale_html_webview_temp_dirs, close_html_preview,
    configure_html_webview_host, is_html_language, is_html_webview_runtime_alive,
    open_html_preview, peek_cached_html_height, peek_html_frame, release_chat_html_previews,
    release_owner_html_previews, reload_html_preview, sync_html_webview_theme,
    tool_html_render_toggle_key,
};
pub use crate::image_cache::{
    ATTACHMENT_PREVIEW_MAX_EDGE_PX, ImageActionNotice, ImageByteLoader, ImageContextMenuRequest,
    ImageGalleryItem, ImageLightboxRequest, ImageSourceRef, LoadedImageBytes, LocalFileStamp,
    MAX_LOCAL_IMAGE_FILE_BYTES, MAX_REMOTE_IMAGE_FILE_BYTES, clear_image_cache,
    decode_image_preview_bytes, detect_media_type_from_bytes_and_path, image_cache_memory_bytes,
    local_file_stamp_from_metadata, probe_local_file_stamp,
};
pub use crate::input_history::{
    HistoryStepDown, HistoryStepUp, InputHistoryNavigator, MAX_PROMPT_HISTORY_ENTRIES,
};
pub use crate::lightbox::{ImageLightboxEvent, ImageLightboxView, LightboxPayload};
pub use crate::markdown::{
    MarkdownBlock, MarkdownPendingRequests, MarkdownRenderContext, TABLE_RESIZE_MAX_COL_WIDTH,
    TABLE_RESIZE_MIN_COL_WIDTH, TableColResizeHandler, TableColWidths, parse_markdown_blocks,
    render_markdown_blocks,
};
pub use crate::markdown_export::{
    ChatExportMetadata, format_chat_as_markdown, sanitize_export_filename,
};
pub use crate::math::clear_math_cache;
pub use crate::mermaid::{MermaidLightboxRequest, clear_mermaid_cache, mermaid_cache_memory_bytes};
pub use crate::minimap::{
    MINIMAP_OVERLAY_WIDTH_PX, MINIMAP_RESTING_MAX_BARS, MinimapEvent, MinimapView,
};
pub use crate::model_options_picker::{
    MODEL_SEARCH_THRESHOLD, ModelOptionsPicker, ModelOptionsPickerEvent, filter_model_options,
    selected_option_label, summarize_extra_option,
};
pub use crate::plan_card::{
    PLAN_CARD_PADDING_X_PX, PLAN_CARD_PADDING_Y_PX, PLAN_CARD_RADIUS_PX, PLAN_STEP_FONT_SIZE_PX,
    PLAN_STEP_ICON_SIZE_PX, PLAN_STEP_LINE_HEIGHT_PX, PLAN_STEP_LIST_GAP_PX, PLAN_STEP_ROW_GAP_PX,
    render_plan_step_row,
};
pub use crate::prompt_cards::{
    AuthRequiredCardHandlers, AuthRequiredCardModel, ChoicePickFn, CollapsedToggleFn, CopyCodeFn,
    CopyCommandFn, OTHER_OPTION_SENTINEL, PermissionRespondFn, PlanHeightChangeFn, PlanToggleFn,
    PromptCardsPanel, PromptCardsPanelEvent, PromptCardsPanelStyle, PromptSubagentContext,
    QuestionCardHandlers, QuestionDisclosureState, QuestionDraftState, QuestionFieldValidation,
    QuestionInputCallbackEvent, StepSelectFn, SubagentOpenFn, TrustApproveFn, TrustModalHandlers,
    TrustSelectFileFn, UrlRespondFn, WindowActionFn, WorkspaceTrustModalData,
    effective_choice_options, estimate_auth_required_card_height, estimate_prompt_stack_height,
    render_auth_required_card, render_permission_card, render_plan_bar, render_question_card,
    render_url_card, render_workspace_trust_modal,
};
pub use crate::queued_prompts_panel::{
    QueuedPromptsPanel, QueuedPromptsPanelEvent, VISIBLE_QUEUE_ROWS, is_queued_item_expandable,
};
pub use crate::running_items_tray::{
    RunningItemsTrayData, RunningItemsTrayEvent, RunningItemsTrayHandlers, RunningItemsTrayView,
    TrayBackgroundTaskHandler, TraySubagentHandler, TrayToggleHandler, render_running_items_tray,
    running_tray_fingerprint,
};
pub use crate::selection::{append_quote_block, format_quote_block};
pub use crate::status_metrics::{
    STATUS_BAR_PLACEHOLDER, StatusBarItemDisplayModel, format_cache_hit_rate_display,
    format_cache_percent, format_generation_seconds, format_git_branch_display,
    format_integer_grouped, format_latency_ms, format_tokens_per_sec_display, format_ttft_display,
};
pub use crate::subagent_card::{
    format_compact_tokens, format_subagent_elapsed, subagent_status_colors,
    subagent_status_icon_for, subagent_status_label,
};
pub use crate::subagent_header::{
    SubagentActionFn, SubagentHeaderHandlers, SubagentHeaderProps, SubagentSelectFn,
    display_subagent_label, render_cross_agent_needs_you_banner, render_subagent_sheet_header,
};
pub use crate::subagent_metadata_bar::SubagentMetadataBar;
pub use crate::subagent_switcher::{
    SubagentGroupExpandFn, SubagentSwitcherHandlers, SubagentSwitcherProps, SubagentTreeGroup,
    SubagentTreeGroupSet, flatten_subagent_tree, group_subagent_tree,
    render_subagent_tree_switcher,
};

pub(crate) mod utils;

mod agent_status;
mod artifact_card;
mod attachment_strip;
mod background_task_card;
mod background_task_sheet;
mod cache_util;
mod chat_find;
mod chat_lifecycle;
mod chat_view;
mod client_commands;
mod completion_popup;
mod composer_chrome;
mod diff_body;
mod diff_card;
mod diff_stats;
mod diff_summary;
mod diff_theme;
mod disclosures;
mod external_sync_banner;
mod feed_card;
mod grouper;
mod highlight;
mod html_frame;
mod image_cache;
mod input_history;
mod lightbox;
mod markdown;
mod markdown_export;
mod math;
mod mermaid;
mod minimap;
mod model_options_picker;
mod plan_card;
mod prompt_cards;
mod queued_prompts_panel;
mod running_items_tray;
mod selection;
mod selection_menu;
mod status_metrics;
mod subagent_card;
mod subagent_header;
mod subagent_metadata_bar;
mod subagent_switcher;
mod user_bubble;
mod work_group;
