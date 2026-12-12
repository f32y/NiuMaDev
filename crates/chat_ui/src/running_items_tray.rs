//! Collapsible floating tray displaying currently active subagents and background tasks
//! above the composer, including quick stop/inspect actions and an overflow popover.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, point, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{BackgroundTask, SubagentSummary};
use nmd_protocol::id::{BackgroundTaskId, SubagentId};
use nmd_protocol::state::{CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference};
use nmd_ui::{
    ActiveTheme, Badge, Button, CollapsibleReveal, DotPulseSpinner, EdgeFadeMask, Icon, IconName,
    OVERLAY_PRIORITY_POPOVER, PopoverMenu, ShimmerText, SurfaceRim, TerminalCaretIndicator, UiSize,
    UiTone, render_rotating_chevron, tooltip_text,
};

use crate::{
    background_task_status_icon, format_background_task_elapsed, format_subagent_elapsed,
    subagent_status_icon_for,
};

pub type TrayToggleHandler = Rc<dyn Fn(&mut Window, &mut App)>;
pub type TraySubagentHandler = Rc<dyn Fn(SubagentId, &mut Window, &mut App)>;
pub type TrayBackgroundTaskHandler = Rc<dyn Fn(BackgroundTaskId, &mut Window, &mut App)>;

/// Display data for [`render_running_items_tray`].
pub struct RunningItemsTrayData<'a> {
    pub active_subagents: &'a [SubagentSummary],
    pub active_tasks: &'a [BackgroundTask],
    pub attention_subagents: &'a HashSet<SubagentId>,
    pub chat_width: ChatWidthPreference,
    pub main_idle: bool,
    pub panel_open: bool,
    pub panel_mounted: bool,
    pub panel_initial_open: bool,
    pub now_ms: u64,
}

/// Callback handlers wired into [`render_running_items_tray`].
#[derive(Clone)]
pub struct RunningItemsTrayHandlers {
    pub on_toggle_panel: TrayToggleHandler,
    pub on_open_subagent: TraySubagentHandler,
    pub on_stop_subagent: TraySubagentHandler,
    pub on_open_background_task: TrayBackgroundTaskHandler,
    pub on_stop_background_task: TrayBackgroundTaskHandler,
}

/// Renders the collapsible running-items tray (and optional overflow popover when the main
/// agent is idle with multiple active items).
pub fn render_running_items_tray(
    data: RunningItemsTrayData<'_>,
    handlers: RunningItemsTrayHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let total = data.active_subagents.len() + data.active_tasks.len();

    if total == 0 {
        return div().into_any_element();
    }

    let max_width = match data.chat_width {
        ChatWidthPreference::Comfortable => Some(px(CHAT_WIDTH_COMFORTABLE_PX as f32)),
        ChatWidthPreference::Wide => Some(px(CHAT_WIDTH_WIDE_PX as f32)),
        ChatWidthPreference::Full => None,
    };

    let summary_label = if !data.active_subagents.is_empty() && !data.active_tasks.is_empty() {
        tr!(
            cx,
            "background_task.mixed_running",
            subagents = data.active_subagents.len(),
            tasks = data.active_tasks.len()
        )
    } else if !data.active_subagents.is_empty() {
        if data.active_subagents.len() == 1 {
            tr!(cx, "subagent.active_bar_single")
        } else {
            tr!(
                cx,
                "subagent.active_bar_multiple",
                count = data.active_subagents.len()
            )
        }
    } else if data.active_tasks.len() == 1 {
        tr!(cx, "background_task.running_single")
    } else {
        tr!(
            cx,
            "background_task.running_multiple",
            count = data.active_tasks.len()
        )
    };

    let leading_icon: AnyElement =
        if data.active_subagents.is_empty() && !data.active_tasks.is_empty() {
            TerminalCaretIndicator::new("running-tray-caret")
                .size(px(14.0))
                .color(theme.accent)
                .into_any_element()
        } else {
            DotPulseSpinner::new("running-tray-dots")
                .size(px(13.5))
                .color(theme.accent)
                .into_any_element()
        };

    let latest_detail = if let Some(latest) = data.active_subagents.last() {
        let mut text = if latest.label.trim().is_empty() {
            tr!(cx, "subagent.default_label").to_string()
        } else {
            latest.label.clone()
        };

        if let Some(op) = &latest.current_operation {
            let op_text = op
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(op.tool_name.as_str());

            if !op_text.is_empty() {
                text.push_str(": ");
                text.push_str(op_text);
            }
        }

        text
    } else if let Some(task) = data.active_tasks.last() {
        task.command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(task.label.as_str())
            .to_string()
    } else {
        String::new()
    };

    // Right-side quick actions (preserving legacy debug selectors for existing subagent bar tests).
    let mut actions = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .flex_shrink_0()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    if data.active_subagents.len() == 1
        && data.active_tasks.is_empty()
        && let Some(latest) = data.active_subagents.first()
        && latest.can_stop
    {
        let stop_id = latest.subagent_id.clone();
        let on_stop = Rc::clone(&handlers.on_stop_subagent);

        actions = actions.child(
            div()
                .debug_selector(|| "active-subagents-bar-stop".to_string())
                .child(
                    Button::new("active-subagents-stop", tr!(cx, "subagent.stop"))
                        .size(UiSize::Xs)
                        .danger()
                        .icon(IconName::Square)
                        .on_click(move |_ev, window, cx| {
                            cx.stop_propagation();
                            on_stop(stop_id.clone(), window, cx);
                        }),
                ),
        );
    }

    if let Some(latest) = data.active_subagents.last() {
        let view_id = latest.subagent_id.clone();
        let on_open = Rc::clone(&handlers.on_open_subagent);

        actions = actions.child(
            div()
                .debug_selector(|| "active-subagents-bar-view".to_string())
                .child(
                    Button::new("active-subagents-view", tr!(cx, "subagent.show"))
                        .size(UiSize::Xs)
                        .ghost()
                        .icon(IconName::PanelBottom)
                        .on_click(move |_ev, window, cx| {
                            cx.stop_propagation();
                            on_open(view_id.clone(), window, cx);
                        }),
                ),
        );
    } else if let Some(task) = data.active_tasks.last() {
        let view_task = task.task_id.clone();
        let on_open = Rc::clone(&handlers.on_open_background_task);

        actions = actions.child(
            Button::new(
                "active-bg-task-view",
                tr!(cx, "background_task.view_output"),
            )
            .size(UiSize::Xs)
            .ghost()
            .icon(IconName::Terminal)
            .on_click(move |_ev, window, cx| {
                cx.stop_propagation();
                on_open(view_task.clone(), window, cx);
            }),
        );
    }

    // Bottom Idle Shimmer Popover (`w-80` grouped popover trigger when multiple items and idle).
    if data.main_idle && total > 1 {
        let pop_subs = data.active_subagents.to_vec();
        let pop_tasks = data.active_tasks.to_vec();
        let pop_attention = data.attention_subagents.clone();
        let pop_handlers = handlers.clone();
        let now = data.now_ms;

        actions = actions.child(
            PopoverMenu::new("running-items-popover")
                .attach(Anchor::BottomRight)
                .anchor(Anchor::TopRight)
                .offset(point(px(0.0), px(-6.0)))
                .priority(OVERLAY_PRIORITY_POPOVER)
                .trigger_with_open(move |open, _window, cx| {
                    let theme = cx.theme();
                    let hover_bg = theme.bg_control_hover;

                    div()
                        .id("running-items-popover-trigger")
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .h(px(24.0))
                        .px(px(8.0))
                        .rounded_full()
                        .bg(if open {
                            theme.bg_control_hover
                        } else {
                            theme.bg_control
                        })
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_secondary)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .child(tr!(
                            cx,
                            "background_task.running_items_title",
                            count = total
                        ))
                        .child(
                            Icon::new(IconName::ChevronUp)
                                .size(px(11.5))
                                .color(theme.fg_muted),
                        )
                })
                .content_with_debug_selector("running-items-popover-card", move |_window, cx| {
                    render_running_items_popover_content(
                        &pop_subs,
                        &pop_tasks,
                        &pop_attention,
                        now,
                        &pop_handlers,
                        cx,
                    )
                }),
        );
    }

    actions = actions.child(render_rotating_chevron(
        "running-panel-chevron",
        data.panel_open,
        px(12.5),
        theme.fg_muted,
    ));

    let title_node: AnyElement = if data.main_idle {
        ShimmerText::new("running-tray-shimmer", summary_label)
            .active(true)
            .font_size(px(12.0))
            .font_weight(FontWeight::SEMIBOLD)
            .colors(theme.fg_secondary, theme.fg_primary)
            .into_any_element()
    } else {
        div()
            .flex_shrink_0()
            .text_size(px(12.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.fg_primary)
            .child(summary_label)
            .into_any_element()
    };

    let hover_bg = theme.bg_control;
    let on_toggle = Rc::clone(&handlers.on_toggle_panel);

    let header = div()
        .id("running-items-header")
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .w_full()
        .px(px(12.0))
        .py(px(6.5))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_ev: &ClickEvent, window, cx| {
            on_toggle(window, cx);
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .min_w_0()
                .flex_1()
                .child(leading_icon)
                .child(title_node)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(latest_detail),
                ),
        )
        .child(actions);

    let mut bar = div()
        .debug_selector(|| "active-subagents-bar".to_string())
        .relative()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(12.0))
        .border_1()
        .border_color(if !data.attention_subagents.is_empty() {
            theme.warn.opacity(0.45)
        } else {
            theme.accent_border
        })
        .bg(theme.bg_panel)
        .shadow(theme.shadow_card.clone())
        .overflow_hidden()
        .child(SurfaceRim::inset_hairline(px(12.0), theme.surface_hairline))
        .child(header);

    if data.panel_mounted {
        let list_body = render_running_items_expanded_list(
            data.active_subagents,
            data.active_tasks,
            data.attention_subagents,
            data.now_ms,
            &handlers,
            cx,
        );

        bar = bar.child(
            CollapsibleReveal::new("running-items-reveal", data.panel_open, list_body)
                .initial_open(data.panel_initial_open),
        );
    }

    if let Some(width) = max_width {
        bar = bar.max_w(width);
    }

    div()
        .flex()
        .justify_center()
        .w_full()
        .px(px(24.0))
        .pt(px(4.0))
        .child(bar)
        .into_any_element()
}

fn render_running_items_expanded_list(
    active_subagents: &[SubagentSummary],
    active_tasks: &[BackgroundTask],
    attention_subagents: &HashSet<SubagentId>,
    now_ms: u64,
    handlers: &RunningItemsTrayHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = theme.bg_panel;
    let hover_bg = theme.bg_control;

    let mut list = div()
        .id("running-items-tray-list")
        .flex()
        .flex_col()
        .w_full()
        .max_h(px(200.0))
        .overflow_y_scroll()
        .border_t_1()
        .border_color(theme.border_subtle);

    for sub in active_subagents {
        let needs_attention = attention_subagents.contains(&sub.subagent_id);
        let row_group = SharedString::from(format!("running-row-sa-{}", sub.subagent_id.as_str()));

        let label = if sub.label.trim().is_empty() {
            tr!(cx, "subagent.default_label")
        } else {
            SharedString::from(sub.label.clone())
        };

        let elapsed = format_subagent_elapsed(sub, now_ms);
        let open_id = sub.subagent_id.clone();
        let on_open = Rc::clone(&handlers.on_open_subagent);

        let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        if let Some(el) = elapsed {
            right = right.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(el),
            );
        }

        if sub.can_stop {
            let stop_id = sub.subagent_id.clone();
            let on_stop = Rc::clone(&handlers.on_stop_subagent);
            let danger = theme.danger;
            let danger_soft = theme.danger_soft;

            right = right.child(
                div()
                    .id(SharedString::from(format!("{row_group}-stop")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .opacity(0.0)
                    .group_hover(row_group.clone(), |s| s.opacity(1.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(danger_soft))
                    .tooltip(tooltip_text(tr!(cx, "subagent.stop")))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        on_stop(stop_id.clone(), window, cx);
                    })
                    .child(Icon::new(IconName::Square).size(px(11.0)).color(danger)),
            );
        }

        let row = div()
            .id(SharedString::from(format!("{row_group}-btn")))
            .group(row_group.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .px(px(12.0))
            .py(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(move |_ev: &ClickEvent, window, cx| {
                on_open(open_id.clone(), window, cx);
            })
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(subagent_status_icon_for(
                        SharedString::from(format!("{row_group}-icon")),
                        sub.status,
                        needs_attention,
                        false,
                        px(12.5),
                        theme,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.0))
                            .text_color(theme.fg_primary)
                            .child(label),
                    )
                    .child(
                        div()
                            .opacity(0.0)
                            .group_hover(row_group, |s| s.opacity(1.0))
                            .child(EdgeFadeMask::right(surface, px(20.0))),
                    ),
            )
            .child(right);

        list = list.child(row);
    }

    for task in active_tasks {
        let row_group = SharedString::from(format!("running-row-bg-{}", task.task_id.as_str()));

        let label = task
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(task.label.as_str())
            .to_string();

        let elapsed = format_background_task_elapsed(
            task.started_at_ms,
            task.settled_at_ms,
            task.duration_ms,
            task.status,
            now_ms,
        );

        let open_task = task.task_id.clone();
        let on_open = Rc::clone(&handlers.on_open_background_task);

        let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        if let Some(el) = elapsed {
            right = right.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(el),
            );
        }

        if task.can_stop == Some(true) {
            let stop_task = task.task_id.clone();
            let on_stop = Rc::clone(&handlers.on_stop_background_task);
            let danger = theme.danger;
            let danger_soft = theme.danger_soft;

            right = right.child(
                div()
                    .id(SharedString::from(format!("{row_group}-stop")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .opacity(0.0)
                    .group_hover(row_group.clone(), |s| s.opacity(1.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(danger_soft))
                    .tooltip(tooltip_text(tr!(cx, "background_task.cancel")))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        on_stop(stop_task.clone(), window, cx);
                    })
                    .child(Icon::new(IconName::Square).size(px(11.0)).color(danger)),
            );
        }

        let row = div()
            .id(SharedString::from(format!("{row_group}-btn")))
            .group(row_group.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .px(px(12.0))
            .py(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(move |_ev: &ClickEvent, window, cx| {
                on_open(open_task.clone(), window, cx);
            })
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(background_task_status_icon(
                        SharedString::from(format!("{row_group}-icon")),
                        task.status,
                        px(13.0),
                        theme,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.5))
                            .text_color(theme.fg_primary)
                            .child(label),
                    )
                    .child(
                        div()
                            .opacity(0.0)
                            .group_hover(row_group, |s| s.opacity(1.0))
                            .child(EdgeFadeMask::right(surface, px(20.0))),
                    ),
            )
            .child(right);

        list = list.child(row);
    }

    list.into_any_element()
}

fn render_running_items_popover_content(
    active_subagents: &[SubagentSummary],
    active_tasks: &[BackgroundTask],
    attention_subagents: &HashSet<SubagentId>,
    now_ms: u64,
    handlers: &RunningItemsTrayHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control_hover;

    let mut card = div()
        .id("running-items-popover-card")
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w(px(320.0))
        .max_h(px(360.0))
        .overflow_y_scroll()
        .p(px(8.0));

    if !active_subagents.is_empty() {
        card = card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(6.0))
                .py(px(2.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "background_task.subagents_section")),
                )
                .child(Badge::new(active_subagents.len().to_string()).tone(UiTone::Accent)),
        );

        for sub in active_subagents {
            let needs_attention = attention_subagents.contains(&sub.subagent_id);

            let label = if sub.label.trim().is_empty() {
                tr!(cx, "subagent.default_label")
            } else {
                SharedString::from(sub.label.clone())
            };

            let elapsed = format_subagent_elapsed(sub, now_ms);
            let open_id = sub.subagent_id.clone();
            let on_open = Rc::clone(&handlers.on_open_subagent);

            let mut row = div()
                .id(SharedString::from(format!(
                    "pop-subagent-{}",
                    sub.subagent_id.as_str()
                )))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    on_open(open_id.clone(), window, cx);
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .min_w_0()
                        .flex_1()
                        .child(subagent_status_icon_for(
                            SharedString::from(format!("pop-sa-icon-{}", sub.subagent_id.as_str())),
                            sub.status,
                            needs_attention,
                            false,
                            px(12.5),
                            theme,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.0))
                                .text_color(theme.fg_primary)
                                .child(label),
                        ),
                );

            if let Some(el) = elapsed {
                row = row.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(el),
                );
            }

            card = card.child(row);
        }
    }

    if !active_tasks.is_empty() {
        if !active_subagents.is_empty() {
            card = card.child(div().w_full().h(px(1.0)).bg(theme.border_subtle));
        }

        card = card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(6.0))
                .py(px(2.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "background_task.section_title")),
                )
                .child(Badge::new(active_tasks.len().to_string()).tone(UiTone::Accent)),
        );

        for task in active_tasks {
            let label = task
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(task.label.as_str())
                .to_string();

            let elapsed = format_background_task_elapsed(
                task.started_at_ms,
                task.settled_at_ms,
                task.duration_ms,
                task.status,
                now_ms,
            );

            let open_task = task.task_id.clone();
            let on_open = Rc::clone(&handlers.on_open_background_task);

            let mut row = div()
                .id(SharedString::from(format!(
                    "pop-bgtask-{}",
                    task.task_id.as_str()
                )))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    on_open(open_task.clone(), window, cx);
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .min_w_0()
                        .flex_1()
                        .child(background_task_status_icon(
                            SharedString::from(format!("pop-bg-icon-{}", task.task_id.as_str())),
                            task.status,
                            px(13.0),
                            theme,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(11.5))
                                .text_color(theme.fg_primary)
                                .child(label),
                        ),
                );

            if let Some(el) = elapsed {
                row = row.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(el),
                );
            }

            card = card.child(row);
        }
    }

    card.into_any_element()
}
