//! Reusable subagent sheet header (parent breadcrumb, switcher trigger, stop & close buttons)
//! and cross-agent `NeedsYou` warning banner.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_base::id::SubagentId;
use nmd_i18n::tr;
use nmd_protocol::chat::SubagentSummary;
use nmd_ui::{
    ActiveTheme, Button, Disableable, Icon, IconButton, IconName, UiSize, blend_hsla, h_between,
    h_stack, tooltip_text,
};

use crate::subagent_card::subagent_status_icon_for;
use crate::utils::{sheet_header_bar, trunc_text};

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
    let hover_bg = theme.bg_control_hover;
    let mut left = h_stack(6.0).min_w_0().flex_1();

    if let Some(parent_id) = props.summary.parent_subagent_id.clone() {
        let parent_label = props
            .all_subagents
            .iter()
            .find(|item| item.subagent_id == parent_id)
            .map(|item| display_subagent_label(item, cx))
            .unwrap_or_else(|| tr!(cx, "subagent.default_label"));

        let parent_selector = parent_id.clone();
        let on_select_parent = handlers.on_select_parent;

        left = left.child(
            h_stack(4.0)
                .id("subagent-sheet-parent-breadcrumb")
                .debug_selector(move || {
                    format!("subagent-sheet-parent:{}", parent_selector.as_str())
                })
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
                .child(div().max_w(px(140.0)).truncate().child(parent_label)),
        );
    }

    let on_toggle_switcher = handlers.on_toggle_switcher;

    left = left.child(
        h_stack(7.0)
            .id("subagent-sheet-switcher-trigger")
            .debug_selector(|| "subagent-sheet-switcher-trigger".to_string())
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
                hover_bg
            } else {
                theme.bg_control
            })
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .tooltip(tooltip_text(tr!(cx, "subagent.switch_agent")))
            .on_click(move |_ev: &ClickEvent, window, cx| on_toggle_switcher(window, cx))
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
                trunc_text(13.0, theme.fg_primary, current_label)
                    .max_w(px(280.0))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(13.0))
                    .color(theme.fg_muted),
            ),
    );

    let mut right = h_stack(6.0).flex_shrink_0();

    if props.summary.status.is_active() && props.summary.can_stop {
        let stop_id = props.active_subagent_id.clone();
        let on_stop = handlers.on_stop;

        let stop_label = if props.stopping {
            tr!(cx, "subagent.stopping")
        } else {
            tr!(cx, "subagent.stop")
        };

        right = right.child(
            Button::new("subagent-sheet-stop", stop_label)
                .debug_selector(|| "subagent-sheet-stop-btn".to_string())
                .size(UiSize::Xs)
                .danger()
                .icon(IconName::Square)
                .disabled(props.stopping)
                .on_click(move |_ev, window, cx| on_stop(stop_id.clone(), window, cx)),
        );
    }

    let on_close = handlers.on_close;

    right = right.child(
        IconButton::new("subagent-sheet-close-btn", IconName::X)
            .debug_selector(|| "subagent-sheet-close-btn".to_string())
            .size(UiSize::Sm)
            .ghost()
            .icon_color(theme.fg_secondary)
            .on_click(move |_ev, window, cx| on_close(window, cx)),
    );

    sheet_header_bar(left, right, theme).into_any_element()
}

pub fn render_cross_agent_needs_you_banner(
    label: SharedString,
    on_jump: SubagentActionFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    h_between()
        .debug_selector(|| "subagent-sheet-needs-you-banner".to_string())
        .gap(px(10.0))
        .w_full()
        .px(px(14.0))
        .py(px(7.0))
        .border_b_1()
        .border_color(blend_hsla(theme.border_subtle, theme.warn, 0.45))
        .bg(theme.warn_soft)
        .child(
            h_stack(7.0)
                .min_w_0()
                .flex_1()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(13.5))
                        .color(theme.warn),
                )
                .child(
                    trunc_text(
                        12.0,
                        theme.fg_primary,
                        tr!(cx, "subagent.needs_you", label = label),
                    )
                    .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(
            Button::new(
                "subagent-needs-you-jump",
                tr!(cx, "subagent.needs_you_jump"),
            )
            .debug_selector(|| "subagent-sheet-needs-you-jump".to_string())
            .size(UiSize::Xs)
            .primary()
            .on_click(move |_ev, window, cx| on_jump(window, cx)),
        )
        .into_any_element()
}
