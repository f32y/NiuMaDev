//! Turn diff summary card (`N files changed +A -D` + `Review`) and muted turn micro-action row.

use std::collections::HashSet;
use std::rc::Rc;

use chrono::{DateTime, Datelike, Local};
use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, ClickEvent, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, SharedString, SpringAnimation, SpringConfig,
    StatefulInteractiveElement, Styled, Window, div, px, svg,
};
use nmt_ui::{ActiveTheme, Icon, IconName, Theme, tooltip_text, tr};

use crate::diff_stats::{DiffLineKind, FileDiffSummary, INITIAL_VISIBLE_DIFF_LINES};
use crate::grouper::TurnFooterRow;

/// Critically damped spring curve shared by message action bar fade-in and fade-out transitions.
pub(crate) const ACTION_FADE_SPRING: SpringConfig = SpringConfig::new(780.0, 56.0, 1.0);

pub type KeyToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type CopyTextHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type ForkTurnHandler = Rc<dyn Fn(u32, &mut Window, &mut App)>;

pub struct TurnFooterRenderContext<'a> {
    pub now_ms: u64,
    pub show_actions: bool,
    pub expanded_diff_footers: &'a HashSet<SharedString>,
    pub expanded_diff_files: &'a HashSet<SharedString>,
    pub on_toggle_footer: Option<KeyToggleHandler>,
    pub on_review_footer: Option<KeyToggleHandler>,
    pub on_toggle_file: Option<KeyToggleHandler>,
    pub on_copy: Option<CopyTextHandler>,
    pub on_fork: Option<ForkTurnHandler>,
}

/// Renders the optional Turn Diff Summary Bar followed by the muted turn micro-action row.
pub fn render_turn_footer(
    row: &TurnFooterRow,
    ctx: &TurnFooterRenderContext<'_>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let mut stack = div().flex().flex_col().w_full();

    if !row.diff_files.is_empty() {
        stack = stack.child(render_diff_summary_card(row, ctx, theme, cx));
    }

    stack = stack.child(render_micro_action_row(row, ctx, theme, cx));

    stack.into_any_element()
}

fn render_diff_summary_card(
    row: &TurnFooterRow,
    ctx: &TurnFooterRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let is_open = ctx.expanded_diff_footers.contains(&row.key);
    let file_count = row.diff_files.len();

    let files_label = if file_count == 1 {
        tr!(cx, "chat.files_changed_one")
    } else {
        tr!(cx, "chat.files_changed_many", count = file_count)
    };

    let chevron = if is_open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };

    let header_hover = theme.bg_control;
    let footer_key_left = row.key.clone();

    let mut left_summary = div()
        .id(SharedString::from(format!("{}-summary-toggle", row.key)))
        .flex()
        .items_center()
        .gap(px(6.0))
        .flex_1()
        .min_w_0()
        .h_full()
        .cursor_pointer()
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(files_label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(3.0))
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .child(
                    div()
                        .text_color(theme.diff.add_fg)
                        .child(format!("+{}", row.total_added)),
                )
                .child(
                    div()
                        .text_color(theme.diff.del_fg)
                        .child(format!("-{}", row.total_deleted)),
                ),
        )
        .child(Icon::new(chevron).size(px(14.0)).color(theme.fg_muted));

    if let Some(on_toggle) = ctx.on_toggle_footer.as_ref().map(Rc::clone) {
        left_summary = left_summary.on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(footer_key_left.clone(), window, cx);
        });
    }

    let review_hover_bg = theme.bg_control_hover;
    let review_hover_fg = theme.fg_primary;
    let footer_key_review = row.key.clone();

    let mut review_btn = div()
        .id(SharedString::from(format!("{}-review", row.key)))
        .flex()
        .items_center()
        .gap(px(5.0))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control)
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.fg_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(review_hover_bg).text_color(review_hover_fg))
        .child(
            Icon::new(IconName::FileCode)
                .size(px(14.0))
                .color(theme.fg_secondary),
        )
        .child(tr!(cx, "chat.review"));

    if let Some(on_review) = ctx.on_review_footer.as_ref().map(Rc::clone) {
        review_btn = review_btn.on_click(move |_event: &ClickEvent, window, cx| {
            on_review(footer_key_review.clone(), window, cx);
        });
    }

    let mut card = div()
        .flex()
        .flex_col()
        .w_full()
        .mt(px(12.0))
        .mb(px(6.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .h(px(44.0))
                .px(px(14.0))
                .child(left_summary)
                .child(review_btn),
        );

    if is_open {
        let mut file_list = div()
            .flex()
            .flex_col()
            .w_full()
            .border_t_1()
            .border_color(theme.border_subtle);

        for (file_idx, file) in row.diff_files.iter().enumerate() {
            let file_key = SharedString::from(format!("{}-file-{file_idx}", row.key));
            let file_open = ctx.expanded_diff_files.contains(&file_key);

            let file_chevron = if file_open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            };

            let toggle_key = file_key.clone();

            let mut file_header = div()
                .id(SharedString::from(format!("{file_key}-row")))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .h(px(34.0))
                .px(px(14.0))
                .cursor_pointer()
                .hover(move |s| s.bg(header_hover))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(file.badge.color(theme))
                                .child(file.badge.label),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.5))
                                .text_color(theme.fg_primary)
                                .child(file.path.clone()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(3.0))
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .child(
                                    div()
                                        .text_color(theme.diff.add_fg)
                                        .child(format!("+{}", file.added)),
                                )
                                .child(
                                    div()
                                        .text_color(theme.diff.del_fg)
                                        .child(format!("-{}", file.deleted)),
                                ),
                        )
                        .child(Icon::new(file_chevron).size(px(13.0)).color(theme.fg_muted)),
                );

            if file_idx > 0 {
                file_header = file_header.border_t_1().border_color(theme.border_subtle);
            }

            if let Some(on_toggle_file) = ctx.on_toggle_file.as_ref().map(Rc::clone) {
                file_header = file_header.on_click(move |_event: &ClickEvent, window, cx| {
                    on_toggle_file(toggle_key.clone(), window, cx);
                });
            }

            file_list = file_list.child(file_header);

            if file_open {
                file_list = file_list.child(render_inline_diff_preview(file, theme));
            }
        }

        card = card.child(file_list);
    }

    card.into_any_element()
}

/// Renders bounded unified diff lines for a single `FileDiffSummary`.
pub fn render_inline_diff_preview(file: &FileDiffSummary, theme: &Theme) -> AnyElement {
    let code_size = theme.typography.code_font_size;

    let mut box_el = div()
        .flex()
        .flex_col()
        .w_full()
        .bg(theme.bg_code)
        .border_t_1()
        .border_color(theme.border_subtle)
        .py(px(6.0))
        .font_family("Menlo")
        .text_size(px(code_size.min(12.0)))
        .line_height(px(18.0));

    for line in file.lines.iter().take(INITIAL_VISIBLE_DIFF_LINES) {
        let (row_bg, marker, fg) = match line.kind {
            DiffLineKind::Added => (theme.diff.add_bg, "+", theme.diff.add_fg),
            DiffLineKind::Removed => (theme.diff.del_bg, "-", theme.diff.del_fg),
            DiffLineKind::Context => (Hsla::transparent_black(), " ", theme.fg_secondary),
        };

        let line_no = line
            .new_line
            .or(line.old_line)
            .map_or_else(String::new, |num| num.to_string());

        box_el = box_el.child(
            div()
                .flex()
                .items_start()
                .w_full()
                .bg(row_bg)
                .px(px(10.0))
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(30.0))
                        .flex_shrink_0()
                        .text_color(theme.fg_muted)
                        .child(line_no),
                )
                .child(
                    div()
                        .w(px(10.0))
                        .flex_shrink_0()
                        .text_color(fg)
                        .child(marker),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.fg_primary)
                        .child(line.text.clone()),
                ),
        );
    }

    if file.lines.len() > INITIAL_VISIBLE_DIFF_LINES || file.truncated {
        box_el = box_el.child(
            div()
                .px(px(14.0))
                .pt(px(4.0))
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child("..."),
        );
    }

    box_el.into_any_element()
}

fn render_micro_action_row(
    row: &TurnFooterRow,
    ctx: &TurnFooterRenderContext<'_>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let hover_bg = theme.bg_control;
    let hover_fg = theme.fg_primary;
    let fg_muted = theme.fg_muted;
    let copy_text = row.copy_text.clone();
    let copy_tooltip = tr!(cx, "chat.copy");
    let fork_tooltip = tr!(cx, "chat.fork");
    let timestamp = format_exact_timestamp(row.ended_at_ms, ctx.now_ms);
    let row_key = row.key.clone();
    let turn = row.turn;
    let show_actions = ctx.show_actions;
    let on_copy = ctx.on_copy.as_ref().map(Rc::clone);
    let on_fork = ctx.on_fork.as_ref().map(Rc::clone);

    div()
        .h(px(24.0))
        .mt(px(4.0))
        .mb(px(4.0))
        .with_spring(
            SharedString::from(format!("{row_key}-action-fade")),
            SpringAnimation::new(ACTION_FADE_SPRING)
                .to(show_actions)
                .with_epsilon(0.01),
            move |slot, phase: AnimationPhase| {
                let alpha = phase.0.clamp(0.0, 1.0);

                if !show_actions && alpha <= 0.01 {
                    return slot;
                }

                let mut actions = div()
                    .debug_selector({
                        let key = row_key.clone();

                        move || format!("turn-actions:{key}")
                    })
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h_full()
                    .opacity(alpha);

                if !copy_text.is_empty() {
                    let copy_group = SharedString::from(format!("{row_key}-copy-btn"));

                    let mut copy_btn = div()
                        .id(SharedString::from(format!("{row_key}-copy")))
                        .group(copy_group.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(6.0))
                        .opacity(0.55)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg).opacity(1.0))
                        .tooltip(tooltip_text(copy_tooltip))
                        .child(
                            svg()
                                .path(IconName::Copy.path())
                                .size(px(13.5))
                                .flex_shrink_0()
                                .text_color(fg_muted)
                                .group_hover(copy_group, move |s| s.text_color(hover_fg)),
                        );

                    if let Some(on_copy) = on_copy {
                        copy_btn = copy_btn.on_click(move |_event: &ClickEvent, window, cx| {
                            on_copy(copy_text.clone(), window, cx);
                        });
                    }

                    actions = actions.child(copy_btn);
                }

                let fork_group = SharedString::from(format!("{row_key}-fork-btn"));

                let mut fork_btn = div()
                    .id(SharedString::from(format!("{row_key}-fork")))
                    .group(fork_group.clone())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .opacity(0.55)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).opacity(1.0))
                    .tooltip(tooltip_text(fork_tooltip))
                    .child(
                        svg()
                            .path(IconName::GitFork.path())
                            .size(px(13.5))
                            .flex_shrink_0()
                            .text_color(fg_muted)
                            .group_hover(fork_group, move |s| s.text_color(hover_fg)),
                    );

                if let Some(on_fork) = on_fork {
                    fork_btn = fork_btn.on_click(move |_event: &ClickEvent, window, cx| {
                        on_fork(turn, window, cx);
                    });
                }

                actions = actions.child(fork_btn);

                if let Some(timestamp) = timestamp {
                    actions = actions.child(
                        div()
                            .ml(px(2.0))
                            .text_size(px(12.0))
                            .text_color(fg_muted)
                            .opacity(0.65)
                            .child(timestamp),
                    );
                }

                slot.child(actions)
            },
        )
        .into_any_element()
}

/// Formats a Unix millisecond timestamp into an exact local wall-clock string.
///
/// Uses `HH:MM` for messages on the same local date as `now_ms`, `MM-DD HH:MM`
/// for earlier dates within the same local year, and `YYYY-MM-DD HH:MM` otherwise.
pub fn format_exact_timestamp(timestamp_ms: u64, now_ms: u64) -> Option<SharedString> {
    if timestamp_ms == 0 {
        return None;
    }

    let ts_millis = i64::try_from(timestamp_ms).ok()?;
    let dt = DateTime::from_timestamp_millis(ts_millis)?.with_timezone(&Local);

    let now = i64::try_from(now_ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .map(|instant| instant.with_timezone(&Local));

    let formatted = match now {
        Some(now_dt) if dt.date_naive() == now_dt.date_naive() => dt.format("%H:%M").to_string(),
        Some(now_dt) if dt.year() == now_dt.year() => dt.format("%m-%d %H:%M").to_string(),
        _ => dt.format("%Y-%m-%d %H:%M").to_string(),
    };

    Some(SharedString::from(formatted))
}
