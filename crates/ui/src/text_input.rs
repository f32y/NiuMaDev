use std::cell::RefCell;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, Context, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, Font, FontWeight,
    GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    MouseButton, PaintQuad, ParentElement, Pixels, Point, Render, ShapedLine, SharedString, Style,
    Styled, TextAlign, TextRun, Window, div, fill, point, px, relative, size,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::{DISABLED_OPACITY, StyledExt, UiSize, center_box, h_flex, shrink0_text};
use crate::text_buffer::{
    EditableTextView, EnterKey, TextEditorCore, TextInputEvent, attach_shared_text_edit_handlers,
    build_text_runs,
};
use crate::theme::ActiveTheme;

#[derive(Clone, PartialEq)]
struct InputShapeKey {
    content_revision: u64,
    masked: bool,
    is_empty: bool,
    placeholder: SharedString,
    font: Font,
    font_size_bits: u32,
    color: Hsla,
}

struct CachedInputLine {
    key: InputShapeKey,
    line: Rc<ShapedLine>,
}

/// Single-line interactive text input with full IME composition, selection, undo/redo,
/// password masking, and optional Antigravity search-pill styling.
pub struct TextInputView {
    core: TextEditorCore,
    suffix: Option<SharedString>,
    height: Pixels,
    search_style: bool,
    inline_style: bool,
    borderless_style: bool,
    pill: bool,
    masked: bool,
    scroll_offset_x: Pixels,
    last_layout: Option<Rc<ShapedLine>>,
    shaped_cache: RefCell<Option<CachedInputLine>>,
}

impl EventEmitter<TextInputEvent> for TextInputView {}

impl Focusable for TextInputView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.core.focus_handle.clone()
    }
}

impl TextInputView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            core: TextEditorCore::new(cx.focus_handle(), false),
            suffix: None,
            height: px(32.0),
            search_style: false,
            inline_style: false,
            borderless_style: false,
            pill: true,
            masked: false,
            scroll_offset_x: px(0.0),
            last_layout: None,
            shaped_cache: RefCell::new(None),
        }
    }

    /// Creates a search-styled `TextInputView` initialized with `placeholder`.
    pub fn with_search(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self::new(cx).search().placeholder(placeholder)
    }

    /// Creates a rounded-rectangle `TextInputView` initialized with `placeholder` and `value`.
    pub fn with_rounded(
        placeholder: impl Into<SharedString>,
        value: impl AsRef<str>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(cx)
            .rounded_rect()
            .placeholder(placeholder)
            .value(value)
    }

    /// Creates a compact (`UiSize::Sm`) rounded-rectangle `TextInputView`.
    pub fn with_small(
        placeholder: impl Into<SharedString>,
        value: impl AsRef<str>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_rounded(placeholder, value, cx).height(UiSize::Sm.height())
    }

    /// Creates a masked rounded-rectangle `TextInputView` for secrets and keys.
    pub fn with_masked(
        placeholder: impl Into<SharedString>,
        value: impl AsRef<str>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_rounded(placeholder, value, cx).masked(true)
    }

    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.core.placeholder = placeholder.into();
        self
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if self.core.set_placeholder(placeholder) {
            cx.notify();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.core.buffer.is_empty()
    }

    pub fn value(mut self, initial: impl AsRef<str>) -> Self {
        self.core.buffer.set_text(initial);
        self
    }

    pub fn search(mut self) -> Self {
        self.search_style = true;
        self.inline_style = false;
        self.pill = true;
        self
    }

    /// Configures a borderless, compact inline edit presentation that sizes to its text content.
    pub fn inline(mut self) -> Self {
        self.inline_style = true;
        self.search_style = false;
        self.borderless_style = false;
        self.pill = false;
        self.height = px(26.0);
        self
    }

    /// Configures a transparent, borderless full-width input suitable for command palettes.
    pub fn borderless(mut self) -> Self {
        self.borderless_style = true;
        self.search_style = false;
        self.inline_style = false;
        self.pill = false;
        self.height = px(32.0);
        self
    }

    pub fn rounded_rect(mut self) -> Self {
        self.pill = false;
        self
    }

    pub fn height(mut self, height: Pixels) -> Self {
        self.height = height;
        self
    }

    pub fn suffix(mut self, suffix: impl Into<SharedString>) -> Self {
        self.suffix = Some(suffix.into());
        self
    }

    pub fn masked(mut self, masked: bool) -> Self {
        self.masked = masked;
        self
    }

    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        if self.masked != masked {
            self.masked = masked;
            cx.notify();
        }
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.core.disabled = disabled;
        self
    }

    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        if self.core.set_disabled(disabled) {
            cx.notify();
        }
    }

    pub fn text(&self) -> &str {
        self.core.buffer.text()
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.core.buffer.selected_text()
    }

    pub fn select_all_text(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.select_all_text_impl(window, cx);
    }

    pub fn set_value(&mut self, value: impl AsRef<str>, cx: &mut Context<Self>) {
        let next = value.as_ref();
        let unchanged = self.core.buffer.text() == next
            && self.core.buffer.marked_range().is_none()
            && self.core.buffer.selected_range() == (next.len()..next.len())
            && self.scroll_offset_x == px(0.0);

        if unchanged {
            return;
        }

        self.core.buffer.set_text(next);
        self.scroll_offset_x = px(0.0);
        cx.notify();
    }

    pub fn set_text(&mut self, value: impl AsRef<str>, window: &Window, cx: &mut Context<Self>) {
        let next = value.as_ref();
        let unchanged = self.core.buffer.text() == next
            && self.core.buffer.marked_range().is_none()
            && self.core.buffer.selected_range() == (next.len()..next.len())
            && self.scroll_offset_x == px(0.0);

        if unchanged {
            return;
        }

        self.core.buffer.set_text(next);
        self.scroll_offset_x = px(0.0);
        window.notify_text_input_changed(&self.core.focus_handle);
        cx.notify();
    }

    pub fn clear(&mut self, window: &Window, cx: &mut Context<Self>) {
        let closed_menu = self.core.context_menu_position.take().is_some();

        if self.core.buffer.clear() {
            self.scroll_offset_x = px(0.0);
            window.notify_text_input_changed(&self.core.focus_handle);
            cx.emit(TextInputEvent::Changed(self.core.buffer.shared_text()));

            cx.notify();
        } else if closed_menu {
            cx.notify();
        }
    }

    fn submit(&mut self, _: &EnterKey, _window: &mut Window, cx: &mut Context<Self>) {
        if self.core.disabled {
            return;
        }
        self.core.context_menu_position = None;
        cx.emit(TextInputEvent::Submit(self.core.buffer.shared_text()));
    }

    fn display_content(&self) -> SharedString {
        if self.masked {
            let count = self.core.buffer.text().chars().count();
            SharedString::from("•".repeat(count))
        } else {
            self.core.buffer.shared_text()
        }
    }

    fn shaped_line(
        &self,
        font: Font,
        font_size: Pixels,
        color: Hsla,
        window: &mut Window,
    ) -> Rc<ShapedLine> {
        let is_empty = self.core.buffer.is_empty();

        let key = InputShapeKey {
            content_revision: self.core.buffer.content_revision(),
            masked: self.masked,
            is_empty,
            placeholder: if is_empty {
                self.core.placeholder.clone()
            } else {
                SharedString::default()
            },
            font: font.clone(),
            font_size_bits: f32::from(font_size).to_bits(),
            color,
        };

        if let Some(cached) = self.shaped_cache.borrow().as_ref()
            && cached.key == key
        {
            return Rc::clone(&cached.line);
        }

        let display_text = if is_empty {
            self.core.placeholder.clone()
        } else {
            self.display_content()
        };

        let marked = if is_empty || self.masked {
            None
        } else {
            self.core.buffer.marked_range()
        };

        let base_run = TextRun {
            len: display_text.len(),
            font,
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = build_text_runs(display_text.len(), base_run, marked.as_ref());

        let line = Rc::new(
            window
                .text_system()
                .shape_line(display_text, font_size, &runs, None),
        );

        *self.shaped_cache.borrow_mut() = Some(CachedInputLine {
            key,
            line: Rc::clone(&line),
        });

        line
    }

    fn display_byte_index(&self, raw_byte_index: usize) -> usize {
        if !self.masked {
            return raw_byte_index;
        }

        let char_count = self.core.buffer.text()[..raw_byte_index.min(self.core.buffer.len())]
            .chars()
            .count();

        char_count * '•'.len_utf8()
    }

    fn raw_byte_index_from_display(&self, display_index: usize) -> usize {
        if !self.masked {
            return display_index.min(self.core.buffer.len());
        }

        let bullet_len = '•'.len_utf8();
        let char_index = display_index / bullet_len;

        self.core
            .buffer
            .text()
            .char_indices()
            .nth(char_index)
            .map_or(self.core.buffer.len(), |(byte_idx, _)| byte_idx)
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.core.buffer.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) =
            (self.core.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.core.buffer.len();
        }

        let display_idx =
            line.closest_index_for_x(position.x - bounds.left() + self.scroll_offset_x);
        self.raw_byte_index_from_display(display_idx)
    }
}

impl EditableTextView for TextInputView {
    fn core(&self) -> &TextEditorCore {
        &self.core
    }

    fn core_mut(&mut self) -> &mut TextEditorCore {
        &mut self.core
    }

    fn is_masked(&self) -> bool {
        self.masked
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        TextInputView::index_for_mouse_position(self, position)
    }

    fn paste_from_clipboard_impl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.core.disabled {
            return;
        }

        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
            && self.core.buffer.replace_text_in_range(None, &text)
        {
            self.emit_text_change(window, cx);
        }
    }
}

impl EntityInputHandler for TextInputView {
    crate::text_buffer::delegate_text_buffer_ime_methods!();

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.core.buffer.range_from_utf16(&range_utf16);
        let start_x = last_layout.x_for_index(self.display_byte_index(range.start));
        let end_x = last_layout.x_for_index(self.display_byte_index(range.end));

        Some(Bounds::from_corners(
            point(bounds.left() + start_x - self.scroll_offset_x, bounds.top()),
            point(
                bounds.left() + end_x - self.scroll_offset_x,
                bounds.bottom(),
            ),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let local = self.core.last_bounds?.localize(&pt)?;
        let last_layout = self.last_layout.as_ref()?;
        let display_idx = last_layout.closest_index_for_x(local.x + self.scroll_offset_x);
        let raw_idx = self.raw_byte_index_from_display(display_idx);
        Some(self.core.buffer.offset_to_utf16(raw_idx))
    }
}

struct SingleLineTextElement {
    input: Entity<TextInputView>,
}

struct SingleLinePrepaint {
    line: Option<Rc<ShapedLine>>,
    scroll_offset_x: Pixels,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl Element for SingleLineTextElement {
    type RequestLayoutState = ();

    type PrepaintState = SingleLinePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let line_height = window.line_height();

        if self.input.read(cx).inline_style {
            let input_entity = self.input.clone();
            let text_style = window.text_style();
            let font_size = text_style.font_size.to_pixels(window.rem_size());
            let font = text_style.font();

            // Measure content width so inline title edits hug short titles tightly while still
            // clamping to the parent container's definite available width for horizontal scroll.
            let layout_id = window.request_measured_layout(
                Style::default(),
                move |known_dimensions, available_space, window, cx| {
                    let theme = cx.theme();
                    let input = input_entity.read(cx);

                    let color = if input.core.buffer.is_empty() {
                        theme.fg_muted
                    } else {
                        theme.fg_primary
                    };

                    let shaped = input.shaped_line(font.clone(), font_size, color, window);

                    let natural_width = (shaped.width.ceil() + px(2.0)).max(px(48.0));

                    let max_width = match available_space.width {
                        AvailableSpace::Definite(limit) => limit.max(px(0.0)),
                        _ => natural_width,
                    };

                    let width = known_dimensions
                        .width
                        .unwrap_or_else(|| natural_width.min(max_width));
                    let height = known_dimensions.height.unwrap_or(line_height);
                    size(width, height)
                },
            );

            return (layout_id, ());
        }

        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = line_height.into();

        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let theme = cx.theme();
        let accent = theme.accent;
        let selection_bg = theme.accent.opacity(0.22);
        let placeholder_fg = theme.fg_muted;
        let text_fg = theme.fg_primary;

        let input = self.input.read(cx);
        let is_empty = input.core.buffer.is_empty();

        let selected = input.core.buffer.selected_range();
        let cursor_display = input.display_byte_index(input.core.buffer.cursor_offset());
        let sel_start_display = input.display_byte_index(selected.start);
        let sel_end_display = input.display_byte_index(selected.end);
        let mut scroll_offset_x = input.scroll_offset_x;
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let color = if is_empty { placeholder_fg } else { text_fg };
        let line = input.shaped_line(style.font(), font_size, color, window);

        let cursor_x = if is_empty {
            px(0.0)
        } else {
            line.x_for_index(cursor_display)
        };

        let available_width = (bounds.size.width - px(2.0)).max(px(1.0));

        if cursor_x - scroll_offset_x > available_width {
            scroll_offset_x = cursor_x - available_width;
        } else if cursor_x < scroll_offset_x {
            scroll_offset_x = cursor_x;
        }

        if line.width <= available_width {
            scroll_offset_x = px(0.0);
        }

        let (selection, cursor) = if selected.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_x - scroll_offset_x, bounds.top()),
                        size(px(1.5), bounds.size.height),
                    ),
                    accent,
                )),
            )
        } else {
            let start_x = line.x_for_index(sel_start_display) - scroll_offset_x;
            let end_x = line.x_for_index(sel_end_display) - scroll_offset_x;

            (
                Some(fill(
                    Bounds::from_corners(
                        point(bounds.left() + start_x, bounds.top()),
                        point(bounds.left() + end_x, bounds.bottom()),
                    ),
                    selection_bg,
                )),
                None,
            )
        };

        SingleLinePrepaint {
            line: Some(line),
            scroll_offset_x,
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).core.focus_handle.clone();

        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );

        let scroll_offset_x = prepaint.scroll_offset_x;

        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }

        if let Some(line) = prepaint.line.take() {
            let paint_origin = point(bounds.origin.x - scroll_offset_x, bounds.origin.y);

            let _ = line.paint(
                paint_origin,
                window.line_height(),
                TextAlign::Left,
                None,
                window,
                cx,
            );

            if focus_handle.is_focused(window)
                && let Some(cursor) = prepaint.cursor.take()
            {
                window.paint_quad(cursor);
            }

            self.input.update(cx, |input, _cx| {
                input.scroll_offset_x = scroll_offset_x;
                input.last_layout = Some(line);
                input.core.last_bounds = Some(bounds);
            });
        }
    }
}

impl Render for TextInputView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let is_focused = self.core.focus_handle.is_focused(window);
        let has_content = !self.core.buffer.is_empty();

        let bg = if self.borderless_style {
            gpui::transparent_black()
        } else if self.search_style || self.inline_style {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let border = if self.search_style && !is_focused {
            theme.border_subtle
        } else {
            theme.border_strong
        };

        let horizontal_padding = if self.borderless_style {
            px(4.0)
        } else if self.inline_style {
            px(6.0)
        } else if self.suffix.is_some() {
            px(9.0)
        } else {
            px(12.0)
        };

        let inner_gap = if self.suffix.is_some() {
            px(4.0)
        } else {
            px(8.0)
        };

        let mut container = attach_shared_text_edit_handlers(
            h_flex()
                .gap(inner_gap)
                .h(self.height)
                .px(horizontal_padding)
                .bg(bg)
                .text_size(px(13.0))
                .line_height(px(18.0))
                .key_context("NmdTextInput")
                .track_focus(&self.core.focus_handle)
                .cursor(CursorStyle::IBeam),
            cx,
        )
        .on_action(cx.listener(Self::submit));

        if self.borderless_style {
            container = container.w_full().min_w_0().text_size(px(14.0));
        } else if self.inline_style {
            container = container
                .min_w_0()
                .max_w_full()
                .rounded(px(6.0))
                .font_weight(FontWeight::MEDIUM);
        } else {
            container = container.w_full().border_1().border_color(border);

            if self.pill {
                container = container.rounded_full();
            } else {
                container = container.rounded(px(8.0));
            }
        }

        if self.core.disabled {
            container = container.opacity(DISABLED_OPACITY);
        }

        if self.search_style {
            container = container.child(
                Icon::new(IconName::Search)
                    .size(px(14.0))
                    .color(theme.fg_muted),
            );
        }

        let text_slot = if self.inline_style {
            div()
                .debug_selector(|| "text-input-inline-slot".to_string())
                .min_w_0()
                .overflow_hidden()
                .child(SingleLineTextElement { input: cx.entity() })
        } else {
            div()
                .flex_min_w_0()
                .overflow_hidden()
                .child(SingleLineTextElement { input: cx.entity() })
        };

        container = container.child(text_slot);

        if let Some(suffix) = &self.suffix {
            container = container.child(shrink0_text(12.0, theme.fg_muted, suffix.clone()));
        }

        if self.search_style && has_content && !self.core.disabled {
            let hover_fg = theme.fg_primary;
            let clear_group = SharedString::new_static("nmd-search-clear");

            container = container.child(
                center_box()
                    .id(("search-clear-button", cx.entity_id()))
                    .group(clear_group.clone())
                    .size(px(18.0))
                    .rounded_full()
                    .cursor_pointer()
                    .hover(move |s| s.text_color(hover_fg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _event, window, cx| {
                            cx.stop_propagation();
                            this.clear(window, cx);
                        }),
                    )
                    .child(
                        Icon::new(IconName::X)
                            .size(px(12.0))
                            .color(theme.fg_muted)
                            .group_hover_color(clear_group, hover_fg),
                    ),
            );
        }

        if let Some(menu) =
            self.render_context_menu_if_open("text-input-context-menu", "text-input-menu", cx)
        {
            container = container.child(menu);
        }

        container
    }
}
