pub(crate) use crate::delegate_text_buffer_ime_methods;

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Action, App, Bounds, ClipboardItem, Context, Div, EventEmitter, FocusHandle,
    InteractiveElement, KeyBinding, KeyBindingContextPredicate, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, OperatingSystem, Pixels, Point, SharedString, TextRun,
    UTF16Selection, UnderlineStyle, Window, actions, px,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::context_menu::{ContextMenu, TextEditContextMenuParams, build_text_edit_context_menu};

pub const MAX_UNDO_HISTORY: usize = 128;

actions!(
    nmd_text_input,
    [
        Backspace,
        Delete,
        DeleteToBeginningOfLine,
        DeleteToEndOfLine,
        DeleteToPreviousWordStart,
        DeleteToNextWordEnd,
        Left,
        Right,
        Up,
        Down,
        PageUp,
        PageDown,
        MoveToPreviousWord,
        MoveToNextWord,
        MoveToStart,
        MoveToEnd,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectToStartOfLine,
        SelectToEndOfLine,
        SelectToPreviousWordStart,
        SelectToNextWordEnd,
        SelectToStart,
        SelectToEnd,
        SelectAll,
        Home,
        End,
        Undo,
        Redo,
        Copy,
        Cut,
        Paste,
        EnterKey,
        ShiftEnterKey,
        CmdEnterKey,
        CmdShiftEnterKey,
        TabKey,
        EscapeKey,
        ShowCharacterPalette,
    ]
);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    Changed(SharedString),
    Submit(SharedString),
    Escape,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SubmitShortcut {
    #[default]
    Enter,
    CmdEnter,
}

#[derive(Clone, Debug)]
struct EditSnapshot {
    content: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TextBufferSnapshot {
    content: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    undo_stack: VecDeque<EditSnapshot>,
    redo_stack: VecDeque<EditSnapshot>,
}

impl TextBufferSnapshot {
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }
}

/// Shared UTF-8 / UTF-16 text editing buffer with IME composition and bounded undo history.
pub(crate) struct TextBuffer {
    content: String,
    is_ascii: bool,
    content_revision: u64,
    cached_shared: RefCell<Option<SharedString>>,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    multiline: bool,
    undo_stack: VecDeque<EditSnapshot>,
    redo_stack: VecDeque<EditSnapshot>,
}

impl TextBuffer {
    pub fn new(initial: impl Into<String>, multiline: bool) -> Self {
        let raw = initial.into();
        let content = sanitize_text(&raw, multiline).into_owned();
        let is_ascii = content.is_ascii();
        let len = content.len();

        Self {
            content,
            is_ascii,
            content_revision: 0,
            cached_shared: RefCell::new(None),
            selected_range: len..len,
            selection_reversed: false,
            marked_range: None,
            multiline,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
        }
    }

    pub fn content_revision(&self) -> u64 {
        self.content_revision
    }

    fn bump_revision(&mut self) {
        self.is_ascii = self.content.is_ascii();
        self.content_revision = self.content_revision.wrapping_add(1);
        *self.cached_shared.get_mut() = None;
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn shared_text(&self) -> SharedString {
        let mut cache = self.cached_shared.borrow_mut();

        if let Some(shared) = cache.as_ref() {
            return shared.clone();
        }

        let shared = SharedString::from(self.content.clone());
        *cache = Some(shared.clone());

        shared
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    pub fn len(&self) -> usize {
        self.content.len()
    }

    pub fn selected_range(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    pub fn selection_reversed(&self) -> bool {
        self.selection_reversed
    }

    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked_range.clone()
    }

    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    pub fn set_text(&mut self, value: impl AsRef<str>) {
        self.set_text_with_cursor(value, false);
    }

    pub fn set_text_with_cursor(&mut self, value: impl AsRef<str>, cursor_at_start: bool) {
        let cleaned = sanitize_text(value.as_ref(), self.multiline);
        let cursor = if cursor_at_start { 0 } else { cleaned.len() };
        let text_changed = self.content.as_str() != cleaned.as_ref() || self.marked_range.is_some();

        if text_changed {
            self.content = cleaned.into_owned();
            self.marked_range = None;
            self.bump_revision();
        }

        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    pub fn export_snapshot(&self) -> TextBufferSnapshot {
        TextBufferSnapshot {
            content: self.shared_text(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
            undo_stack: self.undo_stack.clone(),
            redo_stack: self.redo_stack.clone(),
        }
    }

    pub fn restore_snapshot(&mut self, snapshot: TextBufferSnapshot) {
        let content = sanitize_text(&snapshot.content, self.multiline).into_owned();
        let start = content.floor_char_boundary(snapshot.selected_range.start);
        let end = content.floor_char_boundary(snapshot.selected_range.end);
        self.content = content;
        self.selected_range = start.min(end)..start.max(end);
        self.selection_reversed = snapshot.selection_reversed;
        self.marked_range = None;
        self.undo_stack = snapshot.undo_stack;
        self.redo_stack = snapshot.redo_stack;
        self.bump_revision();
    }

    pub fn clear(&mut self) -> bool {
        if self.content.is_empty() {
            return false;
        }

        self.push_undo_snapshot();
        self.content.clear();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.bump_revision();

        true
    }

    pub fn move_to(&mut self, offset: usize) {
        let clamped = self.content.floor_char_boundary(offset);
        self.selected_range = clamped..clamped;
        self.selection_reversed = false;
    }

    pub fn select_to(&mut self, offset: usize) {
        let clamped = self.content.floor_char_boundary(offset);

        if self.selection_reversed {
            self.selected_range.start = clamped;
        } else {
            self.selected_range.end = clamped;
        }

        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
    }

    pub fn select_all(&mut self) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
    }

    pub fn select_word_at(&mut self, offset: usize) {
        let clamped = self.content.floor_char_boundary(offset);
        let line_start = self.content[..clamped].rfind('\n').map_or(0, |idx| idx + 1);
        let line_end = self.content[clamped..]
            .find('\n')
            .map_or(self.content.len(), |rel| clamped + rel);
        let local_offset = clamped - line_start;

        for (rel_start, word) in self.content[line_start..line_end].split_word_bound_indices() {
            let rel_end = rel_start + word.len();

            if local_offset >= rel_start && local_offset <= rel_end {
                self.selected_range = (line_start + rel_start)..(line_start + rel_end);
                self.selection_reversed = false;
                return;
            }
        }
    }

    pub fn selected_text(&self) -> Option<&str> {
        if self.selected_range.is_empty() {
            None
        } else {
            self.content.get(self.selected_range.clone())
        }
    }

    pub fn previous_boundary(&self, offset: usize) -> usize {
        let clamped = self.content.floor_char_boundary(offset);
        self.content[..clamped]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    pub fn next_boundary(&self, offset: usize) -> usize {
        let clamped = self.content.floor_char_boundary(offset);
        self.content[clamped..]
            .grapheme_indices(true)
            .next()
            .map_or(self.content.len(), |(_, g)| clamped + g.len())
    }

    pub fn line_start_offset(&self, offset: usize) -> usize {
        let clamped = self.content.floor_char_boundary(offset);
        self.content[..clamped].rfind('\n').map_or(0, |idx| idx + 1)
    }

    pub fn line_end_offset(&self, offset: usize) -> usize {
        let clamped = self.content.floor_char_boundary(offset);
        self.content[clamped..]
            .find('\n')
            .map_or(self.content.len(), |rel| clamped + rel)
    }

    pub fn previous_word_start(&self, offset: usize) -> usize {
        let clamped = self.content.floor_char_boundary(offset);

        if clamped == 0 {
            return 0;
        }

        self.content[..clamped]
            .split_word_bound_indices()
            .rev()
            .find_map(|(idx, segment)| (!segment.chars().all(char::is_whitespace)).then_some(idx))
            .unwrap_or(0)
    }

    pub fn next_word_end(&self, offset: usize) -> usize {
        let clamped = self.content.floor_char_boundary(offset);

        if clamped >= self.content.len() {
            return self.content.len();
        }

        self.content[clamped..]
            .split_word_bound_indices()
            .find_map(|(rel_idx, segment)| {
                (!segment.chars().all(char::is_whitespace))
                    .then_some(clamped + rel_idx + segment.len())
            })
            .unwrap_or(self.content.len())
    }

    pub fn offset_from_utf16(&self, offset: usize) -> usize {
        if self.is_ascii {
            return offset.min(self.content.len());
        }

        let mut utf8_offset = 0;
        let mut utf16_count = 0;

        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }

        utf8_offset
    }

    pub fn offset_to_utf16(&self, offset: usize) -> usize {
        if self.is_ascii {
            return offset.min(self.content.len());
        }

        let clamped = self.content.floor_char_boundary(offset);
        let mut utf16_offset = 0;
        let mut utf8_count = 0;

        for ch in self.content.chars() {
            if utf8_count >= clamped {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }

        utf16_offset
    }

    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        if self.is_ascii {
            let len = self.content.len();
            return range.start.min(len)..range.end.min(len);
        }

        let start_byte = self.content.floor_char_boundary(range.start);
        let end_byte = self.content.floor_char_boundary(range.end);

        if end_byte < start_byte {
            return self.offset_to_utf16(start_byte)..self.offset_to_utf16(end_byte);
        }

        let start_utf16 = self.offset_to_utf16(start_byte);
        let delta_utf16: usize = self.content[start_byte..end_byte]
            .chars()
            .map(char::len_utf16)
            .sum();

        start_utf16..(start_utf16 + delta_utf16)
    }

    pub fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        if self.is_ascii {
            let len = self.content.len();
            return range_utf16.start.min(len)..range_utf16.end.min(len);
        }
        if range_utf16.end < range_utf16.start {
            return self.offset_from_utf16(range_utf16.start)
                ..self.offset_from_utf16(range_utf16.end);
        }

        let start_byte = self.offset_from_utf16(range_utf16.start);
        let remaining_utf16 = range_utf16.end - range_utf16.start;
        let mut end_byte = start_byte;
        let mut utf16_seen = 0;

        for ch in self.content[start_byte..].chars() {
            if utf16_seen >= remaining_utf16 {
                break;
            }
            utf16_seen += ch.len_utf16();
            end_byte += ch.len_utf8();
        }

        start_byte..end_byte
    }

    pub fn text_length_utf16(&self) -> usize {
        if self.is_ascii {
            return self.content.len();
        }
        self.content.encode_utf16().count()
    }

    pub fn set_selected_range_utf16(&mut self, range_utf16: Range<usize>) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
    }

    pub fn unmark(&mut self) {
        if self.marked_range.take().is_some() {
            self.bump_revision();
        }
    }

    pub fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
    ) -> bool {
        let cleaned = sanitize_text(new_text, self.multiline);

        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let start = self.content.floor_char_boundary(range.start);
        let end = self.content.floor_char_boundary(range.end).max(start);

        if self.marked_range.is_none() && start == end && cleaned.is_empty() {
            return false;
        }

        self.push_undo_snapshot();
        self.content.replace_range(start..end, &cleaned);
        let cursor = start + cleaned.len();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.bump_revision();

        true
    }

    pub fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
    ) {
        let cleaned = sanitize_text(new_text, self.multiline);

        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let start = self.content.floor_char_boundary(range.start);
        let end = self.content.floor_char_boundary(range.end).max(start);

        if self.marked_range.is_none() {
            self.push_undo_snapshot();
        }

        self.content.replace_range(start..end, &cleaned);

        if cleaned.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(start..start + cleaned.len());
        }

        self.bump_revision();
        let insertion_start_utf16 = self.offset_to_utf16(start);
        let inserted_len_utf16 = cleaned.encode_utf16().count();

        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                let s = insertion_start_utf16 + selected.start.min(inserted_len_utf16);
                let e = insertion_start_utf16 + selected.end.min(inserted_len_utf16);
                self.range_from_utf16(&(s..e))
            })
            .unwrap_or_else(|| {
                let cursor = start + cleaned.len();
                cursor..cursor
            });

        self.selection_reversed = false;
    }

    pub fn backspace(&mut self) -> bool {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if prev == self.cursor_offset() {
                return false;
            }
            self.select_to(prev);
        }

        self.replace_text_in_range(None, "")
    }

    pub fn delete(&mut self) -> bool {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if next == self.cursor_offset() {
                return false;
            }
            self.select_to(next);
        }

        self.replace_text_in_range(None, "")
    }

    pub fn delete_to_beginning_of_line(&mut self) -> bool {
        if self.selected_range.is_empty() {
            let cursor = self.cursor_offset();

            if cursor == 0 {
                return false;
            }

            let line_start = self.line_start_offset(cursor);

            let target = if line_start == cursor {
                self.previous_boundary(cursor)
            } else {
                line_start
            };

            self.select_to(target);
        }

        self.replace_text_in_range(None, "")
    }

    pub fn delete_to_end_of_line(&mut self) -> bool {
        if self.selected_range.is_empty() {
            let cursor = self.cursor_offset();

            if cursor >= self.content.len() {
                return false;
            }

            let line_end = self.line_end_offset(cursor);

            let target = if line_end == cursor {
                self.next_boundary(cursor)
            } else {
                line_end
            };

            self.select_to(target);
        }

        self.replace_text_in_range(None, "")
    }

    pub fn delete_previous_word(&mut self) -> bool {
        if self.selected_range.is_empty() {
            let cursor = self.cursor_offset();
            let target = self.previous_word_start(cursor);
            if target == cursor {
                return false;
            }
            self.select_to(target);
        }

        self.replace_text_in_range(None, "")
    }

    pub fn delete_next_word(&mut self) -> bool {
        if self.selected_range.is_empty() {
            let cursor = self.cursor_offset();
            let target = self.next_word_end(cursor);
            if target == cursor {
                return false;
            }
            self.select_to(target);
        }

        self.replace_text_in_range(None, "")
    }

    pub fn undo(&mut self) -> bool {
        let Some(previous) = self.undo_stack.pop_back() else {
            return false;
        };
        self.push_bounded_redo(self.snapshot());
        self.apply_snapshot(previous);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop_back() else {
            return false;
        };
        self.push_bounded_undo(self.snapshot());
        self.apply_snapshot(next);
        true
    }

    fn snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            content: self.shared_text(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        }
    }

    fn apply_snapshot(&mut self, snapshot: EditSnapshot) {
        self.content = snapshot.content.to_string();
        self.selected_range = snapshot.selected_range;
        self.selection_reversed = snapshot.selection_reversed;
        self.marked_range = None;
        self.bump_revision();
    }

    fn push_undo_snapshot(&mut self) {
        self.redo_stack.clear();
        let snap = self.snapshot();
        self.push_bounded_undo(snap);
    }

    fn push_bounded_undo(&mut self, snapshot: EditSnapshot) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(snapshot);
    }

    fn push_bounded_redo(&mut self, snapshot: EditSnapshot) {
        if self.redo_stack.len() >= MAX_UNDO_HISTORY {
            self.redo_stack.pop_front();
        }
        self.redo_stack.push_back(snapshot);
    }
}

pub(crate) fn build_text_runs(
    display_len: usize,
    base_run: TextRun,
    marked_range: Option<&Range<usize>>,
) -> Vec<TextRun> {
    if display_len == 0 {
        return Vec::new();
    }
    let Some(marked) = marked_range else {
        return vec![base_run];
    };

    let start = marked.start.min(display_len);
    let end = marked.end.min(display_len).max(start);

    vec![
        TextRun {
            len: start,
            ..base_run.clone()
        },
        TextRun {
            len: end - start,
            underline: Some(UnderlineStyle {
                color: Some(base_run.color),
                thickness: px(1.0),
                wavy: false,
                dashed: false,
            }),
            ..base_run.clone()
        },
        TextRun {
            len: display_len - end,
            ..base_run
        },
    ]
    .into_iter()
    .filter(|run| run.len > 0)
    .collect()
}

pub fn bind_input_keys(cx: &mut App) {
    let ctx = KeyBindingContextPredicate::parse("NmdTextInput")
        .ok()
        .map(Rc::new);
    let os = cx.platform_info().os;

    let mut specs: Vec<(&str, Box<dyn Action>)> = vec![
        ("backspace", Box::new(Backspace)),
        ("shift-backspace", Box::new(Backspace)),
        ("delete", Box::new(Delete)),
        ("shift-delete", Box::new(Delete)),
        ("left", Box::new(Left)),
        ("right", Box::new(Right)),
        ("up", Box::new(Up)),
        ("down", Box::new(Down)),
        ("pageup", Box::new(PageUp)),
        ("pagedown", Box::new(PageDown)),
        ("shift-left", Box::new(SelectLeft)),
        ("shift-right", Box::new(SelectRight)),
        ("shift-up", Box::new(SelectUp)),
        ("shift-down", Box::new(SelectDown)),
        ("home", Box::new(Home)),
        ("end", Box::new(End)),
        ("shift-home", Box::new(SelectToStartOfLine)),
        ("shift-end", Box::new(SelectToEndOfLine)),
        ("enter", Box::new(EnterKey)),
        ("shift-enter", Box::new(ShiftEnterKey)),
        ("tab", Box::new(TabKey)),
        ("escape", Box::new(EscapeKey)),
        ("secondary-a", Box::new(SelectAll)),
        ("secondary-c", Box::new(Copy)),
        ("secondary-x", Box::new(Cut)),
        ("secondary-v", Box::new(Paste)),
        ("secondary-z", Box::new(Undo)),
        ("secondary-shift-z", Box::new(Redo)),
        ("secondary-enter", Box::new(CmdEnterKey)),
        ("secondary-shift-enter", Box::new(CmdShiftEnterKey)),
    ];

    if os == OperatingSystem::Mac {
        specs.extend([
            ("cmd-left", Box::new(Home) as Box<dyn Action>),
            ("cmd-right", Box::new(End)),
            ("cmd-shift-left", Box::new(SelectToStartOfLine)),
            ("cmd-shift-right", Box::new(SelectToEndOfLine)),
            ("cmd-up", Box::new(MoveToStart)),
            ("cmd-down", Box::new(MoveToEnd)),
            ("cmd-shift-up", Box::new(SelectToStart)),
            ("cmd-shift-down", Box::new(SelectToEnd)),
            ("alt-left", Box::new(MoveToPreviousWord)),
            ("alt-right", Box::new(MoveToNextWord)),
            ("alt-shift-left", Box::new(SelectToPreviousWordStart)),
            ("alt-shift-right", Box::new(SelectToNextWordEnd)),
            ("alt-backspace", Box::new(DeleteToPreviousWordStart)),
            ("alt-delete", Box::new(DeleteToNextWordEnd)),
            ("cmd-backspace", Box::new(DeleteToBeginningOfLine)),
            ("cmd-delete", Box::new(DeleteToEndOfLine)),
            ("ctrl-a", Box::new(Home)),
            ("ctrl-e", Box::new(End)),
            ("ctrl-shift-a", Box::new(SelectToStartOfLine)),
            ("ctrl-shift-e", Box::new(SelectToEndOfLine)),
            ("ctrl-b", Box::new(Left)),
            ("ctrl-f", Box::new(Right)),
            ("ctrl-h", Box::new(Backspace)),
            ("ctrl-k", Box::new(DeleteToEndOfLine)),
            ("ctrl-cmd-space", Box::new(ShowCharacterPalette)),
        ]);
    } else {
        specs.extend([
            ("ctrl-home", Box::new(MoveToStart) as Box<dyn Action>),
            ("ctrl-end", Box::new(MoveToEnd)),
            ("ctrl-shift-home", Box::new(SelectToStart)),
            ("ctrl-shift-end", Box::new(SelectToEnd)),
            ("ctrl-left", Box::new(MoveToPreviousWord)),
            ("ctrl-right", Box::new(MoveToNextWord)),
            ("ctrl-shift-left", Box::new(SelectToPreviousWordStart)),
            ("ctrl-shift-right", Box::new(SelectToNextWordEnd)),
            ("ctrl-backspace", Box::new(DeleteToPreviousWordStart)),
            ("ctrl-delete", Box::new(DeleteToNextWordEnd)),
            ("ctrl-y", Box::new(Redo)),
        ]);
    }

    let bindings: Vec<KeyBinding> = specs
        .into_iter()
        .filter_map(|(keystrokes, action)| {
            KeyBinding::load(keystrokes, action, ctx.clone(), false, None, cx).ok()
        })
        .collect();
    cx.bind_keys(bindings);
}

#[doc(hidden)]
#[macro_export]
macro_rules! delegate_text_buffer_ime_methods {
    () => {
        fn text_for_range(
            &mut self,
            range_utf16: std::ops::Range<usize>,
            actual_range: &mut Option<std::ops::Range<usize>>,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> Option<String> {
            self.ime_text_for_range(range_utf16, actual_range)
        }

        fn selected_text_range(
            &mut self,
            _ignore_disabled_input: bool,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> Option<gpui::UTF16Selection> {
            self.ime_selected_text_range()
        }

        fn set_selected_text_range(
            &mut self,
            range_utf16: std::ops::Range<usize>,
            window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) {
            self.ime_set_selected_text_range(range_utf16, window, cx);
        }

        fn text_length_utf16(
            &mut self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> Option<usize> {
            self.ime_text_length_utf16()
        }

        fn marked_text_range(
            &self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> Option<std::ops::Range<usize>> {
            self.ime_marked_text_range()
        }

        fn unmark_text(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>) {
            self.ime_unmark_text(window, cx);
        }

        fn replace_text_in_range(
            &mut self,
            range_utf16: Option<std::ops::Range<usize>>,
            new_text: &str,
            window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) {
            self.ime_replace_text_in_range(range_utf16, new_text, window, cx);
        }

        fn replace_and_mark_text_in_range(
            &mut self,
            range_utf16: Option<std::ops::Range<usize>>,
            new_text: &str,
            new_selected_range_utf16: Option<std::ops::Range<usize>>,
            window: &mut gpui::Window,
            cx: &mut gpui::Context<Self>,
        ) {
            self.ime_replace_and_mark_text_in_range(
                range_utf16,
                new_text,
                new_selected_range_utf16,
                window,
                cx,
            );
        }
    };
}

fn sanitize_text(raw: &str, multiline: bool) -> Cow<'_, str> {
    let has_cr = raw.contains('\r');
    let has_lf = !multiline && raw.contains('\n');

    if !has_cr && !has_lf {
        return Cow::Borrowed(raw);
    }

    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(if multiline { '\n' } else { ' ' });
            }
            '\n' if !multiline => out.push(' '),
            other => out.push(other),
        }
    }

    Cow::Owned(out)
}

/// Shared editing, navigation, mouse selection, IME, and context-menu behavior for
/// Shared interactive state owned by both `TextInputView` and `TextAreaView`.
pub(crate) struct TextEditorCore {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) buffer: TextBuffer,
    pub(crate) placeholder: SharedString,
    pub(crate) disabled: bool,
    pub(crate) last_bounds: Option<Bounds<Pixels>>,
    pub(crate) is_selecting: bool,
    pub(crate) context_menu_position: Option<Point<Pixels>>,
    pub(crate) context_menu_epoch: u64,
}

impl TextEditorCore {
    pub(crate) fn new(focus_handle: FocusHandle, multiline: bool) -> Self {
        Self {
            focus_handle,
            buffer: TextBuffer::new("", multiline),
            placeholder: SharedString::default(),
            disabled: false,
            last_bounds: None,
            is_selecting: false,
            context_menu_position: None,
            context_menu_epoch: 0,
        }
    }

    pub(crate) fn set_placeholder(&mut self, placeholder: impl Into<SharedString>) -> bool {
        let next = placeholder.into();

        if self.placeholder != next {
            self.placeholder = next;
            true
        } else {
            false
        }
    }

    pub(crate) fn set_disabled(&mut self, disabled: bool) -> bool {
        if self.disabled != disabled {
            self.disabled = disabled;
            if disabled {
                self.context_menu_position = None;
            }
            true
        } else {
            false
        }
    }
}

/// Shared editing behavior across `TextInputView` and `TextAreaView`.
pub(crate) trait EditableTextView: EventEmitter<TextInputEvent> + Sized + 'static {
    fn core(&self) -> &TextEditorCore;

    fn core_mut(&mut self) -> &mut TextEditorCore;

    fn buffer(&self) -> &TextBuffer {
        &self.core().buffer
    }

    fn buffer_mut(&mut self) -> &mut TextBuffer {
        &mut self.core_mut().buffer
    }

    fn focus_handle_ref(&self) -> &FocusHandle {
        &self.core().focus_handle
    }

    fn is_disabled(&self) -> bool {
        self.core().disabled
    }

    fn is_masked(&self) -> bool {
        false
    }

    fn context_menu_pos_mut(&mut self) -> &mut Option<Point<Pixels>> {
        &mut self.core_mut().context_menu_position
    }

    fn context_menu_epoch_mut(&mut self) -> &mut u64 {
        &mut self.core_mut().context_menu_epoch
    }

    fn is_selecting_mut(&mut self) -> &mut bool {
        &mut self.core_mut().is_selecting
    }

    fn has_last_bounds(&self) -> bool {
        self.core().last_bounds.is_some()
    }

    fn render_context_menu_if_open(
        &self,
        menu_id: &'static str,
        item_id_prefix: &'static str,
        cx: &Context<Self>,
    ) -> Option<ContextMenu> {
        let core = self.core();
        let menu_pos = core.context_menu_position?;
        let has_selection = core.buffer.selected_text().is_some();
        let has_content = !core.buffer.is_empty();
        let masked = self.is_masked();

        Some(render_shared_text_edit_context_menu(
            menu_id,
            item_id_prefix,
            menu_pos,
            core.context_menu_epoch,
            !core.disabled && !masked && has_selection,
            !masked && has_selection,
            !core.disabled,
            has_content,
            cx,
        ))
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize;

    fn paste_from_clipboard_impl(&mut self, window: &mut Window, cx: &mut Context<Self>);

    fn after_cursor_move(&mut self, _scroll: bool, _cx: &mut Context<Self>) {}

    fn after_selection_extend(&mut self) {}

    fn after_text_change(&mut self) {}

    fn emit_text_change(&mut self, window: &Window, cx: &mut Context<Self>) {
        *self.context_menu_pos_mut() = None;
        self.after_text_change();

        window.notify_text_input_changed(self.focus_handle_ref());
        cx.emit(TextInputEvent::Changed(self.buffer().shared_text()));

        cx.notify();
    }

    fn dismiss_context_menu_if_epoch(&mut self, epoch: u64, cx: &mut Context<Self>) {
        if *self.context_menu_epoch_mut() == epoch && self.context_menu_pos_mut().take().is_some() {
            cx.notify();
        }
    }

    fn select_all_text_impl(&mut self, window: &Window, cx: &mut Context<Self>) {
        let prev_sel = self.buffer().selected_range();
        self.buffer_mut().select_all();

        if self.buffer().selected_range() == prev_sel {
            return;
        }

        window.notify_text_selection_changed(self.focus_handle_ref());
        cx.notify();
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) {
        if self.is_masked() {
            return;
        }
        if let Some(selected) = self.buffer().selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_string()));
        }
    }

    fn cut_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_disabled() || self.is_masked() {
            return;
        }

        if let Some(selected) = self.buffer().selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_string()));
            if self.buffer_mut().replace_text_in_range(None, "") {
                self.emit_text_change(window, cx);
            }
        }
    }

    fn move_cursor_to(
        &mut self,
        offset: usize,
        reset_goal_x: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let closed_menu = self.context_menu_pos_mut().take().is_some();
        let prev_sel = self.buffer().selected_range();
        let prev_marked = self.buffer().marked_range().is_some();
        self.buffer_mut().move_to(offset);
        self.after_cursor_move(reset_goal_x, cx);

        if !closed_menu
            && self.buffer().selected_range() == prev_sel
            && self.buffer().marked_range().is_some() == prev_marked
        {
            return;
        }

        window.notify_text_selection_changed(self.focus_handle_ref());
        cx.notify();
    }

    fn extend_selection_to(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let closed_menu = self.context_menu_pos_mut().take().is_some();
        let prev_sel = self.buffer().selected_range();
        let prev_marked = self.buffer().marked_range().is_some();
        self.buffer_mut().select_to(offset);
        self.after_selection_extend();

        if !closed_menu
            && self.buffer().selected_range() == prev_sel
            && self.buffer().marked_range().is_some() == prev_marked
        {
            return;
        }

        window.notify_text_selection_changed(self.focus_handle_ref());
        cx.notify();
    }

    fn edit_buffer(
        &mut self,
        op: impl FnOnce(&mut TextBuffer) -> bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_disabled() && op(self.buffer_mut()) {
            self.emit_text_change(window, cx);
        }
    }

    fn action_left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        let target = if self.buffer().selected_range().is_empty() {
            self.buffer()
                .previous_boundary(self.buffer().cursor_offset())
        } else {
            self.buffer().selected_range().start
        };

        self.move_cursor_to(target, true, window, cx);
    }

    fn action_right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        let target = if self.buffer().selected_range().is_empty() {
            self.buffer().next_boundary(self.buffer().cursor_offset())
        } else {
            self.buffer().selected_range().end
        };

        self.move_cursor_to(target, true, window, cx);
    }

    fn action_move_to_previous_word(
        &mut self,
        _: &MoveToPreviousWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self
            .buffer()
            .previous_word_start(self.buffer().selected_range().start);
        self.move_cursor_to(target, true, window, cx);
    }

    fn action_move_to_next_word(
        &mut self,
        _: &MoveToNextWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self
            .buffer()
            .next_word_end(self.buffer().selected_range().end);
        self.move_cursor_to(target, true, window, cx);
    }

    fn action_move_to_start(
        &mut self,
        _: &MoveToStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_cursor_to(0, true, window, cx);
    }

    fn action_move_to_end(&mut self, _: &MoveToEnd, window: &mut Window, cx: &mut Context<Self>) {
        let len = self.buffer().len();
        self.move_cursor_to(len, true, window, cx);
    }

    fn action_home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let target = self
            .buffer()
            .line_start_offset(self.buffer().cursor_offset());
        self.move_cursor_to(target, true, window, cx);
    }

    fn action_end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.buffer().line_end_offset(self.buffer().cursor_offset());
        self.move_cursor_to(target, true, window, cx);
    }

    fn action_select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        let target = self
            .buffer()
            .previous_boundary(self.buffer().cursor_offset());
        self.extend_selection_to(target, window, cx);
    }

    fn action_select_right(
        &mut self,
        _: &SelectRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.buffer().next_boundary(self.buffer().cursor_offset());
        self.extend_selection_to(target, window, cx);
    }

    fn action_select_to_start_of_line(
        &mut self,
        _: &SelectToStartOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self
            .buffer()
            .line_start_offset(self.buffer().cursor_offset());
        self.extend_selection_to(target, window, cx);
    }

    fn action_select_to_end_of_line(
        &mut self,
        _: &SelectToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.buffer().line_end_offset(self.buffer().cursor_offset());
        self.extend_selection_to(target, window, cx);
    }

    fn action_select_to_previous_word_start(
        &mut self,
        _: &SelectToPreviousWordStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self
            .buffer()
            .previous_word_start(self.buffer().cursor_offset());
        self.extend_selection_to(target, window, cx);
    }

    fn action_select_to_next_word_end(
        &mut self,
        _: &SelectToNextWordEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.buffer().next_word_end(self.buffer().cursor_offset());
        self.extend_selection_to(target, window, cx);
    }

    fn action_select_to_start(
        &mut self,
        _: &SelectToStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.extend_selection_to(0, window, cx);
    }

    fn action_select_to_end(
        &mut self,
        _: &SelectToEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let len = self.buffer().len();
        self.extend_selection_to(len, window, cx);
    }

    fn action_select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        *self.context_menu_pos_mut() = None;
        self.select_all_text_impl(window, cx);
    }

    fn action_backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_buffer(TextBuffer::backspace, window, cx);
    }

    fn action_delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_buffer(TextBuffer::delete, window, cx);
    }

    fn action_delete_to_beginning_of_line(
        &mut self,
        _: &DeleteToBeginningOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_buffer(TextBuffer::delete_to_beginning_of_line, window, cx);
    }

    fn action_delete_to_end_of_line(
        &mut self,
        _: &DeleteToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_buffer(TextBuffer::delete_to_end_of_line, window, cx);
    }

    fn action_delete_previous_word(
        &mut self,
        _: &DeleteToPreviousWordStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_buffer(TextBuffer::delete_previous_word, window, cx);
    }

    fn action_delete_next_word(
        &mut self,
        _: &DeleteToNextWordEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_buffer(TextBuffer::delete_next_word, window, cx);
    }

    fn action_undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_buffer(TextBuffer::undo, window, cx);
    }

    fn action_redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_buffer(TextBuffer::redo, window, cx);
    }

    fn action_copy(&mut self, _: &Copy, _window: &mut Window, cx: &mut Context<Self>) {
        *self.context_menu_pos_mut() = None;
        self.copy_selection(cx);
    }

    fn action_cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        *self.context_menu_pos_mut() = None;
        self.cut_selection(window, cx);
    }

    fn action_paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        *self.context_menu_pos_mut() = None;
        self.paste_from_clipboard_impl(window, cx);
    }

    fn action_escape(&mut self, _: &EscapeKey, _window: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu_pos_mut().take().is_some() {
            cx.notify();
            return;
        }
        cx.emit(TextInputEvent::Escape);
    }

    fn action_show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        window.show_character_palette();
    }

    fn action_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_disabled() {
            return;
        }

        *self.context_menu_pos_mut() = None;
        *self.is_selecting_mut() = true;
        window.focus(self.focus_handle_ref(), cx);
        window.request_virtual_keyboard();
        let index = self.index_for_mouse_position(event.position);

        if event.click_count >= 3 {
            self.buffer_mut().select_all();
        } else if event.click_count == 2 {
            self.buffer_mut().select_word_at(index);
        } else if event.modifiers.shift {
            self.buffer_mut().select_to(index);
        } else {
            self.buffer_mut().move_to(index);
        }

        window.notify_text_selection_changed(self.focus_handle_ref());
        self.after_cursor_move(false, cx);
        cx.notify();
    }

    fn action_right_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_disabled() {
            return;
        }

        cx.stop_propagation();
        *self.is_selecting_mut() = false;
        window.focus(self.focus_handle_ref(), cx);

        if self.buffer().selected_range().is_empty() && self.has_last_bounds() {
            let index = self.index_for_mouse_position(event.position);
            self.buffer_mut().move_to(index);
            window.notify_text_selection_changed(self.focus_handle_ref());
            self.after_cursor_move(false, cx);
        }

        let epoch = self.context_menu_epoch_mut();
        *epoch = epoch.wrapping_add(1);
        *self.context_menu_pos_mut() = Some(event.position);
        cx.notify();
    }

    fn action_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        *self.is_selecting_mut() = false;
    }

    fn action_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *self.is_selecting_mut() {
            let index = self.index_for_mouse_position(event.position);
            let prev_range = self.buffer().selected_range();
            let prev_reversed = self.buffer().selection_reversed();
            self.buffer_mut().select_to(index);

            if self.buffer().selected_range() != prev_range
                || self.buffer().selection_reversed() != prev_reversed
            {
                window.notify_text_selection_changed(self.focus_handle_ref());
                cx.notify();
            }
        }
    }

    fn ime_text_for_range(
        &self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
    ) -> Option<String> {
        let range = self.buffer().range_from_utf16(&range_utf16);
        actual_range.replace(self.buffer().range_to_utf16(&range));
        self.buffer().text().get(range).map(str::to_string)
    }

    fn ime_selected_text_range(&self) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self
                .buffer()
                .range_to_utf16(&self.buffer().selected_range()),
            reversed: self.buffer().selection_reversed(),
        })
    }

    fn ime_set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.buffer_mut().set_selected_range_utf16(range_utf16);
        window.notify_text_selection_changed(self.focus_handle_ref());
        cx.notify();
    }

    fn ime_text_length_utf16(&self) -> Option<usize> {
        Some(self.buffer().text_length_utf16())
    }

    fn ime_marked_text_range(&self) -> Option<Range<usize>> {
        self.buffer()
            .marked_range()
            .as_ref()
            .map(|range| self.buffer().range_to_utf16(range))
    }

    fn ime_unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.buffer().marked_range().is_none() {
            return;
        }
        self.buffer_mut().unmark();
        window.notify_text_input_changed(self.focus_handle_ref());
        cx.notify();
    }

    fn ime_replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_disabled() {
            return;
        }

        if self
            .buffer_mut()
            .replace_text_in_range(range_utf16, new_text)
        {
            self.emit_text_change(window, cx);
        }
    }

    fn ime_replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_disabled() {
            return;
        }

        self.buffer_mut().replace_and_mark_text_in_range(
            range_utf16,
            new_text,
            new_selected_range_utf16,
        );

        self.emit_text_change(window, cx);
    }
}

pub(crate) fn attach_shared_text_edit_handlers<V: EditableTextView>(
    container: Div,
    cx: &Context<V>,
) -> Div {
    container
        .on_action(cx.listener(V::action_backspace))
        .on_action(cx.listener(V::action_delete))
        .on_action(cx.listener(V::action_delete_to_beginning_of_line))
        .on_action(cx.listener(V::action_delete_to_end_of_line))
        .on_action(cx.listener(V::action_delete_previous_word))
        .on_action(cx.listener(V::action_delete_next_word))
        .on_action(cx.listener(V::action_left))
        .on_action(cx.listener(V::action_right))
        .on_action(cx.listener(V::action_move_to_previous_word))
        .on_action(cx.listener(V::action_move_to_next_word))
        .on_action(cx.listener(V::action_move_to_start))
        .on_action(cx.listener(V::action_move_to_end))
        .on_action(cx.listener(V::action_select_left))
        .on_action(cx.listener(V::action_select_right))
        .on_action(cx.listener(V::action_select_to_start_of_line))
        .on_action(cx.listener(V::action_select_to_end_of_line))
        .on_action(cx.listener(V::action_select_to_previous_word_start))
        .on_action(cx.listener(V::action_select_to_next_word_end))
        .on_action(cx.listener(V::action_select_to_start))
        .on_action(cx.listener(V::action_select_to_end))
        .on_action(cx.listener(V::action_select_all))
        .on_action(cx.listener(V::action_home))
        .on_action(cx.listener(V::action_end))
        .on_action(cx.listener(V::action_undo))
        .on_action(cx.listener(V::action_redo))
        .on_action(cx.listener(V::action_copy))
        .on_action(cx.listener(V::action_cut))
        .on_action(cx.listener(V::action_paste))
        .on_action(cx.listener(V::action_escape))
        .on_action(cx.listener(V::action_show_character_palette))
        .on_mouse_down(MouseButton::Left, cx.listener(V::action_mouse_down))
        .on_mouse_down(MouseButton::Right, cx.listener(V::action_right_mouse_down))
        .on_mouse_up(MouseButton::Left, cx.listener(V::action_mouse_up))
        .on_mouse_up_out(MouseButton::Left, cx.listener(V::action_mouse_up))
        .on_mouse_move(cx.listener(V::action_mouse_move))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_shared_text_edit_context_menu<V: EditableTextView>(
    menu_id: &'static str,
    item_id_prefix: &'static str,
    position: Point<Pixels>,
    expected_epoch: u64,
    can_cut: bool,
    can_copy: bool,
    can_paste: bool,
    can_select_all: bool,
    cx: &Context<V>,
) -> ContextMenu {
    let entity_cut = cx.entity().clone();
    let entity_copy = cx.entity().clone();
    let entity_paste = cx.entity().clone();
    let entity_select_all = cx.entity().clone();
    let entity_dismiss = cx.entity().clone();

    build_text_edit_context_menu(
        TextEditContextMenuParams {
            menu_id,
            item_id_prefix,
            position,
            transition_key: expected_epoch,
            can_cut,
            can_copy,
            can_paste,
            can_select_all,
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
                    this.paste_from_clipboard_impl(window, cx);
                });
            }),
            on_select_all: Rc::new(move |window, cx| {
                entity_select_all.update(cx, |this, cx| {
                    window.focus(this.focus_handle_ref(), cx);
                    this.select_all_text_impl(window, cx);
                });
            }),
            on_dismiss: Rc::new(move |_window, cx| {
                entity_dismiss.update(cx, |this, cx| {
                    this.dismiss_context_menu_if_epoch(expected_epoch, cx);
                });
            }),
        },
        cx,
    )
}

#[cfg(test)]
mod tests {
    use super::TextBuffer;

    #[test]
    fn word_boundaries_handle_ascii_spaces_newlines_and_cjk() {
        let buf = TextBuffer::new("hello   world\n你好世界", true);

        assert_eq!(
            buf.previous_word_start(buf.len()),
            "hello   world\n你好世".len()
        );
        assert_eq!(
            buf.previous_word_start("hello   world".len()),
            "hello   ".len()
        );
        assert_eq!(buf.previous_word_start("hello   ".len()), 0);
        assert_eq!(
            buf.previous_word_start("hello   wo".len()),
            "hello   ".len()
        );
        assert_eq!(
            buf.previous_word_start("hello   world\n".len()),
            "hello   ".len()
        );

        assert_eq!(buf.next_word_end(0), "hello".len());
        assert_eq!(buf.next_word_end("hello".len()), "hello   world".len());
        assert_eq!(buf.next_word_end("he".len()), "hello".len());
        assert_eq!(
            buf.next_word_end("hello   world".len()),
            "hello   world\n你".len()
        );
        assert_eq!(buf.next_word_end(buf.len()), buf.len());
    }

    #[test]
    fn line_and_word_deletions_support_undo_and_line_breaks() {
        let mut buf = TextBuffer::new("first line\nsecond word here", true);
        assert!(buf.delete_previous_word());
        assert_eq!(buf.text(), "first line\nsecond word ");

        assert!(buf.delete_to_beginning_of_line());
        assert_eq!(buf.text(), "first line\n");

        // Deleting to beginning of an empty line removes the preceding line break.
        assert!(buf.delete_to_beginning_of_line());
        assert_eq!(buf.text(), "first line");

        assert!(buf.undo());
        assert_eq!(buf.text(), "first line\n");
        buf.move_to(0);
        assert!(buf.delete_next_word());
        assert_eq!(buf.text(), " line\n");

        assert!(buf.delete_to_end_of_line());
        assert_eq!(buf.text(), "\n");

        // Deleting to end of an empty line removes the trailing line break.
        assert!(buf.delete_to_end_of_line());
        assert_eq!(buf.text(), "");
    }

    #[test]
    fn word_and_line_deletions_remove_active_selection_first() {
        let mut buf = TextBuffer::new("alpha beta gamma", false);
        buf.move_to(6);
        buf.select_to(10);
        assert!(buf.delete_previous_word());
        assert_eq!(buf.text(), "alpha  gamma");
        buf.move_to(0);
        buf.select_to(5);
        assert!(buf.delete_to_end_of_line());
        assert_eq!(buf.text(), "  gamma");
    }
}
