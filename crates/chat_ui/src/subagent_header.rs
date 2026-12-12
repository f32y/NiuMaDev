//! Reusable subagent sheet header (parent breadcrumb, switcher trigger, stop & close buttons)
//! and cross-agent `NeedsYou` warning banner.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::SubagentSummary;
use nmd_protocol::id::SubagentId;
use nmd_ui::{ActiveTheme, Button, Disableable, Icon, IconName, UiSize, blend_hsla, tooltip_text};

use crate::subagent_card::subagent_status_icon_for;

pub type SubagentActionFn = Rc<dyn Fn(&mut Window, &mut App)>;

pub type SubagentSelectFn = Rc<dyn Fn(SubagentId, &mut Window, &mut App)>;

pub struct SubagentHeaderProps<'a> {
    pub active_subagent_id: &'a SubagentId,
    pub summary: &'a SubagentSummary,
    pub all_subagents: &'a [SubagentSummary],
    pub active_has_attention: bool,
    pub switcher_open: bool,
    pub stopping: bool,
}

pub struct SubagentHeaderHandlers {
    pub on_select_parent: SubagentSelectFn,
    pub on_toggle_switcher: SubagentActionFn,
    pub on_stop: SubagentSelectFn,
    pub on_close: SubagentActionFn,
}

pub fn display_subagent_label(summary: &SubagentSummary, cx: &App) -> SharedString {
    if summary.label.trim().is_empty() {
        tr!(cx, "subagent.default_label")
    } else {
        SharedString::from(summary.label.clone())
    }
}

pub fn render_subagent_sheet_header(
    props: &SubagentHeaderProps<'_>,
    handlers: SubagentHeaderHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let current_label = display_subagent_label(props.summary, cx);

    let mut left = div().flex().items_center().gap(px(6.0)).min_w_0().flex_1();

    if let Some(parent_id) = props.summary.parent_subagent_id.clone() {
        let parent_label = props
            .all_subagents
            .iter()
            .find(|item| item.subagent_id == parent_id)
            .map(|item| display_subagent_label(item, cx))
            .unwrap_or_else(|| tr!(cx, "subagent.default_label"));

        let hover_bg = theme.bg_control_hover;
        let parent_selector = parent_id.clone();
        let on_select_parent = handlers.on_select_parent;

        left = left.child(
            div()
                .id("subagent-sheet-parent-breadcrumb")
                .debug_selector(move || {
                    format!("subagent-sheet-parent:{}", parent_selector.as_str())
                })
                .flex()
                .items_center()
                .gap(px(4.0))
                .flex_shrink_0()
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .text_size(px(12.0))
                .text_color(theme.fg_secondary)
                .tooltip(tooltip_text(tr!(
                    cx,
                    "subagent.back_to_parent",
                    parent = parent_label.clone()
                )))
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    on_select_parent(parent_id.clone(), window, cx);
                })
                .child(
                    Icon::new(IconName::ChevronLeft)
                        .size(px(13.0))
                        .color(theme.fg_muted),
                )
                .child(
                    div()
                        .max_w(px(140.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(parent_label),
                ),
        );
    }

    let switcher_hover_bg = theme.bg_control_hover;
    let on_toggle_switcher = handlers.on_toggle_switcher;

    left = left.child(
        div()
            .id("subagent-sheet-switcher-trigger")
            .debug_selector(|| "subagent-sheet-switcher-trigger".to_string())
            .flex()
            .items_center()
            .gap(px(7.0))
            .min_w_0()
            .h(px(30.0))
            .px(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(if props.switcher_open {
                theme.accent_border
            } else {
                theme.border_subtle
            })
            .bg(if props.switcher_open {
                theme.bg_control_hover
            } else {
                theme.bg_control
            })
            .cursor_pointer()
            .hover(move |s| s.bg(switcher_hover_bg))
            .tooltip(tooltip_text(tr!(cx, "subagent.switch_agent")))
            .on_click(move |_ev: &ClickEvent, window, cx| {
                on_toggle_switcher(window, cx);
            })
            .child(subagent_status_icon_for(
                SharedString::from(format!(
                    "subagent-sheet-hdr-status-{}",
                    props.active_subagent_id.as_str()
                )),
                props.summary.status,
                props.active_has_attention,
                false,
                px(13.5),
                theme,
            ))
            .child(
                div()
                    .min_w_0()
                    .max_w(px(280.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(current_label),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(13.0))
                    .color(theme.fg_muted),
            ),
    );

    let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

    if props.summary.status.is_active() && props.summary.can_stop {
        let stop_id = props.active_subagent_id.clone();
        let on_stop = handlers.on_stop;

        right = right.child(
            div()
                .debug_selector(|| "subagent-sheet-stop-btn".to_string())
                .child(
                    Button::new(
                        "subagent-sheet-stop",
                        if props.stopping {
                            tr!(cx, "subagent.stopping")
                        } else {
                            tr!(cx, "subagent.stop")
                        },
                    )
                    .size(UiSize::Xs)
                    .danger()
                    .icon(IconName::Square)
                    .disabled(props.stopping)
                    .on_click(move |_ev, window, cx| {
                        on_stop(stop_id.clone(), window, cx);
                    }),
                ),
        );
    }

    let close_hover_bg = theme.bg_control_hover;
    let on_close = handlers.on_close;

    right = right.child(
        div()
            .id("subagent-sheet-close-btn")
            .debug_selector(|| "subagent-sheet-close-btn".to_string())
            .flex()
            .items_center()
            .justify_center()
            .size(px(28.0))
            .rounded(px(7.0))
            .cursor_pointer()
            .hover(move |s| s.bg(close_hover_bg))
            .on_click(move |_ev: &ClickEvent, window, cx| {
                on_close(window, cx);
            })
            .child(
                Icon::new(IconName::X)
                    .size(px(14.5))
                    .color(theme.fg_secondary),
            ),
    );

    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .w_full()
        .px(px(14.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(left)
        .child(right)
        .into_any_element()
}

pub fn render_cross_agent_needs_you_banner(
    label: SharedString,
    on_jump: SubagentActionFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    div()
        .debug_selector(|| "subagent-sheet-needs-you-banner".to_string())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .w_full()
        .px(px(14.0))
        .py(px(7.0))
        .border_b_1()
        .border_color(blend_hsla(theme.border_subtle, theme.warn, 0.45))
        .bg(theme.warn_soft)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .min_w_0()
                .flex_1()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(13.5))
                        .color(theme.warn),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "subagent.needs_you", label = label)),
                ),
        )
        .child(
            div()
                .debug_selector(|| "subagent-sheet-needs-you-jump".to_string())
                .flex_shrink_0()
                .child(
                    Button::new(
                        "subagent-needs-you-jump",
                        tr!(cx, "subagent.needs_you_jump"),
                    )
                    .size(UiSize::Xs)
                    .primary()
                    .on_click(move |_ev, window, cx| {
                        on_jump(window, cx);
                    }),
                ),
        )
        .into_any_element()
}
