use std::mem;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, ClipboardEntry, ClipboardItem, Context, CursorStyle, Element,
    ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, GlobalElementId, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, ParentElement, Pixels,
    Point, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Style, Styled,
    TextAlign, TextRun, UTF16Selection, Window, WrappedLine, div, fill, point, px, relative, size,
};

use crate::context_menu::{TextEditContextMenuParams, build_text_edit_context_menu};
use crate::scrollbar::Scrollbar;
use crate::text_buffer::{
    Backspace, CmdEnterKey, CmdShiftEnterKey, Copy, Cut, Delete, DeleteToBeginningOfLine,
    DeleteToEndOfLine, DeleteToNextWordEnd, DeleteToPreviousWordStart, Down, End, EnterKey,
    EscapeKey, Home, Left, MoveToEnd, MoveToNextWord, MoveToPreviousWord, MoveToStart, PageDown,
    PageUp, Paste, Redo, Right, SelectAll, SelectDown, SelectLeft, SelectRight, SelectToEnd,
    SelectToEndOfLine, SelectToNextWordEnd, SelectToPreviousWordStart, SelectToStart,
    SelectToStartOfLine, SelectUp, ShiftEnterKey, ShowCharacterPalette, SubmitShortcut, TabKey,
    TextBuffer, TextBufferSnapshot, TextInputEvent, Undo, Up, build_text_runs,
};
use crate::theme::ActiveTheme;

const LINE_HEIGHT: f32 = 20.0;
const FONT_SIZE: f32 = 13.5;

struct ParagraphLayout {
    byte_start: usize,
    byte_end: usize,
    y_offset: Pixels,
    height: Pixels,
    wrapped: WrappedLine,
}

/// Extra rich-composer events emitted by `TextAreaView` when completion navigation or media
/// clipboard interception is enabled.
#[derive(Clone, Debug)]
pub enum TextAreaEvent {
    CompletionUp,
    CompletionDown,
    CompletionConfirm,
    CompletionComplete,
    CursorMoved(usize),
    PasteClipboard(ClipboardItem),
    AlternateSubmit(SharedString),
    UpAtStart,
}

/// Snapshot of editable `TextAreaView` state for isolating drafts per tab.
#[derive(Clone, Debug)]
pub struct TextAreaSnapshot {
    buffer: TextBufferSnapshot,
    scroll_offset: Point<Pixels>,
    measured_content_height: Option<Pixels>,
}

impl Default for TextAreaSnapshot {
    fn default() -> Self {
        Self {
            buffer: TextBufferSnapshot::default(),
            scroll_offset: point(px(0.0), px(0.0)),
            measured_content_height: None,
        }
    }
}

impl TextAreaSnapshot {
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
}

/// Multi-line auto-growing wrapped text input with full IME composition,
/// Enter / Cmd+Enter submit modes, and vertical overflow scrolling.
pub struct TextAreaView {
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    buffer: TextBuffer,
    placeholder: SharedString,
    submit_shortcut: SubmitShortcut,
    min_lines: usize,
    max_lines: usize,
    frameless: bool,
    disabled: bool,
    completion_active: bool,
    intercept_clipboard_media: bool,
    last_paragraphs: Vec<ParagraphLayout>,
    last_bounds: Option<Bounds<Pixels>>,
    measured_content_height: Pixels,
    is_selecting: bool,
    pending_ime_sync: bool,
    context_menu_position: Option<Point<Pixels>>,
    context_menu_epoch: u64,
}

impl EventEmitter<TextInputEvent> for TextAreaView {}

impl EventEmitter<TextAreaEvent> for TextAreaView {}

impl Focusable for TextAreaView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextAreaView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            buffer: TextBuffer::new("", true),
            placeholder: SharedString::default(),
            submit_shortcut: SubmitShortcut::Enter,
            min_lines: 2,
            max_lines: 8,
            frameless: false,
            disabled: false,
            completion_active: false,
            intercept_clipboard_media: false,
            last_paragraphs: Vec::new(),
            last_bounds: None,
            measured_content_height: px(2.0 * LINE_HEIGHT),
            is_selecting: false,
            pending_ime_sync: false,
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
        let next = placeholder.into();

        if self.placeholder != next {
            self.placeholder = next;

            cx.notify();
        }
    }

    pub fn frameless(mut self, frameless: bool) -> Self {
        self.frameless = frameless;

        self
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn value(mut self, initial: impl AsRef<str>) -> Self {
        self.buffer.set_text(initial);

        self
    }

    pub fn submit_shortcut(mut self, shortcut: SubmitShortcut) -> Self {
        self.submit_shortcut = shortcut;

        self
    }

    pub fn set_submit_shortcut(&mut self, shortcut: SubmitShortcut, cx: &mut Context<Self>) {
        self.submit_shortcut = shortcut;

        cx.notify();
    }

    pub fn min_lines(mut self, min_lines: usize) -> Self {
        self.min_lines = min_lines.max(1);
        self.measured_content_height = px(self.min_lines as f32 * LINE_HEIGHT);

        self
    }

    pub fn desired_height(&self) -> Pixels {
        let pad = if self.frameless { 18.0 } else { 20.0 };

        let min_h = self.min_lines as f32 * LINE_HEIGHT;
        let max_h = self.max_lines as f32 * LINE_HEIGHT;
        let content = f32::from(self.measured_content_height).clamp(min_h, max_h);

        px(content + pad)
    }

    pub fn max_lines(mut self, max_lines: usize) -> Self {
        self.max_lines = max_lines.max(self.min_lines);

        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }

    pub fn intercept_clipboard_media(mut self, enabled: bool) -> Self {
        self.intercept_clipboard_media = enabled;

        self
    }

    pub fn set_completion_active(&mut self, active: bool) {
        self.completion_active = active;
    }

    pub fn cursor_offset(&self) -> usize {
        self.buffer.cursor_offset()
    }

    pub fn replace_byte_range(
        &mut self,
        range: Range<usize>,
        replacement: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let utf16_range = self.buffer.range_to_utf16(&range);

        if self
            .buffer
            .replace_text_in_range(Some(utf16_range), replacement)
        {
            self.emit_change(window, cx);
        }
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.buffer.selected_text()
    }

    pub fn set_text(&mut self, value: impl AsRef<str>, window: &Window, cx: &mut Context<Self>) {
        self.buffer.set_text(value);

        self.pending_ime_sync = false;

        window.notify_text_input_changed(&self.focus_handle);

        cx.notify();
    }

    pub fn set_text_and_emit(
        &mut self,
        value: impl AsRef<str>,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        self.buffer.set_text(value);

        if let Some(window) = window {
            self.pending_ime_sync = false;

            window.notify_text_input_changed(&self.focus_handle);
        } else {
            self.pending_ime_sync = true;
        }

        cx.emit(TextInputEvent::Changed(self.buffer.shared_text()));

        cx.notify();
    }

    pub fn snapshot(&self) -> TextAreaSnapshot {
        TextAreaSnapshot {
            buffer: self.buffer.export_snapshot(),
            scroll_offset: self.scroll_handle.offset(),
            measured_content_height: Some(self.measured_content_height),
        }
    }

    pub fn restore_snapshot(
        &mut self,
        snapshot: TextAreaSnapshot,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        self.buffer.restore_snapshot(snapshot.buffer);

        self.is_selecting = false;
        self.context_menu_position = None;

        self.scroll_handle.set_offset(snapshot.scroll_offset);

        let min_h = self.min_lines as f32 * LINE_HEIGHT;
        let max_h = self.max_lines as f32 * LINE_HEIGHT;

        self.measured_content_height =
            snapshot
                .measured_content_height
                .map_or(
                    px(min_h),
                    |height| px(f32::from(height).clamp(min_h, max_h)),
                );

        if let Some(window) = window {
            self.pending_ime_sync = false;

            window.notify_text_input_changed(&self.focus_handle);
        } else {
            self.pending_ime_sync = true;
        }

        cx.notify();
    }

    pub fn clear(&mut self, window: &Window, cx: &mut Context<Self>) {
        let closed_menu = self.context_menu_position.take().is_some();

        if self.buffer.clear() {
            self.pending_ime_sync = false;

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

    fn insert_newline(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.buffer.replace_text_in_range(None, "\n") {
            self.emit_change(window, cx);
        }
    }

    fn enter_key(&mut self, _: &EnterKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        self.context_menu_position = None;

        if self.completion_active {
            cx.emit(TextAreaEvent::CompletionConfirm);

            return;
        }

        match self.submit_shortcut {
            SubmitShortcut::Enter => {
                cx.emit(TextInputEvent::Submit(self.buffer.shared_text()));
            }
            SubmitShortcut::CmdEnter => {
                self.insert_newline(window, cx);
            }
        }
    }

    fn tab_key(&mut self, _: &TabKey, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.disabled && self.completion_active {
            cx.emit(TextAreaEvent::CompletionComplete);
        } else {
            cx.propagate();
        }
    }

    fn shift_enter_key(&mut self, _: &ShiftEnterKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        self.insert_newline(window, cx);
    }

    fn cmd_enter_key(&mut self, _: &CmdEnterKey, _window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        cx.emit(TextInputEvent::Submit(self.buffer.shared_text()));
    }

    fn cmd_shift_enter_key(
        &mut self,
        _: &CmdShiftEnterKey,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }

        cx.emit(TextAreaEvent::AlternateSubmit(self.buffer.shared_text()));
    }

    fn escape_key(&mut self, _: &EscapeKey, _window: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu_position.take().is_some() {
            cx.notify();

            return;
        }

        cx.emit(TextInputEvent::Escape);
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

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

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

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

        cx.notify();
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        if self.completion_active {
            cx.emit(TextAreaEvent::CompletionUp);

            return;
        }

        if !self.disabled && self.buffer.is_empty() {
            cx.emit(TextAreaEvent::UpAtStart);

            return;
        }

        self.move_vertically(-1, false, window, cx);
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        if self.completion_active {
            cx.emit(TextAreaEvent::CompletionDown);

            return;
        }

        self.move_vertically(1, false, window, cx);
    }

    fn page_up(&mut self, _: &PageUp, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        let lines = self.page_line_count();

        self.move_vertically(-lines, false, window, cx);
    }

    fn page_down(&mut self, _: &PageDown, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        let lines = self.page_line_count();

        self.move_vertically(lines, false, window, cx);
    }

    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.move_vertically(-1, true, window, cx);
    }

    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.move_vertically(1, true, window, cx);
    }

    fn page_line_count(&self) -> isize {
        let viewport_height = f32::from(self.scroll_handle.bounds().size.height);

        let effective_height = if viewport_height > 0.0 {
            viewport_height
        } else {
            f32::from(self.measured_content_height)
        };

        (effective_height / LINE_HEIGHT).floor().max(1.0) as isize
    }

    fn scroll_cursor_into_view(&self) {
        let viewport_height = f32::from(self.scroll_handle.bounds().size.height);
        let max_scroll = f32::from(self.scroll_handle.max_offset().y);

        if viewport_height <= 0.0 || max_scroll <= 0.0 {
            return;
        }

        let Some(cursor_pos) = position_for_byte_index(
            &self.last_paragraphs,
            self.buffer.cursor_offset(),
            px(LINE_HEIGHT),
        ) else {
            return;
        };

        let pad_top = if self.frameless { 12.0 } else { 10.0 };

        let cursor_top = pad_top + f32::from(cursor_pos.y);
        let cursor_bottom = cursor_top + LINE_HEIGHT;
        let current_scroll = (-f32::from(self.scroll_handle.offset().y)).clamp(0.0, max_scroll);

        let target_scroll = if cursor_top < current_scroll {
            if f32::from(cursor_pos.y) <= 0.0 {
                0.0
            } else {
                cursor_top
            }
        } else if cursor_bottom > current_scroll + viewport_height {
            cursor_bottom - viewport_height
        } else {
            return;
        };

        let clamped = target_scroll.clamp(0.0, max_scroll);
        let current_x = self.scroll_handle.offset().x;

        self.scroll_handle
            .set_offset(point(current_x, px(-clamped)));
    }

    fn move_vertically(
        &mut self,
        delta_lines: isize,
        select: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.last_bounds.is_none() {
            return;
        }

        let Some(cursor_pos) = position_for_byte_index(
            &self.last_paragraphs,
            self.buffer.cursor_offset(),
            px(LINE_HEIGHT),
        ) else {
            return;
        };

        let target_y = cursor_pos.y + px(delta_lines as f32 * LINE_HEIGHT) + px(LINE_HEIGHT * 0.5);

        let target_index = if target_y < px(0.0) {
            0
        } else {
            index_for_local_point(
                &self.last_paragraphs,
                point(cursor_pos.x, target_y),
                px(LINE_HEIGHT),
                self.buffer.len(),
            )
        };

        if select {
            self.buffer.select_to(target_index);
        } else {
            self.buffer.move_to(target_index);

            cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));
        }

        self.scroll_cursor_into_view();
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
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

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
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

        cx.notify();
    }

    fn move_to_start(&mut self, _: &MoveToStart, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.move_to(0);
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

        cx.notify();
    }

    fn move_to_end(&mut self, _: &MoveToEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.move_to(self.buffer.len());
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

        cx.notify();
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        let prev = self.buffer.previous_boundary(self.buffer.cursor_offset());

        self.buffer.select_to(prev);
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        let next = self.buffer.next_boundary(self.buffer.cursor_offset());

        self.buffer.select_to(next);
        self.scroll_cursor_into_view();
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

        let line_start = self.buffer.line_start_offset(self.buffer.cursor_offset());

        self.buffer.select_to(line_start);
        self.scroll_cursor_into_view();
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

        let line_end = self.buffer.line_end_offset(self.buffer.cursor_offset());

        self.buffer.select_to(line_end);
        self.scroll_cursor_into_view();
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
        self.scroll_cursor_into_view();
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
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_to_start(&mut self, _: &SelectToStart, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.select_to(0);
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
    }

    fn select_to_end(&mut self, _: &SelectToEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        self.buffer.select_to(self.buffer.len());
        self.scroll_cursor_into_view();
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

        let line_start = self.buffer.line_start_offset(self.buffer.cursor_offset());

        self.buffer.move_to(line_start);
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

        cx.notify();
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        let line_end = self.buffer.line_end_offset(self.buffer.cursor_offset());

        self.buffer.move_to(line_end);
        self.scroll_cursor_into_view();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

        cx.notify();
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if !self.disabled && self.buffer.backspace() {
            self.emit_change(window, cx);
        }
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if !self.disabled && self.buffer.delete() {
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
            self.scroll_cursor_into_view();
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
            self.scroll_cursor_into_view();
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
            self.scroll_cursor_into_view();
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
            self.scroll_cursor_into_view();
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
        if let Some(selected) = self.buffer.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_string()));
        }
    }

    fn cut_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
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

        let Some(item) = cx.read_from_clipboard() else {
            return;
        };

        if self.intercept_clipboard_media && clipboard_has_attachable_media(&item) {
            cx.emit(TextAreaEvent::PasteClipboard(item));

            return;
        }

        if let Some(text) = item.text()
            && self.buffer.replace_text_in_range(None, &text)
        {
            self.emit_change(window, cx);
        }
    }

    fn select_all_text(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.buffer.select_all();
        window.notify_text_selection_changed(&self.focus_handle);

        cx.notify();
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

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));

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

            cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));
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

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.buffer.is_empty() {
            return 0;
        }

        let Some(bounds) = self.last_bounds else {
            return 0;
        };

        let local = point(position.x - bounds.left(), position.y - bounds.top());

        index_for_local_point(
            &self.last_paragraphs,
            local,
            px(LINE_HEIGHT),
            self.buffer.len(),
        )
    }
}

impl EntityInputHandler for TextAreaView {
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
        let range = self.buffer.range_from_utf16(&range_utf16);
        let line_height = px(LINE_HEIGHT);
        let start = position_for_byte_index(&self.last_paragraphs, range.start, line_height)?;
        let end = position_for_byte_index(&self.last_paragraphs, range.end, line_height)?;

        Some(Bounds::from_corners(
            point(bounds.left() + start.x, bounds.top() + start.y),
            point(bounds.left() + end.x, bounds.top() + end.y + line_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let local = self.last_bounds?.localize(&pt)?;

        let byte_idx = index_for_local_point(
            &self.last_paragraphs,
            local,
            px(LINE_HEIGHT),
            self.buffer.len(),
        );

        Some(self.buffer.offset_to_utf16(byte_idx))
    }
}

struct MultiLineTextElement {
    input: Entity<TextAreaView>,
    min_height: Pixels,
}

struct MultiLinePrepaint {
    paragraphs: Vec<ParagraphLayout>,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
}

impl Element for MultiLineTextElement {
    type RequestLayoutState = ();

    type PrepaintState = MultiLinePrepaint;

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
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();

        style.size.width = relative(1.0).into();

        let input = self.input.clone();
        let min_height = self.min_height;

        let layout_id = window.request_measured_layout(
            style,
            move |known_dims, available_space, window, cx| {
                let width = known_dims
                    .width
                    .unwrap_or_else(|| match available_space.width {
                        AvailableSpace::Definite(w) => w,
                        _ => px(320.0),
                    });

                let wrap_width = width.max(px(40.0));
                let paragraphs = shape_paragraphs(&input, wrap_width, window, cx);

                let content_height = paragraphs
                    .last()
                    .map_or(px(LINE_HEIGHT), |p| p.y_offset + p.height);

                size(width, content_height.max(min_height))
            },
        );

        (layout_id, ())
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
        let line_height = px(LINE_HEIGHT);
        let wrap_width = bounds.size.width.max(px(40.0));
        let paragraphs = shape_paragraphs(&self.input, wrap_width, window, cx);

        let view = self.input.read(cx);
        let is_empty = view.buffer.is_empty();
        let selected = view.buffer.selected_range();
        let cursor_offset = view.buffer.cursor_offset();

        let mut selections = Vec::new();
        let mut cursor = None;

        if selected.is_empty() {
            let pos = if is_empty {
                point(px(0.0), px(0.0))
            } else {
                position_for_byte_index(&paragraphs, cursor_offset, line_height)
                    .unwrap_or_else(|| point(px(0.0), px(0.0)))
            };

            cursor = Some(fill(
                Bounds::new(
                    point(bounds.left() + pos.x, bounds.top() + pos.y + px(1.0)),
                    size(px(1.5), line_height - px(2.0)),
                ),
                accent,
            ));
        } else {
            for para in &paragraphs {
                if selected.end <= para.byte_start || selected.start > para.byte_end {
                    continue;
                }

                let local_start = selected
                    .start
                    .saturating_sub(para.byte_start)
                    .min(para.wrapped.len());

                let local_end = selected
                    .end
                    .saturating_sub(para.byte_start)
                    .min(para.wrapped.len());

                let Some(start_pt) = para.wrapped.position_for_index(local_start, line_height)
                else {
                    continue;
                };

                let Some(end_pt) = para.wrapped.position_for_index(local_end, line_height) else {
                    continue;
                };

                if start_pt.y == end_pt.y {
                    let right = if local_end == para.wrapped.len() && selected.end > para.byte_end {
                        end_pt.x + px(6.0)
                    } else {
                        end_pt.x
                    };

                    selections.push(fill(
                        Bounds::from_corners(
                            point(
                                bounds.left() + start_pt.x,
                                bounds.top() + para.y_offset + start_pt.y,
                            ),
                            point(
                                bounds.left() + right,
                                bounds.top() + para.y_offset + start_pt.y + line_height,
                            ),
                        ),
                        selection_bg,
                    ));
                } else {
                    selections.push(fill(
                        Bounds::from_corners(
                            point(
                                bounds.left() + start_pt.x,
                                bounds.top() + para.y_offset + start_pt.y,
                            ),
                            point(
                                bounds.right(),
                                bounds.top() + para.y_offset + start_pt.y + line_height,
                            ),
                        ),
                        selection_bg,
                    ));

                    let mut mid_y = start_pt.y + line_height;

                    while mid_y < end_pt.y {
                        selections.push(fill(
                            Bounds::from_corners(
                                point(bounds.left(), bounds.top() + para.y_offset + mid_y),
                                point(
                                    bounds.right(),
                                    bounds.top() + para.y_offset + mid_y + line_height,
                                ),
                            ),
                            selection_bg,
                        ));

                        mid_y += line_height;
                    }

                    selections.push(fill(
                        Bounds::from_corners(
                            point(bounds.left(), bounds.top() + para.y_offset + end_pt.y),
                            point(
                                bounds.left() + end_pt.x,
                                bounds.top() + para.y_offset + end_pt.y + line_height,
                            ),
                        ),
                        selection_bg,
                    ));
                }
            }
        }

        MultiLinePrepaint {
            paragraphs,
            cursor,
            selections,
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

        for selection in prepaint.selections.drain(..) {
            window.paint_quad(selection);
        }

        for para in &prepaint.paragraphs {
            let origin = point(bounds.left(), bounds.top() + para.y_offset);

            let _ = para
                .wrapped
                .paint(origin, px(LINE_HEIGHT), TextAlign::Left, None, window, cx);
        }

        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }

        let stored = mem::take(&mut prepaint.paragraphs);

        let content_height = stored
            .last()
            .map_or(px(LINE_HEIGHT), |p| p.y_offset + p.height);

        self.input.update(cx, |input, cx| {
            input.last_paragraphs = stored;
            input.last_bounds = Some(bounds);

            let min_h = input.min_lines as f32 * LINE_HEIGHT;
            let max_h = input.max_lines as f32 * LINE_HEIGHT;
            let clamped = px(f32::from(content_height).clamp(min_h, max_h));

            if (f32::from(input.measured_content_height) - f32::from(clamped)).abs() > 0.5 {
                input.measured_content_height = clamped;

                cx.emit(TextInputEvent::Changed(input.buffer.shared_text()));
            }
        });
    }
}

impl Render for TextAreaView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_ime_sync {
            self.pending_ime_sync = false;

            window.notify_text_input_changed(&self.focus_handle);
        }

        let theme = cx.theme();
        let min_height = px(self.min_lines as f32 * LINE_HEIGHT);
        let max_height = px(self.max_lines as f32 * LINE_HEIGHT);

        let mut container = div()
            .relative()
            .flex()
            .w_full()
            .text_size(px(FONT_SIZE))
            .line_height(px(LINE_HEIGHT))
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
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::move_to_previous_word))
            .on_action(cx.listener(Self::move_to_next_word))
            .on_action(cx.listener(Self::move_to_start))
            .on_action(cx.listener(Self::move_to_end))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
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
            .on_action(cx.listener(Self::enter_key))
            .on_action(cx.listener(Self::shift_enter_key))
            .on_action(cx.listener(Self::cmd_enter_key))
            .on_action(cx.listener(Self::cmd_shift_enter_key))
            .on_action(cx.listener(Self::tab_key))
            .on_action(cx.listener(Self::escape_key))
            .on_action(cx.listener(Self::show_character_palette))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move));

        if !self.frameless {
            container = container
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.bg_panel);
        }

        if self.disabled {
            container = container.opacity(0.5);
        }

        let (pad_x, pad_top, pad_bottom) = if self.frameless {
            (px(16.0), px(12.0), px(6.0))
        } else {
            (px(14.0), px(10.0), px(10.0))
        };

        let mut rendered = container
            .child(
                div()
                    .id("nmt-textarea-scroll")
                    .track_scroll(&self.scroll_handle)
                    .w_full()
                    .max_h(max_height + pad_top + pad_bottom)
                    .overflow_y_scroll()
                    .px(pad_x)
                    .pt(pad_top)
                    .pb(pad_bottom)
                    .child(MultiLineTextElement {
                        input: cx.entity(),
                        min_height,
                    }),
            )
            .child(Scrollbar::vertical(self.scroll_handle.clone()));

        if let Some(menu_pos) = self.context_menu_position {
            let has_selection = self.buffer.selected_text().is_some();
            let has_content = !self.buffer.is_empty();

            let can_paste = !self.disabled
                && cx.read_from_clipboard().is_some_and(|item| {
                    (self.intercept_clipboard_media && clipboard_has_attachable_media(&item))
                        || item.text().is_some_and(|text| !text.is_empty())
                });

            let expected_epoch = self.context_menu_epoch;
            let entity_cut = cx.entity().clone();
            let entity_copy = cx.entity().clone();
            let entity_paste = cx.entity().clone();
            let entity_select_all = cx.entity().clone();
            let entity_dismiss = cx.entity().clone();

            rendered = rendered.child(build_text_edit_context_menu(
                TextEditContextMenuParams {
                    menu_id: "text-area-context-menu",
                    item_id_prefix: "text-area-menu",
                    position: menu_pos,
                    transition_key: expected_epoch,
                    can_cut: !self.disabled && has_selection,
                    can_copy: has_selection,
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

        rendered
    }
}

fn shape_paragraphs(
    input: &Entity<TextAreaView>,
    wrap_width: Pixels,
    window: &mut Window,
    cx: &App,
) -> Vec<ParagraphLayout> {
    let theme = cx.theme();
    let view = input.read(cx);
    let is_empty = view.buffer.is_empty();

    let display_text = if is_empty {
        view.placeholder.clone()
    } else {
        view.buffer.shared_text()
    };

    let marked = if is_empty {
        None
    } else {
        view.buffer.marked_range()
    };

    let style = window.text_style();
    let font_size = px(FONT_SIZE);

    let base_run = TextRun {
        len: display_text.len(),
        font: style.font(),
        color: if is_empty {
            theme.fg_muted
        } else {
            theme.fg_primary
        },
        background_color: None,
        underline: None,
        strikethrough: None,
    };

    let runs = build_text_runs(display_text.len(), base_run, marked.as_ref());

    let shaped_lines = window
        .text_system()
        .shape_text(display_text, font_size, &runs, Some(wrap_width), None)
        .unwrap_or_default();

    let mut y_offset = px(0.0);
    let mut byte_cursor = 0;
    let mut paragraphs = Vec::with_capacity(shaped_lines.len());

    for wrapped in shaped_lines {
        let len = wrapped.len();
        let visual_rows = wrapped.wrap_boundaries().len() + 1;
        let height = px(visual_rows as f32 * LINE_HEIGHT);

        paragraphs.push(ParagraphLayout {
            byte_start: byte_cursor,
            byte_end: byte_cursor + len,
            y_offset,
            height,
            wrapped,
        });

        y_offset += height;
        byte_cursor += len + 1;
    }

    paragraphs
}

fn position_for_byte_index(
    paragraphs: &[ParagraphLayout],
    byte_index: usize,
    line_height: Pixels,
) -> Option<Point<Pixels>> {
    for para in paragraphs {
        if byte_index >= para.byte_start && byte_index <= para.byte_end {
            let local = byte_index - para.byte_start;

            let pt = para
                .wrapped
                .position_for_index(local, line_height)
                .unwrap_or_else(|| point(px(0.0), px(0.0)));

            return Some(point(pt.x, para.y_offset + pt.y));
        }
    }

    paragraphs.last().map(|last| {
        let pt = last
            .wrapped
            .position_for_index(last.wrapped.len(), line_height)
            .unwrap_or_else(|| point(px(0.0), px(0.0)));

        point(pt.x, last.y_offset + pt.y)
    })
}

fn index_for_local_point(
    paragraphs: &[ParagraphLayout],
    local: Point<Pixels>,
    line_height: Pixels,
    content_len: usize,
) -> usize {
    if paragraphs.is_empty() || local.y < px(0.0) {
        return 0;
    }

    for para in paragraphs {
        if local.y < para.y_offset + para.height {
            let para_local = point(local.x.max(px(0.0)), (local.y - para.y_offset).max(px(0.0)));

            let rel = match para
                .wrapped
                .closest_index_for_position(para_local, line_height)
            {
                Ok(idx) | Err(idx) => idx,
            };

            return (para.byte_start + rel).min(content_len);
        }
    }

    content_len
}

fn clipboard_has_attachable_media(item: &ClipboardItem) -> bool {
    item.entries.iter().any(|entry| match entry {
        ClipboardEntry::Image(_) => true,
        ClipboardEntry::ExternalPaths(paths) => !paths.paths().is_empty(),
        ClipboardEntry::String(_) => false,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui::{ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, Image, ImageFormat};

    use super::clipboard_has_attachable_media;

    #[test]
    fn clipboard_media_detection_ignores_plain_text() {
        let item = ClipboardItem::new_string("C:\\tmp\\shot.png".to_string());

        assert!(!clipboard_has_attachable_media(&item));
    }

    #[test]
    fn clipboard_media_detection_accepts_images_with_or_without_text() {
        let image_only = ClipboardItem {
            entries: vec![ClipboardEntry::Image(Image::from_bytes(
                ImageFormat::Png,
                vec![1, 2, 3, 4],
            ))],
        };

        assert!(clipboard_has_attachable_media(&image_only));

        let image_and_text = ClipboardItem {
            entries: vec![
                ClipboardEntry::String(ClipboardString::new(
                    "https://example.com/a.png".to_string(),
                )),
                ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, vec![0x42, 0x4d])),
            ],
        };

        assert!(clipboard_has_attachable_media(&image_and_text));
    }

    #[test]
    fn clipboard_media_detection_accepts_non_empty_paths_even_with_text() {
        let paths_and_text = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(ExternalPaths(
                    vec![PathBuf::from("/tmp/example.png")].into(),
                )),
                ClipboardEntry::String(ClipboardString::new("/tmp/example.png".to_string())),
            ],
        };

        assert!(clipboard_has_attachable_media(&paths_and_text));

        let empty_paths_and_text = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(ExternalPaths(Vec::new().into())),
                ClipboardEntry::String(ClipboardString::new("fallback text".to_string())),
            ],
        };

        assert!(!clipboard_has_attachable_media(&empty_paths_and_text));
    }
}
