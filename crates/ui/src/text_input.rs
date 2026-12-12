use std::cell::RefCell;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, Context, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, Font, FontWeight,
    GlobalElementId, Hsla, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    MouseButton, PaintQuad, ParentElement, Pixels, Point, Render, ShapedLine, SharedString, Style,
    Styled, TextAlign, TextRun, UTF16Selection, Window, div, fill, point, px, relative, size,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::text_buffer::{
    EditableTextView, EnterKey, TextBuffer, TextInputEvent, attach_shared_text_edit_handlers,
    build_text_runs, render_shared_text_edit_context_menu,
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
    focus_handle: FocusHandle,
    buffer: TextBuffer,
    placeholder: SharedString,
    suffix: Option<SharedString>,
    height: Pixels,
    search_style: bool,
    inline_style: bool,
    pill: bool,
    masked: bool,
    disabled: bool,
    scroll_offset_x: Pixels,
    last_layout: Option<Rc<ShapedLine>>,
    shaped_cache: RefCell<Option<CachedInputLine>>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    context_menu_position: Option<Point<Pixels>>,
    context_menu_epoch: u64,
    context_menu_can_paste: bool,
}

impl EventEmitter<TextInputEvent> for TextInputView {}

impl Focusable for TextInputView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextInputView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            buffer: TextBuffer::new("", false),
            placeholder: SharedString::default(),
            suffix: None,
            height: px(32.0),
            search_style: false,
            inline_style: false,
            pill: true,
            masked: false,
            disabled: false,
            scroll_offset_x: px(0.0),
            last_layout: None,
            shaped_cache: RefCell::new(None),
            last_bounds: None,
            is_selecting: false,
            context_menu_position: None,
            context_menu_epoch: 0,
            context_menu_can_paste: false,
        }
    }

    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();

        self
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let next = placeholder.into();

        if self.placeholder != next {
            self.placeholder = next;

            cx.notify();
        }
    }

    pub fn value(mut self, initial: impl AsRef<str>) -> Self {
        self.buffer.set_text(initial);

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
        self.pill = false;
        self.height = px(26.0);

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
        self.disabled = disabled;

        self
    }

    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        if self.disabled != disabled {
            self.disabled = disabled;

            if disabled {
                self.context_menu_position = None;
            }

            cx.notify();
        }
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.buffer.selected_text()
    }

    pub fn select_all_text(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.select_all_text_impl(window, cx);
    }

    pub fn set_value(&mut self, value: impl AsRef<str>, cx: &mut Context<Self>) {
        let next = value.as_ref();
        let unchanged = self.buffer.text() == next
            && self.buffer.marked_range().is_none()
            && self.buffer.selected_range() == (next.len()..next.len())
            && self.scroll_offset_x == px(0.0);

        if unchanged {
            return;
        }

        self.buffer.set_text(next);

        self.scroll_offset_x = px(0.0);

        cx.notify();
    }

    pub fn set_text(&mut self, value: impl AsRef<str>, window: &Window, cx: &mut Context<Self>) {
        self.buffer.set_text(value);

        self.scroll_offset_x = px(0.0);

        window.notify_text_input_changed(&self.focus_handle);

        cx.notify();
    }

    pub fn clear(&mut self, window: &Window, cx: &mut Context<Self>) {
        let closed_menu = self.context_menu_position.take().is_some();

        if self.buffer.clear() {
            self.scroll_offset_x = px(0.0);

            window.notify_text_input_changed(&self.focus_handle);

            cx.emit(TextInputEvent::Changed(self.buffer.shared_text()));

            cx.notify();
        } else if closed_menu {
            cx.notify();
        }
    }

    fn submit(&mut self, _: &EnterKey, _window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        self.context_menu_position = None;

        cx.emit(TextInputEvent::Submit(self.buffer.shared_text()));
    }

    fn display_content(&self) -> SharedString {
        if self.masked {
            let count = self.buffer.text().chars().count();

            SharedString::from("•".repeat(count))
        } else {
            self.buffer.shared_text()
        }
    }

    fn shaped_line(
        &self,
        font: Font,
        font_size: Pixels,
        color: Hsla,
        window: &mut Window,
    ) -> Rc<ShapedLine> {
        let is_empty = self.buffer.is_empty();
        let key = InputShapeKey {
            content_revision: self.buffer.content_revision(),
            masked: self.masked,
            is_empty,
            placeholder: if is_empty {
                self.placeholder.clone()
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
            self.placeholder.clone()
        } else {
            self.display_content()
        };

        let marked = if is_empty || self.masked {
            None
        } else {
            self.buffer.marked_range()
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

        let char_count = self.buffer.text()[..raw_byte_index.min(self.buffer.len())]
            .chars()
            .count();

        char_count * '•'.len_utf8()
    }

    fn raw_byte_index_from_display(&self, display_index: usize) -> usize {
        if !self.masked {
            return display_index.min(self.buffer.len());
        }

        let bullet_len = '•'.len_utf8();
        let char_index = display_index / bullet_len;

        self.buffer
            .text()
            .char_indices()
            .nth(char_index)
            .map_or(self.buffer.len(), |(byte_idx, _)| byte_idx)
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.buffer.is_empty() {
            return 0;
        }

        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };

        if position.y < bounds.top() {
            return 0;
        }

        if position.y > bounds.bottom() {
            return self.buffer.len();
        }

        let display_idx =
            line.closest_index_for_x(position.x - bounds.left() + self.scroll_offset_x);

        self.raw_byte_index_from_display(display_idx)
    }
}

impl EditableTextView for TextInputView {
    fn buffer(&self) -> &TextBuffer {
        &self.buffer
    }

    fn buffer_mut(&mut self) -> &mut TextBuffer {
        &mut self.buffer
    }

    fn focus_handle_ref(&self) -> &FocusHandle {
        &self.focus_handle
    }

    fn is_disabled(&self) -> bool {
        self.disabled
    }

    fn is_masked(&self) -> bool {
        self.masked
    }

    fn context_menu_pos_mut(&mut self) -> &mut Option<Point<Pixels>> {
        &mut self.context_menu_position
    }

    fn context_menu_epoch_mut(&mut self) -> &mut u64 {
        &mut self.context_menu_epoch
    }

    fn is_selecting_mut(&mut self) -> &mut bool {
        &mut self.is_selecting
    }

    fn has_last_bounds(&self) -> bool {
        self.last_bounds.is_some()
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        TextInputView::index_for_mouse_position(self, position)
    }

    fn before_open_context_menu(&mut self, cx: &Context<Self>) {
        self.context_menu_can_paste = !self.disabled
            && cx
                .read_from_clipboard()
                .and_then(|item| item.text())
                .is_some_and(|text| !text.is_empty());
    }

    fn paste_from_clipboard_impl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
            && self.buffer.replace_text_in_range(None, &text)
        {
            self.emit_text_change(window, cx);
        }
    }
}

impl EntityInputHandler for TextInputView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        self.ime_text_for_range(range_utf16, actual_range)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        self.ime_selected_text_range()
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_set_selected_text_range(range_utf16, window, cx);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.ime_text_length_utf16()
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.ime_marked_text_range()
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ime_unmark_text(window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_replace_text_in_range(range_utf16, new_text, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime_replace_and_mark_text_in_range(
            range_utf16,
            new_text,
            new_selected_range_utf16,
            window,
            cx,
        );
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.buffer.range_from_utf16(&range_utf16);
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
        let local = self.last_bounds?.localize(&pt)?;
        let last_layout = self.last_layout.as_ref()?;
        let display_idx = last_layout.closest_index_for_x(local.x + self.scroll_offset_x);
        let raw_idx = self.raw_byte_index_from_display(display_idx);

        Some(self.buffer.offset_to_utf16(raw_idx))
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
                    let color = if input.buffer.is_empty() {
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
        let is_empty = input.buffer.is_empty();

        let selected = input.buffer.selected_range();
        let cursor_display = input.display_byte_index(input.buffer.cursor_offset());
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
        let focus_handle = self.input.read(cx).focus_handle.clone();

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
                input.last_bounds = Some(bounds);
            });
        }
    }
}

impl Render for TextInputView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let is_focused = self.focus_handle.is_focused(window);
        let has_content = !self.buffer.is_empty();

        let bg = if self.search_style || self.inline_style {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let border = if self.search_style && !is_focused {
            theme.border_subtle
        } else {
            theme.border_strong
        };

        let horizontal_padding = if self.inline_style {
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
            div()
                .flex()
                .items_center()
                .gap(inner_gap)
                .h(self.height)
                .px(horizontal_padding)
                .bg(bg)
                .text_size(px(13.0))
                .line_height(px(18.0))
                .key_context("NmtTextInput")
                .track_focus(&self.focus_handle)
                .cursor(CursorStyle::IBeam),
            cx,
        )
        .on_action(cx.listener(Self::submit));

        if self.inline_style {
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

        if self.disabled {
            container = container.opacity(0.5);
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
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(SingleLineTextElement { input: cx.entity() })
        };

        container = container.child(text_slot);

        if let Some(suffix) = &self.suffix {
            container = container.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(suffix.clone()),
            );
        }

        if self.search_style && has_content && !self.disabled {
            let hover_fg = theme.fg_primary;

            container = container.child(
                div()
                    .id("search-clear-button")
                    .flex()
                    .items_center()
                    .justify_center()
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
                    .child(Icon::new(IconName::X).size(px(12.0)).color(theme.fg_muted)),
            );
        }

        if let Some(menu_pos) = self.context_menu_position {
            let has_selection = self.buffer.selected_text().is_some();

            container = container.child(render_shared_text_edit_context_menu(
                "text-input-context-menu",
                "text-input-menu",
                menu_pos,
                self.context_menu_epoch,
                !self.disabled && !self.masked && has_selection,
                !self.masked && has_selection,
                !self.disabled && self.context_menu_can_paste,
                has_content,
                cx,
            ));
        }

        container
    }
}
