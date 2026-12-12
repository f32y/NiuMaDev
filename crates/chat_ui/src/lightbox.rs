//! Full-window image lightbox overlay supporting multi-image galleries, cursor-centered
//! 25%-500% wheel zoom, drag panning, double-click 1x/2x toggle, clipboard image copy,
//! and Finder reveal with explicit GPU texture release on slide switch and close.

use std::cell::Cell;
use std::mem;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, CursorStyle, EventEmitter,
    FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement, ParsedSvg, Pixels,
    Point, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString, StatefulInteractiveElement,
    Styled, StyledImage, Task, Window, canvas, div, img, px,
};
use nmd_i18n::tr;
use nmd_ui::{
    ActiveTheme, Icon, IconButton, IconName, OverlayMotion, Spinner, UiSize,
    overlay_backdrop_transition, overlay_surface_transition, tooltip_text,
};

use crate::image_cache::{
    DecodedImageAsset, ImageByteLoader, ImageGalleryItem, ImageLightboxRequest,
    decode_image_for_lightbox, load_gpui_image_for_clipboard,
};
use crate::mermaid::{
    MermaidLightboxRequest, rasterize_mermaid_at_scale, rasterize_mermaid_png_for_clipboard,
};

pub const LIGHTBOX_MIN_SCALE: f32 = 0.25;
pub const LIGHTBOX_MAX_SCALE: f32 = 5.0;
pub const MERMAID_LIGHTBOX_MAX_SCALE: f32 = 4.0;
const LIGHTBOX_ZOOM_STEP: f32 = 1.25;
const MERMAID_RERASTER_DEBOUNCE: Duration = Duration::from_millis(150);

/// Maps a Lightbox zoom factor to a discrete SVG rasterization tier (`1x / 2x / 4x`).
pub fn desired_mermaid_raster_tier(scale: f32) -> f32 {
    if scale <= 1.25 {
        1.0
    } else if scale <= 2.5 {
        2.0
    } else {
        4.0
    }
}

/// Content payload opened inside the unified Lightbox overlay.
#[derive(Clone, Debug)]
pub enum LightboxPayload {
    Images(ImageLightboxRequest),
    Mermaid(MermaidLightboxRequest),
}

#[derive(Clone, Debug)]
pub enum ImageLightboxEvent {
    Close,
    CopySuccess,
    SourceCopied,
    CopyFailed(SharedString),
    OpenFile(PathBuf),
    RevealFile(PathBuf),
}

struct MermaidLightboxState {
    source: SharedString,
    title: SharedString,
    parsed_svg: Arc<ParsedSvg>,
    background_rgba: [u8; 4],
    natural_width: u32,
    natural_height: u32,
    current_image: Arc<RenderImage>,
    owns_current_texture: bool,
    raster_tier: f32,
}

enum LightboxLoadState {
    Idle,
    Loading,
    Ready(DecodedImageAsset),
    Mermaid(MermaidLightboxState),
    Failed(SharedString),
}

/// Interactive full-window image and Mermaid diagram preview overlay with zoom and pan.
pub struct ImageLightboxView {
    open: bool,
    focus_handle: FocusHandle,
    loader: Option<ImageByteLoader>,
    images: Vec<ImageGalleryItem>,
    current_index: usize,
    loaded: LightboxLoadState,
    load_epoch: u64,
    load_task: Option<Task<()>>,
    mermaid_zoom_epoch: u64,
    zoom_reraster_task: Option<Task<()>>,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
    dragging: bool,
    drag_start: Point<Pixels>,
    drag_origin_offset: (f32, f32),
    viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl EventEmitter<ImageLightboxEvent> for ImageLightboxView {}

impl Focusable for ImageLightboxView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ImageLightboxView {
    pub fn new(loader: Option<ImageByteLoader>, cx: &mut Context<Self>) -> Self {
        Self {
            open: false,
            focus_handle: cx.focus_handle(),
            loader,
            images: Vec::new(),
            current_index: 0,
            loaded: LightboxLoadState::Idle,
            load_epoch: 0,
            load_task: None,
            mermaid_zoom_epoch: 0,
            zoom_reraster_task: None,
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            dragging: false,
            drag_start: Point::default(),
            drag_origin_offset: (0.0, 0.0),
            viewport_bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }

    pub fn open_payload(&mut self, payload: LightboxPayload, cx: &mut Context<Self>) {
        match payload {
            LightboxPayload::Images(request) => self.open_request(request, cx),
            LightboxPayload::Mermaid(request) => self.open_mermaid_request(request, cx),
        }
    }

    pub fn open_request(&mut self, request: ImageLightboxRequest, cx: &mut Context<Self>) {
        if request.images.is_empty() {
            return;
        }

        self.zoom_reraster_task = None;
        self.mermaid_zoom_epoch = self.mermaid_zoom_epoch.wrapping_add(1);

        let target_index = request.initial_index.min(request.images.len() - 1);

        self.images = request.images;
        self.current_index = target_index;
        self.open = true;

        self.reset_viewport();
        self.begin_load_current(cx);

        cx.notify();
    }

    pub fn open_mermaid_request(
        &mut self,
        request: MermaidLightboxRequest,
        cx: &mut Context<Self>,
    ) {
        self.load_task = None;
        self.load_epoch = self.load_epoch.wrapping_add(1);
        self.zoom_reraster_task = None;
        self.mermaid_zoom_epoch = self.mermaid_zoom_epoch.wrapping_add(1);

        self.release_loaded_gpu_texture(cx);
        self.images.clear();

        self.current_index = 0;
        self.open = true;

        self.reset_viewport();

        self.loaded = LightboxLoadState::Mermaid(MermaidLightboxState {
            source: request.source,
            title: request.title,
            parsed_svg: request.diagram.parsed_svg,
            background_rgba: request.diagram.background_rgba,
            natural_width: request.diagram.natural_width,
            natural_height: request.diagram.natural_height,
            current_image: request.diagram.render_image,
            owns_current_texture: false,
            raster_tier: 1.0,
        });

        cx.notify();
    }

    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.open == open {
            return;
        }

        self.open = open;
        self.dragging = false;

        if !open {
            self.load_task = None;
            self.load_epoch = self.load_epoch.wrapping_add(1);
            self.zoom_reraster_task = None;
            self.mermaid_zoom_epoch = self.mermaid_zoom_epoch.wrapping_add(1);
        }

        cx.notify();
    }

    /// Drops any lightbox-owned GPU texture once the modal has finished unmounting.
    pub fn release_resources(&mut self, cx: &mut Context<Self>) {
        self.load_task = None;
        self.load_epoch = self.load_epoch.wrapping_add(1);
        self.zoom_reraster_task = None;
        self.mermaid_zoom_epoch = self.mermaid_zoom_epoch.wrapping_add(1);

        self.release_loaded_gpu_texture(cx);
        self.images.clear();

        self.current_index = 0;

        self.reset_viewport();
    }

    pub fn current_index(&self) -> usize {
        self.current_index
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn offset(&self) -> (f32, f32) {
        (self.offset_x, self.offset_y)
    }

    pub fn is_ready(&self) -> bool {
        matches!(
            self.loaded,
            LightboxLoadState::Ready(_) | LightboxLoadState::Mermaid(_)
        )
    }

    pub fn is_mermaid(&self) -> bool {
        matches!(self.loaded, LightboxLoadState::Mermaid(_))
    }

    pub fn mermaid_raster_tier(&self) -> Option<f32> {
        match &self.loaded {
            LightboxLoadState::Mermaid(state) => Some(state.raster_tier),
            _ => None,
        }
    }

    fn max_scale(&self) -> f32 {
        if self.is_mermaid() {
            MERMAID_LIGHTBOX_MAX_SCALE
        } else {
            LIGHTBOX_MAX_SCALE
        }
    }

    pub fn select_index(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.images.len() || index == self.current_index {
            return;
        }

        self.current_index = index;

        self.reset_viewport();
        self.begin_load_current(cx);

        cx.notify();
    }

    pub fn select_prev(&mut self, cx: &mut Context<Self>) {
        if self.current_index > 0 {
            self.select_index(self.current_index - 1, cx);
        }
    }

    pub fn select_next(&mut self, cx: &mut Context<Self>) {
        if self.current_index + 1 < self.images.len() {
            self.select_index(self.current_index + 1, cx);
        }
    }

    pub fn zoom_in(&mut self, cx: &mut Context<Self>) {
        let next = (self.scale * LIGHTBOX_ZOOM_STEP).clamp(LIGHTBOX_MIN_SCALE, self.max_scale());

        if self.apply_zoom_at(next, None, cx) {
            cx.notify();
        }
    }

    pub fn zoom_out(&mut self, cx: &mut Context<Self>) {
        let next = (self.scale / LIGHTBOX_ZOOM_STEP).clamp(LIGHTBOX_MIN_SCALE, self.max_scale());

        if self.apply_zoom_at(next, None, cx) {
            cx.notify();
        }
    }

    pub fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        if (self.scale - 1.0).abs() < 1e-4
            && self.offset_x.abs() < 0.5
            && self.offset_y.abs() < 0.5
            && !self.dragging
        {
            return;
        }

        self.reset_viewport();
        self.schedule_mermaid_reraster(cx);

        cx.notify();
    }

    fn reset_viewport(&mut self) {
        self.scale = 1.0;
        self.offset_x = 0.0;
        self.offset_y = 0.0;
        self.dragging = false;
    }

    fn release_loaded_gpu_texture(&mut self, cx: &mut Context<Self>) {
        let previous = mem::replace(&mut self.loaded, LightboxLoadState::Idle);

        match previous {
            LightboxLoadState::Ready(asset) => {
                cx.drop_image(asset.render_image, None);
            }
            LightboxLoadState::Mermaid(state) if state.owns_current_texture => {
                cx.drop_image(state.current_image, None);
            }
            _ => {}
        }
    }

    fn schedule_mermaid_reraster(&mut self, cx: &mut Context<Self>) {
        let LightboxLoadState::Mermaid(state) = &self.loaded else {
            self.zoom_reraster_task = None;

            return;
        };

        let desired = desired_mermaid_raster_tier(self.scale);

        self.mermaid_zoom_epoch = self.mermaid_zoom_epoch.wrapping_add(1);

        if (desired - state.raster_tier).abs() < 0.01 {
            self.zoom_reraster_task = None;

            return;
        }

        let epoch = self.mermaid_zoom_epoch;
        let parsed_svg = Arc::clone(&state.parsed_svg);
        let svg_renderer = cx.svg_renderer();
        let bg = cx.background_executor().clone();

        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(MERMAID_RERASTER_DEBOUNCE)
                .await;

            let still_needed = this
                .read_with(cx, |view, _cx| {
                    view.mermaid_zoom_epoch == epoch && view.open
                })
                .unwrap_or(false);

            if !still_needed {
                return;
            }

            let result = bg
                .spawn(
                    async move { rasterize_mermaid_at_scale(&parsed_svg, desired, &svg_renderer) },
                )
                .await;

            let _ = this.update(cx, |view, cx| {
                if view.mermaid_zoom_epoch != epoch || !view.open {
                    if let Ok(image) = result {
                        cx.drop_image(image, None);
                    }

                    return;
                }

                view.zoom_reraster_task = None;

                if let Ok(next_image) = result {
                    if let LightboxLoadState::Mermaid(state) = &mut view.loaded {
                        let prev_image = mem::replace(&mut state.current_image, next_image);
                        let prev_owned = mem::replace(&mut state.owns_current_texture, true);

                        state.raster_tier = desired;

                        if prev_owned {
                            cx.drop_image(prev_image, None);
                        }

                        cx.notify();
                    } else {
                        cx.drop_image(next_image, None);
                    }
                }
            });
        });

        self.zoom_reraster_task = Some(task);
    }

    fn begin_load_current(&mut self, cx: &mut Context<Self>) {
        self.release_loaded_gpu_texture(cx);

        let Some(item) = self.images.get(self.current_index).cloned() else {
            return;
        };

        self.load_epoch = self.load_epoch.wrapping_add(1);

        let epoch = self.load_epoch;
        let loader = self.loader.clone();
        let svg_renderer = cx.svg_renderer();
        let bg = cx.background_executor().clone();

        self.loaded = LightboxLoadState::Loading;

        let task = cx.spawn(async move |this, cx| {
            let result = bg
                .spawn(async move {
                    decode_image_for_lightbox(&item.source, loader.as_ref(), &svg_renderer)
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                if view.load_epoch != epoch || !view.open {
                    if let Ok(asset) = result {
                        cx.drop_image(asset.render_image, None);
                    }

                    return;
                }

                match result {
                    Ok(asset) => {
                        view.loaded = LightboxLoadState::Ready(asset);
                    }
                    Err(message) => {
                        view.loaded = LightboxLoadState::Failed(SharedString::from(message));
                    }
                }

                view.load_task = None;

                cx.notify();
            });
        });

        self.load_task = Some(task);
    }

    fn apply_zoom_at(
        &mut self,
        next_scale: f32,
        cursor_pos: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) -> bool {
        let clamped = next_scale.clamp(LIGHTBOX_MIN_SCALE, self.max_scale());

        if (clamped - self.scale).abs() < 0.001 {
            return false;
        }

        let (next_x, next_y) = compute_cursor_centered_offset(
            self.scale,
            clamped,
            (self.offset_x, self.offset_y),
            cursor_pos,
            self.viewport_bounds.get(),
        );

        self.scale = clamped;
        self.offset_x = next_x;
        self.offset_y = next_y;

        if (self.scale - 1.0).abs() < 0.01 {
            self.offset_x = 0.0;
            self.offset_y = 0.0;
        }

        self.schedule_mermaid_reraster(cx);

        true
    }

    fn handle_wheel_zoom(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta_y = match event.delta {
            ScrollDelta::Lines(delta) => delta.y * 24.0,
            ScrollDelta::Pixels(delta) => f32::from(delta.y),
        };

        if delta_y.abs() < 0.01 {
            return;
        }

        let factor = (1.0 + (delta_y * 0.0025)).clamp(0.75, 1.35);

        if self.apply_zoom_at(self.scale * factor, Some(event.position), cx) {
            cx.notify();
        }
    }

    fn handle_stage_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if event.click_count >= 2 {
            if (self.scale - 1.0).abs() > 0.05 {
                self.reset_viewport();
                self.schedule_mermaid_reraster(cx);
            } else {
                self.apply_zoom_at(2.0, Some(event.position), cx);
            }

            cx.notify();

            return;
        }

        self.dragging = true;
        self.drag_start = event.position;
        self.drag_origin_offset = (self.offset_x, self.offset_y);

        cx.notify();
    }

    fn handle_stage_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if !self.dragging {
            return;
        }

        if event.pressed_button != Some(MouseButton::Left) {
            self.dragging = false;

            cx.notify();

            return;
        }

        let dx = f32::from(event.position.x - self.drag_start.x);
        let dy = f32::from(event.position.y - self.drag_start.y);

        let next_x = self.drag_origin_offset.0 + dx;
        let next_y = self.drag_origin_offset.1 + dy;

        if (next_x - self.offset_x).abs() >= 0.5 || (next_y - self.offset_y).abs() >= 0.5 {
            self.offset_x = next_x;
            self.offset_y = next_y;

            cx.notify();
        }
    }

    fn handle_stage_mouse_up(&mut self, cx: &mut Context<Self>) {
        if self.dragging {
            self.dragging = false;

            cx.notify();
        }
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();

        match key {
            "escape" => {
                cx.stop_propagation();

                cx.emit(ImageLightboxEvent::Close);
            }
            "left" => {
                cx.stop_propagation();
                self.select_prev(cx);
            }
            "right" => {
                cx.stop_propagation();
                self.select_next(cx);
            }
            "+" | "=" => {
                cx.stop_propagation();
                self.zoom_in(cx);
            }
            "-" | "_" => {
                cx.stop_propagation();
                self.zoom_out(cx);
            }
            "0" => {
                cx.stop_propagation();
                self.reset_zoom(cx);
            }
            _ => {}
        }
    }

    fn copy_mermaid_source(&self, cx: &mut Context<Self>) {
        if let LightboxLoadState::Mermaid(state) = &self.loaded {
            cx.write_to_clipboard(ClipboardItem::new_string(state.source.to_string()));

            cx.emit(ImageLightboxEvent::SourceCopied);
        }
    }

    fn copy_current_image(&mut self, cx: &mut Context<Self>) {
        if let LightboxLoadState::Mermaid(state) = &self.loaded {
            let parsed_svg = Arc::clone(&state.parsed_svg);
            let background_rgba = state.background_rgba;
            let svg_renderer = cx.svg_renderer();
            let bg = cx.background_executor().clone();

            cx.spawn(async move |this, cx| {
                let result = bg
                    .spawn(async move {
                        rasterize_mermaid_png_for_clipboard(
                            &parsed_svg,
                            background_rgba,
                            &svg_renderer,
                        )
                    })
                    .await;

                let _ = this.update(cx, |_view, cx| match result {
                    Ok(gpui_img) => {
                        cx.write_to_clipboard(ClipboardItem::new_image(&gpui_img));

                        cx.emit(ImageLightboxEvent::CopySuccess);
                    }
                    Err(err) => {
                        cx.emit(ImageLightboxEvent::CopyFailed(SharedString::from(err)));
                    }
                });
            })
            .detach();

            return;
        }

        let Some(item) = self.images.get(self.current_index).cloned() else {
            return;
        };

        let loader = self.loader.clone();
        let bg = cx.background_executor().clone();

        cx.spawn(async move |this, cx| {
            let result = bg
                .spawn(async move { load_gpui_image_for_clipboard(&item.source, loader.as_ref()) })
                .await;

            let _ = this.update(cx, |_view, cx| match result {
                Ok(gpui_img) => {
                    cx.write_to_clipboard(ClipboardItem::new_image(&gpui_img));

                    cx.emit(ImageLightboxEvent::CopySuccess);
                }
                Err(err) => {
                    cx.emit(ImageLightboxEvent::CopyFailed(SharedString::from(err)));
                }
            });
        })
        .detach();
    }

    fn open_current_file(&self, cx: &mut Context<Self>) {
        if let LightboxLoadState::Ready(asset) = &self.loaded
            && let Some(path) = asset.reveal_path.clone()
        {
            cx.emit(ImageLightboxEvent::OpenFile(path));
        }
    }

    fn reveal_current_file(&self, cx: &mut Context<Self>) {
        if let LightboxLoadState::Ready(asset) = &self.loaded
            && let Some(path) = asset.reveal_path.clone()
        {
            cx.emit(ImageLightboxEvent::RevealFile(path));
        }
    }
}

impl Render for ImageLightboxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let viewport = window.viewport_size();
        let dialog_w = (f32::from(viewport.width) - 64.0).clamp(480.0, 1280.0);
        let dialog_h = (f32::from(viewport.height) - 64.0).clamp(360.0, 860.0);

        let current_item = self.images.get(self.current_index);
        let total_images = self.images.len();

        let title = match &self.loaded {
            LightboxLoadState::Mermaid(state) => state.title.clone(),
            _ => current_item
                .map(|item| item.label.clone())
                .unwrap_or_default(),
        };

        let meta_text = match &self.loaded {
            LightboxLoadState::Ready(asset) => {
                let dims = format!("{}×{}", asset.natural_width, asset.natural_height);
                let size_str = format_byte_size(asset.byte_length);

                Some(SharedString::from(format!("{dims} · {size_str}")))
            }
            LightboxLoadState::Mermaid(state) => Some(SharedString::from(format!(
                "{}×{}",
                state.natural_width, state.natural_height
            ))),
            _ => None,
        };

        let is_mermaid = self.is_mermaid();

        let reveal_available = matches!(
            &self.loaded,
            LightboxLoadState::Ready(asset) if asset.reveal_path.is_some()
        );

        let zoom_pct = format!("{}%", (self.scale * 100.0).round() as u32);
        let hover_bg = theme.bg_control_hover;

        let mut left_header = div().flex().items_center().gap(px(8.0)).min_w_0().flex_1();

        if total_images > 1 {
            left_header = left_header.child(
                div()
                    .debug_selector(|| "lightbox-counter".to_string())
                    .flex_shrink_0()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded_full()
                    .bg(theme.bg_control)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .child(format!("{} / {}", self.current_index + 1, total_images)),
            );
        }

        left_header = left_header.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(title),
        );

        if let Some(meta) = meta_text {
            left_header = left_header.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .text_color(theme.fg_muted)
                    .child(meta),
            );
        }

        let mut controls = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .child(
                div()
                    .id("lightbox-zoom-out-wrap")
                    .tooltip(tooltip_text(tr!(cx, "lightbox.zoom_out")))
                    .child(
                        IconButton::new("lightbox-zoom-out", IconName::Minus)
                            .size(UiSize::Sm)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.zoom_out(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("lightbox-zoom-reset")
                    .debug_selector(|| "lightbox-zoom-label".to_string())
                    .px(px(8.0))
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(tooltip_text(tr!(cx, "lightbox.zoom_reset")))
                    .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                        this.reset_zoom(cx);
                    }))
                    .child(zoom_pct),
            )
            .child(
                div()
                    .id("lightbox-zoom-in-wrap")
                    .tooltip(tooltip_text(tr!(cx, "lightbox.zoom_in")))
                    .child(
                        IconButton::new("lightbox-zoom-in", IconName::Plus)
                            .size(UiSize::Sm)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.zoom_in(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .w(px(1.0))
                    .h(px(16.0))
                    .mx(px(4.0))
                    .bg(theme.border_subtle),
            );

        if is_mermaid {
            controls = controls.child(
                div()
                    .id("lightbox-copy-source-wrap")
                    .debug_selector(|| "lightbox-copy-source".to_string())
                    .tooltip(tooltip_text(tr!(cx, "lightbox.copy_source")))
                    .child(
                        IconButton::new("lightbox-copy-source-btn", IconName::FileCode)
                            .size(UiSize::Sm)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.copy_mermaid_source(cx);
                            })),
                    ),
            );
        }

        controls = controls.child(
            div()
                .id("lightbox-copy-wrap")
                .tooltip(tooltip_text(tr!(cx, "lightbox.copy_image")))
                .child(
                    IconButton::new("lightbox-copy-image", IconName::Copy)
                        .size(UiSize::Sm)
                        .ghost()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.copy_current_image(cx);
                        })),
                ),
        );

        if reveal_available {
            controls = controls
                .child(
                    div()
                        .id("lightbox-open-wrap")
                        .debug_selector(|| "lightbox-open-file".to_string())
                        .tooltip(tooltip_text(tr!(cx, "lightbox.open_file")))
                        .child(
                            IconButton::new("lightbox-open-file", IconName::ExternalLink)
                                .size(UiSize::Sm)
                                .ghost()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.open_current_file(cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .id("lightbox-reveal-wrap")
                        .debug_selector(|| "lightbox-reveal-file".to_string())
                        .tooltip(tooltip_text(tr!(cx, "lightbox.reveal_file")))
                        .child(
                            IconButton::new("lightbox-reveal-file", IconName::FolderOpen)
                                .size(UiSize::Sm)
                                .ghost()
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.reveal_current_file(cx);
                                })),
                        ),
                );
        }

        controls = controls.child(
            div().id("lightbox-close-wrap").child(
                IconButton::new("lightbox-close-btn", IconName::X)
                    .size(UiSize::Sm)
                    .ghost()
                    .on_click(cx.listener(|_this, _event, _window, cx| {
                        cx.emit(ImageLightboxEvent::Close);
                    })),
            ),
        );

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .w_full()
            .h(px(46.0))
            .px(px(14.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(left_header)
            .child(controls);

        let stage_w = (dialog_w - 32.0).max(240.0);
        let stage_h = (dialog_h - 46.0 - 30.0 - 32.0).max(200.0);
        let bounds_tracker = Rc::clone(&self.viewport_bounds);

        let measured = self.viewport_bounds.get().size;

        let vp_w = if f32::from(measured.width) > 1.0 {
            f32::from(measured.width)
        } else {
            stage_w
        };

        let vp_h = if f32::from(measured.height) > 1.0 {
            f32::from(measured.height)
        } else {
            stage_h
        };

        let stage_content = match &self.loaded {
            LightboxLoadState::Ready(asset) => render_lightbox_stage_image(
                &asset.render_image,
                asset.natural_width,
                asset.natural_height,
                vp_w,
                vp_h,
                self.scale,
                (self.offset_x, self.offset_y),
            ),
            LightboxLoadState::Mermaid(state) => render_lightbox_stage_image(
                &state.current_image,
                state.natural_width,
                state.natural_height,
                vp_w,
                vp_h,
                self.scale,
                (self.offset_x, self.offset_y),
            ),
            LightboxLoadState::Loading | LightboxLoadState::Idle => div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .child(Spinner::new().size(px(20.0)).color(theme.fg_muted))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "lightbox.loading")),
                )
                .into_any_element(),
            LightboxLoadState::Failed(reason) => div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(24.0))
                .child(
                    Icon::new(IconName::CircleAlert)
                        .size(px(22.0))
                        .color(theme.fg_muted),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "lightbox.load_failed")),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(reason.clone()),
                )
                .into_any_element(),
        };

        let stage_cursor = if self.dragging {
            CursorStyle::ClosedHand
        } else if self.scale > 1.01 {
            CursorStyle::OpenHand
        } else {
            CursorStyle::PointingHand
        };

        let mut stage = div()
            .id("lightbox-stage")
            .debug_selector(|| "lightbox-stage".to_string())
            .relative()
            .flex_1()
            .w_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.bg_canvas)
            .cursor(stage_cursor)
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _window, cx| {
                cx.stop_propagation();
                this.handle_wheel_zoom(event, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    this.handle_stage_mouse_down(event, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                this.handle_stage_mouse_move(event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                    this.handle_stage_mouse_up(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                    this.handle_stage_mouse_up(cx);
                }),
            )
            .child(
                canvas(
                    move |bounds, _window, _cx| {
                        bounds_tracker.set(bounds);
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(stage_content);

        if total_images > 1 {
            if self.current_index > 0 {
                stage = stage.child(
                    div()
                        .id("lightbox-prev-btn")
                        .debug_selector(|| "lightbox-prev-btn".to_string())
                        .absolute()
                        .left(px(14.0))
                        .top(px((stage_h - 36.0).max(16.0) * 0.5))
                        .size(px(36.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_popover.opacity(0.92))
                        .shadow(theme.shadow_button.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            this.select_prev(cx);
                        }))
                        .child(
                            Icon::new(IconName::ChevronLeft)
                                .size(px(18.0))
                                .color(theme.fg_primary),
                        ),
                );
            }

            if self.current_index + 1 < total_images {
                stage = stage.child(
                    div()
                        .id("lightbox-next-btn")
                        .debug_selector(|| "lightbox-next-btn".to_string())
                        .absolute()
                        .right(px(14.0))
                        .top(px((stage_h - 36.0).max(16.0) * 0.5))
                        .size(px(36.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_popover.opacity(0.92))
                        .shadow(theme.shadow_button.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                            this.select_next(cx);
                        }))
                        .child(
                            Icon::new(IconName::ChevronRight)
                                .size(px(18.0))
                                .color(theme.fg_primary),
                        ),
                );
            }
        }

        let hint_text = if total_images > 1 {
            tr!(cx, "lightbox.controls_hint_gallery")
        } else {
            tr!(cx, "lightbox.controls_hint")
        };

        let footer = div()
            .debug_selector(|| "lightbox-controls-hint".to_string())
            .flex()
            .items_center()
            .justify_center()
            .w_full()
            .h(px(30.0))
            .px(px(14.0))
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(hint_text),
            );

        let surface = div()
            .id("image-lightbox-dialog")
            .debug_selector(|| "image-lightbox-dialog".to_string())
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .w(px(dialog_w))
            .h(px(dialog_h))
            .rounded(px(16.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            })
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                this.handle_key_down(event, cx);
            }))
            .child(header)
            .child(stage)
            .child(footer);

        let animated_surface = overlay_surface_transition(
            "image-lightbox-card-motion",
            self.open,
            OverlayMotion::dialog(),
            surface,
        );

        let mut backdrop = div()
            .id("image-lightbox-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(animated_surface);

        if self.open {
            backdrop = backdrop
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_this, _event, _window, cx| {
                        cx.stop_propagation();

                        cx.emit(ImageLightboxEvent::Close);
                    }),
                )
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                    this.handle_key_down(event, cx);
                }));
        }

        overlay_backdrop_transition(
            "image-lightbox-backdrop-motion",
            self.open,
            theme.backdrop_lightbox,
            backdrop,
        )
    }
}

pub fn compute_cursor_centered_offset(
    old_scale: f32,
    new_scale: f32,
    current_offset: (f32, f32),
    cursor_pos: Option<Point<Pixels>>,
    bounds: Bounds<Pixels>,
) -> (f32, f32) {
    if old_scale <= 0.0 {
        return current_offset;
    }

    let ratio = new_scale / old_scale;

    let Some(cursor) = cursor_pos else {
        return (current_offset.0 * ratio, current_offset.1 * ratio);
    };

    if f32::from(bounds.size.width) <= 0.0 || f32::from(bounds.size.height) <= 0.0 {
        return (current_offset.0 * ratio, current_offset.1 * ratio);
    }

    let center_x = f32::from(bounds.origin.x) + f32::from(bounds.size.width) * 0.5;
    let center_y = f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5;
    let rel_x = f32::from(cursor.x) - center_x;
    let rel_y = f32::from(cursor.y) - center_y;

    let next_x = rel_x - (rel_x - current_offset.0) * ratio;
    let next_y = rel_y - (rel_y - current_offset.1) * ratio;

    (next_x, next_y)
}

fn render_lightbox_stage_image(
    render_image: &Arc<RenderImage>,
    natural_width: u32,
    natural_height: u32,
    vp_w: f32,
    vp_h: f32,
    scale: f32,
    offset: (f32, f32),
) -> AnyElement {
    let nat_w = natural_width.max(1) as f32;
    let nat_h = natural_height.max(1) as f32;

    let fit_scale = ((vp_w - 24.0).max(64.0) / nat_w)
        .min((vp_h - 24.0).max(64.0) / nat_h)
        .min(1.0);

    let draw_w = (nat_w * fit_scale * scale).max(24.0);
    let draw_h = (nat_h * fit_scale * scale).max(24.0);
    let left = (vp_w - draw_w) * 0.5 + offset.0;
    let top = (vp_h - draw_h) * 0.5 + offset.1;

    div()
        .debug_selector(|| "lightbox-rendered-image".to_string())
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(draw_w))
        .h(px(draw_h))
        .child(
            img(Arc::clone(render_image))
                .size_full()
                .object_fit(ObjectFit::Contain),
        )
        .into_any_element()
}

fn format_byte_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use gpui::{point, size};

    use super::*;

    #[test]
    fn cursor_centered_zoom_keeps_pointer_anchor_fixed() {
        let bounds = Bounds::new(point(px(100.0), px(100.0)), size(px(400.0), px(300.0)));
        // Center is (300, 250); pointer is 50px right and 20px below center.
        let cursor = point(px(350.0), px(270.0));

        let (ox, oy) = compute_cursor_centered_offset(1.0, 2.0, (0.0, 0.0), Some(cursor), bounds);

        // Doubling scale around (+50, +20) shifts image center by (-50, -20).
        assert!((ox + 50.0).abs() < 0.01);
        assert!((oy + 20.0).abs() < 0.01);
    }

    #[test]
    fn mermaid_raster_tiers_snap_to_discrete_scales() {
        assert!((desired_mermaid_raster_tier(0.5) - 1.0).abs() < f32::EPSILON);
        assert!((desired_mermaid_raster_tier(1.25) - 1.0).abs() < f32::EPSILON);
        assert!((desired_mermaid_raster_tier(1.5) - 2.0).abs() < f32::EPSILON);
        assert!((desired_mermaid_raster_tier(2.5) - 2.0).abs() < f32::EPSILON);
        assert!((desired_mermaid_raster_tier(3.0) - 4.0).abs() < f32::EPSILON);
    }
}
