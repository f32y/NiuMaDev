//! Full-window image lightbox overlay supporting multi-image galleries, cursor-centered
//! 25%-500% wheel zoom, drag panning, double-click 1x/2x toggle, clipboard image copy,
//! and file manager reveal with GPU texture release on slide switch and close.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::{env, mem};

use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, CursorStyle, EventEmitter,
    FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit, ParentElement, ParsedSvg, Pixels,
    Point, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString, StatefulInteractiveElement,
    Styled, StyledImage, Task, Window, canvas, div, img, px,
};
use nmd_base::format::format_byte_size;
use nmd_i18n::{reveal_file_label, tr};
use nmd_ui::{
    ActiveTheme, Icon, IconButton, IconName, OverlayMotion, Spinner, Theme, UiSize, h_between,
    h_flex, h_stack, overlay_backdrop_transition, overlay_surface_transition, tooltip_text, v_flex,
    v_stack,
};

use crate::image_cache::{
    DecodedImageAsset, ImageByteLoader, ImageGalleryItem, ImageLightboxRequest,
    decode_image_for_lightbox, default_image_save_dir, load_gpui_image_for_clipboard,
    load_raw_image_bytes_for_export, sanitize_filename_component, spawn_copy_image_to_clipboard,
    spawn_save_image_with_prompt, suggested_image_filename,
};
use crate::mermaid::{
    MermaidLightboxRequest, encode_render_image_png_bytes, encode_render_image_png_for_clipboard,
    rasterize_mermaid_at_scale,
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
    SaveSuccess(SharedString),
    SaveFailed(SharedString),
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
        self.current_index = request.initial_index.min(request.images.len() - 1);
        self.images = request.images;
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
        self.cancel_pending_tasks();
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
            self.cancel_pending_tasks();
        }

        cx.notify();
    }

    /// Drops any lightbox-owned GPU texture once the modal has finished unmounting.
    pub fn release_resources(&mut self, cx: &mut Context<Self>) {
        self.cancel_pending_tasks();
        self.release_loaded_gpu_texture(cx);
        self.images.clear();
        self.current_index = 0;
        self.reset_viewport();
    }

    fn cancel_pending_tasks(&mut self) {
        self.load_task = None;
        self.load_epoch = self.load_epoch.wrapping_add(1);
        self.zoom_reraster_task = None;
        self.mermaid_zoom_epoch = self.mermaid_zoom_epoch.wrapping_add(1);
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
        if self.apply_zoom_at(self.scale * LIGHTBOX_ZOOM_STEP, None, cx) {
            cx.notify();
        }
    }

    pub fn zoom_out(&mut self, cx: &mut Context<Self>) {
        if self.apply_zoom_at(self.scale / LIGHTBOX_ZOOM_STEP, None, cx) {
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
        match mem::replace(&mut self.loaded, LightboxLoadState::Idle) {
            LightboxLoadState::Ready(asset) => cx.drop_image(asset.render_image, None),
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

        self.zoom_reraster_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(MERMAID_RERASTER_DEBOUNCE)
                .await;

            if !this
                .read_with(cx, |v, _| v.mermaid_zoom_epoch == epoch && v.open)
                .unwrap_or(false)
            {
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
                        let prev = mem::replace(&mut state.current_image, next_image);
                        let owned = mem::replace(&mut state.owns_current_texture, true);
                        state.raster_tier = desired;

                        if owned {
                            cx.drop_image(prev, None);
                        }

                        cx.notify();
                    } else {
                        cx.drop_image(next_image, None);
                    }
                }
            });
        }));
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

        self.load_task = Some(cx.spawn(async move |this, cx| {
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

                view.loaded = match result {
                    Ok(asset) => LightboxLoadState::Ready(asset),
                    Err(msg) => LightboxLoadState::Failed(SharedString::from(msg)),
                };
                view.load_task = None;
                cx.notify();
            });
        }));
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

        let (nx, ny) = compute_cursor_centered_offset(
            self.scale,
            clamped,
            (self.offset_x, self.offset_y),
            cursor_pos,
            self.viewport_bounds.get(),
        );

        self.scale = clamped;

        (self.offset_x, self.offset_y) = if (self.scale - 1.0).abs() < 0.01 {
            (0.0, 0.0)
        } else {
            (nx, ny)
        };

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

        let factor = (1.0 + delta_y * 0.0025).clamp(0.75, 1.35);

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

        let nx = self.drag_origin_offset.0 + f32::from(event.position.x - self.drag_start.x);
        let ny = self.drag_origin_offset.1 + f32::from(event.position.y - self.drag_start.y);

        if (nx - self.offset_x).abs() >= 0.5 || (ny - self.offset_y).abs() >= 0.5 {
            self.offset_x = nx;
            self.offset_y = ny;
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
        match event.keystroke.key.as_str() {
            "escape" => cx.emit(ImageLightboxEvent::Close),
            "left" => self.select_prev(cx),
            "right" => self.select_next(cx),
            "+" | "=" => self.zoom_in(cx),
            "-" | "_" => self.zoom_out(cx),
            "0" => self.reset_zoom(cx),
            _ => return,
        }

        cx.stop_propagation();
    }

    fn copy_mermaid_source(&mut self, cx: &mut Context<Self>) {
        if let LightboxLoadState::Mermaid(state) = &self.loaded {
            cx.write_to_clipboard(ClipboardItem::new_string(state.source.to_string()));
            cx.emit(ImageLightboxEvent::SourceCopied);
        }
    }

    fn copy_current_image(&mut self, cx: &mut Context<Self>) {
        let on_done = |_: &mut Self, res: Result<(), String>, cx: &mut Context<Self>| {
            cx.emit(match res {
                Ok(()) => ImageLightboxEvent::CopySuccess,
                Err(err) => ImageLightboxEvent::CopyFailed(SharedString::from(err)),
            });
        };

        if let LightboxLoadState::Mermaid(state) = &self.loaded {
            let (image, bg) = (Arc::clone(&state.current_image), state.background_rgba);

            spawn_copy_image_to_clipboard(
                move || encode_render_image_png_for_clipboard(&image, bg),
                on_done,
                cx,
            );

            return;
        }

        let Some(item) = self.images.get(self.current_index).cloned() else {
            return;
        };

        let loader = self.loader.clone();

        spawn_copy_image_to_clipboard(
            move || load_gpui_image_for_clipboard(&item.source, loader.as_ref()),
            on_done,
            cx,
        );
    }

    fn save_current_image(&mut self, cx: &mut Context<Self>) {
        let on_done = |_: &mut Self,
                       res: Result<Option<SharedString>, String>,
                       cx: &mut Context<Self>| match res {
            Ok(Some(name)) => cx.emit(ImageLightboxEvent::SaveSuccess(name)),
            Ok(None) => {}
            Err(err) => cx.emit(ImageLightboxEvent::SaveFailed(SharedString::from(err))),
        };

        if let LightboxLoadState::Mermaid(state) = &self.loaded {
            let (image, bg) = (Arc::clone(&state.current_image), state.background_rgba);
            let name = format!(
                "{}.png",
                sanitize_filename_component(state.title.as_ref(), "diagram")
            );

            spawn_save_image_with_prompt(
                || env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                name,
                move || encode_render_image_png_bytes(&image, bg),
                on_done,
                cx,
            );

            return;
        }

        let Some(item) = self.images.get(self.current_index).cloned() else {
            return;
        };

        let loader = self.loader.clone();
        let source_for_dir = item.source.clone();
        let name = suggested_image_filename(&item);

        spawn_save_image_with_prompt(
            move || default_image_save_dir(&source_for_dir, None),
            name,
            move || load_raw_image_bytes_for_export(&item.source, loader.as_ref()).map(|r| r.bytes),
            on_done,
            cx,
        );
    }

    fn emit_reveal(&self, make: fn(PathBuf) -> ImageLightboxEvent, cx: &mut Context<Self>) {
        if let LightboxLoadState::Ready(asset) = &self.loaded
            && let Some(path) = asset.reveal_path.clone()
        {
            cx.emit(make(path));
        }
    }

    fn open_current_file(&mut self, cx: &mut Context<Self>) {
        self.emit_reveal(ImageLightboxEvent::OpenFile, cx);
    }

    fn reveal_current_file(&mut self, cx: &mut Context<Self>) {
        self.emit_reveal(ImageLightboxEvent::RevealFile, cx);
    }

    fn close_lightbox(&mut self, cx: &mut Context<Self>) {
        cx.emit(ImageLightboxEvent::Close);
    }
}

impl Render for ImageLightboxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let viewport = window.viewport_size();
        let dialog_w = (f32::from(viewport.width) - 64.0).clamp(480.0, 1280.0);
        let dialog_h = (f32::from(viewport.height) - 64.0).clamp(360.0, 860.0);
        let total_images = self.images.len();

        let title = match &self.loaded {
            LightboxLoadState::Mermaid(state) => state.title.clone(),
            _ => self
                .images
                .get(self.current_index)
                .map(|item| item.label.clone())
                .unwrap_or_default(),
        };

        let meta_text = match &self.loaded {
            LightboxLoadState::Ready(asset) => Some(SharedString::from(format!(
                "{}×{} · {}",
                asset.natural_width,
                asset.natural_height,
                format_byte_size(asset.byte_length)
            ))),
            LightboxLoadState::Mermaid(state) => Some(SharedString::from(format!(
                "{}×{}",
                state.natural_width, state.natural_height
            ))),
            _ => None,
        };

        let reveal_available = matches!(
            &self.loaded,
            LightboxLoadState::Ready(asset) if asset.reveal_path.is_some()
        );
        let hover_bg = theme.bg_control_hover;

        let mut left_header = h_stack(8.0).min_w_0().flex_1();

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

        type ToolAction = fn(&mut ImageLightboxView, &mut Context<ImageLightboxView>);

        let make_tool = |cx: &Context<Self>,
                         wrap_id: &'static str,
                         sel: Option<&'static str>,
                         btn_id: &'static str,
                         icon: IconName,
                         tip: Option<SharedString>,
                         action: ToolAction|
         -> AnyElement {
            let mut wrap = div().id(wrap_id);

            if let Some(sel) = sel {
                wrap = wrap.debug_selector(move || sel.to_string());
            }
            if let Some(tip) = tip {
                wrap = wrap.tooltip(tooltip_text(tip));
            }

            wrap.child(
                IconButton::new(btn_id, icon)
                    .size(UiSize::Sm)
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| action(this, cx))),
            )
            .into_any_element()
        };

        let mut controls = h_stack(4.0)
            .flex_shrink_0()
            .child(make_tool(
                cx,
                "lightbox-zoom-out-wrap",
                None,
                "lightbox-zoom-out",
                IconName::Minus,
                Some(tr!(cx, "lightbox.zoom_out")),
                Self::zoom_out,
            ))
            .child(
                h_flex()
                    .id("lightbox-zoom-reset")
                    .debug_selector(|| "lightbox-zoom-label".to_string())
                    .px(px(8.0))
                    .h(px(26.0))
                    .justify_center()
                    .rounded(px(6.0))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(tooltip_text(tr!(cx, "lightbox.zoom_reset")))
                    .on_click(cx.listener(|this, _, _, cx| this.reset_zoom(cx)))
                    .child(format!("{}%", (self.scale * 100.0).round() as u32)),
            )
            .child(make_tool(
                cx,
                "lightbox-zoom-in-wrap",
                None,
                "lightbox-zoom-in",
                IconName::Plus,
                Some(tr!(cx, "lightbox.zoom_in")),
                Self::zoom_in,
            ))
            .child(
                div()
                    .w(px(1.0))
                    .h(px(16.0))
                    .mx(px(4.0))
                    .bg(theme.border_subtle),
            );

        let right_tools: [(_, _, _, _, _, _, ToolAction); 6] = [
            (
                self.is_mermaid(),
                "lightbox-copy-source-wrap",
                Some("lightbox-copy-source"),
                "lightbox-copy-source-btn",
                IconName::FileCode,
                Some(tr!(cx, "lightbox.copy_source")),
                Self::copy_mermaid_source,
            ),
            (
                true,
                "lightbox-copy-wrap",
                None,
                "lightbox-copy-image",
                IconName::Copy,
                Some(tr!(cx, "lightbox.copy_image")),
                Self::copy_current_image,
            ),
            (
                true,
                "lightbox-save-wrap",
                Some("lightbox-save-image"),
                "lightbox-save-image",
                IconName::Download,
                Some(tr!(cx, "lightbox.save_image")),
                Self::save_current_image,
            ),
            (
                reveal_available,
                "lightbox-open-wrap",
                Some("lightbox-open-file"),
                "lightbox-open-file",
                IconName::ExternalLink,
                Some(tr!(cx, "lightbox.open_file")),
                Self::open_current_file,
            ),
            (
                reveal_available,
                "lightbox-reveal-wrap",
                Some("lightbox-reveal-file"),
                "lightbox-reveal-file",
                IconName::FolderOpen,
                Some(reveal_file_label(cx)),
                Self::reveal_current_file,
            ),
            (
                true,
                "lightbox-close-wrap",
                None,
                "lightbox-close-btn",
                IconName::X,
                None,
                Self::close_lightbox,
            ),
        ];

        for (show, wrap_id, sel, btn_id, icon, tip, action) in right_tools {
            if show {
                controls = controls.child(make_tool(cx, wrap_id, sel, btn_id, icon, tip, action));
            }
        }

        let header = h_between()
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
        let measured = self.viewport_bounds.get().size;
        let dim = |val: Pixels, fallback: f32| {
            let v = f32::from(val);
            if v > 1.0 { v } else { fallback }
        };
        let (vp_w, vp_h) = (dim(measured.width, stage_w), dim(measured.height, stage_h));

        let active_image = match &self.loaded {
            LightboxLoadState::Ready(a) => {
                Some((&a.render_image, a.natural_width, a.natural_height))
            }
            LightboxLoadState::Mermaid(s) => {
                Some((&s.current_image, s.natural_width, s.natural_height))
            }
            _ => None,
        };

        let stage_content = if let Some((image, nat_w, nat_h)) = active_image {
            render_stage_image(
                image,
                nat_w,
                nat_h,
                vp_w,
                vp_h,
                self.scale,
                (self.offset_x, self.offset_y),
            )
        } else if let LightboxLoadState::Failed(reason) = &self.loaded {
            v_stack(6.0)
                .items_center()
                .justify_center()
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
                .into_any_element()
        } else {
            v_stack(8.0)
                .items_center()
                .justify_center()
                .child(Spinner::new().size(px(20.0)).color(theme.fg_muted))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "lightbox.loading")),
                )
                .into_any_element()
        };

        let stage_cursor = if self.dragging {
            CursorStyle::ClosedHand
        } else if self.scale > 1.01 {
            CursorStyle::OpenHand
        } else {
            CursorStyle::PointingHand
        };

        let bounds_tracker = Rc::clone(&self.viewport_bounds);

        let mut stage = h_flex()
            .id("lightbox-stage")
            .debug_selector(|| "lightbox-stage".to_string())
            .relative()
            .flex_1()
            .w_full()
            .min_h_0()
            .overflow_hidden()
            .justify_center()
            .bg(theme.bg_canvas)
            .cursor(stage_cursor)
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                cx.stop_propagation();
                this.handle_wheel_zoom(event, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.handle_stage_mouse_down(event, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.handle_stage_mouse_move(event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.handle_stage_mouse_up(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.handle_stage_mouse_up(cx)),
            )
            .child(
                canvas(move |b, _, _| bounds_tracker.set(b), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            )
            .child(stage_content);

        if total_images > 1 {
            let arrow_top = (stage_h - 36.0).max(16.0) * 0.5;

            if self.current_index > 0 {
                stage = stage.child(render_nav_arrow_btn(
                    "lightbox-prev-btn",
                    true,
                    arrow_top,
                    IconName::ChevronLeft,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.select_prev(cx);
                    }),
                ));
            }

            if self.current_index + 1 < total_images {
                stage = stage.child(render_nav_arrow_btn(
                    "lightbox-next-btn",
                    false,
                    arrow_top,
                    IconName::ChevronRight,
                    theme,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.select_next(cx);
                    }),
                ));
            }
        }

        let footer = h_flex()
            .debug_selector(|| "lightbox-controls-hint".to_string())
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
                    .child(if total_images > 1 {
                        tr!(cx, "lightbox.controls_hint_gallery")
                    } else {
                        tr!(cx, "lightbox.controls_hint")
                    }),
            );

        let surface = v_flex()
            .id("image-lightbox-dialog")
            .debug_selector(|| "image-lightbox-dialog".to_string())
            .track_focus(&self.focus_handle)
            .w(px(dialog_w))
            .h(px(dialog_h))
            .rounded(px(16.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.handle_key_down(event, cx);
            }))
            .child(header)
            .child(stage)
            .child(footer);

        let mut backdrop = h_flex()
            .id("image-lightbox-backdrop")
            .absolute()
            .inset_0()
            .justify_center()
            .p(px(24.0))
            .child(overlay_surface_transition(
                "image-lightbox-card-motion",
                self.open,
                OverlayMotion::dialog(),
                surface,
            ));

        if self.open {
            backdrop = backdrop
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(ImageLightboxEvent::Close);
                    }),
                )
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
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

fn render_nav_arrow_btn(
    id: &'static str,
    is_left: bool,
    top_px: f32,
    icon: IconName,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover_bg = theme.bg_control_hover;

    let btn = h_flex()
        .id(id)
        .debug_selector(move || id.to_string())
        .absolute()
        .top(px(top_px))
        .size(px(36.0))
        .rounded_full()
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_popover.opacity(0.92))
        .shadow(theme.shadow_button.clone())
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(Icon::new(icon).size(px(18.0)).color(theme.fg_primary));

    if is_left {
        btn.left(px(14.0))
    } else {
        btn.right(px(14.0))
    }
    .into_any_element()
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

    let rel_x =
        f32::from(cursor.x) - (f32::from(bounds.origin.x) + f32::from(bounds.size.width) * 0.5);
    let rel_y =
        f32::from(cursor.y) - (f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5);
    (
        rel_x - (rel_x - current_offset.0) * ratio,
        rel_y - (rel_y - current_offset.1) * ratio,
    )
}

fn render_stage_image(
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
    let fit = ((vp_w - 24.0).max(64.0) / nat_w)
        .min((vp_h - 24.0).max(64.0) / nat_h)
        .min(1.0);
    let draw_w = (nat_w * fit * scale).max(24.0);
    let draw_h = (nat_h * fit * scale).max(24.0);

    div()
        .debug_selector(|| "lightbox-rendered-image".to_string())
        .absolute()
        .left(px((vp_w - draw_w) * 0.5 + offset.0))
        .top(px((vp_h - draw_h) * 0.5 + offset.1))
        .w(px(draw_w))
        .h(px(draw_h))
        .child(
            img(Arc::clone(render_image))
                .size_full()
                .object_fit(ObjectFit::Contain),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::{point, size};

    use super::*;

    #[test]
    fn cursor_centered_zoom_keeps_pointer_anchor_fixed() {
        let bounds = Bounds::new(point(px(100.0), px(100.0)), size(px(400.0), px(300.0)));

        let (ox, oy) = compute_cursor_centered_offset(
            1.0,
            2.0,
            (0.0, 0.0),
            Some(point(px(350.0), px(270.0))),
            bounds,
        );
        assert!((ox + 50.0).abs() < 0.01);
        assert!((oy + 20.0).abs() < 0.01);
    }

    #[test]
    fn mermaid_raster_tiers_snap_to_discrete_scales() {
        for (scale, expected) in [(0.5, 1.0), (1.25, 1.0), (1.5, 2.0), (2.5, 2.0), (3.0, 4.0)] {
            assert!((desired_mermaid_raster_tier(scale) - expected).abs() < f32::EPSILON);
        }
    }
}
