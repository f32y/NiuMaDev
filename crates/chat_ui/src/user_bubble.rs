//! Right-aligned floating user message bubble with standalone media collage, file chips,
//! and a bottom copy/rewind action bar.

use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Div, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ObjectFit, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled,
    StyledImage, StyledText, Window, div, img, px, relative,
};
use nmd_i18n::tr;
use nmd_protocol::chat::FileReferenceKind;
use nmd_ui::{
    ActiveTheme, FileIcon, HoverActionBar, HoverActionItem, Icon, IconName, SurfaceRim,
    tooltip_text,
};

use crate::diff_summary::format_exact_timestamp;
use crate::grouper::UserRow;
use crate::image_cache::{
    ImageCacheEntry, ImageContextMenuHandler, ImageDecodeRequest, ImageGalleryItem,
    ImageLightboxRequest, ImageLoadTier, ImageOpenHandler, attach_image_context_menu,
    compute_inline_display_size_with_authored, peek_image_dimensions, peek_or_queue_image,
};
use crate::selection::SelectionRenderContext;

const USER_SINGLE_IMAGE_MAX_WIDTH: f32 = 320.0;
const USER_SINGLE_IMAGE_MAX_HEIGHT: f32 = 240.0;
const USER_COLLAGE_WIDTH: f32 = 320.0;
const USER_COLLAGE_TWO_HEIGHT: f32 = 160.0;
const USER_COLLAGE_THREE_HEIGHT: f32 = 192.0;
const USER_COLLAGE_PAIR_ROW_HEIGHT: f32 = 104.0;
const USER_COLLAGE_LONE_ROW_HEIGHT: f32 = 120.0;
const USER_MEDIA_RADIUS: f32 = 18.0;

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
    pub on_image_context_menu: Option<ImageContextMenuHandler>,
}

/// Renders a right-aligned user message (`max_w 75%`) with standalone image media or collage
/// above an optional text/reference bubble (`20px` radius) and a bottom hover action bar.
///
/// Image-only user messages omit the text bubble shell; mixed messages stack the media block
/// directly above the bubble. The bottom action row fades smoothly according to `show_actions`
/// without shifting layout height.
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

    let has_images = !row.attachments.is_empty();
    let has_text_or_refs = !row.text.is_empty() || !row.references.is_empty();

    let mut column = div()
        .id(SharedString::from(format!("user-hover-{row_key}")))
        .flex()
        .flex_col()
        .items_end()
        .min_w_0()
        .gap(px(4.0))
        .max_w(relative(0.75));

    if has_images {
        let gallery: Rc<[ImageGalleryItem]> = row
            .attachments
            .iter()
            .map(ImageGalleryItem::from_blob_ref)
            .collect();

        column = column.child(render_user_media_block(
            row.key.as_ref(),
            &gallery,
            has_text_or_refs,
            pending_images,
            ctx.on_open_image.as_ref(),
            ctx.on_image_context_menu.as_ref(),
            cx,
        ));
    }

    if has_text_or_refs || !has_images {
        let mut bubble_body = div().flex().flex_col().min_w_0().gap(px(8.0));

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
                            FileIcon::from_path(&file_ref.relative_path, is_dir, false)
                                .size(px(12.5)),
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

        let bubble_key = row_key.clone();

        let mut bubble = div()
            .debug_selector(move || format!("user-bubble:{bubble_key}"))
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

        if has_images {
            bubble = bubble.rounded_tr(px(8.0));
        }

        column = column.child(bubble);
    }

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

#[allow(clippy::too_many_arguments)]
fn render_user_media_block(
    row_key: &str,
    gallery: &Rc<[ImageGalleryItem]>,
    has_bubble_below: bool,
    pending_images: &mut Vec<ImageDecodeRequest>,
    on_open_image: Option<&ImageOpenHandler>,
    on_context_menu: Option<&ImageContextMenuHandler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let border_hover = theme.border_strong;
    let media_debug_key = SharedString::from(format!("user-media:{row_key}"));

    let mut frame = div()
        .debug_selector(move || media_debug_key.to_string())
        .max_w_full()
        .rounded(px(USER_MEDIA_RADIUS))
        .border_1()
        .border_color(theme.border_subtle)
        .overflow_hidden()
        .shadow(theme.shadow_glass.clone())
        .hover(move |s| s.border_color(border_hover));

    if has_bubble_below {
        frame = frame.rounded_br(px(6.0));
    }

    match gallery.len() {
        1 => {
            let item = &gallery[0];

            let cached =
                peek_or_queue_image(&item.source, ImageLoadTier::Inline, 0, pending_images);

            let natural_dims = match &cached {
                Some(ImageCacheEntry::Ready(asset)) => {
                    Some((asset.natural_width, asset.natural_height))
                }
                _ => peek_image_dimensions(&item.source),
            };

            let (w, h) = compute_inline_display_size_with_authored(
                natural_dims,
                item.authored_width_px,
                item.authored_height_px,
                USER_SINGLE_IMAGE_MAX_WIDTH,
                USER_SINGLE_IMAGE_MAX_HEIGHT,
            );

            let tile = build_user_media_tile(
                row_key,
                gallery,
                0,
                cached,
                ObjectFit::Contain,
                on_open_image,
                on_context_menu,
                cx,
            )
            .size_full();

            frame
                .w(px(w))
                .h(px(h))
                .bg(theme.bg_panel)
                .child(tile)
                .into_any_element()
        }
        2 => {
            let left = render_collage_tile(
                row_key,
                gallery,
                0,
                pending_images,
                on_open_image,
                on_context_menu,
                cx,
            )
            .flex_1()
            .h_full()
            .min_w_0();

            let right = render_collage_tile(
                row_key,
                gallery,
                1,
                pending_images,
                on_open_image,
                on_context_menu,
                cx,
            )
            .flex_1()
            .h_full()
            .min_w_0();

            frame
                .w(px(USER_COLLAGE_WIDTH))
                .h(px(USER_COLLAGE_TWO_HEIGHT))
                .flex()
                .flex_row()
                .gap(px(1.0))
                .bg(theme.border_subtle)
                .child(left)
                .child(right)
                .into_any_element()
        }
        3 => {
            let hero = render_collage_tile(
                row_key,
                gallery,
                0,
                pending_images,
                on_open_image,
                on_context_menu,
                cx,
            )
            .w(relative(0.6))
            .h_full()
            .flex_shrink_0();

            let top_right = render_collage_tile(
                row_key,
                gallery,
                1,
                pending_images,
                on_open_image,
                on_context_menu,
                cx,
            )
            .flex_1()
            .w_full()
            .min_h_0();

            let bottom_right = render_collage_tile(
                row_key,
                gallery,
                2,
                pending_images,
                on_open_image,
                on_context_menu,
                cx,
            )
            .flex_1()
            .w_full()
            .min_h_0();

            let right_col = div()
                .flex()
                .flex_col()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .gap(px(1.0))
                .child(top_right)
                .child(bottom_right);

            frame
                .w(px(USER_COLLAGE_WIDTH))
                .h(px(USER_COLLAGE_THREE_HEIGHT))
                .flex()
                .flex_row()
                .gap(px(1.0))
                .bg(theme.border_subtle)
                .child(hero)
                .child(right_col)
                .into_any_element()
        }
        _ => {
            let mut grid = frame
                .w(px(USER_COLLAGE_WIDTH))
                .flex()
                .flex_col()
                .gap(px(1.0))
                .bg(theme.border_subtle);

            let total = gallery.len();

            let mut idx = 0;

            while idx < total {
                if idx + 1 < total {
                    let first = render_collage_tile(
                        row_key,
                        gallery,
                        idx,
                        pending_images,
                        on_open_image,
                        on_context_menu,
                        cx,
                    )
                    .flex_1()
                    .h_full()
                    .min_w_0();

                    let second = render_collage_tile(
                        row_key,
                        gallery,
                        idx + 1,
                        pending_images,
                        on_open_image,
                        on_context_menu,
                        cx,
                    )
                    .flex_1()
                    .h_full()
                    .min_w_0();

                    grid = grid.child(
                        div()
                            .flex()
                            .flex_row()
                            .w_full()
                            .h(px(USER_COLLAGE_PAIR_ROW_HEIGHT))
                            .gap(px(1.0))
                            .child(first)
                            .child(second),
                    );

                    idx += 2;
                } else {
                    let lone = render_collage_tile(
                        row_key,
                        gallery,
                        idx,
                        pending_images,
                        on_open_image,
                        on_context_menu,
                        cx,
                    )
                    .w_full()
                    .h(px(USER_COLLAGE_LONE_ROW_HEIGHT));

                    grid = grid.child(lone);

                    idx += 1;
                }
            }

            grid.into_any_element()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_collage_tile(
    row_key: &str,
    gallery: &Rc<[ImageGalleryItem]>,
    index: usize,
    pending_images: &mut Vec<ImageDecodeRequest>,
    on_open_image: Option<&ImageOpenHandler>,
    on_context_menu: Option<&ImageContextMenuHandler>,
    cx: &App,
) -> Stateful<Div> {
    let cached = peek_or_queue_image(
        &gallery[index].source,
        ImageLoadTier::Thumbnail,
        0,
        pending_images,
    );

    build_user_media_tile(
        row_key,
        gallery,
        index,
        cached,
        ObjectFit::Cover,
        on_open_image,
        on_context_menu,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_user_media_tile(
    row_key: &str,
    gallery: &Rc<[ImageGalleryItem]>,
    index: usize,
    cached: Option<ImageCacheEntry>,
    fit: ObjectFit,
    on_open_image: Option<&ImageOpenHandler>,
    on_context_menu: Option<&ImageContextMenuHandler>,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let item = &gallery[index];
    let tile_id = SharedString::from(format!("{row_key}-att-img-{index}"));
    let debug_id = tile_id.clone();

    let (inner, tooltip_label): (AnyElement, SharedString) = match cached {
        Some(ImageCacheEntry::Ready(asset)) => (
            img(Arc::clone(&asset.render_image))
                .size_full()
                .object_fit(fit)
                .into_any_element(),
            item.label.clone(),
        ),
        Some(ImageCacheEntry::Failed(reason)) => (
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(4.0))
                .px(px(6.0))
                .bg(theme.bg_control)
                .child(
                    Icon::new(IconName::CircleAlert)
                        .size(px(15.0))
                        .color(theme.fg_muted),
                )
                .into_any_element(),
            reason,
        ),
        None => (
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.bg_control)
                .child(
                    Icon::new(IconName::Image)
                        .size(px(18.0))
                        .color(theme.fg_muted),
                )
                .into_any_element(),
            item.label.clone(),
        ),
    };

    let mut tile = div()
        .id(tile_id)
        .debug_selector(move || debug_id.to_string())
        .bg(theme.bg_panel)
        .overflow_hidden()
        .cursor_pointer()
        .tooltip(tooltip_text(tooltip_label))
        .child(inner);

    if let Some(handler) = on_open_image.cloned() {
        let gallery_for_click = Rc::clone(gallery);

        tile = tile
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_event: &ClickEvent, window, cx| {
                cx.stop_propagation();

                handler(
                    ImageLightboxRequest {
                        images: gallery_for_click.to_vec(),
                        initial_index: index,
                    },
                    window,
                    cx,
                );
            });
    }

    attach_image_context_menu(tile, Rc::clone(gallery), index, on_context_menu)
}
