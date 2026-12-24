//! Unified `DiffCard` component with dual line-number gutters, collapsed `⋯` hunk separators,
//! bounded `160`-line initial render with on-demand expand, and Copy Patch / Open / Reveal actions.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px, svg,
};
use nmd_i18n::{reveal_file_label, tr};
use nmd_ui::{ActiveTheme, Icon, IconName, Theme, tooltip_text};

use crate::diff_body::DiffBodyElement;
use crate::diff_stats::{FileDiffSummary, INITIAL_VISIBLE_DIFF_LINES};
use crate::diff_theme::{ActiveDiffTheme, DiffThemeColors};
use crate::highlight::{HighlightRequest, peek_or_queue_diff_highlight};

pub type DiffCardToggleHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

/// Builds the namespaced `markdown_view_toggles` key for expanding a diff card beyond its
/// initial line cap while preserving `card_key` for element IDs and debug selectors.
pub fn diff_body_toggle_key(card_key: &str) -> SharedString {
    SharedString::from(format!("{card_key}-diff-body"))
}

/// Callbacks and expansion state for rendering one `DiffCard`.
pub struct DiffCardRenderContext {
    pub card_key: SharedString,
    pub expanded_all: bool,
    pub on_toggle_expand_all: Option<DiffCardToggleHandler>,
}

/// Renders a unified diff card shared by `TurnDiffSummary` expanded files and `WorkGroup` edits.
pub fn render_diff_card(
    file: &FileDiffSummary,
    ctx: &DiffCardRenderContext,
    pending_highlights: &mut Vec<HighlightRequest>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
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

    let total_lines = file.lines.len();

    let visible_limit = if ctx.expanded_all {
        total_lines
    } else {
        total_lines.min(INITIAL_VISIBLE_DIFF_LINES)
    };

    let highlight_lookup =
        peek_or_queue_diff_highlight(file, visible_limit, theme, pending_highlights);

    let diff_theme = cx.diff_theme();

    root = root.child(DiffBodyElement::new(
        file.clone(),
        visible_limit,
        highlight_lookup,
        theme,
        diff_theme,
    ));

    if total_lines > INITIAL_VISIBLE_DIFF_LINES {
        let remaining = total_lines - INITIAL_VISIBLE_DIFF_LINES;
        let toggle_key = diff_body_toggle_key(ctx.card_key.as_ref());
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

pub(crate) fn render_diff_stat_counts(
    added: usize,
    deleted: usize,
    text_size: gpui::Pixels,
    diff_theme: DiffThemeColors,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(3.0))
        .flex_shrink_0()
        .text_size(text_size)
        .font_weight(FontWeight::MEDIUM)
        .child(
            div()
                .text_color(diff_theme.add_fg)
                .child(format!("+{added}")),
        )
        .child(
            div()
                .text_color(diff_theme.del_fg)
                .child(format!("-{deleted}")),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_diff_quick_actions(
    key: &SharedString,
    row_group: SharedString,
    is_open: bool,
    can_open: bool,
    file: &FileDiffSummary,
    open_id_suffix: &'static str,
    open_selector_prefix: &'static str,
    reveal_id_suffix: &'static str,
    reveal_selector_prefix: &'static str,
    on_copy: Option<&DiffCardToggleHandler>,
    on_open_file: Option<&DiffCardToggleHandler>,
    on_reveal_file: Option<&DiffCardToggleHandler>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let mut quick_actions = div().flex().items_center().gap(px(2.0)).flex_shrink_0();

    if !is_open {
        quick_actions = quick_actions
            .opacity(0.0)
            .group_hover(row_group, |s| s.opacity(1.0));
    }

    if let Some(on_copy) = on_copy.map(Rc::clone) {
        let file_for_copy = file.clone();
        let copy_selector_key = key.clone();

        quick_actions = quick_actions.child(render_diff_action_btn(
            SharedString::from(format!("{key}-copy-patch")),
            move || format!("diff-copy:{copy_selector_key}"),
            IconName::Copy,
            tr!(cx, "chat.copy_patch"),
            theme,
            move |_event, window, cx| {
                const ASYNC_PATCH_LINE_THRESHOLD: usize = 64;
                const ASYNC_PATCH_BYTE_THRESHOLD: usize = 16 * 1024;

                if file_for_copy.lines.len() <= ASYNC_PATCH_LINE_THRESHOLD
                    && file_for_copy.total_text_bytes <= ASYNC_PATCH_BYTE_THRESHOLD
                {
                    let patch = SharedString::from(file_for_copy.to_unified_patch());

                    on_copy(patch, window, cx);
                } else {
                    let file_bg = file_for_copy.clone();
                    let on_copy_cb = Rc::clone(&on_copy);

                    window
                        .spawn(cx, async move |cx| {
                            let patch = cx
                                .background_executor()
                                .spawn(
                                    async move { SharedString::from(file_bg.to_unified_patch()) },
                                )
                                .await;

                            let _ = cx.update(|window, cx| {
                                on_copy_cb(patch, window, cx);
                            });
                        })
                        .detach();
                }
            },
        ));
    }

    if can_open && let Some(on_open) = on_open_file.map(Rc::clone) {
        let path = file.path.clone();
        let open_selector_key = key.clone();

        quick_actions = quick_actions.child(render_diff_action_btn(
            SharedString::from(format!("{key}-{open_id_suffix}")),
            move || format!("{open_selector_prefix}:{open_selector_key}"),
            IconName::ExternalLink,
            tr!(cx, "chat.open_file"),
            theme,
            move |_event, window, cx| {
                on_open(path.clone(), window, cx);
            },
        ));
    }

    if let Some(on_reveal) = on_reveal_file.map(Rc::clone) {
        let path = file.path.clone();
        let reveal_selector_key = key.clone();

        quick_actions = quick_actions.child(render_diff_action_btn(
            SharedString::from(format!("{key}-{reveal_id_suffix}")),
            move || format!("{reveal_selector_prefix}:{reveal_selector_key}"),
            IconName::Folder,
            reveal_file_label(cx),
            theme,
            move |_event, window, cx| {
                on_reveal(path.clone(), window, cx);
            },
        ));
    }

    quick_actions.into_any_element()
}
