//! Bottom sheet drawer for inspecting a background task's full syntax-highlighted command
//! (collapsible `3lh -> 40vh`) and virtualized, line-numbered, auto-scrolling output logs.

use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, AppContext, AsyncApp, Context, EventEmitter, FocusHandle, Focusable,
    FollowMode, FontWeight, IntoElement, ListAlignment, ListState, ParentElement, Render,
    SharedString, Styled, StyledText, Subscription, Task, Window, div, list, px,
};
use nmd_base::id::{BackgroundTaskId, ChatId};
use nmd_base::now_ms;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskOutputChannel, BackgroundTaskOutputSnapshot, BackgroundTaskStatus,
};
use nmd_ui::{
    ActiveTheme, Badge, Banner, BottomSheet, Button, Disableable, FloatingScrollPill, Icon,
    IconButton, IconName, ScrollArea, Scrollbar, Theme, UiSize, UiTone, h_between, h_flex, h_stack,
    tooltip_text, v_stack,
};

use crate::highlight::{
    HighlightRequest, HighlightedCode, dispatch_highlight_requests, peek_or_queue_code_highlight,
};
use crate::utils::{sheet_header_bar, shrink0_text, trunc_text};
use crate::{
    background_task_status_icon, background_task_status_label, format_background_task_elapsed,
    is_background_task_active,
};

const COLLAPSED_COMMAND_HEIGHT_PX: f32 = 64.0;
const LOG_POLL_INTERVAL_MS: u64 = 500;

/// Host-supplied callback for asynchronously loading a background task's current output snapshot.
pub type BackgroundTaskOutputLoader = Rc<
    dyn Fn(
        ChatId,
        BackgroundTask,
        &mut App,
        Box<dyn FnOnce(BackgroundTaskOutputSnapshot, &mut AsyncApp) + 'static>,
    ),
>;

#[derive(Clone, Debug)]
pub enum BackgroundTaskSheetEvent {
    Close,
    StopTask(BackgroundTaskId),
    CopyCommand(SharedString),
}

#[derive(Clone, Debug)]
struct LogLine {
    number: usize,
    text: SharedString,
    channel: BackgroundTaskOutputChannel,
}

pub struct BackgroundTaskSheet {
    output_loader: BackgroundTaskOutputLoader,
    chat_id: ChatId,
    task: BackgroundTask,
    lines: Rc<[LogLine]>,
    last_snapshot_sig: Option<(usize, usize, usize, bool)>,
    flatten_seq: u64,
    flatten_task: Option<Task<()>>,
    last_polled_elapsed_secs: u64,
    truncated: bool,
    command_expanded: bool,
    command_highlights: Option<(String, HighlightedCode)>,
    list_state: ListState,
    show_jump_bottom: bool,
    stopping: bool,
    window_visible: bool,
    poll_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<BackgroundTaskSheetEvent> for BackgroundTaskSheet {}

impl Focusable for BackgroundTaskSheet {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BackgroundTaskSheet {
    pub fn new(
        output_loader: BackgroundTaskOutputLoader,
        chat_id: ChatId,
        task: BackgroundTask,
        window_visible: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let list_state = ListState::new(0, ListAlignment::Bottom, px(300.0));
        list_state.set_follow_mode(FollowMode::Tail);
        let weak_self = cx.weak_entity();
        let list_for_handler = list_state.clone();

        list_state.set_scroll_handler(move |_event, _window, cx| {
            let Some(entity) = weak_self.upgrade() else {
                return;
            };

            let handle = list_for_handler.clone();

            cx.defer(move |cx| {
                let show_jump = !handle.is_following_tail()
                    && !handle.is_scrolled_to_end().unwrap_or(true)
                    && handle.item_count() > 0;

                entity.update(cx, |this, cx| {
                    if this.show_jump_bottom != show_jump {
                        this.show_jump_bottom = show_jump;
                        cx.notify();
                    }
                });
            });
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            this.command_highlights = None;
            cx.notify();
        });
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        let mut sheet = Self {
            output_loader,
            chat_id,
            task,
            lines: Rc::from([]),
            last_snapshot_sig: None,
            flatten_seq: 0,
            flatten_task: None,
            last_polled_elapsed_secs: 0,
            truncated: false,
            command_expanded: false,
            command_highlights: None,
            list_state,
            show_jump_bottom: false,
            stopping: false,
            window_visible,
            poll_task: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![theme_sub, locale_sub],
        };
        sheet.refresh_output(cx);
        sheet.sync_poll_task(cx);

        sheet
    }

    pub fn task_id(&self) -> &BackgroundTaskId {
        &self.task.task_id
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }
        self.window_visible = visible;
        self.sync_poll_task(cx);
    }

    pub fn sync_task(&mut self, task: BackgroundTask, cx: &mut Context<Self>) {
        if self.task == task {
            return;
        }

        let changed_command = self.task.command != task.command;
        let changed_output_meta = self.task.output_file != task.output_file
            || self.task.output_preview != task.output_preview
            || self.task.summary != task.summary
            || self.task.error != task.error;
        let was_active = is_background_task_active(self.task.status);
        let now_active = is_background_task_active(task.status);
        self.task = task;

        if !now_active {
            self.stopping = false;
        }
        if changed_command {
            self.command_highlights = None;
        }
        if was_active != now_active || !now_active || changed_output_meta {
            self.refresh_output(cx);
            self.sync_poll_task(cx);
        }

        cx.notify();
    }

    pub fn switch_task(&mut self, task: BackgroundTask, cx: &mut Context<Self>) {
        if self.task.task_id == task.task_id {
            self.sync_task(task, cx);
            return;
        }

        self.task = task;
        self.lines = Rc::from([]);
        self.last_snapshot_sig = None;
        self.flatten_seq = self.flatten_seq.wrapping_add(1);
        self.flatten_task = None;
        self.last_polled_elapsed_secs = 0;
        self.truncated = false;
        self.command_expanded = false;
        self.command_highlights = None;
        self.stopping = false;
        self.show_jump_bottom = false;

        self.list_state.reset(0);
        self.list_state.set_follow_mode(FollowMode::Tail);
        self.refresh_output(cx);
        self.sync_poll_task(cx);
        cx.notify();
    }

    pub fn mark_stop_finished(&mut self, cx: &mut Context<Self>) {
        if self.stopping {
            self.stopping = false;
            cx.notify();
        }
    }

    fn refresh_output(&mut self, cx: &mut Context<Self>) {
        let weak = cx.weak_entity();
        let target_id = self.task.task_id.clone();

        (self.output_loader)(
            self.chat_id.clone(),
            self.task.clone(),
            cx,
            Box::new(move |snapshot, async_cx| {
                let _ = weak.update(async_cx, |this, cx| {
                    if this.task.task_id == target_id {
                        this.apply_output_snapshot(snapshot, cx);
                    }
                });
            }),
        );
    }

    fn apply_output_snapshot(
        &mut self,
        snapshot: BackgroundTaskOutputSnapshot,
        cx: &mut Context<Self>,
    ) {
        let total_bytes: usize = snapshot.chunks.iter().map(|c| c.text.len()).sum();
        let last_chunk_len = snapshot.chunks.last().map_or(0, |c| c.text.len());

        let sig = (
            snapshot.chunks.len(),
            total_bytes,
            last_chunk_len,
            snapshot.truncated,
        );

        if self.last_snapshot_sig == Some(sig) {
            return;
        }

        self.flatten_seq = self.flatten_seq.wrapping_add(1);
        let seq = self.flatten_seq;
        let target_id = self.task.task_id.clone();
        let truncated = snapshot.truncated;

        self.flatten_task = Some(cx.spawn(async move |this, cx| {
            let next_lines = cx
                .background_spawn(async move { flatten_output_lines(&snapshot) })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.flatten_seq != seq || this.task.task_id != target_id {
                    return;
                }
                this.flatten_task = None;
                this.apply_flattened_output(sig, truncated, next_lines, cx);
            });
        }));
    }

    fn apply_flattened_output(
        &mut self,
        sig: (usize, usize, usize, bool),
        truncated: bool,
        next_lines: Vec<LogLine>,
        cx: &mut Context<Self>,
    ) {
        let prev_len = self.lines.len();
        let next_len = next_lines.len();

        let same_tail = prev_len == next_len
            && self.truncated == truncated
            && self
                .lines
                .last()
                .zip(next_lines.last())
                .is_none_or(|(a, b)| a.text == b.text && a.channel == b.channel);

        self.last_snapshot_sig = Some(sig);

        if same_tail && prev_len > 0 {
            return;
        }

        let was_following = self.list_state.is_following_tail() || prev_len == 0;
        self.lines = Rc::from(next_lines);
        self.truncated = truncated;

        if next_len >= prev_len {
            self.list_state
                .splice(prev_len..prev_len, next_len - prev_len);
        } else {
            self.list_state.reset(next_len);
        }

        if was_following && next_len > 0 {
            self.list_state.scroll_to_end();
            self.show_jump_bottom = false;
        }

        cx.notify();
    }

    fn sync_poll_task(&mut self, cx: &mut Context<Self>) {
        if !is_background_task_active(self.task.status) || !self.window_visible {
            self.poll_task = None;
            return;
        }
        if self.poll_task.is_some() {
            return;
        }

        self.poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(LOG_POLL_INTERVAL_MS))
                    .await;

                let keep_going = this
                    .update(cx, |this, cx| {
                        if !this.window_visible || !is_background_task_active(this.task.status) {
                            this.poll_task = None;
                            return false;
                        }

                        this.refresh_output(cx);
                        let elapsed_secs = now_ms().saturating_sub(this.task.started_at_ms) / 1_000;

                        if elapsed_secs != this.last_polled_elapsed_secs {
                            this.last_polled_elapsed_secs = elapsed_secs;
                            cx.notify();
                        }

                        true
                    })
                    .unwrap_or(false);

                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn peek_or_queue_command_highlights(
        &mut self,
        command: &str,
        cx: &mut Context<Self>,
    ) -> Option<HighlightedCode> {
        if let Some((cached_cmd, cached)) = &self.command_highlights
            && cached_cmd == command
        {
            return Some(Rc::clone(cached));
        }

        let lang = SharedString::new_static("bash");
        let code = SharedString::from(command.to_string());
        let mut pending: Vec<HighlightRequest> = Vec::new();

        if let Some(runs) =
            peek_or_queue_code_highlight(Some(&lang), &code, true, cx.theme(), &mut pending)
        {
            self.command_highlights = Some((command.to_string(), Rc::clone(&runs)));
            return Some(runs);
        }
        if !pending.is_empty() {
            dispatch_highlight_requests(pending, cx.weak_entity(), cx);
        }

        None
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let active = is_background_task_active(self.task.status);

        let status_tone = match self.task.status {
            BackgroundTaskStatus::Pending
            | BackgroundTaskStatus::Running
            | BackgroundTaskStatus::Stopping => UiTone::Accent,
            BackgroundTaskStatus::Completed => UiTone::Ok,
            BackgroundTaskStatus::Failed => UiTone::Danger,
            BackgroundTaskStatus::Stopped | BackgroundTaskStatus::Unknown => UiTone::Neutral,
        };

        let elapsed = format_background_task_elapsed(
            self.task.started_at_ms,
            self.task.settled_at_ms,
            self.task.duration_ms,
            self.task.status,
            now_ms(),
        );

        let title = if self.task.label.trim().is_empty() {
            tr!(cx, "background_task.section_title")
        } else {
            SharedString::from(self.task.label.clone())
        };

        let mut header_left = h_stack(8.0)
            .min_w_0()
            .flex_1()
            .child(background_task_status_icon(
                SharedString::from(format!("bgtask-sheet-icon-{}", self.task.task_id.as_str())),
                self.task.status,
                px(15.0),
                theme,
            ))
            .child(trunc_text(13.5, theme.fg_primary, title).font_weight(FontWeight::SEMIBOLD))
            .child(
                Badge::new(background_task_status_label(self.task.status, cx)).tone(status_tone),
            );

        if self.task.is_daemon == Some(true) {
            header_left = header_left
                .child(Badge::new(tr!(cx, "background_task.daemon_badge")).tone(UiTone::Neutral));
        }

        if let Some(code) = self.task.exit_code
            && code != 0
        {
            header_left = header_left.child(
                Badge::new(tr!(cx, "background_task.exit_code", code = code)).tone(UiTone::Danger),
            );
        }

        if let Some(elapsed_text) = elapsed {
            header_left = header_left.child(shrink0_text(11.5, theme.fg_muted, elapsed_text));
        }

        let mut header_right = h_stack(6.0).flex_shrink_0();

        if let Some(cmd) = self
            .task
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let cmd_copy = SharedString::from(cmd.to_string());

            header_right = header_right.child(
                Button::new(
                    "bgtask-sheet-copy-cmd",
                    tr!(cx, "background_task.copy_command"),
                )
                .ghost()
                .size(UiSize::Xs)
                .icon(IconName::Copy)
                .on_click(cx.listener(move |_this, _ev, _window, cx| {
                    cx.emit(BackgroundTaskSheetEvent::CopyCommand(cmd_copy.clone()));
                })),
            );
        }

        if active && self.task.can_stop == Some(true) {
            let task_id = self.task.task_id.clone();

            header_right = header_right.child(
                Button::new("bgtask-sheet-stop", tr!(cx, "background_task.cancel"))
                    .danger()
                    .size(UiSize::Xs)
                    .icon(IconName::Square)
                    .disabled(self.stopping)
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.stopping = true;
                        cx.emit(BackgroundTaskSheetEvent::StopTask(task_id.clone()));
                        cx.notify();
                    })),
            );
        }

        header_right = header_right.child(
            IconButton::new("bgtask-sheet-close", IconName::X)
                .debug_selector(|| "bgtask-sheet-close".to_string())
                .size(UiSize::Sm)
                .ghost()
                .icon_color(theme.fg_muted)
                .tooltip(tooltip_text(tr!(cx, "lightbox.close")))
                .on_click(cx.listener(|_this, _ev, _window, cx| {
                    cx.emit(BackgroundTaskSheetEvent::Close);
                })),
        );

        sheet_header_bar(header_left, header_right, theme).into_any_element()
    }

    fn render_command_section(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let cmd = self.task.command.clone().filter(|c| !c.trim().is_empty())?;
        let highlights = self.peek_or_queue_command_highlights(&cmd, cx);
        let is_multiline = cmd.lines().nth(3).is_some() || cmd.chars().nth(160).is_some();
        let expanded = self.command_expanded;
        let expanded_max_h = (f32::from(window.bounds().size.height) * 0.40).clamp(160.0, 360.0);

        let theme = cx.theme();
        let fg_primary = theme.fg_primary;
        let fg_muted = theme.fg_muted;
        let border_subtle = theme.border_subtle;
        let bg_code = theme.bg_code;
        let mono_family = theme.mono_font_family.clone();

        let styled_cmd = match highlights {
            Some(runs) if !runs.is_empty() => {
                StyledText::new(SharedString::from(cmd)).with_highlights(runs.iter().cloned())
            }
            _ => StyledText::new(SharedString::from(cmd)),
        };

        let mut cmd_box = v_stack(6.0)
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(border_subtle)
            .bg(bg_code);

        if self.task.cwd.is_some() || is_multiline {
            let mut meta_bar = h_between().gap(px(8.0));

            if let Some(cwd) = self
                .task
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                meta_bar = meta_bar.child(
                    h_stack(5.0)
                        .min_w_0()
                        .flex_1()
                        .text_size(px(11.0))
                        .font_family(mono_family.clone())
                        .text_color(fg_muted)
                        .child(Icon::new(IconName::Folder).size(px(11.5)).color(fg_muted))
                        .child(div().min_w_0().truncate().child(cwd.to_string())),
                );
            }

            if is_multiline {
                let toggle_label = if expanded {
                    tr!(cx, "background_task.collapse_command")
                } else {
                    tr!(cx, "background_task.expand_command")
                };

                meta_bar = meta_bar.child(
                    Button::new("bgtask-cmd-toggle", toggle_label)
                        .ghost()
                        .size(UiSize::Xs)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.command_expanded = !this.command_expanded;
                            cx.notify();
                        })),
                );
            }

            cmd_box = cmd_box.child(meta_bar);
        }

        let code_content = div()
            .w_full()
            .min_w_0()
            .font_family(mono_family)
            .text_size(px(12.0))
            .line_height(px(18.0))
            .text_color(fg_primary)
            .child(styled_cmd);

        let code_body: AnyElement = if expanded {
            ScrollArea::keyed("bgtask-sheet-cmd-scroll")
                .max_h(px(expanded_max_h))
                .child(code_content)
                .into_any_element()
        } else {
            code_content
                .max_h(px(COLLAPSED_COMMAND_HEIGHT_PX))
                .overflow_hidden()
                .into_any_element()
        };

        Some(cmd_box.child(code_body).into_any_element())
    }
}

fn flatten_output_lines(snapshot: &BackgroundTaskOutputSnapshot) -> Vec<LogLine> {
    let mut lines = Vec::new();
    let mut number = 1usize;

    for chunk in &snapshot.chunks {
        let channel = chunk.channel.unwrap_or(BackgroundTaskOutputChannel::Stdout);

        for raw_line in chunk.text.lines() {
            lines.push(LogLine {
                number,
                text: SharedString::from(raw_line.to_string()),
                channel,
            });
            number += 1;
        }
    }

    lines
}

impl Render for BackgroundTaskSheet {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx);
        let command_section = self.render_command_section(window, cx);

        let theme = cx.theme();
        let fg_primary = theme.fg_primary;
        let fg_muted = theme.fg_muted;
        let fg_danger = theme.danger;
        let mono_family = theme.mono_font_family.clone();
        let gutter_color = fg_muted.opacity(0.55);
        let lines = Rc::clone(&self.lines);

        let log_body: AnyElement = if lines.is_empty() {
            h_flex()
                .justify_center()
                .flex_1()
                .size_full()
                .text_size(px(12.5))
                .text_color(fg_muted)
                .child(tr!(cx, "background_task.no_output"))
                .into_any_element()
        } else {
            let log_list = list(self.list_state.clone(), move |ix, _window, _cx| {
                let Some(line) = lines.get(ix) else {
                    return div().into_any_element();
                };

                let text_color = if line.channel == BackgroundTaskOutputChannel::Stderr {
                    fg_danger
                } else {
                    fg_primary
                };

                div()
                    .flex()
                    .items_start()
                    .gap(px(12.0))
                    .w_full()
                    .px(px(14.0))
                    .py(px(1.5))
                    .font_family(mono_family.clone())
                    .text_size(px(12.0))
                    .line_height(px(18.0))
                    .child(
                        div()
                            .w(px(40.0))
                            .flex_shrink_0()
                            .text_right()
                            .text_color(gutter_color)
                            .child(line.number.to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(text_color)
                            .child(line.text.clone()),
                    )
                    .into_any_element()
            })
            .size_full()
            .py(px(8.0));

            let mut log_wrap = div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(log_list)
                .child(Scrollbar::for_list(self.list_state.clone()));

            if self.show_jump_bottom {
                log_wrap = log_wrap.child(
                    FloatingScrollPill::new(
                        "bgtask-jump-latest",
                        tr!(cx, "background_task.follow_tail"),
                    )
                    .height(px(28.0))
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.list_state.set_follow_mode(FollowMode::Tail);
                        this.list_state.scroll_to_end();
                        this.show_jump_bottom = false;
                        cx.notify();
                    })),
                );
            }

            log_wrap.into_any_element()
        };

        let weak_close = cx.weak_entity();

        let mut sheet = BottomSheet::new("background-task-sheet")
            .focus_handle(self.focus_handle.clone())
            .panel_debug_selector(|| "background-task-sheet".to_string())
            .on_close(move |_window, cx| {
                let _ = weak_close.update(cx, |_this, cx| cx.emit(BackgroundTaskSheetEvent::Close));
            })
            .child(header);

        if let Some(cmd_el) = command_section {
            sheet = sheet.child(cmd_el);
        }

        if self.truncated {
            sheet = sheet.child(
                Banner::new(UiTone::Warn, tr!(cx, "background_task.truncated_hint"))
                    .compact()
                    .flat(),
            );
        }

        sheet.child(log_body)
    }
}
