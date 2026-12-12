use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    FontWeight, GlobalElementId, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, ParentElement, Pixels,
    Point, Render, ShapedLine, SharedString, Style, Styled, TextAlign, TextRun, UTF16Selection,
    Window, div, fill, point, px, relative, size,
};

use crate::assets::IconName;
use crate::context_menu::{TextEditContextMenuParams, build_text_edit_context_menu};
use crate::icon::Icon;
use crate::text_buffer::{
    Backspace, Copy, Cut, Delete, DeleteToBeginningOfLine, DeleteToEndOfLine, DeleteToNextWordEnd,
    DeleteToPreviousWordStart, End, EnterKey, EscapeKey, Home, Left, MoveToEnd, MoveToNextWord,
    MoveToPreviousWord, MoveToStart, Paste, Redo, Right, SelectAll, SelectLeft, SelectRight,
    SelectToEnd, SelectToEndOfLine, SelectToNextWordEnd, SelectToPreviousWordStart, SelectToStart,
    SelectToStartOfLine, ShowCharacterPalette, TextBuffer, TextInputEvent, Undo, build_text_runs,
};
use crate::theme::ActiveTheme;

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
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    context_menu_position: Option<Point<Pixels>>,
    context_menu_epoch: u64,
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
            last_bounds: None,
            is_selecting: false,
            context_menu_position: None,
            context_menu_epoch: 0,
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
        self.placeholder = placeholder.into();

        cx.notify();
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
        self.buffer.select_all();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    pub fn set_value(&mut self, value: impl AsRef<str>, cx: &mut Context<Self>) {
        self.buffer.set_text(value);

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

    fn emit_change(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        window.notify_text_input_changed(&self.focus_handle);

        cx.emit(TextInputEvent::Changed(self.buffer.shared_text()));

        cx.notify();
    }

    fn dismiss_context_menu_if_epoch(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if self.context_menu_epoch == epoch && self.context_menu_position.take().is_some() {
            cx.notify();
        }
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        if self.buffer.selected_range().is_empty() {
            let prev = self.buffer.previous_boundary(self.buffer.cursor_offset());

            self.buffer.move_to(prev);
        } else {
            self.buffer.move_to(self.buffer.selected_range().start);
        }

        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        if self.buffer.selected_range().is_empty() {
            let next = self.buffer.next_boundary(self.buffer.cursor_offset());

            self.buffer.move_to(next);
        } else {
            self.buffer.move_to(self.buffer.selected_range().end);
        }

        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        let prev = self.buffer.previous_boundary(self.buffer.cursor_offset());

        self.buffer.select_to(prev);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        let next = self.buffer.next_boundary(self.buffer.cursor_offset());

        self.buffer.select_to(next);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn move_to_previous_word(
        &mut self,
        _: &MoveToPreviousWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu_position = None;

        let target = self
            .buffer
            .previous_word_start(self.buffer.selected_range().start);

        self.buffer.move_to(target);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn move_to_next_word(
        &mut self,
        _: &MoveToNextWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu_position = None;

        let target = self.buffer.next_word_end(self.buffer.selected_range().end);

        self.buffer.move_to(target);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn move_to_start(&mut self, _: &MoveToStart, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.move_to(0);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn move_to_end(&mut self, _: &MoveToEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.move_to(self.buffer.len());
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_to_start_of_line(
        &mut self,
        _: &SelectToStartOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu_position = None;

        self.buffer.select_to(0);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_to_end_of_line(
        &mut self,
        _: &SelectToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu_position = None;

        self.buffer.select_to(self.buffer.len());
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_to_previous_word_start(
        &mut self,
        _: &SelectToPreviousWordStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu_position = None;

        let target = self.buffer.previous_word_start(self.buffer.cursor_offset());

        self.buffer.select_to(target);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_to_next_word_end(
        &mut self,
        _: &SelectToNextWordEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu_position = None;

        let target = self.buffer.next_word_end(self.buffer.cursor_offset());

        self.buffer.select_to(target);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_to_start(&mut self, _: &SelectToStart, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.select_to(0);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_to_end(&mut self, _: &SelectToEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.select_to(self.buffer.len());
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.select_all();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.move_to(0);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.move_to(self.buffer.len());
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        if self.buffer.backspace() {
            self.emit_change(window, cx);
        }
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        if self.buffer.delete() {
            self.emit_change(window, cx);
        }
    }

    fn delete_to_beginning_of_line(
        &mut self,
        _: &DeleteToBeginningOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.disabled && self.buffer.delete_to_beginning_of_line() {
            self.emit_change(window, cx);
        }
    }

    fn delete_to_end_of_line(
        &mut self,
        _: &DeleteToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.disabled && self.buffer.delete_to_end_of_line() {
            self.emit_change(window, cx);
        }
    }

    fn delete_previous_word(
        &mut self,
        _: &DeleteToPreviousWordStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.disabled && self.buffer.delete_previous_word() {
            self.emit_change(window, cx);
        }
    }

    fn delete_next_word(
        &mut self,
        _: &DeleteToNextWordEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.disabled && self.buffer.delete_next_word() {
            self.emit_change(window, cx);
        }
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if !self.disabled && self.buffer.undo() {
            self.emit_change(window, cx);
        }
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if !self.disabled && self.buffer.redo() {
            self.emit_change(window, cx);
        }
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) {
        if self.masked {
            return;
        }

        if let Some(selected) = self.buffer.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_string()));
        }
    }

    fn cut_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled || self.masked {
            return;
        }

        if let Some(selected) = self.buffer.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_string()));

            if self.buffer.replace_text_in_range(None, "") {
                self.emit_change(window, cx);
            }
        }
    }

    fn paste_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
            && self.buffer.replace_text_in_range(None, &text)
        {
            self.emit_change(window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.copy_selection(cx);
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.cut_selection(window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.paste_from_clipboard(window, cx);
    }

    fn submit(&mut self, _: &EnterKey, _window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        self.context_menu_position = None;

        cx.emit(TextInputEvent::Submit(self.buffer.shared_text()));
    }

    fn escape(&mut self, _: &EscapeKey, _window: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu_position.take().is_some() {
            cx.notify();

            return;
        }

        cx.emit(TextInputEvent::Escape);
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }

        self.context_menu_position = None;
        self.is_selecting = true;

        window.focus(&self.focus_handle, cx);
        window.request_virtual_keyboard();

        let index = self.index_for_mouse_position(event.position);

        if event.click_count >= 3 {
            self.buffer.select_all();
        } else if event.click_count == 2 {
            self.buffer.select_word_at(index);
        } else if event.modifiers.shift {
            self.buffer.select_to(index);
        } else {
            self.buffer.move_to(index);
        }

        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn on_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }

        cx.stop_propagation();

        self.is_selecting = false;

        window.focus(&self.focus_handle, cx);

        if self.buffer.selected_range().is_empty() && self.last_bounds.is_some() {
            let index = self.index_for_mouse_position(event.position);

            self.buffer.move_to(index);
            window.notify_text_selection_changed(&self.focus_handle);
        }

        self.context_menu_epoch = self.context_menu_epoch.wrapping_add(1);
        self.context_menu_position = Some(event.position);

        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            let index = self.index_for_mouse_position(event.position);

            self.buffer.select_to(index);
            window.notify_text_selection_changed(&self.focus_handle);

            cx.notify();
        }
    }

    fn display_content(&self) -> SharedString {
        if self.masked {
            let count = self.buffer.text().chars().count();

            SharedString::from("•".repeat(count))
        } else {
            self.buffer.shared_text()
        }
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

impl EntityInputHandler for TextInputView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.buffer.range_from_utf16(&range_utf16);

        actual_range.replace(self.buffer.range_to_utf16(&range));

        self.buffer.text().get(range).map(str::to_string)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.buffer.range_to_utf16(&self.buffer.selected_range()),
            reversed: self.buffer.selection_reversed(),
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.buffer.set_selected_range_utf16(range_utf16);
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.buffer.text_length_utf16())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.buffer
            .marked_range()
            .as_ref()
            .map(|range| self.buffer.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.unmark();
        window.notify_text_input_changed(&self.focus_handle);

        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }

        if self.buffer.replace_text_in_range(range_utf16, new_text) {
            self.emit_change(window, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }

        self.buffer
            .replace_and_mark_text_in_range(range_utf16, new_text, new_selected_range_utf16);

        self.emit_change(window, cx);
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
    line: Option<ShapedLine>,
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
                    let input = input_entity.read(cx);

                    let display_text = if input.buffer.is_empty() {
                        input.placeholder.clone()
                    } else {
                        input.display_content()
                    };

                    let run = TextRun {
                        len: display_text.len(),
                        font: font.clone(),
                        color: cx.theme().fg_primary,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };

                    let shaped =
                        window
                            .text_system()
                            .shape_line(display_text, font_size, &[run], None);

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

        let display_text = if is_empty {
            input.placeholder.clone()
        } else {
            input.display_content()
        };

        let selected = input.buffer.selected_range();
        let cursor_display = input.display_byte_index(input.buffer.cursor_offset());
        let sel_start_display = input.display_byte_index(selected.start);
        let sel_end_display = input.display_byte_index(selected.end);

        let marked = if is_empty || input.masked {
            None
        } else {
            input.buffer.marked_range()
        };

        let mut scroll_offset_x = input.scroll_offset_x;

        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());

        let base_run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: if is_empty { placeholder_fg } else { text_fg },
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        let runs = build_text_runs(display_text.len(), base_run, marked.as_ref());

        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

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

        let mut container = div()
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
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_to_beginning_of_line))
            .on_action(cx.listener(Self::delete_to_end_of_line))
            .on_action(cx.listener(Self::delete_previous_word))
            .on_action(cx.listener(Self::delete_next_word))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::move_to_previous_word))
            .on_action(cx.listener(Self::move_to_next_word))
            .on_action(cx.listener(Self::move_to_start))
            .on_action(cx.listener(Self::move_to_end))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_to_start_of_line))
            .on_action(cx.listener(Self::select_to_end_of_line))
            .on_action(cx.listener(Self::select_to_previous_word_start))
            .on_action(cx.listener(Self::select_to_next_word_end))
            .on_action(cx.listener(Self::select_to_start))
            .on_action(cx.listener(Self::select_to_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::escape))
            .on_action(cx.listener(Self::show_character_palette))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move));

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

            let can_paste = !self.disabled
                && cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .is_some_and(|text| !text.is_empty());

            let expected_epoch = self.context_menu_epoch;
            let entity_cut = cx.entity().clone();
            let entity_copy = cx.entity().clone();
            let entity_paste = cx.entity().clone();
            let entity_select_all = cx.entity().clone();
            let entity_dismiss = cx.entity().clone();

            container = container.child(build_text_edit_context_menu(
                TextEditContextMenuParams {
                    menu_id: "text-input-context-menu",
                    item_id_prefix: "text-input-menu",
                    position: menu_pos,
                    transition_key: expected_epoch,
                    can_cut: !self.disabled && !self.masked && has_selection,
                    can_copy: !self.masked && has_selection,
                    can_paste,
                    can_select_all: has_content,
                    on_cut: Rc::new(move |window, cx| {
                        entity_cut.update(cx, |this, cx| {
                            this.cut_selection(window, cx);
                        });
                    }),
                    on_copy: Rc::new(move |_window, cx| {
                        entity_copy.update(cx, |this, cx| {
                            this.copy_selection(cx);
                        });
                    }),
                    on_paste: Rc::new(move |window, cx| {
                        entity_paste.update(cx, |this, cx| {
                            this.paste_from_clipboard(window, cx);
                        });
                    }),
                    on_select_all: Rc::new(move |window, cx| {
                        entity_select_all.update(cx, |this, cx| {
                            window.focus(&this.focus_handle, cx);
                            this.select_all_text(window, cx);
                        });
                    }),
                    on_dismiss: Rc::new(move |_window, cx| {
                        entity_dismiss.update(cx, |this, cx| {
                            this.dismiss_context_menu_if_epoch(expected_epoch, cx);
                        });
                    }),
                },
                cx,
            ));
        }

        container
    }
}
