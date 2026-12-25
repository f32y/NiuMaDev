use gpui::{Div, Hsla, Pixels, Styled, div, px};

use crate::theme::Theme;

/// Horizontal flex container aligned along the vertical center axis.
#[inline]
pub fn h_flex() -> Div {
    div().flex().items_center()
}

/// Vertical flex container (`flex-col`).
#[inline]
pub fn v_flex() -> Div {
    div().flex().flex_col()
}

/// Horizontal centered flex row with uniform gap in logical pixels.
#[inline]
pub fn h_stack(gap_px: f32) -> Div {
    div().flex().items_center().gap(px(gap_px))
}

/// Vertical flex column with uniform gap in logical pixels.
#[inline]
pub fn v_stack(gap_px: f32) -> Div {
    div().flex().flex_col().gap(px(gap_px))
}

/// Horizontal centered flex row with space-between justification.
#[inline]
pub fn h_between() -> Div {
    div().flex().items_center().justify_between()
}

/// Zero-cost layout conveniences for GPUI `Styled` containers.
pub trait StyledExt: Styled + Sized {
    /// Marks a flex child as shrinkable with single-line ellipsis truncation.
    #[inline]
    fn ellipsis(self) -> Self {
        self.flex_1().min_w_0().truncate()
    }
}

impl<T: Styled> StyledExt for T {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UiSize {
    Xxs,
    Xs,
    Sm,
    #[default]
    Md,
    Lg,
}

impl UiSize {
    pub const fn height(self) -> Pixels {
        match self {
            Self::Xxs => px(20.0),
            Self::Xs => px(24.0),
            Self::Sm => px(28.0),
            Self::Md => px(32.0),
            Self::Lg => px(36.0),
        }
    }

    pub const fn text_size(self) -> Pixels {
        match self {
            Self::Xxs => px(10.5),
            Self::Xs => px(11.0),
            Self::Sm => px(12.0),
            Self::Md => px(13.0),
            Self::Lg => px(14.0),
        }
    }

    pub const fn icon_size(self) -> Pixels {
        match self {
            Self::Xxs => px(11.0),
            Self::Xs => px(12.0),
            Self::Sm => px(14.0),
            Self::Md => px(15.0),
            Self::Lg => px(16.0),
        }
    }

    pub const fn padding_x(self) -> Pixels {
        match self {
            Self::Xxs => px(8.0),
            Self::Xs => px(10.0),
            Self::Sm => px(12.0),
            Self::Md => px(14.0),
            Self::Lg => px(18.0),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UiTone {
    #[default]
    Neutral,
    Accent,
    Ok,
    Warn,
    Danger,
}

impl UiTone {
    pub const fn color(self, theme: &Theme) -> Hsla {
        match self {
            Self::Neutral => theme.fg_muted,
            Self::Accent => theme.accent,
            Self::Ok => theme.ok,
            Self::Warn => theme.warn,
            Self::Danger => theme.danger,
        }
    }

    pub const fn soft_colors(self, theme: &Theme) -> (Hsla, Hsla) {
        match self {
            Self::Neutral => (theme.bg_control, theme.fg_muted),
            Self::Accent => (theme.accent_soft, theme.accent),
            Self::Ok => (theme.ok_soft, theme.ok),
            Self::Warn => (theme.warn_soft, theme.warn),
            Self::Danger => (theme.danger_soft, theme.danger),
        }
    }
}

pub trait Disableable: Sized {
    fn disabled(self, disabled: bool) -> Self;
}

pub trait Selectable: Sized {
    fn selected(self, selected: bool) -> Self;
}
