//! Right-aligned floating user message bubble with standalone media collage, file chips,
//! and a bottom copy/rewind action bar.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::f32::consts::PI;
use std::panic::Location;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ClickEvent, ContentMask, Div, Element, ElementId,
    Font, FontWeight, GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, MouseButton, ObjectFit, ParentElement, Pixels, SharedString, SpringState, Stateful,
    StatefulInteractiveElement, Style, Styled, StyledImage, StyledText, TextRun, TextStyle,
    Transformation, Window, WrappedLine, div, fill, img, linear_color_stop, linear_gradient, point,
    px, radians, relative, size, svg,
};
use nmd_i18n::tr;
use nmd_protocol::chat::FileReferenceType;
use nmd_ui::{
    ActiveTheme, CollapsibleMotion, FileIcon, HoverActionBar, HoverActionItem, Icon, IconName,
    SurfaceRim, schedule_view_frame_tick, tooltip_text,
};

use crate::chat_find::FindSegmentKey;
use crate::diff_summary::format_exact_timestamp;
use crate::grouper::UserRow;
use crate::image_cache::{
    ImageCacheEntry, ImageContextMenuHandler, ImageDecodeRequest, ImageGalleryItem,
    ImageLightboxRequest, ImageLoadTier, ImageOpenHandler, attach_image_context_menu,
    compute_inline_display_size_with_authored, peek_image_dimensions, peek_or_queue_image,
};
use crate::selection::{FindSegmentLookup, SelectionRenderContext, TextSelectionBinding};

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
const HIDDEN_WIDTH_PROBE_BUDGET: usize = 32;
const HIDDEN_WIDTH_MAX_SCAN_BYTES: usize = 256 * 1024;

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

        let mut media_ctx = UserMediaCtx {
            row_key: row.key.as_ref(),
            gallery: &gallery,
            pending_images,
            on_open_image: ctx.on_open_image.as_ref(),
            on_context_menu: ctx.on_image_context_menu.as_ref(),
            cx,
        };
        column = column.child(media_ctx.render_block(has_text_or_refs));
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
            let selection_binding = ctx.selection.map(|sel_ctx| {
                sel_ctx.allocate_text_binding(
                    row.text.as_ref(),
                    Some(FindSegmentLookup::Full(FindSegmentKey::user_text())),
                )
            });

            let text_el = CollapsibleUserTextElement {
                row_key: row_key.clone(),
                text: row.text.clone(),
                is_expanded: ctx.is_expanded,
                animate_transitions: ctx.animate_transitions,
                frame_interval: ctx.frame_interval,
                expand_label: tr!(cx, "chat.show_more"),
                collapse_label: tr!(cx, "chat.collapse_content"),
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
    let turn = row.turn;

    if has_copy || has_rewind || created_at_ms > 0 {
        if let Some(on_hover) = ctx.on_hover.clone() {
            column = column.on_hover(move |hovered, window, cx| on_hover(*hovered, window, cx));
        }

        let copy_tooltip = tr!(cx, "chat.copy");
        let rewind_tooltip = tr!(cx, "chat.rewind");
        let row_key_lazy = row_key.clone();
        let on_copy = ctx.on_copy.clone();
        let on_rewind = ctx.on_rewind.clone();

        let action_bar = HoverActionBar::new(format!("{row_key}-action-fade"), ctx.show_actions)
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
                        .with_on_click(move |_event, window, cx| handler(turn, window, cx)),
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

struct UserMediaCtx<'a> {
    row_key: &'a str,
    gallery: &'a Rc<[ImageGalleryItem]>,
    pending_images: &'a mut Vec<ImageDecodeRequest>,
    on_open_image: Option<&'a ImageOpenHandler>,
    on_context_menu: Option<&'a ImageContextMenuHandler>,
    cx: &'a App,
}

impl UserMediaCtx<'_> {
    fn render_block(&mut self, has_bubble_below: bool) -> AnyElement {
        let theme = self.cx.theme();
        let border_hover = theme.border_strong;
        let media_debug_key = SharedString::from(format!("user-media:{}", self.row_key));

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

        match self.gallery.len() {
            1 => {
                let item = &self.gallery[0];

                let cached = peek_or_queue_image(
                    &item.source,
                    ImageLoadTier::Inline,
                    0,
                    self.pending_images,
                );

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

                let tile = self.build_tile(0, cached, ObjectFit::Contain).size_full();

                frame
                    .w(px(w))
                    .h(px(h))
                    .bg(theme.bg_panel)
                    .child(tile)
                    .into_any_element()
            }
            2 => {
                let left = self.collage_tile(0).flex_1().h_full().min_w_0();
                let right = self.collage_tile(1).flex_1().h_full().min_w_0();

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
                let hero = self
                    .collage_tile(0)
                    .w(relative(0.6))
                    .h_full()
                    .flex_shrink_0();

                let top_right = self.collage_tile(1).flex_1().w_full().min_h_0();
                let bottom_right = self.collage_tile(2).flex_1().w_full().min_h_0();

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
            total => {
                let mut grid = frame
                    .w(px(USER_COLLAGE_WIDTH))
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .bg(theme.border_subtle);

                let mut idx = 0;

                while idx < total {
                    if idx + 1 < total {
                        let first = self.collage_tile(idx).flex_1().h_full().min_w_0();
                        let second = self.collage_tile(idx + 1).flex_1().h_full().min_w_0();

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
                        let lone = self
                            .collage_tile(idx)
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

    fn collage_tile(&mut self, index: usize) -> Stateful<Div> {
        let cached = peek_or_queue_image(
            &self.gallery[index].source,
            ImageLoadTier::Thumbnail,
            0,
            self.pending_images,
        );

        self.build_tile(index, cached, ObjectFit::Cover)
    }

    fn build_tile(
        &self,
        index: usize,
        cached: Option<ImageCacheEntry>,
        fit: ObjectFit,
    ) -> Stateful<Div> {
        let theme = self.cx.theme();
        let item = &self.gallery[index];
        let tile_id = SharedString::from(format!("{}-att-img-{index}", self.row_key));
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

        if let Some(handler) = self.on_open_image.cloned() {
            let gallery_for_click = Rc::clone(self.gallery);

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

        attach_image_context_menu(tile, Rc::clone(self.gallery), index, self.on_context_menu)
    }
}

#[derive(Clone, Copy, Debug)]
struct UserTextMeasureResult {
    content_width: Pixels,
    total_visual_lines: usize,
    overflows: bool,
    collapsed_byte_end: usize,
    all_paragraphs_unwrapped: bool,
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

#[derive(Clone, Debug)]
struct UserTextMeasureKey {
    text: SharedString,
    font: Font,
    font_size_bits: u32,
    line_height_bits: u32,
    scale_factor_bits: u32,
}

impl UserTextMeasureKey {
    fn matches(&self, other: &Self) -> bool {
        self.font_size_bits == other.font_size_bits
            && self.line_height_bits == other.line_height_bits
            && self.scale_factor_bits == other.scale_factor_bits
            && self.font == other.font
            && shared_str_eq(&self.text, &other.text)
    }
}

fn shared_str_eq(a: &SharedString, b: &SharedString) -> bool {
    let (a_str, b_str) = (a.as_ref(), b.as_ref());
    (a_str.as_ptr() == b_str.as_ptr() && a_str.len() == b_str.len()) || a_str == b_str
}

fn opt_widths_match(a: Option<Pixels>, b: Option<Pixels>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (f32::from(a) - f32::from(b)).abs() < 0.5,
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug)]
struct CachedMeasureEntry {
    wrap_width: Option<Pixels>,
    is_full: bool,
    result: UserTextMeasureResult,
}

#[derive(Default)]
struct UserTextMeasureCache {
    key: Option<UserTextMeasureKey>,
    entries: [Option<CachedMeasureEntry>; 2],
    next_slot: usize,
    collapsed_preview: Option<(usize, SharedString)>,
}

impl UserTextMeasureCache {
    fn reset_if_key_changed(&mut self, key: &UserTextMeasureKey) {
        if !self.key.as_ref().is_some_and(|cached| cached.matches(key)) {
            self.key = Some(key.clone());
            self.entries = [None, None];
            self.next_slot = 0;
            self.collapsed_preview = None;
        }
    }

    fn collapsed_preview(&mut self, text: &SharedString, byte_end: usize) -> SharedString {
        if let Some((cached_end, cached_str)) = self.collapsed_preview.as_ref()
            && *cached_end == byte_end
        {
            return cached_str.clone();
        }

        let preview = SharedString::from(text[..byte_end].to_string());
        self.collapsed_preview = Some((byte_end, preview.clone()));

        preview
    }

    fn lookup(&self, wrap_width: Option<Pixels>, need_full: bool) -> Option<UserTextMeasureResult> {
        for entry in self.entries.iter().flatten() {
            if need_full && !entry.is_full {
                continue;
            }
            if opt_widths_match(entry.wrap_width, wrap_width) {
                return Some(entry.result);
            }
            if entry.result.all_paragraphs_unwrapped
                && wrap_width
                    .is_none_or(|w| f32::from(w) >= f32::from(entry.result.content_width) + 1.0)
            {
                return Some(entry.result);
            }
        }

        None
    }

    fn store(&mut self, wrap_width: Option<Pixels>, is_full: bool, result: UserTextMeasureResult) {
        for slot in &mut self.entries {
            if let Some(entry) = slot
                && opt_widths_match(entry.wrap_width, wrap_width)
            {
                if !(entry.is_full && !is_full) {
                    *entry = CachedMeasureEntry {
                        wrap_width,
                        is_full,
                        result,
                    };
                }

                return;
            }
        }

        let idx = self.next_slot % self.entries.len();

        self.entries[idx] = Some(CachedMeasureEntry {
            wrap_width,
            is_full,
            result,
        });

        self.next_slot = idx + 1;
    }

    fn lookup_or_measure(
        &mut self,
        input: &UserTextMeasureInput,
        wrap_width: Option<Pixels>,
        require_full: bool,
        window: &Window,
    ) -> UserTextMeasureResult {
        if let Some(cached) = self.lookup(wrap_width, require_full) {
            return cached;
        }

        let res = measure_user_text(
            &input.text,
            TextMeasureMetrics {
                text_style: &input.text_style,
                font_size: input.font_size,
                line_height: input.line_height,
                wrap_width,
            },
            input.need_full_measure,
            window,
        );
        self.store(wrap_width, input.need_full_measure, res);

        res
    }
}

struct CachedToggleMetrics {
    expand_label: SharedString,
    collapse_label: SharedString,
    ui_font_family: SharedString,
    scale_factor_bits: u32,
    min_toggle_width: Pixels,
}

struct UserTextElementState {
    spring: SpringState,
    target: f32,
    updated_at: Instant,
    measure_cache: Rc<RefCell<UserTextMeasureCache>>,
    toggle_metrics: Option<CachedToggleMetrics>,
}

struct ToggleButtonStyle {
    ui_font_family: SharedString,
    surface_bg: Hsla,
    border_subtle: Hsla,
    fg_secondary: Hsla,
    fg_primary: Hsla,
    hover_bg: Hsla,
}

/// Custom GPUI `Element` clamping overflowing user bubbles to [`USER_BUBBLE_MAX_COLLAPSED_LINES`]
/// lines with a bottom fade scrim, stable expand/collapse width, and critically damped spring motion.
struct CollapsibleUserTextElement {
    row_key: SharedString,
    text: SharedString,
    is_expanded: bool,
    animate_transitions: bool,
    frame_interval: Option<Duration>,
    expand_label: SharedString,
    collapse_label: SharedString,
    toggle_style: ToggleButtonStyle,
    selection_binding: Option<TextSelectionBinding>,
    on_toggle: Option<UserToggleExpandHandler>,
}

struct CollapsibleUserTextLayoutState {
    input: Rc<UserTextMeasureInput>,
    measure_cache: Rc<RefCell<UserTextMeasureCache>>,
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

fn line_metrics(
    lines: &[WrappedLine],
    line_height: Pixels,
    wrap_width: Option<Pixels>,
) -> (Pixels, usize, bool) {
    let mut width = Pixels::ZERO;
    let mut vlines = 0usize;
    let mut wrapped = false;

    for line in lines {
        if !line.wrap_boundaries.is_empty() {
            wrapped = true;
        }
        width = width.max(line.size(line_height).width).ceil();
        vlines += line.wrap_boundaries.len() + 1;
    }

    if wrapped && let Some(w) = wrap_width {
        width = w;
    }

    (width, vlines.max(1), wrapped)
}

#[derive(Clone, Copy)]
struct TextMeasureMetrics<'a> {
    text_style: &'a TextStyle,
    font_size: Pixels,
    line_height: Pixels,
    wrap_width: Option<Pixels>,
}

fn shape_paragraph(
    para: &str,
    metrics: TextMeasureMetrics<'_>,
    window: &Window,
) -> (Pixels, usize, bool) {
    if para.is_empty() {
        return (Pixels::ZERO, 1, false);
    }

    let run = metrics.text_style.to_run(para.len());

    let shaped = window
        .text_system()
        .shape_text(
            SharedString::new(para),
            metrics.font_size,
            &[run],
            metrics.wrap_width,
            None,
        )
        .unwrap_or_default();

    line_metrics(&shaped, metrics.line_height, metrics.wrap_width)
}

fn bounded_probe_slice(para: &str, font_size: Pixels, wrap_width: Option<Pixels>) -> &str {
    let Some(w) = wrap_width else {
        return para;
    };

    let max_chars =
        ((f32::from(w) / (f32::from(font_size).max(1.0) * 0.2)).ceil() as usize).clamp(128, 2048);

    if para.len() <= max_chars {
        return para;
    }

    para.char_indices()
        .nth(max_chars)
        .map_or(para, |(idx, _)| &para[..idx])
}

fn rough_visual_units(para: &str) -> usize {
    if para.is_ascii() {
        para.len()
    } else {
        para.chars()
            .map(|ch| if ch.is_ascii() { 1 } else { 2 })
            .sum()
    }
}

/// Probes the widest hidden paragraphs below the collapsed preview so collapsed and expanded
/// bubbles keep identical width without shaping every line of huge pasted logs.
fn probe_hidden_paragraphs_width(
    remaining: &str,
    metrics: TextMeasureMetrics<'_>,
    content_width: &mut Pixels,
    any_wrapped: &mut bool,
    window: &Window,
) -> bool {
    if remaining.is_empty() {
        return true;
    }
    if metrics.wrap_width.is_some_and(|w| *content_width >= w) {
        return false;
    }

    let (scan_slice, mut checked_all) = if remaining.len() > HIDDEN_WIDTH_MAX_SCAN_BYTES {
        (
            &remaining[..remaining.floor_char_boundary(HIDDEN_WIDTH_MAX_SCAN_BYTES)],
            false,
        )
    } else {
        (remaining, true)
    };

    let mut top: Vec<(usize, &str)> = Vec::with_capacity(HIDDEN_WIDTH_PROBE_BUDGET);

    for para in scan_slice.split('\n') {
        if para.is_empty() {
            continue;
        }

        let probe = bounded_probe_slice(para, metrics.font_size, metrics.wrap_width);
        let units = rough_visual_units(probe);

        if top.len() < HIDDEN_WIDTH_PROBE_BUDGET {
            top.push((units, probe));
        } else {
            checked_all = false;

            if let Some((min_idx, &(min_units, _))) =
                top.iter().enumerate().min_by_key(|(_, (u, _))| *u)
                && units > min_units
            {
                top[min_idx] = (units, probe);
            }
        }
    }

    top.sort_unstable_by_key(|&(units, _)| Reverse(units));
    let font_px = f32::from(metrics.font_size).max(1.0);

    for &(units, probe) in &top {
        if (units as f32) * font_px * 1.25 <= f32::from(*content_width) {
            break;
        }

        let (para_w, _, wrapped) = shape_paragraph(probe, metrics, window);
        *content_width = (*content_width).max(para_w);
        *any_wrapped |= wrapped;

        if metrics.wrap_width.is_some_and(|w| *content_width >= w) {
            return false;
        }
    }

    checked_all
}

fn measure_user_text(
    text: &SharedString,
    metrics: TextMeasureMetrics<'_>,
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
            all_paragraphs_unwrapped: true,
        };
    }

    // Single-paragraph fast path shares `SharedString` directly with GPUI's line layout cache.
    if !raw.contains('\n') {
        let run = metrics.text_style.to_run(raw.len());

        let lines = window
            .text_system()
            .shape_text(
                text.clone(),
                metrics.font_size,
                &[run],
                metrics.wrap_width,
                None,
            )
            .unwrap_or_default();
        let (mut content_width, total_visual_lines, any_wrapped) =
            line_metrics(&lines, metrics.line_height, metrics.wrap_width);

        if let Some(w) = metrics.wrap_width {
            content_width = if any_wrapped { w } else { content_width.min(w) };
        }

        return UserTextMeasureResult {
            content_width,
            total_visual_lines,
            overflows: total_visual_lines > USER_BUBBLE_MAX_COLLAPSED_LINES,
            collapsed_byte_end: raw.len(),
            all_paragraphs_unwrapped: !any_wrapped,
        };
    }

    let mut content_width = Pixels::ZERO;
    let mut total_visual_lines = 0usize;
    let mut collapsed_byte_end = raw.len();
    let mut overflows = false;
    let mut any_wrapped = false;
    let mut all_paragraphs_checked = true;
    let mut byte_offset = 0usize;
    let mut paragraphs = raw.split('\n').peekable();

    while let Some(para) = paragraphs.next() {
        let para_end = byte_offset + para.len();
        let (para_w, para_visual_lines, wrapped) = shape_paragraph(para, metrics, window);
        content_width = content_width.max(para_w);
        any_wrapped |= wrapped;
        total_visual_lines += para_visual_lines;

        if !overflows {
            if total_visual_lines > USER_BUBBLE_MAX_COLLAPSED_LINES {
                overflows = true;
                collapsed_byte_end = para_end;
            } else if total_visual_lines == USER_BUBBLE_MAX_COLLAPSED_LINES
                && paragraphs.peek().is_some()
            {
                overflows = true;
                collapsed_byte_end = para_end;
                if !measure_all {
                    total_visual_lines += 1;
                }
            }
        }

        byte_offset = para_end + 1;

        if overflows && !measure_all {
            let remaining = raw.get(byte_offset..).unwrap_or("");

            all_paragraphs_checked = probe_hidden_paragraphs_width(
                remaining,
                metrics,
                &mut content_width,
                &mut any_wrapped,
                window,
            );

            break;
        }
    }

    if let Some(w) = metrics.wrap_width {
        content_width = if any_wrapped { w } else { content_width.min(w) };
    }

    UserTextMeasureResult {
        content_width,
        total_visual_lines,
        overflows,
        collapsed_byte_end,
        all_paragraphs_unwrapped: all_paragraphs_checked && !any_wrapped,
    }
}

fn measure_toggle_label_width(
    window: &Window,
    label: &SharedString,
    font: &Font,
    color: Hsla,
) -> Pixels {
    let run = TextRun {
        len: label.len(),
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };

    window
        .text_system()
        .shape_line(label.clone(), px(USER_TOGGLE_FONT_SIZE_PX), &[run], None)
        .width
}

fn step_expand_spring(
    state: &mut UserTextElementState,
    is_expanded: bool,
    target: f32,
    animate: bool,
    now: Instant,
) -> (f32, bool) {
    let config = if is_expanded {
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
        let settled = config.is_settled(state.spring, target, CollapsibleMotion::EPSILON);

        if settled {
            state.spring = SpringState {
                position: target,
                velocity: 0.0,
            };
        }

        settled
    };

    (state.spring.position.clamp(0.0, 1.0), done)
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

    let chevron = svg()
        .path(IconName::ChevronDown.path())
        .size(px(USER_TOGGLE_ICON_SIZE_PX))
        .flex_shrink_0()
        .text_color(style.fg_secondary)
        .with_transformation(Transformation::rotate(radians(
            progress.clamp(0.0, 1.0) * PI,
        )));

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
        let text_style = window.text_style();
        let rem_size = window.rem_size();
        let font_size = text_style.font_size.to_pixels(rem_size);
        let line_height =
            window.pixel_snap(text_style.line_height.to_pixels(font_size.into(), rem_size));
        let scale_factor_bits = window.scale_factor().to_bits();

        let measure_key = UserTextMeasureKey {
            text: self.text.clone(),
            font: text_style.font(),
            font_size_bits: f32::from(font_size).to_bits(),
            line_height_bits: f32::from(line_height).to_bits(),
            scale_factor_bits,
        };

        let mut toggle_font = text_style.font();
        toggle_font.family = self.toggle_style.ui_font_family.clone();
        toggle_font.weight = FontWeight::MEDIUM;

        let (progress, done, measure_cache, min_toggle_width) = window.with_element_state(
            global_id.expect("CollapsibleUserTextElement requires an ElementId"),
            |state: Option<UserTextElementState>, window| {
                let now = cx.background_executor().now();

                let mut state = state.unwrap_or_else(|| UserTextElementState {
                    spring: SpringState {
                        position: target,
                        velocity: 0.0,
                    },
                    target,
                    updated_at: now,
                    measure_cache: Rc::new(RefCell::new(UserTextMeasureCache::default())),
                    toggle_metrics: None,
                });

                let (progress, done) =
                    step_expand_spring(&mut state, self.is_expanded, target, animate, now);
                state
                    .measure_cache
                    .borrow_mut()
                    .reset_if_key_changed(&measure_key);

                let min_toggle_width = match state.toggle_metrics.as_ref() {
                    Some(cached)
                        if cached.scale_factor_bits == scale_factor_bits
                            && shared_str_eq(&cached.expand_label, &self.expand_label)
                            && shared_str_eq(&cached.collapse_label, &self.collapse_label)
                            && shared_str_eq(
                                &cached.ui_font_family,
                                &self.toggle_style.ui_font_family,
                            ) =>
                    {
                        cached.min_toggle_width
                    }
                    _ => {
                        let expand_w = measure_toggle_label_width(
                            window,
                            &self.expand_label,
                            &toggle_font,
                            self.toggle_style.fg_secondary,
                        );

                        let collapse_w = measure_toggle_label_width(
                            window,
                            &self.collapse_label,
                            &toggle_font,
                            self.toggle_style.fg_secondary,
                        );

                        let width = (expand_w.max(collapse_w)
                            + px(USER_TOGGLE_ICON_SIZE_PX
                                + USER_TOGGLE_ICON_GAP_PX
                                + USER_TOGGLE_HORIZONTAL_PADDING_PX))
                        .ceil();

                        state.toggle_metrics = Some(CachedToggleMetrics {
                            expand_label: self.expand_label.clone(),
                            collapse_label: self.collapse_label.clone(),
                            ui_font_family: self.toggle_style.ui_font_family.clone(),
                            scale_factor_bits,
                            min_toggle_width: width,
                        });

                        width
                    }
                };

                let measure_cache = Rc::clone(&state.measure_cache);
                ((progress, done, measure_cache, min_toggle_width), state)
            },
        );

        let input = Rc::new(UserTextMeasureInput {
            text: self.text.clone(),
            text_style,
            font_size,
            line_height,
            need_full_measure: self.is_expanded || progress > 0.0,
            progress,
            min_toggle_width,
        });
        let input_cb = Rc::clone(&input);
        let cache_cb = Rc::clone(&measure_cache);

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

                let result = cache_cb.borrow_mut().lookup_or_measure(
                    &input_cb,
                    wrap_width,
                    input_cb.need_full_measure,
                    window,
                );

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
                measure_cache,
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

        let result = layout_state.measure_cache.borrow_mut().lookup_or_measure(
            &layout_state.input,
            Some(wrap_width),
            false,
            window,
        );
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
            layout_state
                .measure_cache
                .borrow_mut()
                .collapsed_preview(&self.text, result.collapsed_byte_end)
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

        let toggle_el = overflows.then(|| {
            let toggle_origin = point(
                bounds.origin.x,
                text_bounds.bottom() + px(USER_TOGGLE_TOP_GAP_PX),
            );

            let toggle_label = if self.is_expanded {
                self.collapse_label.clone()
            } else {
                self.expand_label.clone()
            };

            let mut btn = build_user_bubble_toggle_button(
                &self.row_key,
                self.is_expanded,
                layout_state.progress,
                toggle_label,
                &self.toggle_style,
                self.on_toggle.as_ref(),
            );

            btn.prepaint_as_root(
                toggle_origin,
                size(
                    AvailableSpace::Definite(bounds.size.width),
                    AvailableSpace::Definite(px(USER_TOGGLE_BAR_HEIGHT_PX)),
                ),
                window,
                cx,
            );

            btn
        });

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
