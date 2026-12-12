use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Action, App, KeyBinding, KeyBindingContextPredicate, OperatingSystem, SharedString, TextRun,
    UnderlineStyle, actions, px,
};
use unicode_segmentation::UnicodeSegmentation;

pub const MAX_UNDO_HISTORY: usize = 128;

actions!(
    nmt_text_input,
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
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TextBufferSnapshot {
    content: String,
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
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    multiline: bool,
    undo_stack: VecDeque<EditSnapshot>,
    redo_stack: VecDeque<EditSnapshot>,
}

impl TextBuffer {
    pub fn new(initial: impl Into<String>, multiline: bool) -> Self {
        let content = sanitize_text(&initial.into(), multiline);
        let len = content.len();

        Self {
            content,
            selected_range: len..len,
            selection_reversed: false,
            marked_range: None,
            multiline,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn shared_text(&self) -> SharedString {
        SharedString::from(self.content.clone())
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
        let cleaned = sanitize_text(value.as_ref(), self.multiline);
        let end = cleaned.len();

        self.content = cleaned;
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;

        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    pub fn export_snapshot(&self) -> TextBufferSnapshot {
        TextBufferSnapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
            undo_stack: self.undo_stack.clone(),
            redo_stack: self.redo_stack.clone(),
        }
    }

    pub fn restore_snapshot(&mut self, snapshot: TextBufferSnapshot) {
        let content = sanitize_text(&snapshot.content, self.multiline);
        let len = content.len();
        let start = clamp_char_boundary(&content, snapshot.selected_range.start.min(len));
        let end = clamp_char_boundary(&content, snapshot.selected_range.end.min(len));

        self.content = content;
        self.selected_range = start.min(end)..start.max(end);
        self.selection_reversed = snapshot.selection_reversed;
        self.marked_range = None;
        self.undo_stack = snapshot.undo_stack;
        self.redo_stack = snapshot.redo_stack;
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

        true
    }

    pub fn move_to(&mut self, offset: usize) {
        let clamped = clamp_char_boundary(&self.content, offset);

        self.selected_range = clamped..clamped;
        self.selection_reversed = false;
    }

    pub fn select_to(&mut self, offset: usize) {
        let clamped = clamp_char_boundary(&self.content, offset);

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
        let clamped = clamp_char_boundary(&self.content, offset);

        for (start, word) in self.content.split_word_bound_indices() {
            let end = start + word.len();

            if clamped >= start && clamped <= end {
                self.selected_range = start..end;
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
        let clamped = clamp_char_boundary(&self.content, offset);

        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < clamped).then_some(idx))
            .unwrap_or(0)
    }

    pub fn next_boundary(&self, offset: usize) -> usize {
        let clamped = clamp_char_boundary(&self.content, offset);

        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > clamped).then_some(idx))
            .unwrap_or(self.content.len())
    }

    pub fn line_start_offset(&self, offset: usize) -> usize {
        let clamped = clamp_char_boundary(&self.content, offset);

        self.content[..clamped].rfind('\n').map_or(0, |idx| idx + 1)
    }

    pub fn line_end_offset(&self, offset: usize) -> usize {
        let clamped = clamp_char_boundary(&self.content, offset);

        self.content[clamped..]
            .find('\n')
            .map_or(self.content.len(), |rel| clamped + rel)
    }

    pub fn previous_word_start(&self, offset: usize) -> usize {
        let clamped = clamp_char_boundary(&self.content, offset);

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
        let clamped = clamp_char_boundary(&self.content, offset);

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
        let clamped = clamp_char_boundary(&self.content, offset);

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
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    pub fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    pub fn text_length_utf16(&self) -> usize {
        self.content.encode_utf16().count()
    }

    pub fn set_selected_range_utf16(&mut self, range_utf16: Range<usize>) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
    }

    pub fn unmark(&mut self) {
        self.marked_range = None;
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

        let start = clamp_char_boundary(&self.content, range.start);
        let end = clamp_char_boundary(&self.content, range.end).max(start);

        if self.marked_range.is_none() && start == end && cleaned.is_empty() {
            return false;
        }

        self.push_undo_snapshot();
        self.content.replace_range(start..end, &cleaned);

        let cursor = start + cleaned.len();

        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;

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

        let start = clamp_char_boundary(&self.content, range.start);
        let end = clamp_char_boundary(&self.content, range.end).max(start);

        if self.marked_range.is_none() {
            self.push_undo_snapshot();
        }

        self.content.replace_range(start..end, &cleaned);

        if cleaned.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(start..start + cleaned.len());
        }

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
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        }
    }

    fn apply_snapshot(&mut self, snapshot: EditSnapshot) {
        self.content = snapshot.content;
        self.selected_range = snapshot.selected_range;
        self.selection_reversed = snapshot.selection_reversed;
        self.marked_range = None;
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
    let ctx = KeyBindingContextPredicate::parse("NmtTextInput")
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

fn sanitize_text(raw: &str, multiline: bool) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");

    if multiline {
        normalized
    } else {
        normalized.replace('\n', " ")
    }
}

fn clamp_char_boundary(text: &str, offset: usize) -> usize {
    let mut index = offset.min(text.len());

    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }

    index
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
