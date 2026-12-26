//! Framework-agnostic desktop application core: shell state models, right-panel tab state,
//! quick-search query/filter state, provider form materialization, prompt-cache expiry math,
//! status-bar lane ordering, and window geometry DTOs.
//!
//! Kept free of GPUI, Tokio, and native terminal dependencies so business state machines
//! compile in under a second and run deterministic unit tests in sub-millisecond time.

pub use self::actions::{
    ArtifactProceedPlan, CancelTurnTarget, ConfirmKind, ConfirmSpec, ConfirmToneSpec,
    EmptyChatDisposition, EmptyChatDispositionInput, InteractionSurface, LifecycleEffect,
    LifecyclePlan, LifecycleRequest, OpenTargetPlan, PromptFailureInput, PromptFailureRollbackPlan,
    PromptResponseKind, PromptStartPhase, PromptSubmitInput, PromptSubmitPlan, PromptSurface,
    RightSidebarFocusAction, TabBusySummary, TabCloseEffect, TabClosePlan, TabClosePrefs,
    TabCloseScope, ToastMessage, ToastSpec, ToastToneSpec, bound_drawer_is_busy_or_spawning,
    count_closable_other_workspace_tabs, plan_artifact_proceed, plan_cancel_turn_target,
    plan_invalid_url, plan_lifecycle, plan_open_target, plan_prompt_failure_rollback,
    plan_prompt_submit, plan_tab_close, resolve_empty_chat_disposition, summarize_busy_tabs,
    summarize_busy_tabs_excluding,
};
pub use self::cache_expiry::{
    CacheExpiryEvaluation, EXPIRED_REFRESH_INTERVAL_MS, MAX_CACHE_TIMER_DELAY_MS,
    evaluate_cache_expiry, next_cache_timer_delay_ms,
};
pub use self::providers_form::{
    ProviderFormTextFields, apply_text_fields_to_config, apply_text_fields_to_options,
    extract_provider_text_fields, parse_custom_cache_ttl, resolve_custom_api_config,
};
pub use self::quick_search::{
    DEFAULT_QUICK_SEARCH_LIMIT, QuickSearchState, QuickSearchTarget, QuickSearchWorkspaceFilter,
};
pub use self::right_panel::{AuxTab, AuxTabId, AuxTabType, ChatRightPanelState, SideChatEntry};
pub use self::shell_models::{
    ActiveSurface, BackgroundViewLru, ChatActivitySummary, ChatSummary, DESKTOP_UI_STATE_KEY,
    DesktopAttentionDecision, DesktopAttentionInput, DesktopAttentionTrigger,
    DesktopNotificationKind, DesktopUiState, DesktopUiStatePatch, FallbackActiveTarget,
    FeedBadgeCounts, HIDDEN_PUBLISHER_COALESCE_MS, MAIN_COLUMN_MIN_WIDTH,
    MAX_CACHED_BACKGROUND_VIEWS, MAX_NAV_HISTORY, NavHistory, NavTarget, PersistedAppState,
    RIGHT_PANEL_DEFAULT_RATIO, RIGHT_PANEL_DEFAULT_WIDTH, RIGHT_PANEL_MAX_RATIO,
    RIGHT_PANEL_MIN_RATIO, RIGHT_PANEL_MIN_WIDTH, RelativeTimeBucket, ResolvedTabSlot,
    RightPanelSizing, RightPanelSplitBounds, SIDEBAR_DEFAULT_WIDTH, SIDEBAR_MAX_WIDTH,
    SIDEBAR_MIN_WIDTH, TerminalRuntimeState, TerminalSummary, WorkspaceTabRef,
    apply_workspace_tab_order, chat_tab_order_key, clamp_right_panel_ratio, clamp_sidebar_width,
    clamp_terminal_drawer_height, count_closable_workspace_tabs, count_hibernatable_workspace_tabs,
    effective_coalesce_ms, evaluate_desktop_attention, format_relative_time,
    hydrate_right_panel_sizing, is_chat_busy, next_relative_time_refresh_delay_ms,
    normalize_workspace_path_key, parse_chat_tab_order_key, partition_pinned_first,
    publisher_coalesce_ms_for_display, relative_time_bucket, resolve_fallback_active_target,
    resolve_right_panel_split_bounds, resolve_workspace_tab_slots, resolve_workspace_tabs,
    right_panel_bps_to_ratio, right_panel_ratio_to_bps, terminal_tab_order_key,
};
pub use self::status_bar::{
    StatusBarDropTarget, StatusBarLane, apply_status_bar_drop, is_noop_status_bar_drop,
    partition_status_bar_items,
};
pub use self::window_bounds::PersistedWindowBounds;

pub mod actions;
pub mod cache_expiry;
pub mod providers_form;
pub mod quick_search;
pub mod right_panel;
pub mod shell_models;
pub mod status_bar;
pub mod window_bounds;
