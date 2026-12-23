use std::cell::{Cell, RefCell};

use crate::blocks::BlockSnapshot;
use crate::frame::PublishedFrame;
use crate::ghostty::{BlockReader, BlockRef, CellWide, RawPalette, SnapshotRow};

/// One line coordinate in a unified selection space (frozen blocks followed by live rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SelectionPoint {
    pub line: usize,
    pub col: u16,
}

impl SelectionPoint {
    pub const fn new(line: usize, col: u16) -> Self {
        Self { line, col }
    }
}

/// Interactive terminal selection mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SelectionMode {
    #[default]
    Char,
    Word,
    Line,
    Block,
}

/// Inclusive selection range defined by drag anchor, active focus, and mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionRange {
    pub anchor: SelectionPoint,
    pub focus: SelectionPoint,
    pub mode: SelectionMode,
}

impl SelectionRange {
    pub const fn new(anchor: SelectionPoint, focus: SelectionPoint, mode: SelectionMode) -> Self {
        Self {
            anchor,
            focus,
            mode,
        }
    }

    pub fn ordered(self) -> (SelectionPoint, SelectionPoint) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    /// Inclusive column range `(start_col, end_col)` selected on `line`, if any.
    pub fn line_col_bounds(self, line: usize, cols: u16) -> Option<(u16, u16)> {
        if cols == 0 {
            return None;
        }

        let last_col = cols - 1;
        let (start, end) = self.ordered();

        if line < start.line || line > end.line {
            return None;
        }

        match self.mode {
            SelectionMode::Block => {
                let left = self.anchor.col.min(self.focus.col).min(last_col);
                let right = self.anchor.col.max(self.focus.col).min(last_col);

                Some((left, right))
            }
            SelectionMode::Line => Some((0, last_col)),
            SelectionMode::Char | SelectionMode::Word => {
                if start.line == end.line {
                    Some((start.col.min(last_col), end.col.min(last_col)))
                } else if line == start.line {
                    Some((start.col.min(last_col), last_col))
                } else if line == end.line {
                    Some((0, end.col.min(last_col)))
                } else {
                    Some((0, last_col))
                }
            }
        }
    }
}

/// One materialized line exposed by a `SelectionSurface` for selection operations.
#[derive(Clone, Debug)]
pub struct SelectionLine {
    pub cols: u16,
    pub wrapped: bool,
    pub cells: Vec<(String, CellWide)>,
}

impl SelectionLine {
    pub fn from_snapshot_row(row: &SnapshotRow, cols: u16) -> Self {
        let mut cells = vec![(String::new(), CellWide::Narrow); cols as usize];

        for cell in &row.cells {
            if let Some(slot) = cells.get_mut(cell.col as usize) {
                *slot = (cell.text.as_str().to_string(), cell.wide);
            }
        }

        Self {
            cols,
            wrapped: row.meta.wrapped,
            cells,
        }
    }

    /// Snaps a column at a double-width `SpacerTail` back to its leading cell.
    pub fn snap_start_col(&self, col: u16) -> u16 {
        let idx = (col as usize).min(self.cells.len().saturating_sub(1));

        if idx > 0 && self.cells[idx].1 == CellWide::SpacerTail {
            (idx - 1) as u16
        } else {
            idx as u16
        }
    }

    /// Snaps a column at a double-width `Wide` cell forward to include its `SpacerTail`.
    pub fn snap_end_col(&self, col: u16) -> u16 {
        let idx = (col as usize).min(self.cells.len().saturating_sub(1));

        if idx + 1 < self.cells.len()
            && self.cells[idx].1 == CellWide::Wide
            && self.cells[idx + 1].1 == CellWide::SpacerTail
        {
            (idx + 1) as u16
        } else {
            idx as u16
        }
    }

    /// Extracts text from inclusive column range `(start_col, end_col)`, skipping
    /// spacer placeholders and optionally trimming trailing spaces.
    pub fn slice_text(&self, start_col: u16, end_col: u16, trim_end: bool) -> String {
        if self.cells.is_empty() || start_col > end_col {
            return String::new();
        }

        let start = self.snap_start_col(start_col) as usize;
        let end = (end_col as usize).min(self.cells.len() - 1);

        let mut out = String::new();

        for (text, wide) in &self.cells[start..=end] {
            if matches!(wide, CellWide::SpacerTail | CellWide::SpacerHead) {
                continue;
            }

            if text.is_empty() {
                out.push(' ');
            } else {
                out.push_str(text);
            }
        }

        if trim_end {
            out.truncate(out.trim_end_matches(' ').len());
        }

        out
    }

    fn cell_class(&self, col: usize) -> CharClass {
        let Some((text, wide)) = self.cells.get(col) else {
            return CharClass::Space;
        };

        if *wide == CellWide::SpacerTail && col > 0 {
            return self.cell_class(col - 1);
        }

        let Some(first) = text.chars().next() else {
            return CharClass::Space;
        };

        if first.is_whitespace() {
            CharClass::Space
        } else if is_word_char(first) {
            CharClass::Word
        } else {
            CharClass::Punct
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Space,
    Word,
    Punct,
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | ':' | '~' | '@' | '+' | '%')
}

/// Abstract line surface spanning either a single live frame or frozen blocks + live viewport.
pub trait SelectionSurface {
    fn line_count(&self) -> usize;

    fn line(&self, index: usize) -> Option<SelectionLine>;

    /// Begins a scoped batch read so implementations may reuse block handles across
    /// sequential `line()` calls without pinning handles past the operation.
    fn begin_batch(&self) {}

    /// Ends a scoped batch read and releases any temporarily held block handles.
    fn end_batch(&self) {}
}

struct SurfaceBatchGuard<'a, S: SelectionSurface + ?Sized>(&'a S);

impl<'a, S: SelectionSurface + ?Sized> SurfaceBatchGuard<'a, S> {
    fn new(surface: &'a S) -> Self {
        surface.begin_batch();

        Self(surface)
    }
}

impl<S: SelectionSurface + ?Sized> Drop for SurfaceBatchGuard<'_, S> {
    fn drop(&mut self) {
        self.0.end_batch();
    }
}

impl SelectionSurface for PublishedFrame {
    fn line_count(&self) -> usize {
        self.rows_data.len()
    }

    fn line(&self, index: usize) -> Option<SelectionLine> {
        let row = self.rows_data.get(index)?;

        Some(SelectionLine::from_snapshot_row(row, self.cols))
    }
}

/// Live-only `BlockList` selection surface backed purely by `PublishedFrame` with zero
/// `BlockReader` / FFI access. Indices below `frozen_total_rows` return `None`.
pub struct LiveBlockSurface<'a> {
    frame: &'a PublishedFrame,
    frozen_total_rows: usize,
}

impl<'a> LiveBlockSurface<'a> {
    pub fn new(frame: &'a PublishedFrame, frozen_total_rows: usize) -> Self {
        Self {
            frame,
            frozen_total_rows,
        }
    }
}

impl SelectionSurface for LiveBlockSurface<'_> {
    fn line_count(&self) -> usize {
        self.frozen_total_rows + self.frame.live_block_row_count()
    }

    fn line(&self, index: usize) -> Option<SelectionLine> {
        let local_row = index.checked_sub(self.frozen_total_rows)?;
        let row = self.frame.live_block_row(local_row)?;

        Some(SelectionLine::from_snapshot_row(row, self.frame.cols))
    }
}

/// Returns whether expanding `point` with `mode` could touch a frozen block (requiring
/// `BlockReader::acquire` FFI) or scan more than `max_sync_rows` soft-wrapped rows.
pub fn selection_expand_needs_async(
    frame: &PublishedFrame,
    frozen_lines: usize,
    is_block_list: bool,
    point: SelectionPoint,
    mode: SelectionMode,
    max_sync_rows: usize,
) -> bool {
    if is_block_list {
        if point.line < frozen_lines {
            return true;
        }

        if mode != SelectionMode::Line {
            return false;
        }

        let total_live = frame.live_block_row_count();
        let local = point.line - frozen_lines;

        if local >= total_live {
            return false;
        }

        let mut start = local;

        while start > 0 {
            let Some(prev) = frame.live_block_row(start - 1) else {
                break;
            };

            if !prev.meta.wrapped {
                break;
            }

            start -= 1;

            if local - start + 1 > max_sync_rows {
                return true;
            }
        }

        // `expand_logical_line` checks `surface.line(start_line - 1)` when `start_line > 0`.
        // Reaching live row 0 while frozen rows precede it would cross into the last frozen block.
        if start == 0 && frozen_lines > 0 {
            return true;
        }

        let mut end = local;

        while end + 1 < total_live {
            let Some(curr) = frame.live_block_row(end) else {
                break;
            };

            if !curr.meta.wrapped {
                break;
            }

            end += 1;

            if end - start + 1 > max_sync_rows {
                return true;
            }
        }

        return false;
    }

    if mode != SelectionMode::Line {
        return false;
    }

    let total = frame.rows_data.len();

    if point.line >= total {
        return false;
    }

    let mut start = point.line;

    while start > 0 {
        if !frame.rows_data[start - 1].meta.wrapped {
            break;
        }

        start -= 1;

        if point.line - start + 1 > max_sync_rows {
            return true;
        }
    }

    let mut end = point.line;

    while end + 1 < total {
        if !frame.rows_data[end].meta.wrapped {
            break;
        }

        end += 1;

        if end - start + 1 > max_sync_rows {
            return true;
        }
    }

    false
}

/// Unified surface spanning every frozen block in `BlockSnapshot` followed by the
/// live `PublishedFrame`, reading frozen rows lock-free via `BlockReader` while acquiring
/// each frozen block's `BlockRef` at most once across sequential row reads.
pub struct UnifiedSurface<'a> {
    blocks: &'a BlockSnapshot,
    reader: &'a BlockReader,
    frame: &'a PublishedFrame,
    block_ends: Vec<usize>,
    frozen_total_rows: usize,
    palette: RawPalette,
    batch_depth: Cell<usize>,
    cached_block: RefCell<Option<(usize, BlockRef)>>,
}

impl<'a> UnifiedSurface<'a> {
    pub fn new(
        blocks: &'a BlockSnapshot,
        reader: &'a BlockReader,
        frame: &'a PublishedFrame,
    ) -> Self {
        let entries = blocks.entries();

        let mut block_ends = Vec::with_capacity(entries.len());
        let mut acc = 0usize;

        for entry in entries {
            acc += entry.rows;

            block_ends.push(acc);
        }

        Self {
            blocks,
            reader,
            frame,
            block_ends,
            frozen_total_rows: acc,
            palette: reader.palette(),
            batch_depth: Cell::new(0),
            cached_block: RefCell::new(None),
        }
    }

    pub fn frozen_line_count(&self) -> usize {
        self.frozen_total_rows
    }
}

impl SelectionSurface for UnifiedSurface<'_> {
    fn line_count(&self) -> usize {
        self.frozen_total_rows + self.frame.live_block_row_count()
    }

    fn begin_batch(&self) {
        self.batch_depth.set(self.batch_depth.get() + 1);
    }

    fn end_batch(&self) {
        let next = self.batch_depth.get().saturating_sub(1);

        self.batch_depth.set(next);

        if next == 0 {
            *self.cached_block.borrow_mut() = None;
        }
    }

    fn line(&self, index: usize) -> Option<SelectionLine> {
        if index >= self.frozen_total_rows {
            let local_row = index - self.frozen_total_rows;
            let row = self.frame.live_block_row(local_row)?;

            return Some(SelectionLine::from_snapshot_row(row, self.frame.cols));
        }

        let block_idx = self.block_ends.partition_point(|&end| end <= index);
        let entry = self.blocks.entries().get(block_idx)?;

        let block_start = block_idx
            .checked_sub(1)
            .and_then(|prev| self.block_ends.get(prev).copied())
            .unwrap_or(0);

        let local_row = index - block_start;

        if self.batch_depth.get() == 0 {
            let block_ref = self.reader.acquire(entry.handle)?;

            let snapshot = block_ref
                .read_row(local_row, &self.palette)
                .ok()
                .flatten()?;

            return Some(SelectionLine::from_snapshot_row(
                &snapshot,
                block_ref.cols(),
            ));
        }

        let mut cached = self.cached_block.borrow_mut();

        if cached.as_ref().is_none_or(|(idx, _)| *idx != block_idx) {
            // Release any previously held BlockRef before acquiring the next block.
            *cached = None;

            let block_ref = self.reader.acquire(entry.handle)?;

            *cached = Some((block_idx, block_ref));
        }

        let (_, block_ref) = cached.as_ref()?;

        let snapshot = block_ref
            .read_row(local_row, &self.palette)
            .ok()
            .flatten()?;

        Some(SelectionLine::from_snapshot_row(
            &snapshot,
            block_ref.cols(),
        ))
    }
}

/// Expands a double-click point to the surrounding word token on its row.
pub fn expand_word(surface: &impl SelectionSurface, point: SelectionPoint) -> SelectionRange {
    let _batch = SurfaceBatchGuard::new(surface);

    let Some(line) = surface.line(point.line) else {
        return SelectionRange::new(point, point, SelectionMode::Word);
    };

    if line.cells.is_empty() {
        return SelectionRange::new(point, point, SelectionMode::Word);
    }

    let snapped = line.snap_start_col(point.col) as usize;
    let target = line.cell_class(snapped);

    let mut start = snapped;
    let mut end = line.snap_end_col(point.col) as usize;

    while start > 0 && line.cell_class(start - 1) == target {
        start -= 1;
    }

    while end + 1 < line.cells.len() && line.cell_class(end + 1) == target {
        end += 1;
    }

    SelectionRange::new(
        SelectionPoint::new(point.line, line.snap_start_col(start as u16)),
        SelectionPoint::new(point.line, line.snap_end_col(end as u16)),
        SelectionMode::Word,
    )
}

/// Expands a triple-click point across all soft-wrapped rows of its logical line.
pub fn expand_logical_line(
    surface: &impl SelectionSurface,
    point: SelectionPoint,
) -> SelectionRange {
    let _batch = SurfaceBatchGuard::new(surface);
    let total = surface.line_count();

    if total == 0 || point.line >= total {
        return SelectionRange::new(point, point, SelectionMode::Line);
    }

    let mut start_line = point.line;

    while start_line > 0 {
        let Some(prev) = surface.line(start_line - 1) else {
            break;
        };

        if !prev.wrapped {
            break;
        }

        start_line -= 1;
    }

    let mut end_line = point.line;

    while end_line + 1 < total {
        let Some(curr) = surface.line(end_line) else {
            break;
        };

        if !curr.wrapped {
            break;
        }

        end_line += 1;
    }

    let last_col = surface
        .line(end_line)
        .map_or(0, |line| line.cols.saturating_sub(1));

    SelectionRange::new(
        SelectionPoint::new(start_line, 0),
        SelectionPoint::new(end_line, last_col),
        SelectionMode::Line,
    )
}

/// Extracts plain text for `range`, rejoining soft-wrapped rows for linear
/// selections and slicing exact columns for rectangular `Block` selections.
pub fn extract_selected_text(surface: &impl SelectionSurface, range: SelectionRange) -> String {
    let _batch = SurfaceBatchGuard::new(surface);
    let total = surface.line_count();

    if total == 0 {
        return String::new();
    }

    let (start, end) = range.ordered();
    let first_line = start.line.min(total - 1);
    let last_line = end.line.min(total - 1);

    let mut out = String::new();

    for line_idx in first_line..=last_line {
        let Some(line) = surface.line(line_idx) else {
            continue;
        };

        let Some((col_start, col_end)) = range.line_col_bounds(line_idx, line.cols) else {
            continue;
        };

        let is_last = line_idx == last_line;
        let join_next = range.mode != SelectionMode::Block && line.wrapped && !is_last;
        let trim_end = !join_next;

        out.push_str(&line.slice_text(col_start, col_end, trim_end));

        if !is_last && !join_next {
            out.push('\n');
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ghostty::{CellStyle, CellText, RowMeta, TerminalCell};

    struct TestSurface(Vec<SelectionLine>);

    impl SelectionSurface for TestSurface {
        fn line_count(&self) -> usize {
            self.0.len()
        }

        fn line(&self, index: usize) -> Option<SelectionLine> {
            self.0.get(index).cloned()
        }
    }

    fn make_row(text: &str, cols: u16, wrapped: bool) -> SelectionLine {
        let mut cells = Vec::new();
        let mut col = 0u16;

        for ch in text.chars() {
            let is_wide = !ch.is_ascii() && ch > '\u{2E7F}';

            cells.push(TerminalCell {
                col,
                text: CellText::from(ch),
                wide: if is_wide {
                    CellWide::Wide
                } else {
                    CellWide::Narrow
                },
                style: CellStyle::default(),
            });

            if is_wide {
                cells.push(TerminalCell {
                    col: col + 1,
                    text: CellText::default(),
                    wide: CellWide::SpacerTail,
                    style: CellStyle::default(),
                });

                col += 2;
            } else {
                col += 1;
            }
        }

        let snapshot = SnapshotRow {
            cells,
            meta: RowMeta {
                wrapped,
                ..RowMeta::default()
            },
            version: 1,
        };

        SelectionLine::from_snapshot_row(&snapshot, cols)
    }

    #[test]
    fn linear_selection_unwraps_soft_wraps_and_snaps_wide_chars() {
        let surface = TestSurface(vec![
            make_row("hello ", 6, true),
            make_row("世界!", 6, false),
            make_row("next", 6, false),
        ]);

        // Triple-click on row 1 selects both wrapped rows 0 and 1.
        let line_sel = expand_logical_line(&surface, SelectionPoint::new(1, 1));

        assert_eq!(line_sel.anchor, SelectionPoint::new(0, 0));
        assert_eq!(line_sel.focus, SelectionPoint::new(1, 5));
        assert_eq!(extract_selected_text(&surface, line_sel), "hello 世界!");

        // Selecting starting on the SpacerTail of '世' (col 1) snaps to col 0.
        let wide_single = SelectionRange::new(
            SelectionPoint::new(1, 1),
            SelectionPoint::new(1, 1),
            SelectionMode::Char,
        );

        assert_eq!(extract_selected_text(&surface, wide_single), "世");

        // Selecting cols 1..=2 covers both '世' (0..=1) and '界' (2..=3).
        let wide_pair = SelectionRange::new(
            SelectionPoint::new(1, 1),
            SelectionPoint::new(1, 2),
            SelectionMode::Char,
        );

        assert_eq!(extract_selected_text(&surface, wide_pair), "世界");
    }

    #[test]
    fn block_selection_slices_rectangular_columns() {
        let surface = TestSurface(vec![
            make_row("abcdef", 6, false),
            make_row("123456", 6, false),
            make_row("ABCDEF", 6, false),
        ]);

        let rect = SelectionRange::new(
            SelectionPoint::new(0, 1),
            SelectionPoint::new(2, 3),
            SelectionMode::Block,
        );

        assert_eq!(extract_selected_text(&surface, rect), "bcd\n234\nBCD");
    }

    #[test]
    fn word_selection_expands_identifier_tokens() {
        let surface = TestSurface(vec![make_row("foo src/main.rs:42 bar", 24, false)]);
        let range = expand_word(&surface, SelectionPoint::new(0, 8));

        assert_eq!(extract_selected_text(&surface, range), "src/main.rs:42");
    }

    #[test]
    fn selection_expand_needs_async_detects_soft_wrap_into_frozen_blocks_and_long_wraps() {
        use std::sync::Arc;

        use crate::TerminalPalette;
        use crate::frame::PublishedFrame;

        let row_with_wrap = |wrapped: bool| {
            Arc::new(SnapshotRow {
                cells: Vec::new(),
                meta: RowMeta {
                    wrapped,
                    ..RowMeta::default()
                },
                version: 1,
            })
        };

        let palette = TerminalPalette::default();

        // Live row 0 wraps into live row 1, which wraps into live row 2; row 3 starts a new line.
        let mut frame = PublishedFrame::empty(80, 4, &palette);

        frame.rows_data = vec![
            row_with_wrap(true),
            row_with_wrap(true),
            row_with_wrap(false),
            row_with_wrap(false),
        ];

        // In BlockList mode with 10 frozen rows, live rows are at indices 10..14.
        // Clicking live row 11 or 12 in Line mode walks back to live row 0 and would inspect
        // frozen row 9, so it must route to the background task.
        assert!(selection_expand_needs_async(
            &frame,
            10,
            true,
            SelectionPoint::new(11, 0),
            SelectionMode::Line,
            64,
        ));
        assert!(selection_expand_needs_async(
            &frame,
            10,
            true,
            SelectionPoint::new(12, 0),
            SelectionMode::Line,
            64,
        ));

        // Live row 13 is preceded by a hard break (row 12 is not wrapped), so it stays live-only.
        assert!(!selection_expand_needs_async(
            &frame,
            10,
            true,
            SelectionPoint::new(13, 0),
            SelectionMode::Line,
            64,
        ));

        // Word selection on any live row never walks across rows.
        assert!(!selection_expand_needs_async(
            &frame,
            10,
            true,
            SelectionPoint::new(10, 0),
            SelectionMode::Word,
            64,
        ));
        assert!(selection_expand_needs_async(
            &frame,
            10,
            true,
            SelectionPoint::new(9, 0),
            SelectionMode::Word,
            64,
        ));

        // Long wrapped logical line (> 64 rows) in standard viewport mode also routes off-thread.
        let mut long_rows = vec![row_with_wrap(true); 70];

        long_rows.push(row_with_wrap(false));

        let mut long_frame = PublishedFrame::empty(80, long_rows.len() as u16, &palette);

        long_frame.rows_data = long_rows;

        assert!(selection_expand_needs_async(
            &long_frame,
            0,
            false,
            SelectionPoint::new(35, 0),
            SelectionMode::Line,
            64,
        ));

        // `LiveBlockSurface` refuses frozen indices and reads live rows without FFI.
        let live_surface = LiveBlockSurface::new(&frame, 10);

        assert_eq!(live_surface.line_count(), 14);
        assert!(live_surface.line(9).is_none());
        assert!(live_surface.line(10).is_some());
    }
}
