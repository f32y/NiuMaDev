//! Shared dropdown trigger, menu surface, option row, and section header chrome primitives.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, CursorStyle, Div, ElementId, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, SharedString, Stateful, Styled, Window, div,
    point, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::overlay_host::{OverlayAction, OverlayPlacement, transient_popover_surface};
use crate::styled_ext::{DISABLED_OPACITY, h_between, h_stack, v_flex};
use crate::theme::Theme;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SelectAlign {
    Left,
    #[default]
    Right,
}

const SELECT_MENU_MAX_HEIGHT_PX: f32 = 420.0;
const MENU_VIEWPORT_VERTICAL_MARGIN_PX: f32 = 32.0;
const MENU_MIN_HEIGHT_PX: f32 = 120.0;

pub(crate) fn select_menu_viewport_max_height(window: &Window) -> Pixels {
    px(
        (f32::from(window.viewport_size().height) - MENU_VIEWPORT_VERTICAL_MARGIN_PX)
            .clamp(MENU_MIN_HEIGHT_PX, SELECT_MENU_MAX_HEIGHT_PX),
    )
}

pub(crate) fn context_menu_viewport_max_height(window: &Window) -> Pixels {
    px(
        (f32::from(window.viewport_size().height) - MENU_VIEWPORT_VERTICAL_MARGIN_PX)
            .max(MENU_MIN_HEIGHT_PX),
    )
}

pub(crate) fn menu_popover_surface(
    theme: &Theme,
    open: bool,
    stop_right_click: bool,
    min_width: Pixels,
    on_dismiss: Option<OverlayAction>,
) -> Div {
    transient_popover_surface(theme, open, stop_right_click, on_dismiss)
        .flex()
        .flex_col()
        .min_w(min_width)
        .overflow_hidden()
}

pub(crate) fn dropdown_placement(align: SelectAlign, open_upward: bool) -> OverlayPlacement {
    let (anchor, y) = match (align, open_upward) {
        (SelectAlign::Left, false) => (Anchor::TopLeft, 6.0),
        (SelectAlign::Right, false) => (Anchor::TopRight, 6.0),
        (SelectAlign::Left, true) => (Anchor::BottomLeft, -34.0),
        (SelectAlign::Right, true) => (Anchor::BottomRight, -34.0),
    };

    OverlayPlacement::Relative {
        anchor,
        offset: point(px(0.0), px(y)),
    }
}

pub(crate) fn aligned_dropdown_root(align: SelectAlign) -> Div {
    match align {
        SelectAlign::Left => v_flex().items_start(),
        SelectAlign::Right => v_flex().items_end(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn dropdown_trigger_pill(
    id: SharedString,
    is_open: bool,
    disabled: bool,
    compact: bool,
    warn: bool,
    min_width: Pixels,
    max_width: Option<Pixels>,
    content: AnyElement,
    on_open: Option<OverlayAction>,
    theme: &Theme,
) -> Stateful<Div> {
    let (hover_bg, idle_bg, gap, h, pl, pr, text) = if compact {
        (
            theme.bg_control,
            Hsla::transparent_black(),
            5.0,
            28.0,
            9.0,
            9.0,
            12.0,
        )
    } else {
        (
            theme.bg_control_hover,
            theme.bg_control,
            10.0,
            32.0,
            14.0,
            11.0,
            13.0,
        )
    };

    let fg = match (disabled, warn, compact) {
        (true, _, _) => theme.fg_muted,
        (false, true, _) => theme.warn,
        (false, false, true) => theme.fg_secondary,
        (false, false, false) => theme.fg_primary,
    };

    let debug_id = id.clone();

    let base = h_between()
        .id(id)
        .debug_selector(move || debug_id.to_string())
        .rounded_full()
        .bg(if is_open { hover_bg } else { idle_bg })
        .text_color(fg)
        .flex_shrink_0()
        .gap(px(gap))
        .h(px(h))
        .pl(px(pl))
        .pr(px(pr))
        .text_size(px(text))
        .when(compact, |s| s.font_weight(FontWeight::MEDIUM))
        .when(!compact, |s| s.min_w(min_width))
        .when_some(max_width, |s, max_w| s.max_w(max_w))
        .child(content)
        .child(
            Icon::new(IconName::ChevronDown)
                .size(px(12.0))
                .color(theme.fg_muted),
        );

    if disabled {
        return base
            .opacity(DISABLED_OPACITY)
            .cursor(CursorStyle::OperationNotAllowed);
    }

    base.cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .when_some((!is_open).then_some(on_open).flatten(), |s, open_cb| {
            s.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                open_cb(window, cx);
            })
        })
}

pub fn menu_option_row(
    id: impl Into<ElementId>,
    gap: Pixels,
    left: impl IntoElement,
    trailing: Option<Div>,
    bg_override: Option<Hsla>,
    hover_bg: Option<Hsla>,
) -> Stateful<Div> {
    let row = h_between()
        .id(id)
        .gap(gap)
        .w_full()
        .px(px(10.0))
        .rounded(px(8.0))
        .child(left)
        .when_some(trailing, |r, t| r.child(t));

    if let Some(bg) = bg_override {
        row.bg(bg)
    } else if let Some(hover) = hover_bg {
        row.hover(move |s| s.bg(hover))
    } else {
        row
    }
}

pub fn menu_section_header(title: SharedString, theme: &Theme) -> Div {
    div()
        .px(px(10.0))
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.fg_muted)
        .child(title)
}

pub(crate) fn menu_pill_badge(
    label: SharedString,
    bg: Hsla,
    text_size: Pixels,
    py: Pixels,
    theme: &Theme,
) -> Div {
    div()
        .px(px(6.0))
        .py(py)
        .rounded_full()
        .bg(bg)
        .text_size(text_size)
        .text_color(theme.fg_muted)
        .child(label)
}

pub(crate) fn menu_trailing_with_check(
    gap: f32,
    extra: Option<AnyElement>,
    check_color: Option<Hsla>,
) -> Div {
    h_stack(gap)
        .flex_shrink_0()
        .when_some(extra, |t, el| t.child(el))
        .when_some(check_color, |t, c| {
            t.child(Icon::new(IconName::Check).size(px(14.0)).color(c))
        })
}
