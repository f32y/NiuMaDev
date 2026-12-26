//! Collapsible floating tray displaying currently active subagents and background tasks
//! above the composer, including quick stop/inspect actions and an overflow popover.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, Empty, Entity, EventEmitter, FontWeight,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, point, px,
};
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_i18n::tr;
use nmd_protocol::chat::{BackgroundTask, SubagentSummary, ViewSlots};
use nmd_protocol::state::ChatWidthPreference;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, CollapsibleReveal, Divider, DotPulseSpinner, EdgeFadeMask,
    Icon, IconName, OVERLAY_PRIORITY_POPOVER, PopoverMenu, PromptCaretIndicator, ScrollArea,
    ShimmerText, StyledExt, UiSize, UiTone, h_between_gap, h_stack, render_rotating_chevron,
    shrink0_text, text_el,
};

use crate::subagent_card::format_operation_text;
use crate::subagent_header::display_subagent_label;
use crate::utils::{card_shell, hover_stop_action_btn, section_count_header, stop_prop_button};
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

    let summary_label = match (data.active_subagents.len(), data.active_tasks.len()) {
        (subs, tasks) if subs > 0 && tasks > 0 => tr!(
            cx,
            "background_task.mixed_running",
            subagents = subs,
            tasks = tasks
        ),
        (1, 0) => tr!(cx, "subagent.active_bar_single"),
        (subs, 0) => tr!(cx, "subagent.active_bar_multiple", count = subs),
        (0, 1) => tr!(cx, "background_task.running_single"),
        (0, tasks) => tr!(cx, "background_task.running_multiple", count = tasks),
        _ => unreachable!(),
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
        let mut text = display_subagent_label(latest, cx).to_string();

        if let Some(op) = &latest.current_operation {
            let op_text = format_operation_text(op);
            if !op_text.is_empty() {
                text.push_str(": ");
                text.push_str(op_text);
            }
        }

        text
    } else if let Some(task) = data.active_tasks.last() {
        task_row_label(task).to_string()
    } else {
        String::new()
    };

    let mut actions = h_stack(6.0)
        .flex_shrink_0()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    if data.active_subagents.len() == 1
        && data.active_tasks.is_empty()
        && let Some(latest) = data.active_subagents.first()
        && latest.can_stop
    {
        actions = actions.child(
            stop_prop_button(
                "active-subagents-stop",
                tr!(cx, "subagent.stop"),
                bind_tray_id(&latest.subagent_id, &handlers.on_stop_subagent),
            )
            .debug_selector(|| "active-subagents-bar-stop".to_string())
            .size(UiSize::Xs)
            .danger()
            .icon(IconName::Square),
        );
    }

    if let Some(latest) = data.active_subagents.last() {
        actions = actions.child(
            stop_prop_button(
                "active-subagents-view",
                tr!(cx, "subagent.show"),
                bind_tray_id(&latest.subagent_id, &handlers.on_open_subagent),
            )
            .debug_selector(|| "active-subagents-bar-view".to_string())
            .size(UiSize::Xs)
            .ghost()
            .icon(IconName::PanelBottom),
        );
    } else if let Some(task) = data.active_tasks.last() {
        actions = actions.child(
            stop_prop_button(
                "active-bg-task-view",
                tr!(cx, "background_task.view_output"),
                bind_tray_id(&task.task_id, &handlers.on_open_background_task),
            )
            .size(UiSize::Xs)
            .ghost()
            .icon(IconName::Terminal),
        );
    }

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

                    h_stack(4.0)
                        .id("running-items-popover-trigger")
                        .h(px(24.0))
                        .px(px(8.0))
                        .rounded_full()
                        .bg(if open { hover_bg } else { theme.bg_control })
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
        shrink0_text(12.0, theme.fg_primary, summary_label)
            .font_weight(FontWeight::SEMIBOLD)
            .into_any_element()
    };

    let hover_bg = theme.bg_control;
    let on_toggle = Rc::clone(&handlers.on_toggle_panel);

    let header = h_between_gap(10.0)
        .id("running-items-header")
        .w_full()
        .pad_xy(12.0, 6.5)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_ev: &ClickEvent, window, cx| on_toggle(window, cx))
        .child(
            h_stack(7.0)
                .flex_min_w_0()
                .child(leading_icon)
                .child(title_node)
                .child(text_el(12.0, theme.fg_muted, latest_detail).ellipsis()),
        )
        .child(actions);

    let border = if !data.attention_subagents.is_empty() {
        theme.warn.opacity(0.45)
    } else {
        theme.accent_border
    };

    let mut bar = card_shell(12.0, border, theme.bg_panel, theme)
        .debug_selector(|| "active-subagents-bar".to_string())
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

    if let Some(width) = data.chat_width.max_width_px() {
        bar = bar.max_w(px(width as f32));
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

type IdActionHandler<Id> = Rc<dyn Fn(Id, &mut Window, &mut App)>;

fn bind_tray_id<Id: Clone + 'static>(id: &Id, handler: &IdActionHandler<Id>) -> BoxedWindowAction {
    let id = id.clone();
    let handler = Rc::clone(handler);
    Box::new(move |window, cx| handler(id.clone(), window, cx))
}

struct RunningItemSpec {
    row_id: SharedString,
    icon: AnyElement,
    label: SharedString,
    mono_label: bool,
    elapsed: Option<SharedString>,
    on_open: BoxedWindowAction,
    stop: Option<(SharedString, BoxedWindowAction)>,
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

fn build_subagent_spec(
    sub: &SubagentSummary,
    expanded: bool,
    attention: &HashSet<SubagentId>,
    now_ms: u64,
    handlers: &RunningItemsTrayHandlers,
    cx: &App,
) -> RunningItemSpec {
    let (row_prefix, icon_prefix) = if expanded {
        ("running-row-sa-", "running-row-sa-icon-")
    } else {
        ("pop-subagent-", "pop-sa-icon-")
    };

    let id_str = sub.subagent_id.as_str();

    RunningItemSpec {
        row_id: SharedString::from(format!("{row_prefix}{id_str}")),
        icon: subagent_status_icon_for(
            SharedString::from(format!("{icon_prefix}{id_str}")),
            sub.status,
            attention.contains(&sub.subagent_id),
            false,
            px(12.5),
            cx.theme(),
        ),
        label: display_subagent_label(sub, cx),
        mono_label: false,
        elapsed: format_subagent_elapsed(sub, now_ms),
        on_open: bind_tray_id(&sub.subagent_id, &handlers.on_open_subagent),
        stop: (expanded && sub.can_stop).then(|| {
            (
                tr!(cx, "subagent.stop"),
                bind_tray_id(&sub.subagent_id, &handlers.on_stop_subagent),
            )
        }),
    }
}

fn build_task_spec(
    task: &BackgroundTask,
    expanded: bool,
    now_ms: u64,
    handlers: &RunningItemsTrayHandlers,
    cx: &App,
) -> RunningItemSpec {
    let (row_prefix, icon_prefix) = if expanded {
        ("running-row-bg-", "running-row-bg-icon-")
    } else {
        ("pop-bgtask-", "pop-bg-icon-")
    };

    let id_str = task.task_id.as_str();

    RunningItemSpec {
        row_id: SharedString::from(format!("{row_prefix}{id_str}")),
        icon: background_task_status_icon(
            SharedString::from(format!("{icon_prefix}{id_str}")),
            task.status,
            px(13.0),
            cx.theme(),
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
        on_open: bind_tray_id(&task.task_id, &handlers.on_open_background_task),
        stop: (expanded && task.can_stop == Some(true)).then(|| {
            (
                tr!(cx, "background_task.cancel"),
                bind_tray_id(&task.task_id, &handlers.on_stop_background_task),
            )
        }),
    }
}

fn render_item_label(label: SharedString, mono: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut el = div().ellipsis().text_color(theme.fg_primary).child(label);

    if mono {
        el = el
            .font_family(theme.mono_font_family.clone())
            .text_size(px(11.5));
    } else {
        el = el.text_size(px(12.0));
    }

    el.into_any_element()
}

fn render_tray_item_row(spec: RunningItemSpec, expanded_style: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let hover_bg = if expanded_style {
        theme.bg_control
    } else {
        theme.bg_control_hover
    };

    let row_group = spec.row_id;
    let on_open = spec.on_open;

    let mut left = h_stack(7.0)
        .flex_min_w_0()
        .child(spec.icon)
        .child(render_item_label(spec.label, spec.mono_label, cx));

    if expanded_style {
        let surface = theme.bg_panel;

        left = left.relative().overflow_hidden().child(
            div()
                .opacity(0.0)
                .group_hover(row_group.clone(), |s| s.opacity(1.0))
                .child(EdgeFadeMask::right(surface, px(20.0))),
        );
    }

    let mut right = h_stack(6.0).flex_shrink_0();

    if let Some(el) = spec.elapsed {
        right = right.child(text_el(11.0, theme.fg_muted, el));
    }

    if expanded_style && let Some((stop_tip, on_stop)) = spec.stop {
        right = right.child(hover_stop_action_btn(
            SharedString::from(format!("{row_group}-stop")),
            None,
            row_group.clone(),
            22.0,
            11.0,
            6.0,
            stop_tip,
            theme,
            on_stop,
        ));
    }

    let row_id = if expanded_style {
        SharedString::from(format!("{row_group}-btn"))
    } else {
        row_group.clone()
    };

    let mut row = h_between_gap(8.0)
        .id(row_id)
        .w_full()
        .pad_xy(if expanded_style { 12.0 } else { 8.0 }, 6.0)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_ev: &ClickEvent, window, cx| on_open(window, cx))
        .child(left)
        .child(right);

    if expanded_style {
        row = row.group(row_group);
    } else {
        row = row.rounded(px(8.0));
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
    let mut list = ScrollArea::keyed("running-items-tray-list").max_h(px(200.0));

    for sub in active_subagents {
        let spec = build_subagent_spec(sub, true, attention_subagents, now_ms, handlers, cx);
        list = list.child(render_tray_item_row(spec, true, cx));
    }

    for task in active_tasks {
        let spec = build_task_spec(task, true, now_ms, handlers, cx);
        list = list.child(render_tray_item_row(spec, true, cx));
    }

    div()
        .w_full()
        .border_t_1()
        .border_color(cx.theme().border_subtle)
        .child(list)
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
        card = card.child(section_count_header(
            tr!(cx, "background_task.subagents_section"),
            active_subagents.len(),
            UiTone::Accent,
            6.0,
            2.0,
            theme,
        ));

        for sub in active_subagents {
            let spec = build_subagent_spec(sub, false, attention_subagents, now_ms, handlers, cx);
            card = card.child(render_tray_item_row(spec, false, cx));
        }
    }

    if !active_tasks.is_empty() {
        if !active_subagents.is_empty() {
            card = card.child(Divider::horizontal());
        }

        card = card.child(section_count_header(
            tr!(cx, "background_task.section_title"),
            active_tasks.len(),
            UiTone::Accent,
            6.0,
            2.0,
            theme,
        ));

        for task in active_tasks {
            let spec = build_task_spec(task, false, now_ms, handlers, cx);
            card = card.child(render_tray_item_row(spec, false, cx));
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
        self.chat_id = Some(chat_id.clone());
        self.main_idle = !slots.phase.is_working();

        if next_fp.is_none() {
            self.active_subagents.clear();
            self.active_tasks.clear();
            self.attention_subagents.clear();

            if !was_empty {
                cx.notify();
            }

            return;
        }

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

        self.attention_subagents = slots.attention_subagent_ids();

        cx.notify();
    }

    fn toggle_panel(&mut self, cx: &mut Context<Self>) {
        self.panel_disclosure.toggle(
            SharedString::new_static("running-items-panel"),
            |this: &mut Self| &mut this.panel_disclosure,
            |_this, _key, _cx| {},
            cx,
        );

        cx.notify();
    }
}

fn emit_tray_action<Id: 'static>(
    entity: Entity<RunningItemsTrayView>,
    chat_id: ChatId,
    make_event: fn(ChatId, Id) -> RunningItemsTrayEvent,
) -> IdActionHandler<Id> {
    Rc::new(move |id, _window, cx| {
        let chat_id = chat_id.clone();
        entity.update(cx, |_this, cx| cx.emit(make_event(chat_id, id)));
    })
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
        let entity = cx.entity();

        let toggle_entity = entity.clone();
        let make_sub = |f: fn(ChatId, SubagentId) -> RunningItemsTrayEvent| {
            emit_tray_action(entity.clone(), chat_id.clone(), f)
        };
        let make_bg = |f: fn(ChatId, BackgroundTaskId) -> RunningItemsTrayEvent| {
            emit_tray_action(entity.clone(), chat_id.clone(), f)
        };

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
                now_ms: nmd_base::now_ms(),
            },
            RunningItemsTrayHandlers {
                on_toggle_panel: Rc::new(move |_window, cx| {
                    toggle_entity.update(cx, |this, cx| this.toggle_panel(cx));
                }),
                on_open_subagent: make_sub(|chat_id, subagent_id| {
                    RunningItemsTrayEvent::OpenSubagent {
                        chat_id,
                        subagent_id,
                    }
                }),
                on_stop_subagent: make_sub(|chat_id, subagent_id| {
                    RunningItemsTrayEvent::StopSubagent {
                        chat_id,
                        subagent_id,
                    }
                }),
                on_open_background_task: make_bg(|chat_id, task_id| {
                    RunningItemsTrayEvent::OpenBackgroundTask { chat_id, task_id }
                }),
                on_stop_background_task: make_bg(|chat_id, task_id| {
                    RunningItemsTrayEvent::StopBackgroundTask { chat_id, task_id }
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
    (!slots.phase.is_working()).hash(&mut hasher);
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

    for (subagent_id, _) in slots.attention_targets() {
        subagent_id.hash(&mut hasher);
    }

    Some(hasher.finish())
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{
        QuestionPrompt, QuestionPromptDeliveryMode, QuestionPromptSource, SubagentStatus,
    };
    use nmd_protocol::fixtures::question_prompt;

    use super::*;
    use crate::utils::test_subagent_summary;

    #[test]
    fn running_tray_fingerprint_ignores_async_questions_but_tracks_blocking_questions() {
        let mut subagent = test_subagent_summary("sa-1", None, "Worker", SubagentStatus::Running);
        subagent.started_at_ms = 1;
        let subagent_id = subagent.subagent_id.clone();

        let mut slots = ViewSlots {
            subagents: Some(vec![subagent]),
            ..ViewSlots::default()
        };
        let baseline = running_tray_fingerprint(&slots, true);

        let async_q = QuestionPrompt {
            delivery_mode: QuestionPromptDeliveryMode::Async,
            source_message_id: Some("msg-1".into()),
            subagent_id: Some(subagent_id),
            subagent_label: Some("Worker".into()),
            ..question_prompt("async-1", QuestionPromptSource::AsyncMessage, Vec::new())
        };
        slots.pending_questions = Some(vec![async_q.clone()]);
        assert_eq!(running_tray_fingerprint(&slots, true), baseline);

        slots.pending_questions = Some(vec![QuestionPrompt {
            question_request_id: "rpc-1".into(),
            source: QuestionPromptSource::ElicitationForm,
            delivery_mode: QuestionPromptDeliveryMode::Optional,
            source_message_id: None,
            ..async_q
        }]);

        assert_ne!(running_tray_fingerprint(&slots, true), baseline);
    }

    #[test]
    fn running_tray_fingerprint_tracks_pending_url_elicitations() {
        use nmd_protocol::chat::UrlPrompt;

        let mut subagent = test_subagent_summary("sa-url", None, "Auth", SubagentStatus::Running);
        subagent.started_at_ms = 1;
        let subagent_id = subagent.subagent_id.clone();

        let mut slots = ViewSlots {
            subagents: Some(vec![subagent]),
            ..ViewSlots::default()
        };
        let baseline = running_tray_fingerprint(&slots, true);

        slots.pending_url_elicitations = Some(vec![UrlPrompt {
            elicitation_request_id: "req-url-1".to_string(),
            elicitation_id: "url-1".to_string(),
            tool_call_id: None,
            message: "Sign in".to_string(),
            url: "https://example.com/auth".to_string(),
            display_host: "example.com".to_string(),
            subagent_id: Some(subagent_id.clone()),
            subagent_label: Some("Auth".to_string()),
        }]);

        assert_ne!(running_tray_fingerprint(&slots, true), baseline);
        assert!(slots.attention_subagent_ids().contains(&subagent_id));
    }
}
