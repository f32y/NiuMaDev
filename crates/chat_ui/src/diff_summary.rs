//! Turn diff summary card (`N files changed +A -D` + `Review`) and muted turn micro-action row.

use std::collections::HashSet;
use std::rc::Rc;

use chrono::{DateTime, Datelike, Local};
use gpui::{
    AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::ToolDiffChangeType;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, CollapsibleReveal, FileIcon, HoverActionBar,
    HoverActionItem, Icon, IconName, Theme, render_rotating_chevron,
};

use crate::diff_card::{
    DiffCardRenderContext, diff_body_toggle_key, render_diff_card, render_diff_quick_actions,
    render_diff_stat_counts,
};
use crate::diff_stats::split_display_file_path;
use crate::diff_theme::ActiveDiffTheme;
use crate::disclosures::{
    DisclosureKind, DisclosureMountQuery, DisclosureStateExt, DisclosureToggleHandler,
};
use crate::grouper::TurnFooterRow;
use crate::highlight::HighlightRequest;

/// Maximum number of file rows shown inside an expanded turn diff card before pagination.
pub const INITIAL_VISIBLE_DIFF_FILES: usize = 20;

pub type KeyToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type CopyTextHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type ForkTurnHandler = Rc<dyn Fn(u32, &mut Window, &mut App)>;

pub struct TurnFooterRenderContext<'a> {
    pub now_ms: u64,
    pub workspace_root: Option<&'a str>,
    pub show_actions: bool,
    pub disclosures: &'a AnimatedDisclosureSet,
    pub expanded_diff_file_lists: &'a HashSet<SharedString>,
    pub markdown_view_toggles: Option<&'a HashSet<SharedString>>,
    pub on_toggle_disclosure: Option<DisclosureToggleHandler>,
    pub on_review_footer: Option<KeyToggleHandler>,
    pub on_show_all_files: Option<KeyToggleHandler>,
    pub on_toggle_markdown_view: Option<KeyToggleHandler>,
    pub on_copy: Option<CopyTextHandler>,
    pub on_copy_turn: Option<ForkTurnHandler>,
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
    let is_open = ctx
        .disclosures
        .is_kind_open(DisclosureKind::DiffFooter, row.key.as_ref());
    let is_mounted = ctx
        .disclosures
        .is_kind_mounted(DisclosureKind::DiffFooter, row.key.as_ref());
    let initial_open = ctx
        .disclosures
        .kind_initial_open(DisclosureKind::DiffFooter, row.key.as_ref());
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
        .child(render_diff_stat_counts(
            row.total_added,
            row.total_deleted,
            px(13.0),
            cx.diff_theme(),
        ))
        .child(render_rotating_chevron(
            SharedString::from(format!("{}-summary-chevron", row.key)),
            is_open,
            px(14.0),
            theme.fg_muted,
        ));

    if let Some(on_toggle) = ctx.on_toggle_disclosure.as_ref().map(Rc::clone) {
        left_summary = left_summary.on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(
                DisclosureKind::DiffFooter,
                footer_key_left.clone(),
                window,
                cx,
            );
        });
    }

    let review_hover_bg = theme.bg_control;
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
            let file_open = ctx
                .disclosures
                .is_kind_open(DisclosureKind::DiffFile, file_key.as_ref());
            let file_mounted = ctx
                .disclosures
                .is_kind_mounted(DisclosureKind::DiffFile, file_key.as_ref());
            let file_initial_open = ctx
                .disclosures
                .kind_initial_open(DisclosureKind::DiffFile, file_key.as_ref());

            let toggle_key = file_key.clone();
            let row_selector_key = file_key.clone();
            let row_group = SharedString::from(format!("{file_key}-hover-group"));
            let is_deleted = file.change_type == ToolDiffChangeType::Deleted;
            let can_open = !is_deleted;
            let (base_name, dir_name) =
                split_display_file_path(file.path.as_ref(), ctx.workspace_root);

            let quick_actions = render_diff_quick_actions(
                &file_key,
                row_group.clone(),
                file_open,
                can_open,
                file,
                "row-open",
                "diff-row-open",
                "row-reveal",
                "diff-row-reveal",
                ctx.on_copy.as_ref(),
                ctx.on_open_file.as_ref(),
                ctx.on_reveal_file.as_ref(),
                theme,
                cx,
            );

            let mut icon_el = FileIcon::new(file.icon).size(px(14.0));

            if is_deleted {
                icon_el = icon_el.opacity(0.65);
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
                .child(icon_el)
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
                        .child(render_diff_stat_counts(
                            file.added,
                            file.deleted,
                            px(12.0),
                            cx.diff_theme(),
                        ))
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

            if let Some(on_toggle_file) = ctx.on_toggle_disclosure.as_ref().map(Rc::clone) {
                file_header = file_header
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_event: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        on_toggle_file(DisclosureKind::DiffFile, toggle_key.clone(), window, cx);
                    });
            }

            file_list = file_list.child(file_header);

            if file_mounted {
                let diff_toggle_key = diff_body_toggle_key(file_key.as_ref());

                let diff_ctx = DiffCardRenderContext {
                    card_key: file_key.clone(),
                    expanded_all: ctx
                        .markdown_view_toggles
                        .is_some_and(|set| set.contains(&diff_toggle_key)),
                    on_toggle_expand_all: ctx.on_toggle_markdown_view.as_ref().map(Rc::clone),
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
                                div()
                                    .w_full()
                                    .border_t_1()
                                    .border_color(theme.border_subtle)
                                    .child(render_diff_card(
                                        file,
                                        &diff_ctx,
                                        pending_highlights,
                                        cx,
                                    )),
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
                show_more_btn = show_more_btn
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_event: &ClickEvent, window, cx| {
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

fn render_micro_action_row(
    row: &TurnFooterRow,
    ctx: &TurnFooterRenderContext<'_>,
    _theme: &Theme,
    cx: &App,
) -> AnyElement {
    let row_key = row.key.clone();
    let row_key_lazy = row_key.clone();
    let has_copy_text = row.has_copy_text;
    let on_copy_turn = ctx.on_copy_turn.as_ref().map(Rc::clone);
    let on_fork = ctx.on_fork.as_ref().map(Rc::clone);
    let turn = row.turn;
    let ended_at_ms = row.ended_at_ms;
    let now_ms = ctx.now_ms;
    let copy_tooltip = tr!(cx, "chat.copy");
    let fork_tooltip = tr!(cx, "chat.fork");

    HoverActionBar::new(format!("{row_key}-action-fade"), ctx.show_actions)
        .height(px(24.0))
        .my(px(4.0))
        .debug_selector(format!("turn-actions:{row_key}"))
        .items_lazy(move || {
            let mut items = Vec::with_capacity(3);

            if has_copy_text {
                let mut copy_item = HoverActionItem::button(
                    format!("{row_key_lazy}-copy"),
                    IconName::Copy,
                    copy_tooltip.clone(),
                );

                if let Some(on_copy_turn) = on_copy_turn.as_ref().map(Rc::clone) {
                    copy_item = copy_item.with_on_click(move |_event, window, cx| {
                        on_copy_turn(turn, window, cx);
                    });
                }

                items.push(copy_item);
            }

            let mut fork_item = HoverActionItem::button(
                format!("{row_key_lazy}-fork"),
                IconName::GitFork,
                fork_tooltip.clone(),
            )
            .with_debug_selector(format!("turn-fork:{row_key_lazy}"));

            if let Some(on_fork) = on_fork.as_ref().map(Rc::clone) {
                fork_item = fork_item.with_on_click(move |_event, window, cx| {
                    on_fork(turn, window, cx);
                });
            }

            items.push(fork_item);

            if let Some(timestamp) = format_exact_timestamp(ended_at_ms, now_ms) {
                items.push(HoverActionItem::label(timestamp).with_margin_left(px(2.0)));
            }

            items
        })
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

#[cfg(test)]
mod tests {
    use super::format_exact_timestamp;

    #[test]
    fn exact_timestamp_formats_same_day_same_year_and_prior_year() {
        assert_eq!(format_exact_timestamp(0, 1_700_000_000_000), None);

        // Mid-year anchor avoids timezone date-boundary edge cases across UTC-12..UTC+14.
        let now_ms: u64 = 1_750_000_000_000;

        let same_day = format_exact_timestamp(now_ms, now_ms).expect("same-day timestamp");
        assert_eq!(same_day.len(), 5, "expected HH:MM, got {same_day}");
        assert_eq!(same_day.matches(':').count(), 1);
        assert!(!same_day.contains('-'));

        // 10 days earlier in June stays in the same local year on a different local date.
        let earlier_same_year_ms = now_ms - 10 * 86_400 * 1000;
        let same_year =
            format_exact_timestamp(earlier_same_year_ms, now_ms).expect("same-year timestamp");
        assert_eq!(same_year.len(), 11, "expected MM-DD HH:MM, got {same_year}");
        assert_eq!(same_year.matches('-').count(), 1);
        assert_eq!(same_year.matches(':').count(), 1);

        // 400 days earlier crosses into the prior local year everywhere.
        let prior_year_ms = now_ms - 400 * 86_400 * 1000;
        let prior_year =
            format_exact_timestamp(prior_year_ms, now_ms).expect("prior-year timestamp");

        assert_eq!(
            prior_year.len(),
            16,
            "expected YYYY-MM-DD HH:MM, got {prior_year}"
        );
        assert_eq!(prior_year.matches('-').count(), 2);
        assert_eq!(prior_year.matches(':').count(), 1);
    }
}
