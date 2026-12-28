//! Search hit row renderers and highlighted match line formatting for `QuickSearchDialog`.

use gpui::{
    AnyElement, Context, FontWeight, HighlightStyle, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledText, div, px,
};
use nmd_app_core::quick_search::QuickSearchTarget;
use nmd_i18n::tr;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::{ConversationSearchHit, HighlightedText, WorkspaceSearchHit};
use nmd_ui::{
    ActiveTheme, Icon, IconName, StyledExt, h_between_gap, h_flex, h_stack, text_el, tooltip_text,
    trunc_text, v_stack,
};

use crate::app_state::{display_chat_title, format_relative_time};
use crate::views::picker_helpers::{provider_leading_icon, resolve_chat_provider_meta};
use crate::views::quick_search_dialog::QuickSearchDialog;

pub(super) enum RenderedRow<'a> {
    Chat(&'a ConversationSearchHit),
    Workspace(&'a WorkspaceSearchHit),
}

impl QuickSearchDialog {
    pub(super) fn render_conversation_row(
        &self,
        index: usize,
        hit: &ConversationSearchHit,
        is_selected: bool,
        current_ms: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let row_bg = if is_selected {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let (_, provider_logo, provider_accent) = {
            let store = self.store.read(cx);
            resolve_chat_provider_meta(store, hit.provider_id.as_ref(), hit.provider_type)
        };

        let leading =
            provider_leading_icon(provider_logo, theme.fg_muted, provider_accent.as_deref());

        let target = QuickSearchTarget::Chat {
            chat_id: hit.chat_id.clone(),
            lifecycle: hit.lifecycle,
            matched_item_id: hit.matched_item_id.clone(),
            matched_seq: hit.matched_seq,
            matched_turn: hit.matched_turn,
        };

        let title_el: AnyElement = if hit.title.text.trim().is_empty() {
            trunc_text(13.0, theme.fg_primary, display_chat_title("", cx))
                .font_weight(FontWeight::MEDIUM)
                .into_any_element()
        } else {
            render_highlighted_line(
                &hit.title,
                px(13.0),
                FontWeight::MEDIUM,
                theme.fg_primary,
                theme.accent,
                FontWeight::SEMIBOLD,
            )
        };

        let workspace_tag = h_stack(4.0)
            .flex_shrink_0()
            .text_size(px(12.0))
            .text_color(theme.fg_muted)
            .child(
                Icon::new(IconName::Folder)
                    .size(px(12.0))
                    .color(theme.fg_muted),
            )
            .child(hit.workspace_name.clone());

        let mut content_col = v_stack(3.0)
            .flex_min_w_0()
            .child(h_stack(8.0).min_w_0().child(title_el).child(workspace_tag));

        if let Some(snippet) = &hit.snippet {
            content_col = content_col.child(render_highlighted_line(
                snippet,
                px(12.0),
                FontWeight::NORMAL,
                theme.fg_muted,
                theme.accent,
                FontWeight::MEDIUM,
            ));
        }

        let mut trailing = h_stack(6.0).flex_shrink_0();

        match hit.lifecycle {
            ChatLifecycle::Archived => {
                trailing = trailing.child(
                    h_flex()
                        .id(("quick-search-archived-badge", index))
                        .tooltip(tooltip_text(tr!(cx, "search.archived_tooltip")))
                        .child(
                            Icon::new(IconName::Archive)
                                .size(px(13.0))
                                .color(theme.fg_muted),
                        ),
                );
            }
            ChatLifecycle::Closed => {
                trailing = trailing.child(
                    h_flex()
                        .id(("quick-search-closed-badge", index))
                        .tooltip(tooltip_text(tr!(cx, "search.closed_tooltip")))
                        .child(
                            Icon::new(IconName::History)
                                .size(px(13.0))
                                .color(theme.fg_muted),
                        ),
                );
            }
            ChatLifecycle::Open => {}
        }

        trailing = trailing.child(text_el(
            11.5,
            theme.fg_muted,
            format_relative_time(hit.updated_at_ms, current_ms),
        ));

        h_between_gap(12.0)
            .id(("quick-search-row", index))
            .w_full()
            .pad_xy(10.0, 8.0)
            .rounded(px(8.0))
            .bg(row_bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.activate_target(&target, cx);
            }))
            .child(
                h_stack(10.0)
                    .flex_min_w_0()
                    .child(div().flex_shrink_0().child(leading))
                    .child(content_col),
            )
            .child(trailing)
            .into_any_element()
    }

    pub(super) fn render_workspace_row(
        &self,
        index: usize,
        ws: &WorkspaceSearchHit,
        is_selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let row_bg = if is_selected {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let target = QuickSearchTarget::Workspace(ws.workspace_id.clone());

        h_stack(10.0)
            .id(("quick-search-row", index))
            .w_full()
            .pad_xy(10.0, 8.0)
            .rounded(px(8.0))
            .bg(row_bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.activate_target(&target, cx);
            }))
            .child(
                Icon::new(IconName::Folder)
                    .size(px(15.0))
                    .color(theme.fg_muted),
            )
            .child(
                v_stack(2.0)
                    .flex_min_w_0()
                    .child(render_highlighted_line(
                        &ws.name,
                        px(13.0),
                        FontWeight::MEDIUM,
                        theme.fg_primary,
                        theme.accent,
                        FontWeight::SEMIBOLD,
                    ))
                    .child(render_highlighted_line(
                        &ws.root_path,
                        px(11.5),
                        FontWeight::NORMAL,
                        theme.fg_muted,
                        theme.accent,
                        FontWeight::MEDIUM,
                    )),
            )
            .into_any_element()
    }
}

fn render_highlighted_line(
    highlighted: &HighlightedText,
    font_size: gpui::Pixels,
    base_weight: FontWeight,
    base_color: gpui::Hsla,
    match_color: gpui::Hsla,
    match_weight: FontWeight,
) -> AnyElement {
    let text = SharedString::from(highlighted.text.clone());

    let styled = if highlighted.match_ranges.is_empty() {
        StyledText::new(text)
    } else {
        let highlight_style = HighlightStyle {
            color: Some(match_color),
            font_weight: Some(match_weight),
            ..HighlightStyle::default()
        };

        let runs: Vec<_> = highlighted
            .match_ranges
            .iter()
            .cloned()
            .map(|range| (range, highlight_style))
            .collect();

        StyledText::new(text).with_highlights(runs)
    };

    div()
        .min_w_0()
        .truncate()
        .text_size(font_size)
        .font_weight(base_weight)
        .text_color(base_color)
        .child(styled)
        .into_any_element()
}
