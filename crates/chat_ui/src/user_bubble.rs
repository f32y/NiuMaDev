//! Right-aligned floating user message bubble with standalone media collage, file chips,
//! and a bottom copy/rewind action bar.

use std::cell::RefCell;
use std::f32::consts::PI;
use std::panic::Location;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ClickEvent, ContentMask, Div, Element, ElementId,
    FontWeight, GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, MouseButton, ObjectFit, ParentElement, Pixels, SharedString, SpringState, Stateful,
    StatefulInteractiveElement, Style, Styled, StyledImage, StyledText, TextRun, TextStyle,
    Transformation, Window, div, fill, img, linear_color_stop, linear_gradient, point, px, radians,
    relative, size, svg,
};
use nmd_i18n::tr;
use nmd_protocol::chat::FileReferenceType;
use nmd_ui::{
    ActiveTheme, CollapsibleMotion, FileIcon, HoverActionBar, HoverActionItem, Icon, IconName,
    SurfaceRim, schedule_view_frame_tick, tooltip_text,
};

use crate::diff_summary::format_exact_timestamp;
use crate::grouper::UserRow;
use crate::image_cache::{
    ImageCacheEntry, ImageContextMenuHandler, ImageDecodeRequest, ImageGalleryItem,
    ImageLightboxRequest, ImageLoadTier, ImageOpenHandler, attach_image_context_menu,
    compute_inline_display_size_with_authored, peek_image_dimensions, peek_or_queue_image,
};
use crate::selection::{SelectionRenderContext, TextSelectionBinding};

/// Maximum number of wrapped visual lines shown in a collapsed user bubble.
pub const USER_BUBBLE_MAX_COLLAPSED_LINES: usize = 7;

const USER_TOGGLE_TOP_GAP_PX: f32 = 6.0;
const USER_TOGGLE_BAR_HEIGHT_PX: f32 = 29.0;
const USER_TOGGLE_FOOTER_TOTAL_PX: f32 = USER_TOGGLE_TOP_GAP_PX + USER_TOGGLE_BAR_HEIGHT_PX;
const USER_COLLAPSED_FADE_HEIGHT_PX: f32 = 18.0;
const USER_TOGGLE_FONT_SIZE_PX: f32 = 12.0;
const USER_TOGGLE_ICON_SIZE_PX: f32 = 12.0;
const USER_TOGGLE_ICON_GAP_PX: f32 = 4.0;
const USER_TOGGLE_HORIZONTAL_PADDING_PX: f32 = 16.0;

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

pub type UserToggleExpandHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

/// Returns the namespaced toggle key stored in `ChatView::expanded_code_blocks` for a user bubble.
pub fn user_bubble_expand_key(row_key: &str) -> SharedString {
    SharedString::from(format!("{row_key}-user-expand"))
}

pub struct UserBubbleRenderContext<'a> {
    pub now_ms: u64,
    pub show_actions: bool,
    pub is_expanded: bool,
    pub animate_transitions: bool,
    pub frame_interval: Option<Duration>,
    pub selection: Option<&'a SelectionRenderContext<'a>>,
    pub on_hover: Option<UserHoverHandler>,
    pub on_copy: Option<UserCopyHandler>,
    pub on_rewind: Option<UserRewindHandler>,
    pub on_toggle_expand: Option<UserToggleExpandHandler>,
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
                let is_dir = file_ref.reference_type == FileReferenceType::Directory;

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
            let selection_binding = ctx
                .selection
                .map(|sel_ctx| sel_ctx.allocate_text_binding(row.text.as_ref()));

            let toggle_label = if ctx.is_expanded {
                tr!(cx, "chat.collapse_content")
            } else {
                tr!(cx, "chat.show_more")
            };

            let text_el = CollapsibleUserTextElement {
                row_key: row_key.clone(),
                text: row.text.clone(),
                is_expanded: ctx.is_expanded,
                animate_transitions: ctx.animate_transitions,
                frame_interval: ctx.frame_interval,
                toggle_label,
                toggle_style: ToggleButtonStyle {
                    ui_font_family: theme.ui_font_family.clone(),
                    surface_bg: surface,
                    border_subtle: theme.border_subtle,
                    fg_secondary: theme.fg_secondary,
                    fg_primary: theme.fg_primary,
                    hover_bg: theme.bg_control_hover,
                },
                selection_binding,
                on_toggle: ctx.on_toggle_expand.clone(),
            };

            bubble_body = bubble_body.child(
                div()
                    .min_w_0()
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

#[derive(Clone, Copy, Debug)]
struct UserTextMeasureResult {
    content_width: Pixels,
    total_visual_lines: usize,
    overflows: bool,
    collapsed_byte_end: usize,
}

struct UserTextMeasureInput {
    text: SharedString,
    text_style: TextStyle,
    font_size: Pixels,
    line_height: Pixels,
    need_full_measure: bool,
    progress: f32,
    min_toggle_width: Pixels,
}

struct UserTextSpringState {
    spring: SpringState,
    target: f32,
    updated_at: Instant,
}

struct ToggleButtonStyle {
    ui_font_family: SharedString,
    surface_bg: Hsla,
    border_subtle: Hsla,
    fg_secondary: Hsla,
    fg_primary: Hsla,
    hover_bg: Hsla,
}

/// Custom GPUI `Element` that measures a user bubble's actual wrapped visual line count via
/// `WindowTextSystem::shape_text` at layout time, clamps overflowing messages to
/// [`USER_BUBBLE_MAX_COLLAPSED_LINES`] (7) lines with a soft bottom fade scrim, and animates
/// expand/collapse height, fade scrim, and chevron rotation on a critically damped spring
/// (`CollapsibleMotion`) with zero idle redraws and instant snapping under `reduce_motion`.
struct CollapsibleUserTextElement {
    row_key: SharedString,
    text: SharedString,
    is_expanded: bool,
    animate_transitions: bool,
    frame_interval: Option<Duration>,
    toggle_label: SharedString,
    toggle_style: ToggleButtonStyle,
    selection_binding: Option<TextSelectionBinding>,
    on_toggle: Option<UserToggleExpandHandler>,
}

type CachedUserTextMeasure = Rc<RefCell<Option<(Option<Pixels>, UserTextMeasureResult)>>>;

struct CollapsibleUserTextLayoutState {
    input: Rc<UserTextMeasureInput>,
    last_measure: CachedUserTextMeasure,
    progress: f32,
    done: bool,
}

struct CollapsibleUserTextPrepaint {
    text_el: AnyElement,
    text_bounds: Bounds<Pixels>,
    is_clipped: bool,
    scrim_alpha: f32,
    toggle_el: Option<AnyElement>,
}

fn widths_match(a: Pixels, b: Pixels) -> bool {
    (f32::from(a) - f32::from(b)).abs() < 0.5
}

fn opt_widths_match(a: Option<Pixels>, b: Option<Pixels>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => widths_match(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Counts actual wrapped visual lines at `wrap_width` using GPUI's text shaper.
///
/// When `!measure_all` (settled collapsed), stops as soon as the wrapped visual line count
/// exceeds [`USER_BUBBLE_MAX_COLLAPSED_LINES`] so huge multi-paragraph pasted messages never
/// shape hidden paragraphs beyond the 7-line preview.
fn measure_user_text(
    text: &SharedString,
    text_style: &TextStyle,
    font_size: Pixels,
    line_height: Pixels,
    wrap_width: Option<Pixels>,
    measure_all: bool,
    window: &Window,
) -> UserTextMeasureResult {
    let raw = text.as_ref();

    if raw.is_empty() {
        return UserTextMeasureResult {
            content_width: Pixels::ZERO,
            total_visual_lines: 0,
            overflows: false,
            collapsed_byte_end: 0,
        };
    }

    let mut content_width = Pixels::ZERO;
    let mut total_visual_lines = 0usize;

    // Single-paragraph fast path: zero String allocation and direct `line_layout_cache` sharing
    // with `StyledText`.
    if !raw.contains('\n') {
        let run = text_style.to_run(raw.len());

        let lines = window
            .text_system()
            .shape_text(text.clone(), font_size, &[run], wrap_width, None)
            .unwrap_or_default();

        for line in &lines {
            let line_size = line.size(line_height);

            content_width = content_width.max(line_size.width).ceil();
            total_visual_lines += line.wrap_boundaries.len() + 1;
        }

        if let Some(w) = wrap_width {
            content_width = content_width.min(w);
        }

        return UserTextMeasureResult {
            content_width,
            total_visual_lines,
            overflows: total_visual_lines > USER_BUBBLE_MAX_COLLAPSED_LINES,
            collapsed_byte_end: raw.len(),
        };
    }

    let mut collapsed_byte_end = raw.len();
    let mut overflows = false;
    let mut byte_offset = 0usize;
    let mut paragraphs = raw.split('\n').peekable();

    while let Some(para) = paragraphs.next() {
        let para_end = byte_offset + para.len();

        let para_visual_lines = if para.is_empty() {
            1
        } else {
            let run = text_style.to_run(para.len());

            let shaped = window
                .text_system()
                .shape_text(SharedString::new(para), font_size, &[run], wrap_width, None)
                .unwrap_or_default();

            let mut vlines = 0usize;

            for line in &shaped {
                let line_size = line.size(line_height);

                content_width = content_width.max(line_size.width).ceil();
                vlines += line.wrap_boundaries.len() + 1;
            }

            vlines.max(1)
        };

        total_visual_lines += para_visual_lines;

        if total_visual_lines > USER_BUBBLE_MAX_COLLAPSED_LINES {
            overflows = true;

            if !measure_all {
                collapsed_byte_end = para_end;

                break;
            }
        } else if total_visual_lines == USER_BUBBLE_MAX_COLLAPSED_LINES
            && paragraphs.peek().is_some()
        {
            overflows = true;

            if !measure_all {
                collapsed_byte_end = para_end;
                total_visual_lines += 1;

                break;
            }
        }

        byte_offset = para_end + 1;
    }

    if let Some(w) = wrap_width {
        content_width = content_width.min(w);
    }

    UserTextMeasureResult {
        content_width,
        total_visual_lines,
        overflows,
        collapsed_byte_end,
    }
}

fn build_user_bubble_toggle_button(
    row_key: &SharedString,
    is_expanded: bool,
    progress: f32,
    label: SharedString,
    style: &ToggleButtonStyle,
    on_toggle: Option<&UserToggleExpandHandler>,
) -> AnyElement {
    let selector_prefix = if is_expanded {
        "user-bubble-collapse"
    } else {
        "user-bubble-expand"
    };

    let selector_key = row_key.clone();
    let hover_bg = style.hover_bg;
    let hover_fg = style.fg_primary;
    let chevron_angle = progress.clamp(0.0, 1.0) * PI;

    let chevron = svg()
        .path(IconName::ChevronDown.path())
        .size(px(USER_TOGGLE_ICON_SIZE_PX))
        .flex_shrink_0()
        .text_color(style.fg_secondary)
        .with_transformation(Transformation::rotate(radians(chevron_angle)));

    let mut btn = div()
        .id(SharedString::from(format!("{row_key}-user-expand-toggle")))
        .debug_selector(move || format!("{selector_prefix}:{selector_key}"))
        .flex()
        .items_center()
        .justify_center()
        .gap(px(USER_TOGGLE_ICON_GAP_PX))
        .w_full()
        .flex_1()
        .rounded(px(8.0))
        .whitespace_nowrap()
        .font_family(style.ui_font_family.clone())
        .text_size(px(USER_TOGGLE_FONT_SIZE_PX))
        .line_height(px(16.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(style.fg_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .child(chevron)
        .child(label);

    if let Some(handler) = on_toggle.cloned() {
        let toggle_key = user_bubble_expand_key(row_key.as_ref());

        btn = btn
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_event: &ClickEvent, window, cx| {
                cx.stop_propagation();

                handler(toggle_key.clone(), window, cx);
            });
    }

    div()
        .flex()
        .flex_col()
        .w_full()
        .h_full()
        .pt(px(4.0))
        .border_t_1()
        .border_color(style.border_subtle)
        .child(btn)
        .into_any_element()
}

impl Element for CollapsibleUserTextElement {
    type RequestLayoutState = CollapsibleUserTextLayoutState;

    type PrepaintState = CollapsibleUserTextPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(SharedString::from(format!(
            "{}-user-text",
            self.row_key
        ))))
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let target = if self.is_expanded { 1.0 } else { 0.0 };

        let animate = self.animate_transitions && !cx.reduce_motion();

        let (progress, done) = window.with_element_state(
            global_id.expect("CollapsibleUserTextElement requires an ElementId"),
            |state: Option<UserTextSpringState>, _window| {
                let now = cx.background_executor().now();

                let mut state = state.unwrap_or(UserTextSpringState {
                    spring: SpringState {
                        position: target,
                        velocity: 0.0,
                    },
                    target,
                    updated_at: now,
                });

                let config = if self.is_expanded {
                    CollapsibleMotion::EXPAND_SPRING
                } else {
                    CollapsibleMotion::COLLAPSE_SPRING
                };

                if !animate {
                    state.spring = SpringState {
                        position: target,
                        velocity: 0.0,
                    };
                } else {
                    let elapsed = now.duration_since(state.updated_at).as_secs_f32();

                    if elapsed > 0.0 {
                        // Advance toward the previous target first so idle time before a toggle
                        // doesn't instantaneously jump the spring to the newly flipped target.
                        let prev_config = if state.target >= 0.5 {
                            CollapsibleMotion::EXPAND_SPRING
                        } else {
                            CollapsibleMotion::COLLAPSE_SPRING
                        };

                        state.spring = prev_config.step(state.spring, state.target, elapsed);
                    }
                }

                state.target = target;
                state.updated_at = now;

                let done = if !animate {
                    true
                } else {
                    let settled =
                        config.is_settled(state.spring, target, CollapsibleMotion::EPSILON);

                    if settled {
                        state.spring = SpringState {
                            position: target,
                            velocity: 0.0,
                        };
                    }

                    settled
                };

                let progress = state.spring.position.clamp(0.0, 1.0);

                ((progress, done), state)
            },
        );

        let text_style = window.text_style();
        let rem_size = window.rem_size();
        let font_size = text_style.font_size.to_pixels(rem_size);

        let line_height =
            window.pixel_snap(text_style.line_height.to_pixels(font_size.into(), rem_size));

        let mut toggle_font = text_style.font();

        toggle_font.family = self.toggle_style.ui_font_family.clone();
        toggle_font.weight = FontWeight::MEDIUM;

        let toggle_run = TextRun {
            len: self.toggle_label.len(),
            font: toggle_font,
            color: self.toggle_style.fg_secondary,
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        let label_w = window
            .text_system()
            .shape_line(
                self.toggle_label.clone(),
                px(USER_TOGGLE_FONT_SIZE_PX),
                &[toggle_run],
                None,
            )
            .width;

        let min_toggle_width = (label_w
            + px(USER_TOGGLE_ICON_SIZE_PX
                + USER_TOGGLE_ICON_GAP_PX
                + USER_TOGGLE_HORIZONTAL_PADDING_PX))
        .ceil();

        let need_full_measure = self.is_expanded || progress > 0.0;

        let input = Rc::new(UserTextMeasureInput {
            text: self.text.clone(),
            text_style,
            font_size,
            line_height,
            need_full_measure,
            progress,
            min_toggle_width,
        });

        let last_measure: CachedUserTextMeasure = Rc::new(RefCell::new(None));

        let input_cb = Rc::clone(&input);
        let last_measure_cb = Rc::clone(&last_measure);

        let layout_id = window.request_measured_layout(
            Style::default(),
            move |known_dims, available_space, window, _cx| {
                let wrap_width = known_dims
                    .width
                    .or(match available_space.width {
                        AvailableSpace::Definite(w) => Some(w),
                        _ => None,
                    })
                    .map(|w| w.max(px(1.0)));

                let mut slot = last_measure_cb.borrow_mut();

                let result = if let Some((cached_w, cached_res)) = slot.as_ref()
                    && opt_widths_match(*cached_w, wrap_width)
                {
                    *cached_res
                } else {
                    let res = measure_user_text(
                        &input_cb.text,
                        &input_cb.text_style,
                        input_cb.font_size,
                        input_cb.line_height,
                        wrap_width,
                        input_cb.need_full_measure,
                        window,
                    );

                    *slot = Some((wrap_width, res));

                    res
                };

                let full_h = input_cb.line_height * (result.total_visual_lines as f32);

                let text_h = if result.overflows {
                    let collapsed_h =
                        input_cb.line_height * (USER_BUBBLE_MAX_COLLAPSED_LINES as f32);

                    if input_cb.progress <= 0.0 {
                        collapsed_h
                    } else if input_cb.progress >= 1.0 {
                        full_h
                    } else {
                        collapsed_h + (full_h - collapsed_h) * input_cb.progress
                    }
                } else {
                    full_h
                };

                let mut out_w = result.content_width;
                let mut out_h = text_h;

                if result.overflows {
                    out_w = out_w.max(input_cb.min_toggle_width);

                    if let Some(w) = wrap_width {
                        out_w = out_w.min(w);
                    }

                    out_h += px(USER_TOGGLE_FOOTER_TOTAL_PX);
                }

                if let Some(known_w) = known_dims.width {
                    out_w = known_w;
                }

                size(out_w, out_h)
            },
        );

        (
            layout_id,
            CollapsibleUserTextLayoutState {
                input,
                last_measure,
                progress,
                done,
            },
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let wrap_width = bounds.size.width.max(px(1.0));

        let result = {
            let cached = layout_state.last_measure.borrow();

            if let Some((Some(cached_w), cached_res)) = cached.as_ref()
                && widths_match(*cached_w, wrap_width)
            {
                *cached_res
            } else {
                drop(cached);

                measure_user_text(
                    &layout_state.input.text,
                    &layout_state.input.text_style,
                    layout_state.input.font_size,
                    layout_state.input.line_height,
                    Some(wrap_width),
                    layout_state.input.need_full_measure,
                    window,
                )
            }
        };

        let overflows = result.overflows;

        if overflows && !layout_state.done {
            if let Some(interval) = self.frame_interval {
                schedule_view_frame_tick(window, cx, interval);
            } else {
                window.request_animation_frame();
            }
        }

        let is_clipped = overflows && layout_state.progress < 1.0;

        let scrim_alpha = if is_clipped {
            0.92 * (1.0 - layout_state.progress).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let text_height = if overflows {
            (bounds.size.height - px(USER_TOGGLE_FOOTER_TOTAL_PX)).max(px(0.0))
        } else {
            bounds.size.height.max(px(0.0))
        };

        let text_bounds = Bounds::new(bounds.origin, size(bounds.size.width, text_height));

        let display_text = if !layout_state.input.need_full_measure
            && overflows
            && result.collapsed_byte_end < self.text.len()
        {
            SharedString::from(self.text[..result.collapsed_byte_end].to_string())
        } else {
            self.text.clone()
        };

        let clip_height = is_clipped.then_some(text_height);

        let mut text_el: AnyElement = if let Some(binding) = self.selection_binding.take() {
            binding
                .into_selectable_text(display_text, clip_height)
                .into_any_element()
        } else {
            StyledText::new(display_text).into_any_element()
        };

        text_el.prepaint_as_root(
            text_bounds.origin,
            size(
                AvailableSpace::Definite(text_bounds.size.width),
                AvailableSpace::MinContent,
            ),
            window,
            cx,
        );

        let toggle_el = if overflows {
            let toggle_origin = point(
                bounds.origin.x,
                text_bounds.bottom() + px(USER_TOGGLE_TOP_GAP_PX),
            );

            let toggle_size = size(bounds.size.width, px(USER_TOGGLE_BAR_HEIGHT_PX));

            let mut btn = build_user_bubble_toggle_button(
                &self.row_key,
                self.is_expanded,
                layout_state.progress,
                self.toggle_label.clone(),
                &self.toggle_style,
                self.on_toggle.as_ref(),
            );

            btn.prepaint_as_root(
                toggle_origin,
                size(
                    AvailableSpace::Definite(toggle_size.width),
                    AvailableSpace::Definite(toggle_size.height),
                ),
                window,
                cx,
            );

            Some(btn)
        } else {
            None
        };

        CollapsibleUserTextPrepaint {
            text_el,
            text_bounds,
            is_clipped,
            scrim_alpha,
            toggle_el,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _layout_state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if prepaint.is_clipped {
            window.with_content_mask(Some(ContentMask::new(prepaint.text_bounds)), |window| {
                prepaint.text_el.paint(window, cx);
            });

            if prepaint.scrim_alpha > 0.005 {
                let fade_h =
                    px(USER_COLLAPSED_FADE_HEIGHT_PX).min(prepaint.text_bounds.size.height);

                if fade_h > px(0.0) {
                    let fade_bounds = Bounds::new(
                        point(
                            prepaint.text_bounds.origin.x,
                            prepaint.text_bounds.bottom() - fade_h,
                        ),
                        size(prepaint.text_bounds.size.width, fade_h),
                    );

                    let surface = self.toggle_style.surface_bg;

                    let gradient = linear_gradient(
                        0.0,
                        linear_color_stop(surface.opacity(prepaint.scrim_alpha), 0.0),
                        linear_color_stop(surface.opacity(0.0), 1.0),
                    );

                    window.paint_quad(fill(fade_bounds, gradient));
                }
            }
        } else {
            prepaint.text_el.paint(window, cx);
        }

        if let Some(toggle_el) = prepaint.toggle_el.as_mut() {
            toggle_el.paint(window, cx);
        }
    }
}
