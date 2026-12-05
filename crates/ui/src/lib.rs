pub use crate::assets::{IconName, ProviderLogo, UiAssets};
pub use crate::badge::{Badge, Chip, Kbd, StatusDot};
pub use crate::button::{Button, ButtonVariant, IconButton};
pub use crate::card::{Banner, Card, Divider, EmptyState, InsetCanvas};
pub use crate::checkbox::Checkbox;
pub use crate::choice_card::ChoiceCard;
pub use crate::collapsible::Collapsible;
pub use crate::color_swatch::ColorSwatchPill;
pub use crate::i18n::{ActiveLocale, UiLocale, UiStrings};
pub use crate::icon::{Icon, ProviderIcon, Spinner};
pub use crate::pane_slot::PaneSlot;
pub use crate::progress::{ContextUsageRing, ProgressBar};
pub use crate::radio::Radio;
pub use crate::segmented_control::{SegmentOption, SegmentedControl};
pub use crate::select::{Select, SelectAlign, SelectOption};
pub use crate::setting_group::{SettingFooterLink, SettingGroup, SettingRow};
pub use crate::styled_ext::{Disableable, Selectable, UiSize, UiTone};
pub use crate::theme::{
    ActiveTheme, DiffThemeColors, MotionConfig, Theme, ThemeContrast, TypographyScale, blend_hsla,
    contrast_foreground, hex_hsla, is_dark_window, parse_css_color, rgba_hsla,
};
pub use crate::toggle_switch::ToggleSwitch;

pub mod assets;
pub mod badge;
pub mod button;
pub mod card;
pub mod checkbox;
pub mod choice_card;
pub mod collapsible;
pub mod color_swatch;
pub mod i18n;
pub mod icon;
pub mod pane_slot;
pub mod progress;
pub mod radio;
pub mod segmented_control;
pub mod select;
pub mod setting_group;
pub mod styled_ext;
pub mod theme;
pub mod toggle_switch;

use gpui::{App, WindowAppearance};
use nmt_protocol::state::ResolvedLocale;

/// Initializes `nmt_ui` globals (`Theme` and `UiLocale`) on the GPUI application context.
pub fn init(cx: &mut App, appearance: WindowAppearance, locale: ResolvedLocale) {
    Theme::init(cx, appearance);
    UiLocale::init(cx, locale);
}
