use std::cell::RefCell;
use std::ops::Range;
use std::panic::Location;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, Edges, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, InspectorElementId, InteractiveElement, IntoElement, LayoutId, PaintQuad,
    ParentElement, Pixels, Point, Render, ScrollHandle, SharedString, StatefulInteractiveElement,
    Style, Styled, TextAlign, TextRun, Window, WrappedLine, div, fill, point, px, relative, size,
};

use crate::scrollbar::{SCROLLBAR_TRACK_WIDTH, Scrollbar};
use crate::text_buffer::{
    CmdEnterKey, CmdShiftEnterKey, Down, EditableTextView, EnterKey, PageDown, PageUp, SelectDown,
    SelectUp, ShiftEnterKey, SubmitShortcut, TabKey, TextBuffer, TextBufferSnapshot,
    TextInputEvent, Up, attach_shared_text_edit_handlers, build_text_runs,
    render_shared_text_edit_context_menu,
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

type PasteInterceptor = Box<dyn Fn(&ClipboardItem) -> bool + 'static>;

/// Navigation or confirmation key captured while `TextAreaView` is in key-capture mode
/// (for example while an external popup or autocomplete list is open).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAreaKey {
    Up,
    Down,
    Enter,
    Tab,
}

/// Optional rich-editor events emitted by `TextAreaView`.
#[derive(Clone, Debug)]
pub enum TextAreaEvent {
    InterceptedKey(TextAreaKey),
    CursorMoved(usize),
    PasteIntercepted(ClipboardItem),
    SecondarySubmit(SharedString),
    UpAtEmpty,
    UpAtTop,
    DownAtBottom,
    HeightChanged(Pixels),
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

#[derive(Clone, PartialEq)]
struct TextAreaShapeKey {
    content_revision: u64,
    wrap_width_bits: u32,
    is_empty: bool,
    placeholder: SharedString,
    font: gpui::Font,
    color: gpui::Hsla,
}

struct CachedTextAreaLayout {
    key: TextAreaShapeKey,
    paragraphs: Rc<Vec<ParagraphLayout>>,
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
    content_padding: Option<Edges<Pixels>>,
    disabled: bool,
    capture_navigation_keys: bool,
    capture_up_at_top: bool,
    capture_down_at_bottom: bool,
    paste_interceptor: Option<PasteInterceptor>,
    last_paragraphs: Rc<Vec<ParagraphLayout>>,
    last_paragraphs_revision: Option<u64>,

    /// 2-slot width cache so Taffy intrinsic-width probing does not thrash definite-width shaping.
    shaped_cache: RefCell<[Option<CachedTextAreaLayout>; 2]>,

    last_bounds: Option<Bounds<Pixels>>,
    measured_content_height: Pixels,
    is_selecting: bool,
    pending_ime_sync: bool,
    pending_scroll_cursor_into_view: bool,
    context_menu_position: Option<Point<Pixels>>,
    context_menu_epoch: u64,
    context_menu_can_paste: bool,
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
            content_padding: None,
            disabled: false,
            capture_navigation_keys: false,
            capture_up_at_top: false,
            capture_down_at_bottom: false,
            paste_interceptor: None,
            last_paragraphs: Rc::new(Vec::new()),
            last_paragraphs_revision: None,
            shaped_cache: RefCell::new([None, None]),
            last_bounds: None,
            measured_content_height: px(2.0 * LINE_HEIGHT),
            is_selecting: false,
            pending_ime_sync: false,
            pending_scroll_cursor_into_view: false,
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

    pub fn frameless(mut self, frameless: bool) -> Self {
        self.frameless = frameless;

        self
    }

    /// Overrides the inner scroll viewport padding instead of using the default frameless or
    /// bordered presets, allowing compact single-line composers to center text and action buttons.
    pub fn content_padding(mut self, padding: Edges<Pixels>) -> Self {
        self.content_padding = Some(padding);

        self
    }

    fn resolved_padding(&self) -> Edges<Pixels> {
        if let Some(padding) = self.content_padding {
            return padding;
        }

        if self.frameless {
            Edges {
                top: px(12.0),
                right: px(16.0),
                bottom: px(6.0),
                left: px(16.0),
            }
        } else {
            Edges {
                top: px(10.0),
                right: px(14.0),
                bottom: px(10.0),
                left: px(14.0),
            }
        }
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
        if self.submit_shortcut != shortcut {
            self.submit_shortcut = shortcut;

            cx.notify();
        }
    }

    pub fn min_lines(mut self, min_lines: usize) -> Self {
        self.min_lines = min_lines.max(1);
        self.measured_content_height = px(self.min_lines as f32 * LINE_HEIGHT);

        self
    }

    pub fn desired_height(&self) -> Pixels {
        let padding = self.resolved_padding();
        let pad = f32::from(padding.top) + f32::from(padding.bottom);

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

    /// Registers a predicate that intercepts matching clipboard items on paste and emits
    /// `TextAreaEvent::PasteIntercepted` instead of inserting plain text.
    pub fn intercept_paste(mut self, predicate: impl Fn(&ClipboardItem) -> bool + 'static) -> Self {
        self.paste_interceptor = Some(Box::new(predicate));

        self
    }

    /// Toggles navigation key capture (`Up`, `Down`, `Enter`, `Tab`), emitting
    /// `TextAreaEvent::InterceptedKey` instead of default editor actions while active.
    pub fn set_capture_navigation_keys(&mut self, active: bool) {
        self.capture_navigation_keys = active;
    }

    /// Toggles boundary arrow-key capture (`Up` on the first visual line and `Down` on the
    /// last visual line), emitting `TextAreaEvent::UpAtTop` / `TextAreaEvent::DownAtBottom`
    /// instead of default vertical cursor movement while active.
    pub fn set_boundary_navigation_capture(&mut self, up_at_top: bool, down_at_bottom: bool) {
        self.capture_up_at_top = up_at_top;
        self.capture_down_at_bottom = down_at_bottom;
    }

    pub fn cursor_offset(&self) -> usize {
        self.buffer.cursor_offset()
    }

    pub fn scroll_handle(&self) -> &ScrollHandle {
        &self.scroll_handle
    }

    /// Returns the most recently painted bounds of the inner text content region.
    pub fn text_bounds(&self) -> Option<Bounds<Pixels>> {
        self.last_bounds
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
            self.emit_text_change(window, cx);
        }
    }

    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.buffer.selected_text()
    }

    pub fn set_text(&mut self, value: impl AsRef<str>, window: &Window, cx: &mut Context<Self>) {
        self.set_text_with_cursor(value, false, Some(window), cx);
    }

    pub fn set_text_with_cursor(
        &mut self,
        value: impl AsRef<str>,
        cursor_at_start: bool,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        let next = value.as_ref();

        let target_cursor = if cursor_at_start { 0 } else { next.len() };

        let unchanged = self.buffer.text() == next
            && self.buffer.marked_range().is_none()
            && self.buffer.selected_range() == (target_cursor..target_cursor)
            && !self.pending_ime_sync;

        if unchanged {
            return;
        }

        self.buffer.set_text_with_cursor(next, cursor_at_start);

        self.is_selecting = false;
        self.context_menu_position = None;
        self.pending_scroll_cursor_into_view = true;

        if let Some(window) = window {
            self.pending_ime_sync = false;

            window.notify_text_input_changed(&self.focus_handle);
        } else {
            self.pending_ime_sync = true;
        }

        cx.notify();
    }

    pub fn set_text_and_emit(
        &mut self,
        value: impl AsRef<str>,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        self.buffer.set_text(value);

        self.pending_scroll_cursor_into_view = true;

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
        self.pending_scroll_cursor_into_view = false;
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
            self.pending_scroll_cursor_into_view = false;

            self.scroll_handle.set_offset(point(px(0.0), px(0.0)));

            window.notify_text_input_changed(&self.focus_handle);

            cx.emit(TextInputEvent::Changed(self.buffer.shared_text()));

            cx.notify();
        } else if closed_menu {
            cx.notify();
        }
    }

    fn insert_newline(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.buffer.replace_text_in_range(None, "\n") {
            self.emit_text_change(window, cx);
        }
    }

    fn enter_key(&mut self, _: &EnterKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        self.context_menu_position = None;

        if self.capture_navigation_keys {
            cx.emit(TextAreaEvent::InterceptedKey(TextAreaKey::Enter));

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
        if !self.disabled && self.capture_navigation_keys {
            cx.emit(TextAreaEvent::InterceptedKey(TextAreaKey::Tab));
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

        cx.emit(TextAreaEvent::SecondarySubmit(self.buffer.shared_text()));
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        if self.capture_navigation_keys {
            cx.emit(TextAreaEvent::InterceptedKey(TextAreaKey::Up));

            return;
        }

        if !self.disabled
            && self.buffer.marked_range().is_none()
            && self.buffer.selected_range().is_empty()
        {
            if self.buffer.is_empty() {
                cx.emit(TextAreaEvent::UpAtEmpty);

                return;
            }

            if self.capture_up_at_top && self.is_cursor_on_first_visual_line() {
                cx.emit(TextAreaEvent::UpAtTop);

                return;
            }
        }

        self.move_vertically(-1, false, window, cx);
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu_position = None;

        if self.capture_navigation_keys {
            cx.emit(TextAreaEvent::InterceptedKey(TextAreaKey::Down));

            return;
        }

        if !self.disabled
            && self.capture_down_at_bottom
            && self.buffer.marked_range().is_none()
            && self.buffer.selected_range().is_empty()
            && self.is_cursor_on_last_visual_line()
        {
            cx.emit(TextAreaEvent::DownAtBottom);

            return;
        }

        self.move_vertically(1, false, window, cx);
    }

    fn fresh_cursor_position(&self) -> Option<Point<Pixels>> {
        if self.last_bounds.is_none()
            || self.last_paragraphs_revision != Some(self.buffer.content_revision())
            || self.last_paragraphs.is_empty()
        {
            return None;
        }

        position_for_byte_index(
            &self.last_paragraphs,
            self.buffer.cursor_offset(),
            px(LINE_HEIGHT),
        )
    }

    fn is_cursor_on_first_visual_line(&self) -> bool {
        if self.buffer.is_empty() {
            return true;
        }

        if let Some(pos) = self.fresh_cursor_position() {
            return pos.y < px(LINE_HEIGHT * 0.5);
        }

        !self.buffer.text()[..self.buffer.cursor_offset()].contains('\n')
    }

    fn is_cursor_on_last_visual_line(&self) -> bool {
        if self.buffer.is_empty() {
            return true;
        }

        if let Some(pos) = self.fresh_cursor_position() {
            let total_height = self
                .last_paragraphs
                .last()
                .map_or(px(LINE_HEIGHT), |p| p.y_offset + p.height);

            return pos.y + px(LINE_HEIGHT * 1.5) > total_height;
        }

        !self.buffer.text()[self.buffer.cursor_offset()..].contains('\n')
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

    fn scroll_cursor_into_view(&self) -> bool {
        let viewport_height = f32::from(self.scroll_handle.bounds().size.height);
        let max_scroll = f32::from(self.scroll_handle.max_offset().y);

        if viewport_height <= 0.0 {
            return false;
        }

        if max_scroll <= 0.0 {
            let offset = self.scroll_handle.offset();

            if f32::from(offset.y).abs() > 0.5 {
                self.scroll_handle.set_offset(point(offset.x, px(0.0)));

                return true;
            }

            return false;
        }

        let Some(cursor_pos) = position_for_byte_index(
            &self.last_paragraphs,
            self.buffer.cursor_offset(),
            px(LINE_HEIGHT),
        ) else {
            return false;
        };

        let padding = self.resolved_padding();
        let pad_top = f32::from(padding.top);
        let pad_bottom = f32::from(padding.bottom);

        let cursor_top = f32::from(cursor_pos.y);
        let cursor_bottom = pad_top + cursor_top + LINE_HEIGHT + pad_bottom;
        let current_scroll = (-f32::from(self.scroll_handle.offset().y)).clamp(0.0, max_scroll);

        let target_scroll = if cursor_top < current_scroll {
            cursor_top
        } else if cursor_bottom > current_scroll + viewport_height {
            cursor_bottom - viewport_height
        } else {
            return false;
        };

        let clamped = target_scroll.clamp(0.0, max_scroll);

        if (clamped - current_scroll).abs() <= 0.5 {
            return false;
        }

        let current_x = self.scroll_handle.offset().x;

        self.scroll_handle
            .set_offset(point(current_x, px(-clamped)));

        true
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

impl EditableTextView for TextAreaView {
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
        TextAreaView::index_for_mouse_position(self, position)
    }

    fn before_open_context_menu(&mut self, cx: &Context<Self>) {
        self.context_menu_can_paste = !self.disabled
            && cx.read_from_clipboard().is_some_and(|item| {
                self.paste_interceptor
                    .as_ref()
                    .is_some_and(|predicate| predicate(&item))
                    || item.text().is_some_and(|text| !text.is_empty())
            });
    }

    fn paste_from_clipboard_impl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }

        let Some(item) = cx.read_from_clipboard() else {
            return;
        };

        if self
            .paste_interceptor
            .as_ref()
            .is_some_and(|predicate| predicate(&item))
        {
            cx.emit(TextAreaEvent::PasteIntercepted(item));

            return;
        }

        if let Some(text) = item.text()
            && self.buffer.replace_text_in_range(None, &text)
        {
            self.emit_text_change(window, cx);
        }
    }

    fn after_cursor_move(&mut self, scroll: bool, cx: &mut Context<Self>) {
        if scroll && self.scroll_cursor_into_view() {
            cx.notify();
        }

        cx.emit(TextAreaEvent::CursorMoved(self.buffer.cursor_offset()));
    }

    fn after_selection_extend(&mut self) {
        self.scroll_cursor_into_view();
    }

    fn after_text_change(&mut self) {
        self.pending_scroll_cursor_into_view = true;
    }
}

impl EntityInputHandler for TextAreaView {
    crate::text_buffer::delegate_text_buffer_ime_methods!();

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
    paragraphs: Rc<Vec<ParagraphLayout>>,
    content_revision: Option<u64>,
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
        let content_revision = (!is_empty).then_some(view.buffer.content_revision());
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
            let mask_bounds = window.content_mask().bounds;
            let visible_top = (mask_bounds.top() - bounds.top()).max(px(0.0));
            let visible_bottom = mask_bounds.bottom() - bounds.top();

            let first_visible =
                paragraphs.partition_point(|para| para.y_offset + para.height <= visible_top);

            for para in &paragraphs[first_visible..] {
                if para.y_offset > visible_bottom {
                    break;
                }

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
            content_revision,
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

        let mask_bounds = window.content_mask().bounds;
        let visible_top = (mask_bounds.top() - bounds.top()).max(px(0.0));
        let visible_bottom = mask_bounds.bottom() - bounds.top();

        let first_visible = prepaint
            .paragraphs
            .partition_point(|para| para.y_offset + para.height <= visible_top);

        for para in &prepaint.paragraphs[first_visible..] {
            if para.y_offset > visible_bottom {
                break;
            }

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

        let stored = Rc::clone(&prepaint.paragraphs);

        let content_height = stored
            .last()
            .map_or(px(LINE_HEIGHT), |p| p.y_offset + p.height);

        self.input.update(cx, |input, cx| {
            input.last_paragraphs = stored;
            input.last_paragraphs_revision = prepaint.content_revision;
            input.last_bounds = Some(bounds);

            let min_h = input.min_lines as f32 * LINE_HEIGHT;
            let max_h = input.max_lines as f32 * LINE_HEIGHT;
            let clamped = px(f32::from(content_height).clamp(min_h, max_h));

            let height_changed =
                (f32::from(input.measured_content_height) - f32::from(clamped)).abs() > 0.5;

            if height_changed {
                input.measured_content_height = clamped;

                cx.emit(TextAreaEvent::HeightChanged(clamped));
            }

            if input.pending_scroll_cursor_into_view {
                let scrolled = input.scroll_cursor_into_view();

                if height_changed {
                    // Keep pending for one more layout pass in case an outer fixed-height
                    // container (such as ComposerView's PaneSlot) resizes in response to
                    // HeightChanged and updates the scroll viewport bounds.
                    cx.notify();
                } else {
                    input.pending_scroll_cursor_into_view = false;

                    if scrolled {
                        cx.notify();
                    }
                }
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

        let mut container = attach_shared_text_edit_handlers(
            div()
                .relative()
                .flex()
                .w_full()
                .text_size(px(FONT_SIZE))
                .line_height(px(LINE_HEIGHT))
                .key_context("NmdTextInput")
                .track_focus(&self.focus_handle)
                .cursor(CursorStyle::IBeam),
            cx,
        )
        .on_action(cx.listener(Self::up))
        .on_action(cx.listener(Self::down))
        .on_action(cx.listener(Self::page_up))
        .on_action(cx.listener(Self::page_down))
        .on_action(cx.listener(Self::select_up))
        .on_action(cx.listener(Self::select_down))
        .on_action(cx.listener(Self::enter_key))
        .on_action(cx.listener(Self::shift_enter_key))
        .on_action(cx.listener(Self::cmd_enter_key))
        .on_action(cx.listener(Self::cmd_shift_enter_key))
        .on_action(cx.listener(Self::tab_key));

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

        let padding = self.resolved_padding();

        let (scrollbar_top, scrollbar_bottom, scrollbar_right) = if self.content_padding.is_some() {
            (
                padding.top.min(px(4.0)),
                padding.bottom.min(px(4.0)),
                px(0.0),
            )
        } else if self.frameless {
            (px(10.0), px(4.0), px(2.0))
        } else {
            (px(4.0), px(4.0), px(0.0))
        };

        let mut rendered = container
            .child(
                div()
                    .id("nmd-textarea-scroll")
                    .track_scroll(&self.scroll_handle)
                    .w_full()
                    .max_h(max_height + padding.top + padding.bottom)
                    .overflow_y_scroll()
                    .pt(padding.top)
                    .pr(padding.right)
                    .pb(padding.bottom)
                    .pl(padding.left)
                    .child(MultiLineTextElement {
                        input: cx.entity(),
                        min_height,
                    }),
            )
            .child(
                div()
                    .debug_selector(|| "nmd-textarea-scrollbar".to_string())
                    .absolute()
                    .top(scrollbar_top)
                    .bottom(scrollbar_bottom)
                    .right(scrollbar_right)
                    .w(SCROLLBAR_TRACK_WIDTH)
                    .child(Scrollbar::vertical(self.scroll_handle.clone())),
            );

        if let Some(menu_pos) = self.context_menu_position {
            let has_selection = self.buffer.selected_text().is_some();
            let has_content = !self.buffer.is_empty();

            rendered = rendered.child(render_shared_text_edit_context_menu(
                "text-area-context-menu",
                "text-area-menu",
                menu_pos,
                self.context_menu_epoch,
                !self.disabled && has_selection,
                has_selection,
                !self.disabled && self.context_menu_can_paste,
                has_content,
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
) -> Rc<Vec<ParagraphLayout>> {
    let theme = cx.theme();
    let view = input.read(cx);
    let is_empty = view.buffer.is_empty();
    let style = window.text_style();
    let font = style.font();

    let color = if is_empty {
        theme.fg_muted
    } else {
        theme.fg_primary
    };

    // Quantize wrap width to 0.5px so sub-pixel jitter does not bust the shaping cache.
    let quantized_width = (f32::from(wrap_width) * 2.0).round() / 2.0;

    let key = TextAreaShapeKey {
        content_revision: view.buffer.content_revision(),
        wrap_width_bits: quantized_width.to_bits(),
        is_empty,
        placeholder: if is_empty {
            view.placeholder.clone()
        } else {
            SharedString::default()
        },
        font: font.clone(),
        color,
    };

    {
        let cache = view.shaped_cache.borrow();

        for slot in cache.iter().flatten() {
            if slot.key == key {
                return Rc::clone(&slot.paragraphs);
            }
        }
    }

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

    let font_size = px(FONT_SIZE);

    let base_run = TextRun {
        len: display_text.len(),
        font,
        color,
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

    let paragraphs = Rc::new(paragraphs);

    {
        let mut cache = view.shaped_cache.borrow_mut();

        cache[1] = cache[0].take();

        cache[0] = Some(CachedTextAreaLayout {
            key,
            paragraphs: Rc::clone(&paragraphs),
        });
    }

    paragraphs
}

fn position_for_byte_index(
    paragraphs: &[ParagraphLayout],
    byte_index: usize,
    line_height: Pixels,
) -> Option<Point<Pixels>> {
    let idx = paragraphs.partition_point(|para| para.byte_end < byte_index);

    if let Some(para) = paragraphs.get(idx)
        && byte_index >= para.byte_start
        && byte_index <= para.byte_end
    {
        let local = byte_index - para.byte_start;

        let pt = para
            .wrapped
            .position_for_index(local, line_height)
            .unwrap_or_else(|| point(px(0.0), px(0.0)));

        return Some(point(pt.x, para.y_offset + pt.y));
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

    let idx = paragraphs.partition_point(|para| para.y_offset + para.height <= local.y);

    if let Some(para) = paragraphs.get(idx) {
        let para_local = point(local.x.max(px(0.0)), (local.y - para.y_offset).max(px(0.0)));

        let rel = match para
            .wrapped
            .closest_index_for_position(para_local, line_height)
        {
            Ok(idx) | Err(idx) => idx,
        };

        return (para.byte_start + rel).min(content_len);
    }

    content_len
}
