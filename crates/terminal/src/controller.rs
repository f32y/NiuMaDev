use std::sync::Arc;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::profiles::TargetPlatform;
use crate::viewport::HoveredLink;
use crate::{
    BlockReader, BlockSnapshot, MouseAction, MouseButton, MouseEventInput, PublishedFrame,
    SearchCache, SearchMatch, SearchMatchLocation, SearchOptions, SelectionMode, SelectionPoint,
    SelectionRange, SelectionSurface, TerminalKey, TerminalModes, TerminalModifiers,
    expand_logical_line, expand_word,
};

type RowSearchMatches = SmallVec<[(u16, u16, usize); 2]>;

/// Row-indexed search match spans `(start_col, end_col, match_index)` hiding internal hash-map
/// and small-vector storage details from UI consumers.
#[derive(Clone, Debug, Default)]
pub struct SearchMatchIndex(FxHashMap<SearchMatchLocation, RowSearchMatches>);

impl SearchMatchIndex {
    /// Returns all `(start_col, end_col, match_index)` spans recorded for `location`.
    pub fn matches_for(&self, location: &SearchMatchLocation) -> &[(u16, u16, usize)] {
        self.0.get(location).map_or(&[], SmallVec::as_slice)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn insert(
        &mut self,
        location: SearchMatchLocation,
        start_col: u16,
        end_col: u16,
        match_index: usize,
    ) {
        self.0
            .entry(location)
            .or_default()
            .push((start_col, end_col, match_index));
    }
}

/// Builds a row-indexed [`SearchMatchIndex`] from a flat search match list (safe to run off-thread).
pub fn build_search_match_index(matches: &[SearchMatch]) -> SearchMatchIndex {
    let mut index = SearchMatchIndex::default();

    for (match_idx, item) in matches.iter().enumerate() {
        index.insert(item.location, item.start_col, item.end_col, match_idx);
    }

    index
}

const EDGE_AUTOSCROLL_MARGIN_PX: f32 = 24.0;

/// Guard classification for a `KeyDownEvent` before encoding to the PTY.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyGuardDecision {
    /// Ignore keydown because the platform will deliver character input through IME/AltGr.
    IgnoreForCharacterInput,
    /// Do not consume system window menu/close chords (`Alt+F4`, `Alt+Space` on Windows).
    PassThroughToSystem,
    /// Smart `Ctrl+C`: copy active selection and clear it instead of interrupting the foreground job.
    SmartCopyAndClearSelection,
    /// Forward key press to `libghostty-vt` key encoder.
    EncodeToPty,
}

/// Direction and line velocity for edge auto-scrolling while dragging a selection.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AutoScrollDir {
    None,
    Up(f32),
    Down(f32),
}

/// Result of routing a mouse wheel gesture in the terminal viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WheelOutcome {
    None,
    MouseReport(Vec<MouseEventInput>),
    AltScreenArrows(Vec<u8>),
    ScrollLines(isize),
}

/// Active pointer-drag state for terminal text selection.
#[derive(Clone, Copy, Debug)]
pub struct SelectionDragState {
    pub active: bool,
    pub mode: SelectionMode,
    pub anchor: SelectionPoint,
    pub anchor_range: SelectionRange,
    pub last_point: Option<SelectionPoint>,
}

impl Default for SelectionDragState {
    fn default() -> Self {
        let origin = SelectionPoint::new(0, 0);

        Self {
            active: false,
            mode: SelectionMode::Char,
            anchor: origin,
            anchor_range: SelectionRange::new(origin, origin, SelectionMode::Char),
            last_point: None,
        }
    }
}

/// Interactive floating find-bar state.
#[derive(Clone, Debug, Default)]
pub struct FindState {
    pub open: bool,
    pub query: String,
    pub options: SearchOptions,
    pub matches: Vec<SearchMatch>,
    pub match_index: Arc<SearchMatchIndex>,
    pub active_index: Option<usize>,
    pub dirty: bool,
}

impl FindState {
    pub fn active_match(&self) -> Option<SearchMatch> {
        let idx = self.active_index?;

        self.matches.get(idx).copied()
    }
}

/// Pure GPUI-free interaction controller for `TerminalPane`.
/// Holds selection, link hover, active command-block pill state, find matches,
/// pressed-key tracking, and wheel routing so all core UX rules can be unit-tested without a window.
#[derive(Default)]
pub struct PaneController {
    pub selection: Option<SelectionRange>,
    pub drag: SelectionDragState,
    pub hovered_link: Option<HoveredLink>,
    pub last_link_probe: Option<(SelectionPoint, Option<u64>, u64)>,
    pub active_block_id: Option<u64>,
    pub find: FindState,
    pub search_cache: SearchCache,
    pressed_keys: SmallVec<[TerminalKey; 8]>,
    wheel_remainder: f32,
}

impl PaneController {
    /// Classifies a keyboard down event applying platform-specific system, IME, and smart-copy
    /// guards. Smart `Ctrl+C` selection copy applies only on Windows and Linux; on macOS, `Cmd+C`
    /// copies and `Ctrl+C` always sends `SIGINT` to the PTY.
    pub fn classify_key_down(
        &self,
        key: TerminalKey,
        mods: TerminalModifiers,
        prefer_character_input: bool,
        platform: TargetPlatform,
    ) -> KeyGuardDecision {
        if prefer_character_input {
            return KeyGuardDecision::IgnoreForCharacterInput;
        }

        if platform == TargetPlatform::Windows
            && mods.contains(TerminalModifiers::ALT)
            && !mods.contains(TerminalModifiers::CTRL)
            && !mods.contains(TerminalModifiers::SUPER)
            && matches!(key, TerminalKey::F4 | TerminalKey::Space)
        {
            return KeyGuardDecision::PassThroughToSystem;
        }

        if platform != TargetPlatform::MacOs
            && key == TerminalKey::C
            && mods.contains(TerminalModifiers::CTRL)
            && !mods.contains(TerminalModifiers::ALT)
            && !mods.contains(TerminalModifiers::SUPER)
            && !mods.contains(TerminalModifiers::SHIFT)
            && self.selection.is_some()
        {
            return KeyGuardDecision::SmartCopyAndClearSelection;
        }

        KeyGuardDecision::EncodeToPty
    }

    pub fn record_key_press(&mut self, key: TerminalKey) {
        if key != TerminalKey::Unidentified && !self.pressed_keys.contains(&key) {
            self.pressed_keys.push(key);
        }
    }

    /// Removes `key` from the pressed set, returning `true` only if a matching press
    /// was recorded while focused (avoids stray Kitty `RELEASE` events after blur).
    pub fn take_key_release(&mut self, key: TerminalKey) -> bool {
        if let Some(ix) = self.pressed_keys.iter().position(|k| *k == key) {
            self.pressed_keys.swap_remove(ix);

            true
        } else {
            false
        }
    }

    pub fn clear_pressed_keys(&mut self) {
        self.pressed_keys.clear();
    }

    #[cfg(test)]
    pub fn pressed_key_count(&self) -> usize {
        self.pressed_keys.len()
    }

    /// Starts a single-click character or block selection without acquiring any `SelectionSurface`.
    pub fn start_simple_selection(&mut self, point: SelectionPoint, alt_held: bool) {
        let mode = if alt_held {
            SelectionMode::Block
        } else {
            SelectionMode::Char
        };

        let range = SelectionRange::new(point, point, mode);

        self.drag = SelectionDragState {
            active: true,
            mode,
            anchor: range.anchor,
            anchor_range: range,
            last_point: Some(point),
        };

        self.selection = None;
    }

    /// Initializes a Word or Line selection immediately before off-thread expansion completes.
    pub fn start_pending_expanded_selection(&mut self, point: SelectionPoint, mode: SelectionMode) {
        let range = SelectionRange::new(point, point, mode);

        self.drag = SelectionDragState {
            active: true,
            mode,
            anchor: range.anchor,
            anchor_range: range,
            last_point: Some(point),
        };

        self.selection = Some(range);
    }

    /// Applies an off-thread expanded Word/Line anchor range if it still matches the current selection mode.
    pub fn apply_expanded_selection_start(&mut self, range: SelectionRange) {
        if self.drag.mode != range.mode {
            return;
        }

        self.drag.anchor = range.anchor;
        self.drag.anchor_range = range;
        self.selection = Some(range);
    }

    /// Applies an off-thread expanded Word/Line drag focus range.
    pub fn apply_expanded_selection_drag(
        &mut self,
        point: SelectionPoint,
        focus_expanded: SelectionRange,
    ) {
        if !self.drag.active || self.drag.mode != focus_expanded.mode {
            return;
        }

        let anchor_range = self.drag.anchor_range;

        let range = if point >= self.drag.anchor {
            SelectionRange::new(anchor_range.anchor, focus_expanded.focus, self.drag.mode)
        } else {
            SelectionRange::new(anchor_range.focus, focus_expanded.anchor, self.drag.mode)
        };

        self.selection = Some(range);
    }

    /// Starts a pointer selection: 1 click = Char (or Alt = Block), 2 = Word, 3+ = Logical Line.
    pub fn start_selection(
        &mut self,
        surface: &impl SelectionSurface,
        point: SelectionPoint,
        click_count: usize,
        alt_held: bool,
    ) {
        let (range, mode) = if click_count >= 3 {
            (expand_logical_line(surface, point), SelectionMode::Line)
        } else if click_count == 2 {
            (expand_word(surface, point), SelectionMode::Word)
        } else {
            let mode = if alt_held {
                SelectionMode::Block
            } else {
                SelectionMode::Char
            };

            (SelectionRange::new(point, point, mode), mode)
        };

        self.drag = SelectionDragState {
            active: true,
            mode,
            anchor: range.anchor,
            anchor_range: range,
            last_point: Some(point),
        };

        // Single click delays visual highlight until pointer moves, whereas
        // multi-click immediately highlights the word or logical line.
        if click_count >= 2 {
            self.selection = Some(range);
        } else {
            self.selection = None;
        }
    }

    /// Updates character or block drag selection without acquiring a `SelectionSurface`.
    pub fn update_simple_selection_drag(&mut self, point: SelectionPoint) {
        if !self.drag.active
            || !matches!(self.drag.mode, SelectionMode::Char | SelectionMode::Block)
            || self.drag.last_point == Some(point)
        {
            return;
        }

        self.drag.last_point = Some(point);
        self.selection = Some(SelectionRange::new(self.drag.anchor, point, self.drag.mode));
    }

    pub fn update_selection_drag(
        &mut self,
        surface: &impl SelectionSurface,
        point: SelectionPoint,
    ) {
        if !self.drag.active || self.drag.last_point == Some(point) {
            return;
        }

        self.drag.last_point = Some(point);

        let range = match self.drag.mode {
            SelectionMode::Word => {
                let anchor_word = self.drag.anchor_range;
                let focus_word = expand_word(surface, point);

                if point >= self.drag.anchor {
                    SelectionRange::new(anchor_word.anchor, focus_word.focus, SelectionMode::Word)
                } else {
                    SelectionRange::new(anchor_word.focus, focus_word.anchor, SelectionMode::Word)
                }
            }
            SelectionMode::Line => {
                let anchor_line = self.drag.anchor_range;
                let focus_line = expand_logical_line(surface, point);

                if point >= self.drag.anchor {
                    SelectionRange::new(anchor_line.anchor, focus_line.focus, SelectionMode::Line)
                } else {
                    SelectionRange::new(anchor_line.focus, focus_line.anchor, SelectionMode::Line)
                }
            }
            SelectionMode::Char | SelectionMode::Block => {
                SelectionRange::new(self.drag.anchor, point, self.drag.mode)
            }
        };

        self.selection = Some(range);
    }

    pub fn finish_selection_drag(&mut self) {
        self.drag.active = false;
        self.drag.last_point = None;
    }

    pub fn select_all(&mut self, surface: &impl SelectionSurface) {
        let total = surface.line_count();

        if total == 0 {
            self.selection = None;

            return;
        }

        let last_line = total - 1;

        let last_col = surface
            .line(last_line)
            .map_or(0, |line| line.cols.saturating_sub(1));

        self.select_all_lines(total, last_col);
    }

    /// Selects every line using precomputed dimensions without reading any frozen block rows.
    pub fn select_all_lines(&mut self, total_lines: usize, last_col: u16) {
        if total_lines == 0 {
            self.selection = None;

            return;
        }

        self.selection = Some(SelectionRange::new(
            SelectionPoint::new(0, 0),
            SelectionPoint::new(total_lines - 1, last_col),
            SelectionMode::Line,
        ));
    }

    pub fn clear_selection(&mut self) -> bool {
        self.drag.active = false;

        self.selection.take().is_some()
    }

    /// Toggles the command-block quick-action bar on single click: clicking the active block
    /// hides it, clicking another frozen block switches to it (hiding the previous one),
    /// and clicking the live block or empty area hides it.
    pub fn toggle_active_block(&mut self, clicked: Option<u64>) -> bool {
        let next = match (self.active_block_id, clicked) {
            (Some(active), Some(target)) if active == target => None,
            (_, target) => target,
        };

        if self.active_block_id != next {
            self.active_block_id = next;

            true
        } else {
            false
        }
    }

    /// Computes edge auto-scroll velocity while dragging above or below the viewport.
    pub fn drag_auto_scroll(&self, pointer_y: f32, top_y: f32, bottom_y: f32) -> AutoScrollDir {
        if !self.drag.active || bottom_y <= top_y {
            return AutoScrollDir::None;
        }

        if pointer_y < top_y + EDGE_AUTOSCROLL_MARGIN_PX {
            let overflow = (top_y + EDGE_AUTOSCROLL_MARGIN_PX - pointer_y).max(1.0);

            AutoScrollDir::Up((overflow / 16.0).clamp(1.0, 6.0))
        } else if pointer_y > bottom_y - EDGE_AUTOSCROLL_MARGIN_PX {
            let overflow = (pointer_y - (bottom_y - EDGE_AUTOSCROLL_MARGIN_PX)).max(1.0);

            AutoScrollDir::Down((overflow / 16.0).clamp(1.0, 6.0))
        } else {
            AutoScrollDir::None
        }
    }

    /// Returns true when pointer events should be reported to the PTY application.
    /// Holding `Shift` overrides mouse reporting so the user can always select locally.
    pub fn should_report_mouse(modes: TerminalModes, shift_held: bool) -> bool {
        !shift_held && modes.mouse_reporting_active()
    }

    /// Routes a vertical scroll wheel delta (`> 0` scrolls up toward history, `< 0` scrolls down).
    #[allow(clippy::too_many_arguments)]
    pub fn route_wheel(
        &mut self,
        delta_lines: f32,
        frame: &PublishedFrame,
        col: u16,
        row: u16,
        cell_width: u16,
        cell_height: u16,
        modifiers: TerminalModifiers,
        shift_held: bool,
    ) -> WheelOutcome {
        self.wheel_remainder += delta_lines;

        let whole = self.wheel_remainder.trunc() as isize;

        if whole == 0 {
            return WheelOutcome::None;
        }

        self.wheel_remainder -= whole as f32;

        let steps = whole.unsigned_abs().min(8);
        let scrolling_up = whole > 0;

        if Self::should_report_mouse(frame.modes, shift_held) {
            let button = if scrolling_up {
                MouseButton::WheelUp
            } else {
                MouseButton::WheelDown
            };

            let events = (0..steps)
                .map(|_| MouseEventInput {
                    action: MouseAction::Press,
                    button: Some(button),
                    modifiers,
                    col,
                    row,
                    cols: frame.cols,
                    rows: frame.rows,
                    cell_width,
                    cell_height,
                })
                .collect();

            return WheelOutcome::MouseReport(events);
        }

        // In alternate screen without mouse tracking (e.g. `less` or `man`),
        // translate vertical wheel ticks into Up/Down arrow sequences.
        if frame.alt_screen {
            let seq: &[u8] = match (
                scrolling_up,
                frame.modes.contains(TerminalModes::APP_CURSOR),
            ) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };

            let mut bytes = Vec::with_capacity(seq.len() * steps);

            for _ in 0..steps {
                bytes.extend_from_slice(seq);
            }

            return WheelOutcome::AltScreenArrows(bytes);
        }

        WheelOutcome::ScrollLines(whole)
    }

    pub fn open_find(&mut self) {
        self.find.open = true;
        self.find.dirty = true;
    }

    pub fn close_find(&mut self) {
        self.find.open = false;

        self.find.matches.clear();

        self.find.match_index = Arc::default();

        self.find.active_index = None;
        self.find.dirty = false;
    }

    pub fn set_find_query(&mut self, query: String) {
        if self.find.query != query {
            self.find.query = query;
            self.find.dirty = true;
        }
    }

    pub fn toggle_find_case(&mut self) {
        self.find.options.case_sensitive = !self.find.options.case_sensitive;
        self.find.dirty = true;
    }

    pub fn mark_find_dirty(&mut self) {
        if self.find.open && !self.find.query.is_empty() {
            self.find.dirty = true;
        }
    }

    /// Applies precomputed search matches and their row index (computed off the UI thread) to the
    /// find bar state, preserving the previously active match when still present.
    pub fn apply_find_results(
        &mut self,
        matches: Vec<SearchMatch>,
        match_index: Arc<SearchMatchIndex>,
    ) {
        if !self.find.open {
            return;
        }

        let prev_active = self.find.active_match();

        self.find.matches = matches;
        self.find.match_index = match_index;
        self.find.dirty = false;

        if self.find.matches.is_empty() {
            self.find.active_index = None;
        } else if let Some(prev) = prev_active
            && let Some(pos) = self.find.matches.iter().position(|item| *item == prev)
        {
            self.find.active_index = Some(pos);
        } else {
            // Focus the bottom-most (most recent) match first.
            self.find.active_index = Some(self.find.matches.len() - 1);
        }
    }

    /// Re-runs the cached cross-block + live viewport search when the find bar is open.
    pub fn refresh_find(
        &mut self,
        blocks: &BlockSnapshot,
        reader: &BlockReader,
        frame: &PublishedFrame,
    ) {
        if !self.find.open {
            return;
        }

        if self.find.query.is_empty() {
            self.find.matches.clear();

            self.find.match_index = Arc::default();

            self.find.active_index = None;
            self.find.dirty = false;

            return;
        }

        let matches =
            self.search_cache
                .search(&self.find.query, self.find.options, blocks, reader, frame);

        let index = Arc::new(build_search_match_index(&matches));

        self.apply_find_results(matches, index);
    }

    pub fn find_next(&mut self) -> Option<SearchMatch> {
        let len = self.find.matches.len();

        if len == 0 {
            return None;
        }

        let next = match self.find.active_index {
            Some(idx) => (idx + 1) % len,
            None => 0,
        };

        self.find.active_index = Some(next);

        self.find.matches.get(next).copied()
    }

    pub fn find_prev(&mut self) -> Option<SearchMatch> {
        let len = self.find.matches.len();

        if len == 0 {
            return None;
        }

        let prev = match self.find.active_index {
            Some(0) | None => len - 1,
            Some(idx) => idx - 1,
        };

        self.find.active_index = Some(prev);

        self.find.matches.get(prev).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CellStyle, CellText, CellWide, RowMeta, SelectionLine, SnapshotRow, TerminalCell,
        TerminalPalette, extract_selected_text,
    };

    struct VecSurface(Vec<SelectionLine>);

    impl SelectionSurface for VecSurface {
        fn line_count(&self) -> usize {
            self.0.len()
        }

        fn line(&self, index: usize) -> Option<SelectionLine> {
            self.0.get(index).cloned()
        }
    }

    fn line_from_str(text: &str, wrapped: bool) -> SelectionLine {
        let cells: Vec<TerminalCell> = text
            .chars()
            .enumerate()
            .map(|(col, ch)| TerminalCell {
                col: col as u16,
                text: CellText::from(ch),
                wide: CellWide::Narrow,
                style: CellStyle::default(),
            })
            .collect();

        let row = SnapshotRow {
            cells,
            meta: RowMeta {
                wrapped,
                ..RowMeta::default()
            },
            version: 1,
        };

        SelectionLine::from_snapshot_row(&row, text.chars().count().max(1) as u16)
    }

    #[test]
    fn key_down_guards_block_ime_duplication_pass_windows_system_chords_and_smart_copy() {
        let mut ctrl = PaneController::default();

        assert_eq!(
            ctrl.classify_key_down(
                TerminalKey::A,
                TerminalModifiers::empty(),
                true,
                TargetPlatform::Windows,
            ),
            KeyGuardDecision::IgnoreForCharacterInput
        );

        assert_eq!(
            ctrl.classify_key_down(
                TerminalKey::F4,
                TerminalModifiers::ALT,
                false,
                TargetPlatform::Windows,
            ),
            KeyGuardDecision::PassThroughToSystem
        );

        assert_eq!(
            ctrl.classify_key_down(
                TerminalKey::Space,
                TerminalModifiers::ALT,
                false,
                TargetPlatform::Windows,
            ),
            KeyGuardDecision::PassThroughToSystem
        );

        // Without selection, Ctrl+C goes straight to PTY as SIGINT.
        assert_eq!(
            ctrl.classify_key_down(
                TerminalKey::C,
                TerminalModifiers::CTRL,
                false,
                TargetPlatform::Windows,
            ),
            KeyGuardDecision::EncodeToPty
        );

        // With an active selection, Ctrl+C copies and clears selection on Windows and Linux,
        // while macOS keeps Ctrl+C as SIGINT (Cmd+C handles copy).
        ctrl.selection = Some(SelectionRange::new(
            SelectionPoint::new(0, 0),
            SelectionPoint::new(0, 3),
            SelectionMode::Char,
        ));

        assert_eq!(
            ctrl.classify_key_down(
                TerminalKey::C,
                TerminalModifiers::CTRL,
                false,
                TargetPlatform::Windows,
            ),
            KeyGuardDecision::SmartCopyAndClearSelection
        );

        assert_eq!(
            ctrl.classify_key_down(
                TerminalKey::C,
                TerminalModifiers::CTRL,
                false,
                TargetPlatform::Linux,
            ),
            KeyGuardDecision::SmartCopyAndClearSelection
        );

        assert_eq!(
            ctrl.classify_key_down(
                TerminalKey::C,
                TerminalModifiers::CTRL,
                false,
                TargetPlatform::MacOs,
            ),
            KeyGuardDecision::EncodeToPty
        );
    }

    #[test]
    fn selection_modes_handle_drag_word_line_and_alt_block() {
        let surface = VecSurface(vec![
            line_from_str("hello world", false),
            line_from_str("12345 67890", false),
        ]);

        let mut ctrl = PaneController::default();

        // Double click selects word immediately.
        ctrl.start_selection(&surface, SelectionPoint::new(0, 7), 2, false);

        assert_eq!(
            extract_selected_text(&surface, ctrl.selection.unwrap()),
            "world"
        );

        // Alt + drag selects a vertical column rectangle.
        ctrl.start_selection(&surface, SelectionPoint::new(0, 1), 1, true);
        ctrl.update_selection_drag(&surface, SelectionPoint::new(1, 3));

        assert_eq!(
            extract_selected_text(&surface, ctrl.selection.unwrap()),
            "ell\n234"
        );

        // Triple click selects whole logical line.
        ctrl.start_selection(&surface, SelectionPoint::new(1, 2), 3, false);

        assert_eq!(
            extract_selected_text(&surface, ctrl.selection.unwrap()),
            "12345 67890"
        );
    }

    #[test]
    fn wheel_routing_respects_mouse_tracking_shift_override_and_alt_screen() {
        let mut ctrl = PaneController::default();
        let mut frame = PublishedFrame::empty(80, 24, &TerminalPalette::default());

        // Primary screen scrolls local scrollback.
        assert_eq!(
            ctrl.route_wheel(3.0, &frame, 5, 5, 8, 16, TerminalModifiers::empty(), false),
            WheelOutcome::ScrollLines(3)
        );

        // Alt screen without mouse tracking converts wheel to Up/Down arrows.
        frame.alt_screen = true;

        frame.modes.insert(TerminalModes::APP_CURSOR);

        assert_eq!(
            ctrl.route_wheel(2.0, &frame, 5, 5, 8, 16, TerminalModifiers::empty(), false),
            WheelOutcome::AltScreenArrows(b"\x1bOA\x1bOA".to_vec())
        );

        // Mouse tracking routes wheel as mouse button 4/5 unless Shift is held.
        frame.modes.insert(TerminalModes::MOUSE_REPORT_CLICK);

        let reported =
            ctrl.route_wheel(-1.0, &frame, 5, 5, 8, 16, TerminalModifiers::empty(), false);

        assert!(matches!(reported, WheelOutcome::MouseReport(ref evs) if evs.len() == 1));

        // Shift bypasses mouse reporting.
        assert!(matches!(
            ctrl.route_wheel(1.0, &frame, 5, 5, 8, 16, TerminalModifiers::SHIFT, true),
            WheelOutcome::AltScreenArrows(_)
        ));
    }

    #[test]
    fn blur_clears_pressed_keys_preventing_stray_releases() {
        let mut ctrl = PaneController::default();

        ctrl.record_key_press(TerminalKey::A);

        assert_eq!(ctrl.pressed_key_count(), 1);

        ctrl.clear_pressed_keys();

        assert!(!ctrl.take_key_release(TerminalKey::A));
    }

    #[test]
    fn active_block_toggles_on_click_and_switches_or_hides_on_other_blocks() {
        let mut ctrl = PaneController::default();

        assert_eq!(ctrl.active_block_id, None);

        // First click shows the clicked block's action bar.
        assert!(ctrl.toggle_active_block(Some(10)));
        assert_eq!(ctrl.active_block_id, Some(10));

        // Second click on the same block hides it.
        assert!(ctrl.toggle_active_block(Some(10)));
        assert_eq!(ctrl.active_block_id, None);

        // Clicking a different frozen block hides the previous bar and shows the new one.
        assert!(ctrl.toggle_active_block(Some(10)));
        assert!(ctrl.toggle_active_block(Some(20)));
        assert_eq!(ctrl.active_block_id, Some(20));

        // Clicking the live block or empty space hides the active bar.
        assert!(ctrl.toggle_active_block(None));
        assert_eq!(ctrl.active_block_id, None);
        assert!(!ctrl.toggle_active_block(None));
    }
}
