pub use crate::assets::{APP_ICON_ASSET_PATH, IconName, ProviderLogo, UiAssets};
pub use crate::badge::{Badge, Chip, Kbd, StatusDot};
pub use crate::button::{Button, ButtonVariant, IconButton};
pub use crate::card::{
    Banner, Card, Divider, EdgeFadeDirection, EdgeFadeMask, EmptyState, InsetCanvas, SurfaceRim,
};
pub use crate::checkbox::Checkbox;
pub use crate::choice_card::ChoiceCard;
pub use crate::collapsible::{
    AnimatedDisclosureSet, Collapsible, CollapsibleMotion, CollapsibleReveal,
    render_rotating_chevron,
};
pub use crate::color_swatch::ColorSwatchPill;
pub use crate::context_menu::{
    ContextMenu, ContextMenuIcon, ContextMenuItem, primary_shortcut_label,
};
pub use crate::font_select::{
    FontSelect, FontSelectEvent, FontSelectPreset, SystemFontCatalog, SystemFontCatalogStore,
    SystemFontEntry, ensure_system_fonts_loaded, set_system_font_catalog,
    system_font_catalog_snapshot,
};
pub use crate::i18n::{
    ActiveLocale, UiLocale, locale_code, translate_dynamic_for, translate_for, translate_shared,
    translate_shared_args, translate_shared_args_for, translate_shared_for,
};
pub use crate::icon::{Icon, ProviderIcon, Spinner};
pub use crate::modal::{ConfirmDialog, ConfirmTone, ModalDialog};
pub use crate::overlay_host::{
    OVERLAY_PRIORITY_CONFIRM, OVERLAY_PRIORITY_CONTEXT_MENU, OVERLAY_PRIORITY_DIALOG,
    OVERLAY_PRIORITY_LIGHTBOX, OVERLAY_PRIORITY_POPOVER, OVERLAY_PRIORITY_SELECT,
    OVERLAY_PRIORITY_TOAST, OverlayHost, OverlayLayer,
};
pub use crate::overlay_transition::{
    AnimatedPresence, OverlayMotion, TransformSurface, overlay_backdrop_transition,
    overlay_surface_transition,
};
pub use crate::pane_slot::PaneSlot;
pub use crate::popover_menu::{MenuTrigger, PopoverMenu};
pub use crate::progress::{ContextUsageRing, ProgressBar, ProgressRing};
pub use crate::radio::Radio;
pub use crate::resizable_split::{ResizableSplit, SplitAxis, SplitDirection};
pub use crate::scrollbar::Scrollbar;
pub use crate::segmented_control::{SegmentOption, SegmentedControl};
pub use crate::select::{Select, SelectAlign, SelectOption};
pub use crate::setting_group::{SettingFooterLink, SettingGroup, SettingRow};
pub use crate::shimmer::ShimmerText;
pub use crate::slider::Slider;
pub use crate::status_indicator::{
    AgentDotSpinner, AgentStatusIcon, AgentVisualStatus, AnimationClock, DOT_SPINNER_PERIOD_MS,
    PING_DOT_PERIOD_MS, STATUS_INDICATOR_MAX_FPS, TERMINAL_CARET_PERIOD_MS, TerminalCaretIndicator,
    UnreadPingDot, compute_dot_spinner_opacities, compute_terminal_caret_opacity,
    dot_spinner_geometry, render_status_dot_ring, resolve_agent_visual_status,
};
pub use crate::styled_ext::{Disableable, Selectable, UiSize, UiTone};
pub use crate::text_area::{TextAreaEvent, TextAreaSnapshot, TextAreaView};
pub use crate::text_buffer::{
    Copy as EditCopy, Cut as EditCut, Paste as EditPaste, Redo as EditRedo,
    SelectAll as EditSelectAll, SubmitShortcut, TextInputEvent, Undo as EditUndo, bind_input_keys,
};
pub use crate::text_input::TextInputView;
pub use crate::theme::{
    ActiveTheme, DEFAULT_FONT_FALLBACKS, DEFAULT_MONO_FONT_CANDIDATES, DEFAULT_UI_FONT_CANDIDATES,
    DiffThemeColors, MotionConfig, Theme, ThemeContrast, TypographyScale, blend_hsla,
    contrast_foreground, default_font_fallbacks, default_mono_font_family,
    default_ui_font_display_name, default_ui_font_family, hex_hsla, is_dark_window,
    parse_css_color, resolve_default_mono_font_family, resolve_default_ui_font_family, rgba_hsla,
    ui_font_display_name,
};
pub use crate::toast::{MAX_TOASTS, ToastEntry, ToastQueue, ToastTone, ToastViewport};
pub use crate::toggle_switch::ToggleSwitch;
pub use crate::tooltip::{TooltipView, tooltip_text, tooltip_with_shortcut};
pub use crate::value_stepper::ValueStepper;

pub mod assets;
pub mod badge;
pub mod button;
pub mod card;
pub mod checkbox;
pub mod choice_card;
pub mod collapsible;
pub mod color_swatch;
pub mod context_menu;
pub mod font_select;
pub mod i18n;
pub mod icon;
pub mod modal;
pub mod overlay_host;
pub mod overlay_transition;
pub mod pane_slot;
pub mod popover_menu;
pub mod progress;
pub mod radio;
pub mod resizable_split;
pub mod scrollbar;
pub mod segmented_control;
pub mod select;
pub mod setting_group;
pub mod shimmer;
pub mod slider;
pub mod status_indicator;
pub mod styled_ext;
pub mod text_area;
pub mod text_buffer;
pub mod text_input;
pub mod theme;
pub mod toast;
pub mod toggle_switch;
pub mod tooltip;
pub mod value_stepper;

use gpui::{App, WindowAppearance};
use nmd_protocol::state::ResolvedLocale;
use rust_i18n::i18n;

// Register locale JSON files in rustc dep-info so every build profile re-expands `i18n!` on edit.
const _LOCALE_EN_DEP: &str = include_str!("../../../assets/locales/en.json");
const _LOCALE_ZH_CN_DEP: &str = include_str!("../../../assets/locales/zh-CN.json");

i18n!("../../assets/locales", fallback = "en");

/// Initializes `nmd_ui` globals (`Theme`, `UiLocale`) and text input keybindings.
pub fn init(cx: &mut App, appearance: WindowAppearance, locale: ResolvedLocale) {
    Theme::init(cx, appearance);
    UiLocale::init(cx, locale);

    cx.set_global(SystemFontCatalogStore::default());

    bind_input_keys(cx);
}
