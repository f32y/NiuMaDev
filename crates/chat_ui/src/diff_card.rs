//! Unified `DiffCard` component with dual line-number gutters, collapsed `⋯` hunk separators,
//! bounded `160`-line initial render with on-demand expand, and Copy Patch / Open / Reveal actions.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledText, Window, div, px,
    svg,
};
use nmd_ui::{ActiveTheme, Icon, IconName, Theme, tooltip_text, tr};

use crate::diff_stats::{DiffLineKind, FileDiffSummary, INITIAL_VISIBLE_DIFF_LINES};
use crate::highlight::{HighlightRequest, peek_or_queue_diff_highlight};

pub type DiffCardToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type DiffCardTextHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

/// Callbacks and expansion state for rendering one `DiffCard`.
pub struct DiffCardRenderContext {
    pub card_key: SharedString,
    pub expanded_all: bool,
    pub show_header: bool,
    pub on_toggle_expand_all: Option<DiffCardToggleHandler>,
    pub on_copy_patch: Option<DiffCardTextHandler>,
    pub on_open_file: Option<DiffCardTextHandler>,
    pub on_reveal_file: Option<DiffCardTextHandler>,
}

/// Renders a unified diff card shared by `TurnDiffSummary` expanded files and `WorkGroup` edits.
pub fn render_diff_card(
    file: &FileDiffSummary,
    ctx: &DiffCardRenderContext,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let code_size = theme.typography.code_font_size.min(12.0);
    let hover_bg = theme.bg_control_hover;

    let mut root = div()
        .debug_selector({
            let key = ctx.card_key.clone();

            move || format!("diff-card:{key}")
        })
        .flex()
        .flex_col()
        .w_full()
        .bg(theme.bg_code);

    if ctx.show_header {
        let mut actions = div().flex().items_center().gap(px(2.0)).flex_shrink_0();

        if let Some(on_copy) = ctx.on_copy_patch.as_ref().map(Rc::clone) {
            let file_for_copy = file.clone();
            let key = ctx.card_key.clone();

            actions = actions.child(render_diff_action_btn(
                SharedString::from(format!("{}-copy-patch", ctx.card_key)),
                move || format!("diff-copy:{key}"),
                IconName::Copy,
                tr!(cx, "chat.copy_patch"),
                theme,
                move |_event, window, cx| {
                    let patch = SharedString::from(file_for_copy.to_unified_patch());

                    on_copy(patch, window, cx);
                },
            ));
        }

        if let Some(on_open) = ctx.on_open_file.as_ref().map(Rc::clone) {
            let path = file.path.clone();
            let key = ctx.card_key.clone();

            actions = actions.child(render_diff_action_btn(
                SharedString::from(format!("{}-open-file", ctx.card_key)),
                move || format!("diff-open:{key}"),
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
            let key = ctx.card_key.clone();

            actions = actions.child(render_diff_action_btn(
                SharedString::from(format!("{}-reveal-file", ctx.card_key)),
                move || format!("diff-reveal:{key}"),
                IconName::Folder,
                tr!(cx, "chat.reveal_file"),
                theme,
                move |_event, window, cx| {
                    on_reveal(path.clone(), window, cx);
                },
            ));
        }

        let toolbar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .h(px(30.0))
            .px(px(10.0))
            .bg(theme.bg_control)
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.0))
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
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.5))
                            .text_color(theme.fg_secondary)
                            .child(file.path.clone()),
                    ),
            )
            .child(actions);

        root = root.child(toolbar);
    }

    let total_lines = file.lines.len();

    let visible_limit = if ctx.expanded_all {
        total_lines
    } else {
        total_lines.min(INITIAL_VISIBLE_DIFF_LINES)
    };

    let highlighted_lines =
        peek_or_queue_diff_highlight(file, visible_limit, theme, pending_highlights);

    let mut body = div()
        .flex()
        .flex_col()
        .w_full()
        .py(px(4.0))
        .font_family(theme.mono_font_family.clone())
        .text_size(px(code_size))
        .line_height(px(18.0));

    for (line_idx, line) in file.lines.iter().take(visible_limit).enumerate() {
        match line.kind {
            DiffLineKind::HunkSeparator { omitted } => {
                let omitted_label = if omitted > 0 {
                    tr!(cx, "chat.unchanged_lines", count = omitted)
                } else {
                    line.text.clone()
                };

                body = body.child(
                    div()
                        .debug_selector(|| "diff-hunk-separator".to_string())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .w_full()
                        .px(px(10.0))
                        .py(px(2.0))
                        .my(px(2.0))
                        .bg(theme.bg_control)
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child("⋯")
                                .child(omitted_label),
                        )
                        .child(div().flex_shrink_0().opacity(0.75).child(line.text.clone())),
                );
            }
            DiffLineKind::Context | DiffLineKind::Added | DiffLineKind::Removed => {
                let (row_bg, marker, marker_fg, text_fg) = match line.kind {
                    DiffLineKind::Added => {
                        (theme.diff.add_bg, "+", theme.diff.add_fg, theme.fg_primary)
                    }
                    DiffLineKind::Removed => {
                        (theme.diff.del_bg, "-", theme.diff.del_fg, theme.fg_primary)
                    }
                    DiffLineKind::Context => (
                        Hsla::transparent_black(),
                        " ",
                        theme.fg_muted,
                        theme.fg_secondary,
                    ),
                    DiffLineKind::HunkSeparator { .. } => unreachable!(),
                };

                let old_num = line.old_line.map_or_else(String::new, |n| n.to_string());
                let new_num = line.new_line.map_or_else(String::new, |n| n.to_string());

                let code_el: AnyElement = match highlighted_lines
                    .as_ref()
                    .and_then(|lines| lines.get(line_idx))
                {
                    Some(runs) if !runs.is_empty() => StyledText::new(line.text.clone())
                        .with_highlights(runs.iter().cloned())
                        .into_any_element(),
                    _ => line.text.clone().into_any_element(),
                };

                body = body.child(
                    div()
                        .flex()
                        .items_start()
                        .w_full()
                        .bg(row_bg)
                        .px(px(8.0))
                        .gap(px(6.0))
                        .child(
                            div()
                                .w(px(34.0))
                                .flex_shrink_0()
                                .text_right()
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .opacity(0.75)
                                .child(old_num),
                        )
                        .child(
                            div()
                                .w(px(34.0))
                                .flex_shrink_0()
                                .pr(px(4.0))
                                .border_r_1()
                                .border_color(theme.border_subtle)
                                .text_right()
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .opacity(0.75)
                                .child(new_num),
                        )
                        .child(
                            div()
                                .w(px(12.0))
                                .flex_shrink_0()
                                .text_color(marker_fg)
                                .child(marker),
                        )
                        .child(div().flex_1().min_w_0().text_color(text_fg).child(code_el)),
                );
            }
        }
    }

    root = root.child(body);

    if total_lines > INITIAL_VISIBLE_DIFF_LINES {
        let remaining = total_lines - INITIAL_VISIBLE_DIFF_LINES;
        let toggle_key = ctx.card_key.clone();
        let selector_key = ctx.card_key.clone();

        let (label, icon, selector_prefix) = if ctx.expanded_all {
            (
                tr!(cx, "chat.collapse_output"),
                IconName::ChevronUp,
                "diff-collapse",
            )
        } else {
            (
                tr!(cx, "chat.show_more_lines", count = remaining),
                IconName::ChevronDown,
                "diff-expand",
            )
        };

        let mut expand_bar = div()
            .id(SharedString::from(format!("{}-expand-bar", ctx.card_key)))
            .debug_selector(move || format!("{selector_prefix}:{selector_key}"))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(5.0))
            .w_full()
            .h(px(28.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control)
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(Icon::new(icon).size(px(12.0)).color(theme.fg_muted))
            .child(label);

        if let Some(on_toggle) = ctx.on_toggle_expand_all.as_ref().map(Rc::clone) {
            expand_bar = expand_bar.on_click(move |_event: &ClickEvent, window, cx| {
                on_toggle(toggle_key.clone(), window, cx);
            });
        }

        root = root.child(expand_bar);
    }

    if file.truncated && (ctx.expanded_all || total_lines <= INITIAL_VISIBLE_DIFF_LINES) {
        root = root.child(
            div()
                .px(px(12.0))
                .py(px(5.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(tr!(cx, "chat.diff_truncated")),
        );
    }

    root.into_any_element()
}

pub(crate) fn render_diff_action_btn(
    id: SharedString,
    selector: impl Fn() -> String + 'static,
    icon: IconName,
    tooltip: SharedString,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;
    let hover_fg = theme.fg_primary;
    let btn_group = SharedString::from(format!("{id}-icon-group"));

    div()
        .id(id)
        .debug_selector(selector)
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
