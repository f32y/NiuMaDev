//! Quiet frameless inline Background Task transcript rows (matching Antigravity's native
//! transcript cadence: a lightweight collapsible row at start and a separate completion row when
//! settled) plus shared status/duration helpers reused by the Running tray and BackgroundTaskSheet.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, Pixels, SharedString, Styled,
    Window, div, px,
};
use nmd_base::format::resolve_active_or_settled_elapsed_ms;
use nmd_base::id::BackgroundTaskId;
use nmd_i18n::tr;
use nmd_protocol::chat::{BackgroundTask, BackgroundTaskStatus};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, Icon, IconButton, IconName, PromptCaretIndicator,
    StyledExt, Theme, UiSize, UiTone, h_between_gap, h_stack, render_rotating_chevron,
    shrink0_text, text_el, tooltip_text, v_flex, v_stack,
};

use crate::disclosures::{DisclosureKind, DisclosureStateExt};
use crate::grouper::{BackgroundTaskEntry, BackgroundTaskGroupRow, format_elapsed_duration};
use crate::utils::{
    disclosure_reveal_box, hover_stop_action_btn, inset_card, on_stop_click, scrollable_mono_box,
};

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
    let (icon, color) = match status {
        BackgroundTaskStatus::Pending
        | BackgroundTaskStatus::Running
        | BackgroundTaskStatus::Stopping => {
            return PromptCaretIndicator::new(id)
                .size(size)
                .color(theme.accent)
                .into_any_element();
        }
        BackgroundTaskStatus::Completed => (IconName::CircleCheck, theme.ok),
        BackgroundTaskStatus::Failed => (IconName::CircleAlert, theme.danger),
        BackgroundTaskStatus::Stopped => (IconName::Square, theme.fg_muted),
        BackgroundTaskStatus::Unknown => (IconName::Terminal, theme.fg_muted),
    };

    Icon::new(icon).size(size).color(color).into_any_element()
}

/// Returns the semantic badge tone for a background task status.
pub const fn background_task_status_tone(status: BackgroundTaskStatus) -> UiTone {
    match status {
        BackgroundTaskStatus::Pending
        | BackgroundTaskStatus::Running
        | BackgroundTaskStatus::Stopping => UiTone::Accent,
        BackgroundTaskStatus::Completed => UiTone::Ok,
        BackgroundTaskStatus::Failed => UiTone::Danger,
        BackgroundTaskStatus::Stopped | BackgroundTaskStatus::Unknown => UiTone::Neutral,
    }
}

/// Resolves a non-empty display title for a background task from its label, command, or fallback.
pub fn background_task_display_title(task: &BackgroundTask, cx: &App) -> SharedString {
    resolve_background_task_title(&task.label, task.command.as_deref(), cx)
}

fn resolve_background_task_title(label: &str, command: Option<&str>, cx: &App) -> SharedString {
    let trimmed_label = label.trim();

    if !trimmed_label.is_empty() {
        return SharedString::from(trimmed_label.to_string());
    }

    if let Some(cmd) = command.map(str::trim).filter(|s| !s.is_empty()) {
        return SharedString::from(cmd.to_string());
    }

    tr!(cx, "background_task.section_title")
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
    resolve_active_or_settled_elapsed_ms(
        started_at_ms,
        settled_at_ms,
        duration_ms,
        is_background_task_active(status),
        now_ms,
        100,
    )
    .map(format_elapsed_duration)
}

/// Renders frameless, quiet inline background task transcript rows (matching `WorkGroup` steps
/// and Antigravity's native start/finish command transcript entries).
pub fn render_background_task_group_row(
    group: &BackgroundTaskGroupRow,
    ctx: &BackgroundTaskCardRenderContext<'_>,
    cx: &App,
) -> AnyElement {
    let key = group.key.clone();
    let mut container = v_stack(2.0)
        .debug_selector(move || format!("bg-task-group:{key}"))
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
    let disclosure = ctx
        .disclosures
        .kind_state(DisclosureKind::BackgroundTask, entry_key.as_ref());

    let label = resolve_background_task_title(entry.label.as_ref(), entry.command.as_deref(), cx);

    let elapsed = format_background_task_elapsed(
        entry.started_at_ms,
        entry.settled_at_ms,
        entry.duration_ms,
        entry.status,
        ctx.now_ms,
    );

    let headline = format_inline_headline(&label, entry, active, cx);
    let task_dbg = entry.task_id.clone();

    let mut header = h_stack(6.0)
        .id(SharedString::from(format!("{entry_key}-row")))
        .debug_selector(move || format!("bg-task-row:{}", task_dbg.as_str()))
        .group(entry_key.clone())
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

    header = header.child(div().min_w_0().truncate().child(headline));

    if let Some(code) = entry.exit_code
        && code != 0
    {
        header = header.child(shrink0_text(
            12.0,
            theme.danger.opacity(0.85),
            tr!(cx, "background_task.inline_exited_code", code = code),
        ));
    } else if !active
        && matches!(
            entry.status,
            BackgroundTaskStatus::Failed | BackgroundTaskStatus::Stopped
        )
    {
        let status_label = background_task_status_label(entry.status, cx);

        let color = if entry.status == BackgroundTaskStatus::Failed {
            theme.danger.opacity(0.85)
        } else {
            theme.fg_muted
        };

        header = header.child(shrink0_text(12.0, color, format!("· {status_label}")));
    }

    if active && let Some(el) = elapsed {
        header = header.child(shrink0_text(11.5, theme.fg_muted, format!("· {el}")));
    }

    header = header.child(render_rotating_chevron(
        SharedString::from(format!("{entry_key}-chevron")),
        disclosure.open,
        px(12.0),
        theme.fg_muted,
    ));

    if active
        && entry.can_stop
        && let Some(on_stop) = ctx.on_stop_task.as_ref().map(Rc::clone)
    {
        let stop_id = entry.task_id.clone();
        let selector_id = entry.task_id.clone();

        header = header.child(hover_stop_action_btn(
            SharedString::from(format!("{entry_key}-stop")),
            Some(Box::new(move || {
                format!("bg-task-stop:{}", selector_id.as_str())
            })),
            entry_key.clone(),
            20.0,
            10.5,
            5.0,
            tr!(cx, "background_task.cancel"),
            theme,
            move |window, cx| on_stop(stop_id.clone(), window, cx),
        ));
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

        header = on_stop_click(header, false, move |_ev, window, cx| {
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

    let mut col = v_flex().w_full().child(header);

    if disclosure.mounted {
        let body = render_inline_terminal_box(&entry_key, entry, active, ctx, cx);
        let task_dbg = entry.task_id.clone();

        col = col.child(disclosure_reveal_box(
            move || format!("bg-task-reveal:{}", task_dbg.as_str()),
            format!("{entry_key}-reveal"),
            disclosure,
            body,
        ));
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

    let preformatted_loaded = match output_state {
        Some(BackgroundTaskOutputState::Loaded(pre)) => Some(pre),
        _ => None,
    };

    let active_output = preformatted_loaded.or(entry.fallback_output.as_ref());
    let copy_output = active_output.map(|pre| pre.full.clone());
    let is_loading = matches!(output_state, Some(BackgroundTaskOutputState::Loading));

    let prompt_prefix = display_cwd.map_or_else(|| "$".to_string(), |cwd| format!("{cwd} $"));

    let mut prompt_bar_left = h_stack(4.0)
        .flex_min_w_0()
        .overflow_hidden()
        .font_family(theme.mono_font_family.clone())
        .text_size(px(11.5))
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.fg_muted)
                .child(prompt_prefix),
        );

    if let Some(cmd) = command_text {
        prompt_bar_left = prompt_bar_left.child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.accent)
                .child(cmd.to_string()),
        );
    }

    let mut prompt_bar_right = h_stack(4.0).flex_shrink_0();

    if let Some(on_copy) = ctx.on_copy_text.as_ref().map(Rc::clone)
        && let Some(payload) =
            copy_output.or_else(|| command_text.map(|c| SharedString::from(c.to_string())))
    {
        prompt_bar_right = prompt_bar_right.child(
            IconButton::new(
                SharedString::from(format!("{entry_key}-copy")),
                IconName::Copy,
            )
            .size(UiSize::Xxs)
            .ghost()
            .stop_propagation()
            .tooltip(tooltip_text(tr!(cx, "chat.copy")))
            .on_click(move |_ev, window, cx| on_copy(payload.clone(), window, cx)),
        );
    }

    if let Some(on_open) = ctx.on_open_task.as_ref().map(Rc::clone) {
        let open_id = entry.task_id.clone();
        let selector_id = entry.task_id.clone();

        prompt_bar_right = prompt_bar_right.child(
            IconButton::new(
                SharedString::from(format!("{entry_key}-open-sheet")),
                IconName::Terminal,
            )
            .debug_selector(move || format!("bg-task-open:{}", selector_id.as_str()))
            .size(UiSize::Xxs)
            .ghost()
            .stop_propagation()
            .tooltip(tooltip_text(tr!(cx, "background_task.view_output")))
            .on_click(move |_ev, window, cx| on_open(open_id.clone(), window, cx)),
        );
    }

    let mut box_el = inset_card(8.0, theme.border_subtle, theme.bg_code).my(px(4.0));

    if command_text.is_some() || ctx.on_open_task.is_some() {
        box_el = box_el.child(
            h_between_gap(8.0)
                .w_full()
                .pad_xy(10.0, 6.0)
                .border_b_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .child(prompt_bar_left)
                .child(prompt_bar_right),
        );
    }

    let output_body: AnyElement = if let Some(display) = active_output.map(|p| p.display_text(cx)) {
        scrollable_mono_box(
            format!("{entry_key}-out-scroll"),
            240.0,
            display,
            theme.fg_secondary,
            theme,
        )
    } else if active && !is_loading {
        h_stack(6.0)
            .w_full()
            .pad_xy(10.0, 8.0)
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
        let placeholder = if is_loading {
            tr!(cx, "background_task.loading_output")
        } else {
            tr!(cx, "chat.no_output")
        };

        text_el(11.5, theme.fg_muted, placeholder)
            .w_full()
            .pad_xy(10.0, 8.0)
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
        Some((parent, leaf)) if !parent.is_empty() && !leaf.is_empty() => format!("...{sep}{leaf}"),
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
