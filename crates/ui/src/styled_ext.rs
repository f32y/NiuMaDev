use gpui::{AnyElement, Div, Fill, Hsla, IntoElement, ParentElement, Pixels, Styled, div, px};

use crate::theme::Theme;

/// Standard opacity applied to disabled interactive `nmd_ui` controls.
pub const DISABLED_OPACITY: f32 = 0.48;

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

/// Horizontal centered flex row with space-between justification and uniform gap.
#[inline]
pub fn h_between_gap(gap_px: f32) -> Div {
    h_between().gap(px(gap_px))
}

/// Flex container centered along both horizontal and vertical axes.
#[inline]
pub fn center_box() -> Div {
    h_flex().justify_center()
}

/// Wrapping horizontal centered flex row with uniform gap in logical pixels.
#[inline]
pub fn h_wrap(gap_px: f32) -> Div {
    h_stack(gap_px).flex_wrap()
}

/// Horizontal row that stretches equal-width flex children to a uniform height.
pub fn equal_width_row(gap: f32, items: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    let mut row = div().flex().items_stretch().gap(px(gap)).w_full();

    for item in items {
        row = row.child(div().flex().items_stretch().flex_min_w_0().child(item));
    }

    row.into_any_element()
}

/// Two-column horizontal split with custom flex weights and uniform stretched height.
pub fn weighted_split_row(
    gap: f32,
    left: (f32, AnyElement),
    right: (f32, AnyElement),
) -> AnyElement {
    let slot = |(weight, el): (f32, AnyElement)| {
        div()
            .flex()
            .items_stretch()
            .flex_grow(weight)
            .flex_basis(px(0.0))
            .min_w_0()
            .child(el)
    };

    div()
        .flex()
        .items_stretch()
        .gap(px(gap))
        .w_full()
        .child(slot(left))
        .child(slot(right))
        .into_any_element()
}

/// Single-style text container with explicit font size and foreground color.
#[inline]
pub fn text_el(size_px: f32, color: impl Into<Hsla>, text: impl IntoElement) -> Div {
    div().text_size(px(size_px)).text_color(color).child(text)
}

/// Single-line truncating text element (`min_w_0 + truncate`) with font size and color.
#[inline]
pub fn trunc_text(size_px: f32, color: impl Into<Hsla>, text: impl IntoElement) -> Div {
    text_el(size_px, color, text).min_w_0().truncate()
}

/// Non-shrinking label element (`flex_shrink_0`) with font size and color.
#[inline]
pub fn shrink0_text(size_px: f32, color: impl Into<Hsla>, text: impl IntoElement) -> Div {
    text_el(size_px, color, text).flex_shrink_0()
}

/// Zero-cost layout conveniences for GPUI `Styled` containers.
pub trait StyledExt: Styled + Sized {
    /// Marks a flex child as shrinkable with single-line ellipsis truncation.
    #[inline]
    fn ellipsis(self) -> Self {
        self.flex_1().min_w_0().truncate()
    }

    /// Marks a flex child as growable without overflowing its container width.
    #[inline]
    fn flex_min_w_0(self) -> Self {
        self.flex_1().min_w_0()
    }

    /// Applies horizontal and vertical padding in logical pixels.
    #[inline]
    fn pad_xy(self, x_px: f32, y_px: f32) -> Self {
        self.px(px(x_px)).py(px(y_px))
    }

    /// Applies rounded corners, a 1px border, border color, and background fill.
    #[inline]
    fn surface(self, radius_px: f32, border_color: impl Into<Hsla>, bg: impl Into<Fill>) -> Self {
        self.rounded(px(radius_px))
            .border_1()
            .border_color(border_color)
            .bg(bg)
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
