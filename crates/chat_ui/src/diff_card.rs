//! Unified `DiffCard` component with dual line-number gutters, collapsed `⋯` hunk separators,
//! bounded `160`-line initial render with on-demand expand, and Copy Patch / Open / Reveal actions.

use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Pixels, SharedString, StatefulInteractiveElement, Styled, Window, div, px, svg,
};
use nmd_i18n::{reveal_file_label, tr};
use nmd_ui::{
    ActiveTheme, ExpandFooterBar, IconName, StyledExt, Theme, h_flex, h_stack, text_el,
    tooltip_text, v_flex,
};

use crate::diff_body::DiffBodyElement;
use crate::diff_stats::{FileDiffSummary, INITIAL_VISIBLE_DIFF_LINES};
use crate::diff_theme::{ActiveDiffTheme, DiffThemeColors};
use crate::highlight::{HighlightRequest, peek_or_queue_diff_highlight};
use crate::utils::on_stop_click;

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
    let total_lines = file.lines.len();

    let visible_limit = if ctx.expanded_all {
        total_lines
    } else {
        total_lines.min(INITIAL_VISIBLE_DIFF_LINES)
    };

    let highlight_lookup =
        peek_or_queue_diff_highlight(file, visible_limit, theme, pending_highlights);
    let key_for_dbg = ctx.card_key.clone();

    let mut root = v_flex()
        .debug_selector(move || format!("diff-card:{key_for_dbg}"))
        .w_full()
        .bg(theme.bg_code)
        .child(DiffBodyElement::new(
            file.clone(),
            visible_limit,
            highlight_lookup,
            theme,
            cx.diff_theme(),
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

        let mut expand_bar = ExpandFooterBar::new(
            SharedString::from(format!("{}-expand-bar", ctx.card_key)),
            label,
        )
        .debug_selector(move || format!("{selector_prefix}:{selector_key}"))
        .icon(icon)
        .height(px(28.0))
        .text_size(px(11.5))
        .text_color(theme.fg_secondary)
        .bg(theme.bg_control)
        .hover_bg(theme.bg_control_hover)
        .stop_propagation(false);

        if let Some(on_toggle) = ctx.on_toggle_expand_all.as_ref().map(Rc::clone) {
            expand_bar = expand_bar.on_click(move |_event: &ClickEvent, window, cx| {
                on_toggle(toggle_key.clone(), window, cx);
            });
        }

        root = root.child(expand_bar);
    }

    if file.truncated && (ctx.expanded_all || total_lines <= INITIAL_VISIBLE_DIFF_LINES) {
        root = root.child(
            text_el(11.0, theme.fg_muted, tr!(cx, "chat.diff_truncated"))
                .pad_xy(12.0, 5.0)
                .border_t_1()
                .border_color(theme.border_subtle),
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

    on_stop_click(
        h_flex()
            .id(id)
            .debug_selector(selector)
            .group(btn_group.clone())
            .justify_center()
            .size(px(22.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .tooltip(tooltip_text(tooltip))
            .child(
                svg()
                    .path(icon.path())
                    .size(px(12.5))
                    .flex_shrink_0()
                    .text_color(theme.fg_muted)
                    .group_hover(btn_group, move |s| s.text_color(hover_fg)),
            ),
        false,
        on_click,
    )
    .into_any_element()
}

pub(crate) fn render_diff_stat_counts(
    added: usize,
    deleted: usize,
    text_size: Pixels,
    diff_theme: DiffThemeColors,
) -> AnyElement {
    h_stack(3.0)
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
    let mut quick_actions = h_stack(2.0).flex_shrink_0();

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
                    on_copy(
                        SharedString::from(file_for_copy.to_unified_patch()),
                        window,
                        cx,
                    );
                } else {
                    let file_bg = file_for_copy.clone();
                    let on_copy_cb = Rc::clone(&on_copy);

                    window
                        .spawn(cx, async move |cx| {
                            let patch = cx
                                .background_spawn(async move {
                                    SharedString::from(file_bg.to_unified_patch())
                                })
                                .await;
                            let _ = cx.update(|window, cx| on_copy_cb(patch, window, cx));
                        })
                        .detach();
                }
            },
        ));
    }

    for (enabled, handler, id_suffix, selector_prefix, icon, tip) in [
        (
            can_open,
            on_open_file,
            open_id_suffix,
            open_selector_prefix,
            IconName::ExternalLink,
            tr!(cx, "chat.open_file"),
        ),
        (
            true,
            on_reveal_file,
            reveal_id_suffix,
            reveal_selector_prefix,
            IconName::Folder,
            reveal_file_label(cx),
        ),
    ] {
        if enabled && let Some(on_action) = handler.map(Rc::clone) {
            let path = file.path.clone();
            let selector_key = key.clone();

            quick_actions = quick_actions.child(render_diff_action_btn(
                SharedString::from(format!("{key}-{id_suffix}")),
                move || format!("{selector_prefix}:{selector_key}"),
                icon,
                tip,
                theme,
                move |_event, window, cx| on_action(path.clone(), window, cx),
            ));
        }
    }

    quick_actions.into_any_element()
}
