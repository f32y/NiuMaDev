//! Quiet frameless inline Background Task transcript rows (matching Antigravity's native
//! transcript cadence: a lightweight collapsible row at start and a separate completion row when
//! settled) plus shared status/duration helpers reused by the Running tray and BackgroundTaskSheet.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Pixels, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_base::id::BackgroundTaskId;
use nmd_i18n::tr;
use nmd_protocol::chat::BackgroundTaskStatus;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, CollapsibleReveal, Icon, IconName, PromptCaretIndicator,
    ScrollArea, Theme, render_rotating_chevron, tooltip_text,
};

use crate::disclosures::{DisclosureKind, DisclosureMountQuery, DisclosureStateExt};
use crate::grouper::{BackgroundTaskEntry, BackgroundTaskGroupRow, format_elapsed_duration};

pub type BackgroundTaskActionHandler = Rc<dyn Fn(BackgroundTaskId, &mut Window, &mut App)>;

pub type BackgroundTaskToggleHandler =
    Rc<dyn Fn(SharedString, SharedString, BackgroundTaskId, bool, &mut Window, &mut App)>;

pub type BackgroundTaskCopyHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

const MAX_INLINE_OUTPUT_LINES: usize = 160;

/// Pre-sliced inline output preserving full copy text while avoiding per-frame line counting
/// and tail truncation on large background task logs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreformattedInlineOutput {
    pub full: SharedString,
    pub tail: SharedString,
    pub omitted_lines: usize,
}

impl PreformattedInlineOutput {
    pub fn from_text(full: SharedString) -> Self {
        let (tail, omitted_lines) = split_inline_output_tail(&full);
        Self {
            full,
            tail,
            omitted_lines,
        }
    }

    pub fn display_text(&self, cx: &App) -> SharedString {
        if self.omitted_lines == 0 {
            return self.full.clone();
        }

        let prefix = tr!(
            cx,
            "background_task.earlier_lines_omitted",
            count = self.omitted_lines
        );
        let mut out = String::with_capacity(prefix.len() + 1 + self.tail.len());
        out.push_str(&prefix);
        out.push('\n');
        out.push_str(&self.tail);

        SharedString::from(out)
    }

    pub fn estimated_bytes(&self) -> usize {
        if self.omitted_lines == 0 {
            self.full.len()
        } else {
            self.full.len() + self.tail.len()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackgroundTaskOutputState {
    Loading,
    Loaded(PreformattedInlineOutput),
}

pub struct BackgroundTaskCardRenderContext<'a> {
    pub now_ms: u64,
    pub workspace_root: Option<&'a str>,
    pub disclosures: &'a AnimatedDisclosureSet,
    pub output_states: &'a HashMap<BackgroundTaskId, BackgroundTaskOutputState>,
    pub on_toggle_entry: Option<BackgroundTaskToggleHandler>,
    pub on_open_task: Option<BackgroundTaskActionHandler>,
    pub on_stop_task: Option<BackgroundTaskActionHandler>,
    pub on_copy_text: Option<BackgroundTaskCopyHandler>,
}

/// Returns whether a background task status represents active in-progress work.
pub fn is_background_task_active(status: BackgroundTaskStatus) -> bool {
    status.is_active()
}

/// Returns the canonical status icon for a background task (`>_` blinking caret while active).
pub fn background_task_status_icon(
    id: SharedString,
    status: BackgroundTaskStatus,
    size: Pixels,
    theme: &Theme,
) -> AnyElement {
    match status {
        BackgroundTaskStatus::Pending
        | BackgroundTaskStatus::Running
        | BackgroundTaskStatus::Stopping => PromptCaretIndicator::new(id)
            .size(size)
            .color(theme.accent)
            .into_any_element(),
        BackgroundTaskStatus::Completed => Icon::new(IconName::CircleCheck)
            .size(size)
            .color(theme.ok)
            .into_any_element(),
        BackgroundTaskStatus::Failed => Icon::new(IconName::CircleAlert)
            .size(size)
            .color(theme.danger)
            .into_any_element(),
        BackgroundTaskStatus::Stopped => Icon::new(IconName::Square)
            .size(size)
            .color(theme.fg_muted)
            .into_any_element(),
        BackgroundTaskStatus::Unknown => Icon::new(IconName::Terminal)
            .size(size)
            .color(theme.fg_muted)
            .into_any_element(),
    }
}

/// Returns the localized status label for a background task status.
pub fn background_task_status_label(status: BackgroundTaskStatus, cx: &App) -> SharedString {
    match status {
        BackgroundTaskStatus::Pending => tr!(cx, "background_task.status_pending"),
        BackgroundTaskStatus::Running => tr!(cx, "background_task.status_running"),
        BackgroundTaskStatus::Stopping => tr!(cx, "background_task.status_stopping"),
        BackgroundTaskStatus::Completed => tr!(cx, "background_task.status_completed"),
        BackgroundTaskStatus::Failed => tr!(cx, "background_task.status_failed"),
        BackgroundTaskStatus::Stopped => tr!(cx, "background_task.status_stopped"),
        BackgroundTaskStatus::Unknown => tr!(cx, "background_task.status_unknown"),
    }
}

/// Formats live or settled duration for a background task entry.
pub fn format_background_task_elapsed(
    started_at_ms: u64,
    settled_at_ms: Option<u64>,
    duration_ms: Option<u64>,
    status: BackgroundTaskStatus,
    now_ms: u64,
) -> Option<SharedString> {
    if is_background_task_active(status) {
        if started_at_ms == 0 {
            return None;
        }
        return Some(format_elapsed_duration(
            now_ms.saturating_sub(started_at_ms),
        ));
    }

    let elapsed = duration_ms.or_else(|| {
        settled_at_ms
            .filter(|&end| started_at_ms > 0 && end >= started_at_ms)
            .map(|end| end.saturating_sub(started_at_ms))
    })?;

    (elapsed >= 100).then(|| format_elapsed_duration(elapsed))
}

/// Renders frameless, quiet inline background task transcript rows (matching `WorkGroup` steps
/// and Antigravity's native start/finish command transcript entries).
pub fn render_background_task_group_row(
    group: &BackgroundTaskGroupRow,
    ctx: &BackgroundTaskCardRenderContext<'_>,
    cx: &App,
) -> AnyElement {
    let mut container = div()
        .debug_selector({
            let key = group.key.clone();
            move || format!("bg-task-group:{key}")
        })
        .flex()
        .flex_col()
        .gap(px(2.0))
        .w_full()
        .my(px(2.0));

    for entry in &group.entries {
        container = container.child(render_inline_background_task_row(
            &group.key, entry, ctx, cx,
        ));
    }

    container.into_any_element()
}

fn render_inline_background_task_row(
    group_key: &SharedString,
    entry: &BackgroundTaskEntry,
    ctx: &BackgroundTaskCardRenderContext<'_>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let active = is_background_task_active(entry.status);
    let hover_fg = theme.fg_primary;
    let entry_key = SharedString::from(format!("{group_key}::{}", entry.item_id.as_str()));
    let is_open = ctx
        .disclosures
        .is_kind_open(DisclosureKind::BackgroundTask, entry_key.as_ref());

    let is_mounted = ctx
        .disclosures
        .is_kind_mounted(DisclosureKind::BackgroundTask, entry_key.as_ref());
    let initial_open = ctx
        .disclosures
        .kind_initial_open(DisclosureKind::BackgroundTask, entry_key.as_ref());

    let command_text = entry
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let label: SharedString = if !entry.label.trim().is_empty() {
        entry.label.clone()
    } else if let Some(cmd) = command_text {
        SharedString::from(cmd.to_string())
    } else {
        tr!(cx, "background_task.section_title")
    };

    let elapsed = format_background_task_elapsed(
        entry.started_at_ms,
        entry.settled_at_ms,
        entry.duration_ms,
        entry.status,
        ctx.now_ms,
    );

    let headline = format_inline_headline(&label, entry, active, cx);
    let has_nonzero_exit = entry.exit_code.is_some_and(|c| c != 0);
    let is_error_status = has_nonzero_exit || entry.status == BackgroundTaskStatus::Failed;

    let mut header = div()
        .id(SharedString::from(format!("{entry_key}-row")))
        .debug_selector({
            let task_dbg = entry.task_id.clone();
            move || format!("bg-task-row:{}", task_dbg.as_str())
        })
        .group(entry_key.clone())
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_h(px(24.0))
        .w_full()
        .cursor_pointer()
        .text_size(px(12.5))
        .text_color(theme.fg_muted)
        .hover(move |s| s.text_color(hover_fg));

    if active {
        header = header.child(
            PromptCaretIndicator::new(SharedString::from(format!("{entry_key}-caret")))
                .size(px(12.5))
                .color(theme.fg_muted),
        );
    }

    header = header.child(
        div()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(headline),
    );

    if let Some(code) = entry.exit_code
        && code != 0
    {
        header = header.child(
            div()
                .flex_shrink_0()
                .text_size(px(12.0))
                .text_color(if is_error_status {
                    theme.danger.opacity(0.85)
                } else {
                    theme.fg_muted
                })
                .child(tr!(cx, "background_task.inline_exited_code", code = code)),
        );
    } else if !active
        && matches!(
            entry.status,
            BackgroundTaskStatus::Failed | BackgroundTaskStatus::Stopped
        )
    {
        let status_label = background_task_status_label(entry.status, cx);

        header = header.child(
            div()
                .flex_shrink_0()
                .text_size(px(12.0))
                .text_color(if entry.status == BackgroundTaskStatus::Failed {
                    theme.danger.opacity(0.85)
                } else {
                    theme.fg_muted
                })
                .child(format!("· {status_label}")),
        );
    }

    if active && let Some(el) = elapsed {
        header = header.child(
            div()
                .flex_shrink_0()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(format!("· {el}")),
        );
    }

    header = header.child(render_rotating_chevron(
        SharedString::from(format!("{entry_key}-chevron")),
        is_open,
        px(12.0),
        theme.fg_muted,
    ));

    if active
        && entry.can_stop
        && let Some(on_stop) = ctx.on_stop_task.as_ref().map(Rc::clone)
    {
        let stop_id = entry.task_id.clone();
        let selector_id = entry.task_id.clone();
        let danger = theme.danger;
        let danger_soft = theme.danger_soft;

        header = header.child(
            div()
                .id(SharedString::from(format!("{entry_key}-stop")))
                .debug_selector(move || format!("bg-task-stop:{}", selector_id.as_str()))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(px(5.0))
                .opacity(0.0)
                .group_hover(entry_key.clone(), |s| s.opacity(1.0))
                .cursor_pointer()
                .hover(move |s| s.bg(danger_soft))
                .tooltip(tooltip_text(tr!(cx, "background_task.cancel")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    on_stop(stop_id.clone(), window, cx);
                })
                .child(Icon::new(IconName::Square).size(px(10.5)).color(danger)),
        );
    }

    if let Some(on_toggle) = ctx.on_toggle_entry.as_ref().map(Rc::clone) {
        let toggle_key = entry_key.clone();
        let row_key = group_key.clone();
        let task_id = entry.task_id.clone();

        let needs_lazy_load = entry.output_file.is_some()
            || entry
                .output_preview
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty);

        header = header
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_ev: &ClickEvent, window, cx| {
                cx.stop_propagation();

                on_toggle(
                    toggle_key.clone(),
                    row_key.clone(),
                    task_id.clone(),
                    needs_lazy_load,
                    window,
                    cx,
                );
            });
    }

    let mut col = div().flex().flex_col().w_full().child(header);

    if is_mounted {
        let body = render_inline_terminal_box(&entry_key, entry, active, ctx, cx);

        col = col.child(
            div()
                .w_full()
                .debug_selector({
                    let task_dbg = entry.task_id.clone();
                    move || format!("bg-task-reveal:{}", task_dbg.as_str())
                })
                .child(
                    CollapsibleReveal::new(
                        SharedString::from(format!("{entry_key}-reveal")),
                        is_open,
                        body,
                    )
                    .initial_open(initial_open),
                ),
        );
    }

    col.into_any_element()
}

fn format_inline_headline(
    label: &SharedString,
    entry: &BackgroundTaskEntry,
    active: bool,
    cx: &App,
) -> SharedString {
    if active {
        return tr!(cx, "background_task.inline_running", label = label.as_ref());
    }
    if entry.is_settlement {
        if entry.status == BackgroundTaskStatus::Completed && entry.exit_code.is_none_or(|c| c == 0)
        {
            return tr!(
                cx,
                "background_task.inline_finished",
                label = label.as_ref()
            );
        }

        return label.clone();
    }

    tr!(cx, "background_task.inline_ran", label = label.as_ref())
}

fn render_inline_terminal_box(
    entry_key: &SharedString,
    entry: &BackgroundTaskEntry,
    active: bool,
    ctx: &BackgroundTaskCardRenderContext<'_>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control_hover;

    let command_text = entry
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let display_cwd = entry
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(ctx.workspace_root)
        .map(compact_display_cwd);

    let output_state = ctx.output_states.get(&entry.task_id);

    let preformatted_loaded: Option<&PreformattedInlineOutput> = match output_state {
        Some(BackgroundTaskOutputState::Loaded(pre)) => Some(pre),
        _ => None,
    };

    let active_output: Option<&PreformattedInlineOutput> =
        preformatted_loaded.or(entry.fallback_output.as_ref());
    let copy_output: Option<SharedString> = active_output.map(|pre| pre.full.clone());

    let is_loading = matches!(output_state, Some(BackgroundTaskOutputState::Loading));

    let mut prompt_bar_left = div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .min_w_0()
        .flex_1()
        .overflow_hidden()
        .font_family(theme.mono_font_family.clone())
        .text_size(px(11.5));

    if let Some(cwd) = display_cwd {
        prompt_bar_left = prompt_bar_left.child(
            div()
                .flex_shrink_0()
                .text_color(theme.fg_muted)
                .child(format!("{cwd} $")),
        );
    } else {
        prompt_bar_left =
            prompt_bar_left.child(div().flex_shrink_0().text_color(theme.fg_muted).child("$"));
    }

    if let Some(cmd) = command_text {
        prompt_bar_left = prompt_bar_left.child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(theme.accent)
                .child(cmd.to_string()),
        );
    }

    let mut prompt_bar_right = div().flex().items_center().gap(px(4.0)).flex_shrink_0();

    if let Some(on_copy) = ctx.on_copy_text.as_ref().map(Rc::clone) {
        let copy_payload = copy_output
            .clone()
            .or_else(|| command_text.map(|c| SharedString::from(c.to_string())));

        if let Some(payload) = copy_payload {
            prompt_bar_right = prompt_bar_right.child(
                div()
                    .id(SharedString::from(format!("{entry_key}-copy")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(tooltip_text(tr!(cx, "chat.copy")))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        on_copy(payload.clone(), window, cx);
                    })
                    .child(
                        Icon::new(IconName::Copy)
                            .size(px(11.5))
                            .color(theme.fg_muted),
                    ),
            );
        }
    }

    if let Some(on_open) = ctx.on_open_task.as_ref().map(Rc::clone) {
        let open_id = entry.task_id.clone();
        let selector_id = entry.task_id.clone();

        prompt_bar_right = prompt_bar_right.child(
            div()
                .id(SharedString::from(format!("{entry_key}-open-sheet")))
                .debug_selector(move || format!("bg-task-open:{}", selector_id.as_str()))
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip(tooltip_text(tr!(cx, "background_task.view_output")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_ev: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    on_open(open_id.clone(), window, cx);
                })
                .child(
                    Icon::new(IconName::Terminal)
                        .size(px(11.5))
                        .color(theme.fg_muted),
                ),
        );
    }

    let mut box_el = div()
        .flex()
        .flex_col()
        .w_full()
        .mt(px(4.0))
        .mb(px(4.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_code)
        .overflow_hidden();

    if command_text.is_some() || ctx.on_open_task.is_some() {
        box_el = box_el.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .border_b_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .child(prompt_bar_left)
                .child(prompt_bar_right),
        );
    }

    let output_body: AnyElement = if let Some(display) =
        active_output.map(|pre| pre.display_text(cx))
    {
        ScrollArea::keyed(SharedString::from(format!("{entry_key}-out-scroll")))
            .max_h(px(240.0))
            .px(px(10.0))
            .py(px(8.0))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(11.5))
                    .line_height(px(17.0))
                    .text_color(theme.fg_secondary)
                    .child(display),
            )
            .into_any_element()
    } else if is_loading {
        div()
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .text_size(px(11.5))
            .text_color(theme.fg_muted)
            .child(tr!(cx, "background_task.loading_output"))
            .into_any_element()
    } else if active {
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .text_size(px(11.5))
            .text_color(theme.fg_muted)
            .child(
                PromptCaretIndicator::new(SharedString::from(format!("{entry_key}-body-caret")))
                    .size(px(12.0))
                    .color(theme.fg_muted),
            )
            .child(tr!(cx, "background_task.status_running"))
            .into_any_element()
    } else {
        div()
            .w_full()
            .px(px(10.0))
            .py(px(8.0))
            .text_size(px(11.5))
            .text_color(theme.fg_muted)
            .child(tr!(cx, "chat.no_output"))
            .into_any_element()
    };

    box_el.child(output_body).into_any_element()
}

fn compact_display_cwd(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);

    if trimmed.is_empty() {
        return String::new();
    }

    let sep = if trimmed.contains('\\') { '\\' } else { '/' };

    match trimmed.rsplit_once(['/', '\\']) {
        Some((parent, leaf)) if !parent.is_empty() && !leaf.is_empty() => {
            format!("...{sep}{leaf}")
        }
        _ => trimmed.to_string(),
    }
}

fn split_inline_output_tail(text: &SharedString) -> (SharedString, usize) {
    let mut total_lines = 0usize;
    let mut tail_ring = [""; MAX_INLINE_OUTPUT_LINES];

    for line in text.lines() {
        tail_ring[total_lines % MAX_INLINE_OUTPUT_LINES] = line;
        total_lines += 1;
    }

    if total_lines <= MAX_INLINE_OUTPUT_LINES {
        return (text.clone(), 0);
    }

    let omitted = total_lines - MAX_INLINE_OUTPUT_LINES;
    let start = total_lines % MAX_INLINE_OUTPUT_LINES;
    let mut out = String::with_capacity(text.len().min(8192));

    for offset in 0..MAX_INLINE_OUTPUT_LINES {
        if offset > 0 {
            out.push('\n');
        }
        out.push_str(tail_ring[(start + offset) % MAX_INLINE_OUTPUT_LINES]);
    }

    (SharedString::from(out), omitted)
}

#[cfg(test)]
mod tests {
    use gpui::SharedString;

    use super::{MAX_INLINE_OUTPUT_LINES, PreformattedInlineOutput};

    #[test]
    fn preformatted_inline_output_slices_tail_in_single_pass() {
        let short = SharedString::from("line-1\nline-2");
        let short_out = PreformattedInlineOutput::from_text(short.clone());
        assert_eq!(short_out.omitted_lines, 0);
        assert_eq!(short_out.tail, short);

        let total = MAX_INLINE_OUTPUT_LINES + 25;
        let long_text: String = (1..=total)
            .map(|n| format!("line-{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let long_out = PreformattedInlineOutput::from_text(SharedString::from(long_text));
        assert_eq!(long_out.omitted_lines, 25);
        assert!(long_out.tail.starts_with("line-26\n"));
        assert!(long_out.tail.ends_with(&format!("line-{total}")));
    }
}
