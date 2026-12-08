//! Turn diff summary card (`N files changed +A -D` + `Review`) and muted turn micro-action row.

use std::collections::HashSet;
use std::rc::Rc;

use chrono::{DateTime, Datelike, Local};
use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, ClickEvent, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString, SpringAnimation, SpringConfig,
    StatefulInteractiveElement, Styled, Window, div, px, svg,
};
use nmd_protocol::chat::ToolDiffChangeKind;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, CollapsibleReveal, Icon, IconName, Theme,
    render_rotating_chevron, tooltip_text, tr,
};

use crate::diff_card::{DiffCardRenderContext, render_diff_card};
use crate::diff_stats::split_display_file_path;
use crate::grouper::TurnFooterRow;
use crate::highlight::HighlightRequest;

/// Maximum number of file rows shown inside an expanded turn diff card before pagination.
pub const INITIAL_VISIBLE_DIFF_FILES: usize = 20;

/// Critically damped spring curve shared by message action bar fade-in and fade-out transitions.
pub(crate) const ACTION_FADE_SPRING: SpringConfig = SpringConfig::new(780.0, 56.0, 1.0);

pub type KeyToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type CopyTextHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type ForkTurnHandler = Rc<dyn Fn(u32, &mut Window, &mut App)>;

pub struct TurnFooterRenderContext<'a> {
    pub now_ms: u64,
    pub workspace_root: Option<&'a str>,
    pub show_actions: bool,
    pub expanded_diff_footers: &'a AnimatedDisclosureSet,
    pub expanded_diff_file_lists: &'a HashSet<SharedString>,
    pub expanded_diff_files: &'a AnimatedDisclosureSet,
    pub expanded_diff_bodies: &'a HashSet<SharedString>,
    pub on_toggle_footer: Option<KeyToggleHandler>,
    pub on_review_footer: Option<KeyToggleHandler>,
    pub on_show_all_files: Option<KeyToggleHandler>,
    pub on_toggle_file: Option<KeyToggleHandler>,
    pub on_toggle_diff_body: Option<KeyToggleHandler>,
    pub on_copy: Option<CopyTextHandler>,
    pub on_open_file: Option<CopyTextHandler>,
    pub on_reveal_file: Option<CopyTextHandler>,
    pub on_fork: Option<ForkTurnHandler>,
}

/// Renders the optional Turn Diff Summary Bar followed by the muted turn micro-action row.
pub fn render_turn_footer(
    row: &TurnFooterRow,
    ctx: &TurnFooterRenderContext<'_>,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let mut stack = div().flex().flex_col().w_full();

    if !row.diff_files.is_empty() {
        stack = stack.child(render_diff_summary_card(
            row,
            ctx,
            theme,
            pending_highlights,
            cx,
        ));
    }

    stack = stack.child(render_micro_action_row(row, ctx, theme, cx));

    stack.into_any_element()
}

fn render_diff_summary_card(
    row: &TurnFooterRow,
    ctx: &TurnFooterRenderContext<'_>,
    theme: &Theme,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let is_open = ctx.expanded_diff_footers.is_open(&row.key);
    let is_mounted = ctx.expanded_diff_footers.is_mounted(&row.key);
    let initial_open = ctx.expanded_diff_footers.initial_open(&row.key);
    let file_count = row.diff_files.len();

    let files_label = if file_count == 1 {
        tr!(cx, "chat.files_changed_one")
    } else {
        tr!(cx, "chat.files_changed_many", count = file_count)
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
        .child(render_rotating_chevron(
            SharedString::from(format!("{}-summary-chevron", row.key)),
            is_open,
            px(14.0),
            theme.fg_muted,
        ));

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

    if is_mounted {
        let show_all_files = ctx.expanded_diff_file_lists.contains(&row.key);

        let visible_count = if show_all_files {
            file_count
        } else {
            file_count.min(INITIAL_VISIBLE_DIFF_FILES)
        };

        let remaining_count = file_count.saturating_sub(visible_count);

        let mut file_list = div()
            .flex()
            .flex_col()
            .w_full()
            .border_t_1()
            .border_color(theme.border_subtle);

        for (file_idx, file) in row.diff_files.iter().take(visible_count).enumerate() {
            let file_key = SharedString::from(format!("{}-file-{file_idx}", row.key));
            let file_open = ctx.expanded_diff_files.is_open(&file_key);
            let file_mounted = ctx.expanded_diff_files.is_mounted(&file_key);
            let file_initial_open = ctx.expanded_diff_files.initial_open(&file_key);

            let toggle_key = file_key.clone();
            let row_selector_key = file_key.clone();
            let row_group = SharedString::from(format!("{file_key}-hover-group"));
            let is_deleted = file.change_kind == ToolDiffChangeKind::Deleted;
            let can_open = !is_deleted;

            let (base_name, dir_name) =
                split_display_file_path(file.path.as_ref(), ctx.workspace_root);

            let mut quick_actions = div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .flex_shrink_0()
                .opacity(0.0)
                .group_hover(row_group.clone(), |s| s.opacity(1.0));

            if can_open && let Some(on_open) = ctx.on_open_file.as_ref().map(Rc::clone) {
                let path = file.path.clone();
                let open_selector_key = file_key.clone();

                quick_actions = quick_actions.child(render_file_row_action_btn(
                    SharedString::from(format!("{file_key}-row-open")),
                    move || format!("diff-row-open:{open_selector_key}"),
                    IconName::ExternalLink,
                    tr!(cx, "chat.open_file"),
                    theme,
                    move |_event, window, cx| {
                        on_open(path.clone(), window, cx);
                    },
                ));
            }

            if let Some(on_reveal) = ctx.on_reveal_file.as_ref().map(Rc::clone) {
                let path = file.path.clone();
                let reveal_selector_key = file_key.clone();

                quick_actions = quick_actions.child(render_file_row_action_btn(
                    SharedString::from(format!("{file_key}-row-reveal")),
                    move || format!("diff-row-reveal:{reveal_selector_key}"),
                    IconName::Folder,
                    tr!(cx, "chat.reveal_file"),
                    theme,
                    move |_event, window, cx| {
                        on_reveal(path.clone(), window, cx);
                    },
                ));
            }

            let mut badge_el = div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(file.badge.color(theme))
                .child(file.badge.label);

            if is_deleted {
                badge_el = badge_el.opacity(0.65);
            }

            let mut base_name_el = div()
                .flex_shrink_0()
                .font_family(theme.mono_font_family.clone())
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .child(base_name);

            if is_deleted {
                let deleted_selector_key = file_key.clone();

                base_name_el = base_name_el
                    .debug_selector(move || format!("diff-file-deleted:{deleted_selector_key}"))
                    .text_color(theme.fg_muted)
                    .line_through();
            } else {
                base_name_el = base_name_el.text_color(theme.fg_primary);
            }

            let mut left_info = div()
                .flex()
                .items_center()
                .gap(px(7.0))
                .min_w_0()
                .flex_1()
                .child(badge_el)
                .child(base_name_el);

            if let Some(dir) = dir_name {
                left_info = left_info.child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(dir),
                );
            }

            let mut file_header = div()
                .id(SharedString::from(format!("{file_key}-row")))
                .debug_selector(move || format!("diff-file-row:{row_selector_key}"))
                .group(row_group)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .h(px(34.0))
                .px(px(14.0))
                .cursor_pointer()
                .hover(move |s| s.bg(header_hover))
                .child(left_info)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .child(quick_actions)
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
                        .child(render_rotating_chevron(
                            SharedString::from(format!("{file_key}-chevron")),
                            file_open,
                            px(13.0),
                            theme.fg_muted,
                        )),
                );

            if file_idx > 0 {
                file_header = file_header.border_t_1().border_color(theme.border_subtle);
            }

            if let Some(on_toggle_file) = ctx.on_toggle_file.as_ref().map(Rc::clone) {
                file_header = file_header.on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_toggle_file(toggle_key.clone(), window, cx);
                });
            }

            file_list = file_list.child(file_header);

            if file_mounted {
                let diff_ctx = DiffCardRenderContext {
                    card_key: file_key.clone(),
                    expanded_all: ctx.expanded_diff_bodies.contains(&file_key),
                    show_header: true,
                    on_toggle_expand_all: ctx.on_toggle_diff_body.as_ref().map(Rc::clone),
                    on_copy_patch: ctx.on_copy.as_ref().map(Rc::clone),
                    on_open_file: ctx.on_open_file.as_ref().map(Rc::clone),
                    on_reveal_file: ctx.on_reveal_file.as_ref().map(Rc::clone),
                };

                let diff_selector = file_key.clone();

                file_list = file_list.child(
                    div()
                        .w_full()
                        .debug_selector(move || format!("diff-file-reveal:{diff_selector}"))
                        .child(
                            CollapsibleReveal::new(
                                SharedString::from(format!("{file_key}-reveal")),
                                file_open,
                                render_diff_card(file, &diff_ctx, pending_highlights, cx),
                            )
                            .initial_open(file_initial_open),
                        ),
                );
            }
        }

        if remaining_count > 0 {
            let show_more_key = row.key.clone();
            let show_more_selector = row.key.clone();
            let show_more_hover_fg = theme.fg_primary;

            let mut show_more_btn = div()
                .id(SharedString::from(format!("{}-show-more-files", row.key)))
                .debug_selector(move || format!("diff-show-more:{show_more_selector}"))
                .flex()
                .items_center()
                .justify_center()
                .w_full()
                .h(px(32.0))
                .rounded_b(px(11.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .cursor_pointer()
                .hover(move |s| s.bg(header_hover).text_color(show_more_hover_fg))
                .child(tr!(cx, "chat.show_more_files", count = remaining_count));

            if let Some(on_show_all) = ctx.on_show_all_files.as_ref().map(Rc::clone) {
                show_more_btn = show_more_btn.on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_show_all(show_more_key.clone(), window, cx);
                });
            }

            file_list = file_list.child(show_more_btn);
        }

        let footer_selector = row.key.clone();

        card = card.child(
            div()
                .w_full()
                .debug_selector(move || format!("diff-footer-reveal:{footer_selector}"))
                .child(
                    CollapsibleReveal::new(
                        SharedString::from(format!("{}-footer-reveal", row.key)),
                        is_open,
                        file_list,
                    )
                    .initial_open(initial_open),
                ),
        );
    }

    card.into_any_element()
}

fn render_file_row_action_btn<S, F>(
    id: SharedString,
    debug_selector: S,
    icon: IconName,
    tooltip: SharedString,
    theme: &Theme,
    on_click: F,
) -> AnyElement
where
    S: Fn() -> String + 'static,
    F: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
{
    let hover_bg = theme.bg_control_hover;
    let hover_fg = theme.fg_primary;
    let btn_group = SharedString::from(format!("{id}-icon-group"));

    div()
        .id(id)
        .debug_selector(debug_selector)
        .group(btn_group.clone())
        .flex()
        .items_center()
        .justify_center()
        .size(px(22.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(tooltip_text(tooltip))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(move |event, window, cx| {
            cx.stop_propagation();

            on_click(event, window, cx);
        })
        .child(
            svg()
                .path(icon.path())
                .size(px(12.5))
                .flex_shrink_0()
                .text_color(theme.fg_muted)
                .group_hover(btn_group, move |s| s.text_color(hover_fg)),
        )
        .into_any_element()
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
                let fork_selector_key = row_key.clone();

                let mut fork_btn = div()
                    .id(SharedString::from(format!("{row_key}-fork")))
                    .debug_selector(move || format!("turn-fork:{fork_selector_key}"))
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
