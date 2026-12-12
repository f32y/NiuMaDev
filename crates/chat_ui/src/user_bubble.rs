//! Right-aligned floating user message bubble with file chips and a bottom copy action.

use std::rc::Rc;

use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, ClickEvent, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, SpringAnimation, StatefulInteractiveElement, Styled,
    StyledText, Window, div, px, relative, svg,
};
use nmd_i18n::tr;
use nmd_ui::{ActiveTheme, IconName, SurfaceRim, tooltip_text};

use crate::diff_summary::{ACTION_FADE_SPRING, format_exact_timestamp};
use crate::grouper::UserRow;
use crate::image_cache::{
    ImageDecodeRequest, ImageGalleryItem, ImageOpenHandler, render_image_thumbnail_strip,
};
use crate::selection::SelectionRenderContext;

pub type UserCopyHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type UserRewindHandler = Rc<dyn Fn(u32, &mut Window, &mut App)>;

pub type UserHoverHandler = Rc<dyn Fn(bool, &mut Window, &mut App)>;

pub struct UserBubbleRenderContext<'a> {
    pub now_ms: u64,
    pub show_actions: bool,
    pub selection: Option<&'a SelectionRenderContext<'a>>,
    pub on_hover: Option<UserHoverHandler>,
    pub on_copy: Option<UserCopyHandler>,
    pub on_rewind: Option<UserRewindHandler>,
    pub on_open_image: Option<ImageOpenHandler>,
}

/// Renders a right-aligned adaptive-width user message bubble (`20px` radius, `max_w 75%`)
/// with a compact timestamp and copy button aligned directly below the bubble.
///
/// The bottom action row fades smoothly in and out according to `show_actions` without shifting
/// layout height.
pub fn render_user_bubble(
    row: &UserRow,
    ctx: &UserBubbleRenderContext<'_>,
    pending_images: &mut Vec<ImageDecodeRequest>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let surface = if theme.is_dark() {
        theme.bg_popover
    } else {
        theme.bg_panel
    };

    let chat_size = theme.typography.chat_font_size;
    let chat_line_height = px(chat_size * theme.typography.chat_line_height);
    let hover_bg = theme.bg_control;
    let hover_fg = theme.fg_primary;
    let fg_muted = theme.fg_muted;
    let copy_text = row.text.clone();
    let row_key = row.key.clone();

    let mut bubble_body = div().flex().flex_col().min_w_0().gap(px(8.0));

    if !row.attachments.is_empty() {
        let gallery_items: Vec<ImageGalleryItem> = row
            .attachments
            .iter()
            .map(ImageGalleryItem::from_blob_ref)
            .collect();

        bubble_body = bubble_body.child(render_image_thumbnail_strip(
            &format!("{}-att", row.key),
            &gallery_items,
            88.0,
            pending_images,
            ctx.on_open_image.as_ref(),
            cx,
        ));
    }

    if !row.references.is_empty() {
        let mut chips = div().flex().flex_wrap().items_center().gap(px(6.0));

        for file_ref in &row.references {
            chips = chips.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_inline_code)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .child(format!("@{}", file_ref.relative_path)),
            );
        }

        bubble_body = bubble_body.child(chips);
    }

    if !row.text.is_empty() {
        let text_el: AnyElement = if let Some(sel_ctx) = ctx.selection {
            sel_ctx
                .wrap_text(
                    StyledText::new(row.text.clone()),
                    row.text.clone(),
                    Vec::new(),
                    None,
                )
                .into_any_element()
        } else {
            row.text.clone().into_any_element()
        };

        bubble_body = bubble_body.child(
            div()
                .text_size(px(chat_size))
                .line_height(chat_line_height)
                .text_color(theme.fg_primary)
                .child(text_el),
        );
    }

    let bubble = div()
        .relative()
        .max_w_full()
        .min_w_0()
        .px(px(16.0))
        .py(px(10.0))
        .rounded(px(20.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(surface)
        .shadow(theme.shadow_glass.clone())
        .child(SurfaceRim::specular_top(
            px(20.0),
            theme.surface_specular_top,
        ))
        .child(bubble_body);

    let mut column = div()
        .id(SharedString::from(format!("user-hover-{row_key}")))
        .flex()
        .flex_col()
        .items_end()
        .min_w_0()
        .gap(px(4.0))
        .max_w(relative(0.75))
        .child(bubble);

    let has_copy = !row.text.is_empty();
    let has_rewind = ctx.on_rewind.is_some();
    let created_at_ms = row.created_at_ms;
    let now_ms = ctx.now_ms;
    let has_timestamp = created_at_ms > 0;
    let show_actions = ctx.show_actions;
    let on_copy = ctx.on_copy.clone();
    let on_rewind = ctx.on_rewind.clone();
    let turn = row.turn;

    if has_copy || has_rewind || has_timestamp {
        if let Some(on_hover) = ctx.on_hover.clone() {
            column = column.on_hover(move |hovered, window, cx| {
                on_hover(*hovered, window, cx);
            });
        }

        let copy_tooltip = tr!(cx, "chat.copy");
        let rewind_tooltip = tr!(cx, "chat.rewind");

        let action_row = div()
            .flex()
            .items_center()
            .justify_end()
            .h(px(22.0))
            .pr(px(6.0))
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

                            move || format!("user-actions:{key}")
                        })
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .h_full()
                        .opacity(alpha);

                    if let Some(timestamp) = format_exact_timestamp(created_at_ms, now_ms) {
                        actions = actions.child(
                            div()
                                .text_size(px(12.0))
                                .text_color(fg_muted)
                                .opacity(0.65)
                                .whitespace_nowrap()
                                .child(timestamp),
                        );
                    }

                    if let Some(handler) = on_rewind.clone() {
                        let btn_group = SharedString::from(format!("{row_key}-rewind-btn"));

                        let rewind_button = div()
                            .id(SharedString::from(format!("{row_key}-rewind")))
                            .debug_selector(move || format!("user-rewind:turn-{turn}"))
                            .group(btn_group.clone())
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(22.0))
                            .rounded(px(6.0))
                            .opacity(0.55)
                            .hover(move |s| s.bg(hover_bg).opacity(1.0))
                            .cursor_pointer()
                            .tooltip(tooltip_text(rewind_tooltip.clone()))
                            .on_click(move |_event: &ClickEvent, window, cx| {
                                handler(turn, window, cx);
                            })
                            .child(
                                svg()
                                    .path(IconName::RotateCcw.path())
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(fg_muted)
                                    .group_hover(btn_group, move |s| s.text_color(hover_fg)),
                            );

                        actions = actions.child(rewind_button);
                    }

                    if has_copy {
                        let btn_group = SharedString::from(format!("{row_key}-copy-btn"));

                        let mut copy_button = div()
                            .id(SharedString::from(format!("{row_key}-copy")))
                            .group(btn_group.clone())
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(22.0))
                            .rounded(px(6.0))
                            .opacity(0.55)
                            .hover(move |s| s.bg(hover_bg).opacity(1.0))
                            .cursor_pointer()
                            .tooltip(tooltip_text(copy_tooltip.clone()))
                            .child(
                                svg()
                                    .path(IconName::Copy.path())
                                    .size(px(13.5))
                                    .flex_shrink_0()
                                    .text_color(fg_muted)
                                    .group_hover(btn_group, move |s| s.text_color(hover_fg)),
                            );

                        if let Some(handler) = on_copy.clone() {
                            copy_button =
                                copy_button.on_click(move |_event: &ClickEvent, window, cx| {
                                    handler(copy_text.clone(), window, cx);
                                });
                        }

                        actions = actions.child(copy_button);
                    }

                    slot.child(actions)
                },
            );

        column = column.child(action_row);
    }

    div()
        .flex()
        .justify_end()
        .w_full()
        .mt(px(20.0))
        .mb(px(10.0))
        .child(column)
        .into_any_element()
}
