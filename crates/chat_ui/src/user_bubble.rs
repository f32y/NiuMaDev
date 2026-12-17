//! Right-aligned floating user message bubble with file chips and a bottom copy action.

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Window, div, px, relative,
};
use nmd_i18n::tr;
use nmd_protocol::chat::FileReferenceKind;
use nmd_ui::{ActiveTheme, FileIcon, HoverActionBar, HoverActionItem, IconName, SurfaceRim};

use crate::diff_summary::format_exact_timestamp;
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

    let surface = theme.elevated_surface();

    let chat_size = theme.typography.body_font_size;
    let chat_line_height = px(chat_size * theme.typography.body_line_height);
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
            let is_dir = file_ref.kind == FileReferenceKind::Directory;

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
                    .child(
                        FileIcon::from_path(&file_ref.relative_path, is_dir, false).size(px(12.5)),
                    )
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
        let row_key_lazy = row_key.clone();

        let action_bar = HoverActionBar::new(format!("{row_key}-action-fade"), show_actions)
            .height(px(22.0))
            .align_end()
            .pr(px(6.0))
            .debug_selector(format!("user-actions:{row_key}"))
            .items_lazy(move || {
                let mut items = Vec::with_capacity(3);

                if let Some(timestamp) = format_exact_timestamp(created_at_ms, now_ms) {
                    items.push(HoverActionItem::label(timestamp));
                }

                if let Some(handler) = on_rewind.as_ref().map(Rc::clone) {
                    items.push(
                        HoverActionItem::button(
                            format!("{row_key_lazy}-rewind"),
                            IconName::RotateCcw,
                            rewind_tooltip.clone(),
                        )
                        .with_debug_selector(format!("user-rewind:turn-{turn}"))
                        .with_on_click(move |_event, window, cx| {
                            handler(turn, window, cx);
                        }),
                    );
                }

                if has_copy {
                    let mut copy_item = HoverActionItem::button(
                        format!("{row_key_lazy}-copy"),
                        IconName::Copy,
                        copy_tooltip.clone(),
                    );

                    if let Some(handler) = on_copy.as_ref().map(Rc::clone) {
                        let copy_text = copy_text.clone();

                        copy_item = copy_item.with_on_click(move |_event, window, cx| {
                            handler(copy_text.clone(), window, cx);
                        });
                    }

                    items.push(copy_item);
                }

                items
            });

        column = column.child(action_bar);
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
