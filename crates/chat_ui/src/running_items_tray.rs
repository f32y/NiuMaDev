//! Collapsible floating tray displaying currently active subagents and background tasks
//! above the composer, including quick stop/inspect actions and an overflow popover.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, Empty, EventEmitter, FontWeight,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, point, px,
};
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_i18n::tr;
use nmd_protocol::chat::{BackgroundTask, SubagentSummary, ViewSlots};
use nmd_protocol::state::ChatWidthPreference;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, Badge, Button, CollapsibleReveal, DotPulseSpinner,
    EdgeFadeMask, Icon, IconName, OVERLAY_PRIORITY_POPOVER, PopoverMenu, PromptCaretIndicator,
    ScrollArea, ShimmerText, SurfaceRim, UiSize, UiTone, render_rotating_chevron, tooltip_text,
};

use crate::{
    background_task_status_icon, format_background_task_elapsed, format_subagent_elapsed,
    is_background_task_active, subagent_status_icon_for,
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

    let max_width = data.chat_width.max_width_px().map(|w| px(w as f32));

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
            PromptCaretIndicator::new("running-tray-caret")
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
            Button::new("active-subagents-stop", tr!(cx, "subagent.stop"))
                .debug_selector(|| "active-subagents-bar-stop".to_string())
                .size(UiSize::Xs)
                .danger()
                .icon(IconName::Square)
                .on_click(move |_ev, window, cx| {
                    cx.stop_propagation();

                    on_stop(stop_id.clone(), window, cx);
                }),
        );
    }

    if let Some(latest) = data.active_subagents.last() {
        let view_id = latest.subagent_id.clone();
        let on_open = Rc::clone(&handlers.on_open_subagent);

        actions = actions.child(
            Button::new("active-subagents-view", tr!(cx, "subagent.show"))
                .debug_selector(|| "active-subagents-bar-view".to_string())
                .size(UiSize::Xs)
                .ghost()
                .icon(IconName::PanelBottom)
                .on_click(move |_ev, window, cx| {
                    cx.stop_propagation();

                    on_open(view_id.clone(), window, cx);
                }),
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

type BoxedWindowAction = Box<dyn Fn(&mut Window, &mut App)>;

struct RunningItemSpec {
    row_id: SharedString,
    icon: AnyElement,
    label: SharedString,
    mono_label: bool,
    elapsed: Option<SharedString>,
    on_open: BoxedWindowAction,
    stop: Option<(SharedString, BoxedWindowAction)>,
}

fn subagent_row_label(sub: &SubagentSummary, cx: &App) -> SharedString {
    if sub.label.trim().is_empty() {
        tr!(cx, "subagent.default_label")
    } else {
        SharedString::from(sub.label.clone())
    }
}

fn task_row_label(task: &BackgroundTask) -> SharedString {
    SharedString::from(
        task.command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(task.label.as_str())
            .to_string(),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_subagent_spec(
    sub: &SubagentSummary,
    row_prefix: &str,
    icon_prefix: &str,
    attention: &HashSet<SubagentId>,
    now_ms: u64,
    handlers: &RunningItemsTrayHandlers,
    include_stop: bool,
    cx: &App,
) -> RunningItemSpec {
    let theme = cx.theme();
    let id_str = sub.subagent_id.as_str();
    let open_id = sub.subagent_id.clone();
    let on_open = Rc::clone(&handlers.on_open_subagent);

    let stop = (include_stop && sub.can_stop).then(|| {
        let stop_id = sub.subagent_id.clone();
        let on_stop = Rc::clone(&handlers.on_stop_subagent);

        (
            tr!(cx, "subagent.stop"),
            Box::new(move |window: &mut Window, cx: &mut App| on_stop(stop_id.clone(), window, cx))
                as Box<dyn Fn(&mut Window, &mut App)>,
        )
    });

    RunningItemSpec {
        row_id: SharedString::from(format!("{row_prefix}{id_str}")),
        icon: subagent_status_icon_for(
            SharedString::from(format!("{icon_prefix}{id_str}")),
            sub.status,
            attention.contains(&sub.subagent_id),
            false,
            px(12.5),
            theme,
        ),
        label: subagent_row_label(sub, cx),
        mono_label: false,
        elapsed: format_subagent_elapsed(sub, now_ms),
        on_open: Box::new(move |window, cx| on_open(open_id.clone(), window, cx)),
        stop,
    }
}

fn build_task_spec(
    task: &BackgroundTask,
    row_prefix: &str,
    icon_prefix: &str,
    now_ms: u64,
    handlers: &RunningItemsTrayHandlers,
    include_stop: bool,
    cx: &App,
) -> RunningItemSpec {
    let theme = cx.theme();
    let id_str = task.task_id.as_str();
    let open_id = task.task_id.clone();
    let on_open = Rc::clone(&handlers.on_open_background_task);

    let stop = (include_stop && task.can_stop == Some(true)).then(|| {
        let stop_id = task.task_id.clone();
        let on_stop = Rc::clone(&handlers.on_stop_background_task);

        (
            tr!(cx, "background_task.cancel"),
            Box::new(move |window: &mut Window, cx: &mut App| on_stop(stop_id.clone(), window, cx))
                as Box<dyn Fn(&mut Window, &mut App)>,
        )
    });

    RunningItemSpec {
        row_id: SharedString::from(format!("{row_prefix}{id_str}")),
        icon: background_task_status_icon(
            SharedString::from(format!("{icon_prefix}{id_str}")),
            task.status,
            px(13.0),
            theme,
        ),
        label: task_row_label(task),
        mono_label: true,
        elapsed: format_background_task_elapsed(
            task.started_at_ms,
            task.settled_at_ms,
            task.duration_ms,
            task.status,
            now_ms,
        ),
        on_open: Box::new(move |window, cx| on_open(open_id.clone(), window, cx)),
        stop,
    }
}

fn render_item_label(label: SharedString, mono: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let mut el = div()
        .min_w_0()
        .flex_1()
        .truncate()
        .text_color(theme.fg_primary)
        .child(label);

    if mono {
        el = el
            .font_family(theme.mono_font_family.clone())
            .text_size(px(11.5));
    } else {
        el = el.text_size(px(12.0));
    }

    el.into_any_element()
}

fn render_expanded_item_row(spec: RunningItemSpec, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let surface = theme.bg_panel;
    let hover_bg = theme.bg_control;
    let row_group = spec.row_id;

    let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

    if let Some(el) = spec.elapsed {
        right = right.child(
            div()
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(el),
        );
    }

    if let Some((stop_tip, on_stop)) = spec.stop {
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
                .tooltip(tooltip_text(stop_tip))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_stop(window, cx);
                })
                .child(Icon::new(IconName::Square).size(px(11.0)).color(danger)),
        );
    }

    let on_open = spec.on_open;

    div()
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
        .on_click(move |_ev: &ClickEvent, window, cx| on_open(window, cx))
        .child(
            div()
                .relative()
                .flex()
                .items_center()
                .gap(px(7.0))
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .child(spec.icon)
                .child(render_item_label(spec.label, spec.mono_label, cx))
                .child(
                    div()
                        .opacity(0.0)
                        .group_hover(row_group, |s| s.opacity(1.0))
                        .child(EdgeFadeMask::right(surface, px(20.0))),
                ),
        )
        .child(right)
        .into_any_element()
}

fn render_popover_item_row(spec: RunningItemSpec, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control_hover;
    let on_open = spec.on_open;

    let mut row = div()
        .id(spec.row_id)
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
        .on_click(move |_ev: &ClickEvent, window, cx| on_open(window, cx))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .min_w_0()
                .flex_1()
                .child(spec.icon)
                .child(render_item_label(spec.label, spec.mono_label, cx)),
        );

    if let Some(el) = spec.elapsed {
        row = row.child(
            div()
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(el),
        );
    }

    row.into_any_element()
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

    let mut list = ScrollArea::keyed("running-items-tray-list").max_h(px(200.0));

    for sub in active_subagents {
        let spec = build_subagent_spec(
            sub,
            "running-row-sa-",
            "running-row-sa-icon-",
            attention_subagents,
            now_ms,
            handlers,
            true,
            cx,
        );

        list = list.child(render_expanded_item_row(spec, cx));
    }

    for task in active_tasks {
        let spec = build_task_spec(
            task,
            "running-row-bg-",
            "running-row-bg-icon-",
            now_ms,
            handlers,
            true,
            cx,
        );

        list = list.child(render_expanded_item_row(spec, cx));
    }

    div()
        .w_full()
        .border_t_1()
        .border_color(theme.border_subtle)
        .child(list)
        .into_any_element()
}

fn render_popover_section_header(title: SharedString, count: usize, cx: &App) -> AnyElement {
    let theme = cx.theme();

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
                .child(title),
        )
        .child(Badge::new(count.to_string()).tone(UiTone::Accent))
        .into_any_element()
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

    let mut card = ScrollArea::keyed("running-items-popover-card")
        .w(px(320.0))
        .max_h(px(360.0))
        .gap(px(6.0))
        .p(px(8.0));

    if !active_subagents.is_empty() {
        card = card.child(render_popover_section_header(
            tr!(cx, "background_task.subagents_section"),
            active_subagents.len(),
            cx,
        ));

        for sub in active_subagents {
            let spec = build_subagent_spec(
                sub,
                "pop-subagent-",
                "pop-sa-icon-",
                attention_subagents,
                now_ms,
                handlers,
                false,
                cx,
            );

            card = card.child(render_popover_item_row(spec, cx));
        }
    }

    if !active_tasks.is_empty() {
        if !active_subagents.is_empty() {
            card = card.child(div().w_full().h(px(1.0)).bg(theme.border_subtle));
        }

        card = card.child(render_popover_section_header(
            tr!(cx, "background_task.section_title"),
            active_tasks.len(),
            cx,
        ));

        for task in active_tasks {
            let spec = build_task_spec(
                task,
                "pop-bgtask-",
                "pop-bg-icon-",
                now_ms,
                handlers,
                false,
                cx,
            );

            card = card.child(render_popover_item_row(spec, cx));
        }
    }

    card.into_any_element()
}

/// Events emitted by [`RunningItemsTrayView`] when the user inspects or stops a running item.
#[derive(Clone, Debug)]
pub enum RunningItemsTrayEvent {
    OpenSubagent {
        chat_id: ChatId,
        subagent_id: SubagentId,
    },
    StopSubagent {
        chat_id: ChatId,
        subagent_id: SubagentId,
    },
    OpenBackgroundTask {
        chat_id: ChatId,
        task_id: BackgroundTaskId,
    },
    StopBackgroundTask {
        chat_id: ChatId,
        task_id: BackgroundTaskId,
    },
}

/// Redraw-isolated GPUI view hosting the docked running subagents / background tasks tray.
///
/// Owns its own disclosure animation and content fingerprint so subagent operation ticks
/// and tray expand/collapse clicks only repaint the tray instead of the surrounding workspace.
pub struct RunningItemsTrayView {
    chat_id: Option<ChatId>,
    active_subagents: Vec<SubagentSummary>,
    active_tasks: Vec<BackgroundTask>,
    attention_subagents: HashSet<SubagentId>,
    chat_width: ChatWidthPreference,
    main_idle: bool,
    fingerprint: Option<u64>,
    panel_disclosure: AnimatedDisclosureSet,
}

impl EventEmitter<RunningItemsTrayEvent> for RunningItemsTrayView {}

impl RunningItemsTrayView {
    pub fn new(chat_width: ChatWidthPreference) -> Self {
        Self {
            chat_id: None,
            active_subagents: Vec::new(),
            active_tasks: Vec::new(),
            attention_subagents: HashSet::new(),
            chat_width,
            main_idle: true,
            fingerprint: None,
            panel_disclosure: AnimatedDisclosureSet::new(),
        }
    }

    pub fn has_items(&self) -> bool {
        self.chat_id.is_some()
            && (!self.active_subagents.is_empty() || !self.active_tasks.is_empty())
    }

    pub fn set_chat_width(&mut self, chat_width: ChatWidthPreference, cx: &mut Context<Self>) {
        if self.chat_width == chat_width {
            return;
        }

        self.chat_width = chat_width;

        if self.fingerprint.is_some() {
            cx.notify();
        }
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.fingerprint.is_none() && self.chat_id.is_none() {
            return;
        }

        self.chat_id = None;

        self.active_subagents.clear();
        self.active_tasks.clear();
        self.attention_subagents.clear();

        self.main_idle = true;
        self.fingerprint = None;

        cx.notify();
    }

    /// Synchronizes the tray from the active chat's [`ViewSlots`], skipping redraws when
    /// the tray fingerprint and chat width are unchanged.
    pub fn sync_from_slots(
        &mut self,
        chat_id: &ChatId,
        slots: &ViewSlots,
        subagents_docked: bool,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) {
        let next_fp = running_tray_fingerprint(slots, subagents_docked);
        let width_changed = self.chat_width != chat_width;
        let chat_changed = self.chat_id.as_ref() != Some(chat_id);

        if next_fp == self.fingerprint && !chat_changed && (!width_changed || next_fp.is_none()) {
            self.chat_width = chat_width;

            return;
        }

        let was_empty = self.fingerprint.is_none();

        self.chat_width = chat_width;
        self.fingerprint = next_fp;

        if next_fp.is_none() {
            self.chat_id = Some(chat_id.clone());

            self.active_subagents.clear();
            self.active_tasks.clear();
            self.attention_subagents.clear();

            self.main_idle = !slots.phase.is_working();

            if !was_empty {
                cx.notify();
            }

            return;
        }

        self.chat_id = Some(chat_id.clone());

        self.active_subagents = if subagents_docked {
            slots
                .subagents
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|item| item.status.is_active())
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        self.active_tasks = slots
            .background_tasks
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter(|task| is_background_task_active(task.status))
            .cloned()
            .collect();

        self.attention_subagents = slots
            .pending_permissions
            .iter()
            .filter_map(|p| p.subagent_id.clone())
            .chain(
                slots
                    .pending_questions
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .filter(|q| q.blocks_turn())
                    .filter_map(|q| q.subagent_id.clone()),
            )
            .collect();

        self.main_idle = !slots.phase.is_working();

        cx.notify();
    }

    fn toggle_panel(&mut self, cx: &mut Context<Self>) {
        let key = SharedString::new_static("running-items-panel");

        self.panel_disclosure.toggle(
            key,
            |this: &mut Self| &mut this.panel_disclosure,
            |_this, _key, _cx| {},
            cx,
        );

        cx.notify();
    }
}

impl Render for RunningItemsTrayView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(chat_id) = self.chat_id.clone() else {
            return Empty.into_any_element();
        };

        if self.active_subagents.is_empty() && self.active_tasks.is_empty() {
            return Empty.into_any_element();
        }

        let panel_key = SharedString::new_static("running-items-panel");
        let entity_toggle = cx.entity().clone();
        let entity_open_sa = cx.entity().clone();
        let entity_stop_sa = cx.entity().clone();
        let entity_open_bg = cx.entity().clone();
        let entity_stop_bg = cx.entity().clone();
        let chat_open_sa = chat_id.clone();
        let chat_stop_sa = chat_id.clone();
        let chat_open_bg = chat_id.clone();
        let chat_stop_bg = chat_id;

        let now_ms = nmd_base::now_ms();

        render_running_items_tray(
            RunningItemsTrayData {
                active_subagents: &self.active_subagents,
                active_tasks: &self.active_tasks,
                attention_subagents: &self.attention_subagents,
                chat_width: self.chat_width,
                main_idle: self.main_idle,
                panel_open: self.panel_disclosure.is_open(&panel_key),
                panel_mounted: self.panel_disclosure.is_mounted(&panel_key),
                panel_initial_open: self.panel_disclosure.initial_open(&panel_key),
                now_ms,
            },
            RunningItemsTrayHandlers {
                on_toggle_panel: Rc::new(move |_window, cx| {
                    entity_toggle.update(cx, |this, cx| this.toggle_panel(cx));
                }),
                on_open_subagent: Rc::new(move |subagent_id, _window, cx| {
                    let chat_id = chat_open_sa.clone();

                    entity_open_sa.update(cx, |_this, cx| {
                        cx.emit(RunningItemsTrayEvent::OpenSubagent {
                            chat_id,
                            subagent_id,
                        });
                    });
                }),
                on_stop_subagent: Rc::new(move |subagent_id, _window, cx| {
                    let chat_id = chat_stop_sa.clone();

                    entity_stop_sa.update(cx, |_this, cx| {
                        cx.emit(RunningItemsTrayEvent::StopSubagent {
                            chat_id,
                            subagent_id,
                        });
                    });
                }),
                on_open_background_task: Rc::new(move |task_id, _window, cx| {
                    let chat_id = chat_open_bg.clone();

                    entity_open_bg.update(cx, |_this, cx| {
                        cx.emit(RunningItemsTrayEvent::OpenBackgroundTask { chat_id, task_id });
                    });
                }),
                on_stop_background_task: Rc::new(move |task_id, _window, cx| {
                    let chat_id = chat_stop_bg.clone();

                    entity_stop_bg.update(cx, |_this, cx| {
                        cx.emit(RunningItemsTrayEvent::StopBackgroundTask { chat_id, task_id });
                    });
                }),
            },
            cx,
        )
    }
}

/// Computes a lightweight fingerprint of the docked `RunningItemsTray` state, returning `None`
/// when the tray is hidden.
pub fn running_tray_fingerprint(slots: &ViewSlots, subagents_docked: bool) -> Option<u64> {
    let subagents = slots.subagents.as_deref().unwrap_or(&[]);
    let tasks = slots.background_tasks.as_deref().unwrap_or(&[]);

    let has_active_subagents = subagents_docked && subagents.iter().any(|s| s.status.is_active());
    let has_active_tasks = tasks.iter().any(|t| is_background_task_active(t.status));

    if !has_active_subagents && !has_active_tasks {
        return None;
    }

    let mut hasher = DefaultHasher::new();

    let main_idle = !slots.phase.is_working();

    main_idle.hash(&mut hasher);
    subagents_docked.hash(&mut hasher);

    if has_active_subagents {
        for s in subagents.iter().filter(|s| s.status.is_active()) {
            s.subagent_id.hash(&mut hasher);
            s.label.hash(&mut hasher);
            s.agent_type.hash(&mut hasher);

            if let Some(op) = &s.current_operation {
                op.tool_name.hash(&mut hasher);
                op.summary.hash(&mut hasher);
            }

            s.status.hash(&mut hasher);
        }
    }

    if has_active_tasks {
        for t in tasks.iter().filter(|t| is_background_task_active(t.status)) {
            t.task_id.hash(&mut hasher);
            t.label.hash(&mut hasher);
            t.command.hash(&mut hasher);
            t.status.hash(&mut hasher);
        }
    }

    for p in &slots.pending_permissions {
        p.subagent_id.hash(&mut hasher);
    }

    for q in slots
        .pending_questions
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|q| q.blocks_turn())
    {
        q.subagent_id.hash(&mut hasher);
    }

    Some(hasher.finish())
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{
        QuestionPrompt, QuestionPromptDeliveryMode, QuestionPromptSource, SubagentStatus,
        SubagentSummary,
    };

    use super::*;

    #[test]
    fn running_tray_fingerprint_ignores_async_questions_but_tracks_blocking_questions() {
        let subagent_id = SubagentId::from("sa-1");

        let subagent = SubagentSummary {
            subagent_id: subagent_id.clone(),
            parent_subagent_id: None,
            turn: 1,
            label: "Worker".into(),
            agent_type: None,
            model: None,
            effort: None,
            status: SubagentStatus::Running,
            started_at_ms: 1,
            settled_at_ms: None,
            tokens: None,
            tool_count: None,
            current_operation: None,
            last_message: None,
            error: None,
            is_background: false,
            can_stop: false,
            has_transcript: true,
        };

        let mut slots = ViewSlots {
            subagents: Some(vec![subagent]),
            ..ViewSlots::default()
        };

        let baseline = running_tray_fingerprint(&slots, true);

        let async_q = QuestionPrompt {
            question_request_id: "async-1".into(),
            source: QuestionPromptSource::AsyncMessage,
            delivery_mode: QuestionPromptDeliveryMode::Async,
            source_message_id: Some("msg-1".into()),
            tool_call_id: None,
            message: None,
            questions: Vec::new(),
            subagent_id: Some(subagent_id),
            subagent_label: Some("Worker".into()),
        };

        slots.pending_questions = Some(vec![async_q.clone()]);

        assert_eq!(running_tray_fingerprint(&slots, true), baseline);

        let blocking_q = QuestionPrompt {
            question_request_id: "rpc-1".into(),
            source: QuestionPromptSource::ElicitationForm,
            delivery_mode: QuestionPromptDeliveryMode::Optional,
            source_message_id: None,
            ..async_q
        };

        slots.pending_questions = Some(vec![blocking_q]);

        assert_ne!(running_tray_fingerprint(&slots, true), baseline);
    }
}
