//! Shared sidebar row micro-chrome reused by workspace/tab rows and bot rows.

use gpui::{
    Div, Hsla, InteractiveElement, MouseButton, ParentElement, Pixels, SharedString, Stateful,
    Styled, div, linear_color_stop, linear_gradient, px,
};
use nmd_ui::{Icon, IconName, Theme};

/// Compact 22x22 hover action button used inside sidebar row hover action strips.
pub(super) fn sidebar_action_icon_button(
    id: SharedString,
    dbg: String,
    btn_group: SharedString,
    icon: IconName,
    icon_size: Pixels,
    theme: &Theme,
) -> Stateful<Div> {
    let hover_bg = theme.sidebar_action_hover;
    let base_fg = theme.fg_muted;
    let hover_fg = theme.fg_primary;

    div()
        .id(id)
        .debug_selector(move || dbg.clone())
        .group(btn_group.clone())
        .flex()
        .items_center()
        .justify_center()
        .size(px(22.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg))
        .child(
            Icon::new(icon)
                .size(icon_size)
                .color(base_fg)
                .group_hover_color(btn_group, hover_fg),
        )
}

/// Absolute right-edge gradient-faded action strip revealed on parent `group_hover`
/// (or pinned visible while an attached row menu is open).
pub(super) fn sidebar_hover_actions_strip(
    dbg: String,
    fade_surface: Hsla,
    pl_px: f32,
    rounded_r_px: f32,
    always_visible: bool,
    row_group: SharedString,
) -> Div {
    let actions_fade = linear_gradient(
        90.0,
        linear_color_stop(fade_surface.opacity(0.0), 0.0),
        linear_color_stop(fade_surface, 0.34),
    );

    div()
        .debug_selector(move || dbg.clone())
        .absolute()
        .right(px(4.0))
        .top_0()
        .bottom_0()
        .flex()
        .items_center()
        .pl(px(pl_px))
        .rounded_r(px(rounded_r_px))
        .bg(actions_fade)
        .opacity(if always_visible { 1.0 } else { 0.0 })
        .group_hover(row_group, |style| style.opacity(1.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}
