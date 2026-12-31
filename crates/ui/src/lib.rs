pub use crate::analytics::{
    AnalyticsTableCard, ChartLegendItem, HeatmapCell, HeatmapIntensity, IntensityHeatmapCard,
    MetricCard, ProportionBarCard, ProportionLegendLayout, ProportionSegment, ProviderShareCard,
    RankedBarRow, RankedBreakdownCard, StackedBarChartCard, StackedBarColumn,
    StructuredTooltipData, StructuredTooltipFooterRow, StructuredTooltipRow, StructuredTooltipView,
    TableColumn, analytics_card_header, compute_heatmap_intensity, compute_stacked_bar_heights,
    heatmap_intensity_colors, mono_pill, mono_table_cell, proportion_track,
    stacked_proportion_track, table_expand_toggle,
};
pub use crate::assets::{IconName, UiAssets};
pub use crate::async_weak::AsyncWeakEntity;
pub use crate::badge::{Badge, Chip, IconBadge, Kbd, KbdChord, StatusDot};
pub use crate::banner::Banner;
pub use crate::bottom_sheet::BottomSheet;
pub use crate::button::{Button, ButtonVariant, IconButton};
pub use crate::cache::{BoundedGpuCache, BoundedLru, GpuCacheEntry, Memoized, TwoGenCache};
pub use crate::card::Card;
pub use crate::checkbox::Checkbox;
pub use crate::choice_card::ChoiceCard;
pub use crate::collapsible::{
    AnimatedDisclosureSet, Collapsible, CollapsibleMotion, CollapsibleReveal,
    DisclosureMountSnapshot, render_rotating_chevron,
};
pub use crate::collapsible_pane::{CollapsiblePane, CollapsiblePaneMotion, PaneEdge};
pub use crate::color_swatch::ColorSwatchPill;
pub use crate::context_menu::{ContextMenu, ContextMenuIcon, ContextMenuItem};
pub use crate::copy_button::CopyButton;
pub use crate::disclosure_card::{
    CardShell, CardVariant, ChevronPlacement, DisclosureCard, ExpandFooterBar,
};
pub use crate::divider::Divider;
pub use crate::drag_preview::{DragGrip, DragPreviewPill};
pub use crate::empty_state::{EmptyState, LoadingCard, StatusPlaceholderCard};
pub use crate::file_icon::{FileIcon, FileIconId, SvgIconId, clear_file_icon_cache};
pub use crate::filter_chip_bar::{FilterChipBar, FilterChipItem};
pub use crate::find_bar::FindBar;
pub use crate::floating_action_bar::{FloatingActionBar, FloatingActionItem};
pub use crate::floating_scroll_pill::{
    FloatingScrollPill, should_show_scroll_to_bottom, should_show_scroll_to_bottom_with_padding,
};
pub use crate::font_catalog::{
    FontSelectPreset, SystemFontCatalogStore, ensure_system_fonts_loaded, set_system_font_catalog,
    system_font_catalog_snapshot,
};
pub use crate::font_select::{FontChoice, FontSelect, FontSelectEvent};
pub use crate::form_field::{
    FormField, IconChoiceChip, PathInputField, SecretInputField, ValidatedInputSlot,
};
pub use crate::hover_action_bar::{HoverActionBar, HoverActionItem};
pub use crate::hover_popover::{
    HoverPopoverController, HoverPopoverFrame, HoverPopoverMount, hover_popover_card,
    popover_empty_state, popover_kv_row, popover_kv_section, popover_loading_row,
    wrap_hover_popover,
};
pub use crate::hover_tracker::window_hover_tracker;
pub use crate::icon::{BadgedIcon, CornerBadge, Icon, IconCorner, Spinner};
pub use crate::inline_drawer::{InlineDrawerFooter, InlineImportDrawer};
pub use crate::key_value_editor::{KeyValueEditor, KeyValueRow};
pub use crate::labels::UiLabels;
pub use crate::master_detail::{MasterDetailLayout, RailItem, RailSection, RailSectionLabel};
pub use crate::menu_chrome::{
    SelectAlign, dropdown_trigger_pill, menu_option_row, menu_section_header,
};
pub use crate::menu_nav::{
    MenuNavAction, edge_selectable_index, parse_menu_nav_key, step_selectable_index,
};
pub use crate::modal::{ConfirmDialog, ConfirmTone, ModalDialog, ModalFooter, ModalResizeConfig};
pub use crate::motion::{
    ACTION_FADE_SPRING, CHECKBOX_SPRING, RADIO_SPRING, SEGMENT_SPRING, TOGGLE_SPRING,
};
pub use crate::overlay_host::{
    ActiveTransientOverlay, OVERLAY_PRIORITY_CONFIRM, OVERLAY_PRIORITY_CONTEXT_MENU,
    OVERLAY_PRIORITY_DIALOG, OVERLAY_PRIORITY_DIALOG_SELECT, OVERLAY_PRIORITY_FLOATING_BANNER,
    OVERLAY_PRIORITY_LIGHTBOX, OVERLAY_PRIORITY_POPOVER, OVERLAY_PRIORITY_SELECT,
    OVERLAY_PRIORITY_SHEET, OVERLAY_PRIORITY_SUBMODAL, OVERLAY_PRIORITY_SUBMODAL_SELECT,
    OVERLAY_PRIORITY_TOAST, OverlayAction, OverlayHost, OverlayLayer, OverlayPlacement,
    TransientOverlayKind, active_transient_overlay_kind, anchored_overlay,
    dismiss_active_transient_overlay, dismiss_other_transient_overlays, popover_surface,
    register_entity_overlay, transient_popover_surface, unregister_transient_overlay,
};
pub use crate::overlay_transition::{
    AnimatedPresence, OverlayMotion, overlay_backdrop_transition, overlay_surface_transition,
};
pub use crate::pane_header::PaneHeaderBar;
pub use crate::pane_slot::PaneSlot;
pub use crate::picker_list::{PickerList, PickerSectionLabel, SearchablePickerBody};
pub use crate::popover_menu::{MenuTrigger, PopoverChecklistRow, PopoverMenu};
pub use crate::progress::{ProgressBar, ProgressRing};
pub use crate::provider_assets::{ProviderAssets, ProviderIcon, ProviderLogo};
pub use crate::radio::Radio;
pub use crate::resizable_split::{ResizableSplit, SplitAxis, SplitDirection};
pub use crate::scroll_area::{
    HorizontalScrollArea, ScrollArea, apply_vertical_wheel_to_horizontal_scroll,
};
pub use crate::scrollbar::{ListScrollbarView, SCROLLBAR_TRACK_WIDTH, Scrollbar};
pub use crate::section_header::{
    CollapsibleSectionHeader, CollapsibleSectionHeaderConfig, SectionHeaderEvent,
};
pub use crate::segmented_control::{SegmentOption, SegmentedControl};
pub use crate::select::{
    Select, SelectOption, dismiss_active_select, has_active_select, is_select_open,
};
pub use crate::setting_group::{SettingGroup, SettingRow};
pub use crate::shimmer::ShimmerText;
pub use crate::shortcut::{
    format_shortcut_for_os, format_shortcut_tokens_for_os, format_single_keystroke,
    format_single_keystroke_tokens, is_function_key, is_primary_modifier,
    keystroke_to_shortcut_spec, normalize_shortcut_spec, primary_shortcut_label,
};
pub use crate::slider::Slider;
pub use crate::split_button::SplitButton;
pub use crate::status_indicator::{AnimationClock, DotPulseSpinner, PromptCaretIndicator};
pub use crate::stream_fade::{
    INITIAL_FADE_MAX_BYTES, MAX_STREAM_FADE_CHUNKS, MAX_WAVE_SLICES, MAX_WAVE_STAGGER_MS,
    STREAM_FADE_SETTLE_GRACE_MS, StreamFadeBinding, StreamFadeConfig, StreamFadeElementState,
    StreamFadeFrame, StreamFadeItemState, StreamFadeLookup, StreamFadeParams, StreamFadeSegmentKey,
    StreamFadeSpec, StreamFadeStateStore, WAVE_SLICE_TARGET_BYTES, WAVE_SPLIT_THRESHOLD_BYTES,
    WAVE_STAGGER_MS, apply_stream_fade_to_highlights,
};
pub use crate::styled_ext::{
    DISABLED_OPACITY, Disableable, Selectable, StyledExt, UiSize, UiTone, center_box,
    equal_width_row, h_between, h_between_gap, h_flex, h_stack, h_wrap, shrink0_text, text_el,
    trunc_text, v_flex, v_stack, weighted_split_row,
};
pub use crate::surface::{EdgeFadeDirection, EdgeFadeMask, InsetCanvas, SurfaceRim};
pub use crate::tab_strip::{ScrollableTabStrip, TabPill, TabStripState};
pub use crate::text_area::{TextAreaEvent, TextAreaKey, TextAreaSnapshot, TextAreaView};
pub use crate::text_buffer::{
    Copy as EditCopy, Cut as EditCut, Paste as EditPaste, Redo as EditRedo,
    SelectAll as EditSelectAll, SubmitShortcut, TextInputEvent, Undo as EditUndo, bind_input_keys,
};
pub use crate::text_input::TextInputView;
pub use crate::theme::{
    ActiveTheme, DEFAULT_FONT_FALLBACKS, DEFAULT_MONO_FONT_CANDIDATES, DEFAULT_UI_FONT_CANDIDATES,
    MotionConfig, Theme, ThemeColorSpec, ThemeContrast, ThemeMode, ThemeSpec, TypographyScale,
    blend_hsla, contrast_foreground, default_font_fallbacks, default_mono_font_family,
    default_ui_font_display_name, default_ui_font_family, hex_hsla, is_dark_window,
    parse_css_color, resolve_default_mono_font_family, resolve_default_mono_font_family_with,
    resolve_default_ui_font_family, resolve_default_ui_font_family_with, rgba_hsla,
    ui_font_display_name,
};
pub use crate::toast::{MAX_TOASTS, ToastEntry, ToastQueue, ToastTone, ToastViewport};
pub use crate::toggle_switch::ToggleSwitch;
pub use crate::tooltip::{TooltipView, tooltip_surface, tooltip_text, tooltip_with_shortcut};
pub use crate::utils::{
    IndexedFilterCache, RenderCounter, SeqGuard, schedule_view_frame_tick, tokenize_search_query,
    tokens_match_any,
};
pub use crate::value_stepper::{StepperSpec, StepperValue, ValueStepper, steppable_input_box};

#[macro_use]
mod macros;
mod analytics;
mod assets;
mod async_weak;
mod badge;
mod banner;
mod bottom_sheet;
mod button;
mod cache;
mod card;
mod checkbox;
mod choice_card;
mod collapsible;
mod collapsible_pane;
mod color_swatch;
mod context_menu;
mod copy_button;
mod disclosure_card;
mod divider;
mod drag_preview;
mod empty_state;
mod file_icon;
mod filter_chip_bar;
mod find_bar;
mod floating_action_bar;
mod floating_scroll_pill;
mod font_catalog;
mod font_select;
mod form_field;
mod hover_action_bar;
mod hover_popover;
mod hover_tracker;
mod icon;
mod inline_drawer;
mod key_value_editor;
mod labels;
mod master_detail;
mod menu_chrome;
mod menu_nav;
mod modal;
mod motion;
mod overlay_host;
mod overlay_transition;
mod pane_header;
mod pane_slot;
mod picker_list;
mod popover_menu;
mod progress;
mod provider_assets;
mod radio;
mod resizable_split;
mod scroll_area;
mod scrollbar;
mod section_header;
mod segmented_control;
mod select;
mod setting_group;
mod shimmer;
mod shortcut;
mod slider;
mod split_button;
mod status_indicator;
mod stream_fade;
mod styled_ext;
mod surface;
mod tab_strip;
mod text_area;
mod text_buffer;
mod text_input;
mod theme;
mod toast;
mod toggle_switch;
mod tooltip;
mod utils;
mod value_stepper;

use gpui::{App, WindowAppearance};

/// Initializes pure design-system globals (`Theme`, `UiLabels`, font catalog) and text input keybindings.
pub fn init(cx: &mut App, appearance: WindowAppearance) {
    Theme::init(cx, appearance);
    UiLabels::init(cx);
    cx.set_global(font_catalog::SystemFontCatalogStore::default());
    cx.set_global(overlay_host::ActiveTransientOverlay::default());
    bind_input_keys(cx);
}
