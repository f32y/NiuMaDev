//! Cross-paragraph and cross-code-block transcript selection model, `SelectableTextElement`,
//! smart link/file path detection, and document-level text extraction.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::mem;
use std::ops::{ControlFlow, Range};
use std::panic::Location;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, ContentMask, Corners, CursorStyle, Element, ElementId, GlobalElementId,
    HighlightStyle, Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, Pixels, Point,
    ShapedLine, SharedString, Size, StyledText, TextLayout, Window, fill, point, px,
};
use nmd_base::path::{
    parse_file_uri_to_local_path, starts_with_ignore_ascii_case, strip_windows_drive_leading_slash,
};
use nmd_protocol::chat::NoticeType;
use nmd_ui::{AnimatedDisclosureSet, DisclosureMountSnapshot};
use rustc_hash::FxHashMap;

use crate::chat_find::{FindSegmentKey, RowFindHighlights};
use crate::grouper::{PreparedRow, WorkStep};
use crate::markdown::{
    INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS, ListItemBlock, MarkdownBlock,
    blockquote_child_block_idx, build_streaming_code_tail_preview, footnote_child_block_idx,
    list_item_child_block_idx,
};
use crate::stream_fade::{
    StreamFadeConfig, StreamFadeSegmentKey, StreamFadeSpec, apply_stream_fade_to_highlights,
};
use crate::work_group::{format_command_output_display, format_tool_input_display};

const MAX_DETECTION_CANDIDATE_CHARS: usize = 512;

/// Row-span threshold above which full transcript selection extraction runs off the UI thread.
pub const ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD: usize = 64;

/// Maximum bounded prefix scanned for smart URL/email/path target detection.
pub const MAX_SELECTION_TARGET_SCAN_CHARS: usize = MAX_DETECTION_CANDIDATE_CHARS + 16;

const SHELL_CODE_LANGUAGES: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "shell",
    "shellsession",
    "console",
    "terminal",
    "fish",
    "powershell",
    "pwsh",
    "ps1",
    "cmd",
    "bat",
    "dos",
];

/// Returns `true` when a Markdown fenced code block language tag represents a shell command.
pub fn is_shell_code_language(lang: &str) -> bool {
    let trimmed = lang.trim();

    SHELL_CODE_LANGUAGES
        .iter()
        .any(|candidate| trimmed.eq_ignore_ascii_case(candidate))
}

/// Unique logical identity for one selectable text block inside a transcript row.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TextSegmentId {
    pub row_key: SharedString,
    pub segment_index: u32,
}

/// Logical document coordinate inside the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionPoint {
    pub row_key: SharedString,
    pub row_index: usize,
    pub segment_index: u32,
    pub byte_offset: usize,
}

impl SelectionPoint {
    fn sort_key(&self) -> (usize, u32, usize) {
        (self.row_index, self.segment_index, self.byte_offset)
    }
}

/// Active document selection spanning one or more segments and rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptSelection {
    pub anchor: SelectionPoint,
    pub focus: SelectionPoint,
}

impl TranscriptSelection {
    pub fn ordered(&self) -> (&SelectionPoint, &SelectionPoint) {
        if self.anchor.sort_key() <= self.focus.sort_key() {
            (&self.anchor, &self.focus)
        } else {
            (&self.focus, &self.anchor)
        }
    }

    pub fn is_collapsed(&self) -> bool {
        self.anchor.row_index == self.focus.row_index
            && self.anchor.segment_index == self.focus.segment_index
            && self.anchor.byte_offset == self.focus.byte_offset
    }

    /// Computes the byte range selected inside a specific segment, if any.
    pub fn range_for_segment(
        &self,
        row_index: usize,
        segment_index: u32,
        text_len: usize,
    ) -> Option<Range<usize>> {
        if self.is_collapsed() || text_len == 0 {
            return None;
        }

        let (start, end) = self.ordered();
        let pos = (row_index, segment_index);
        let start_seg = (start.row_index, start.segment_index);
        let end_seg = (end.row_index, end.segment_index);

        if pos < start_seg || pos > end_seg {
            return None;
        }

        let from = if pos == start_seg {
            start.byte_offset.min(text_len)
        } else {
            0
        };

        let to = if pos == end_seg {
            end.byte_offset.min(text_len)
        } else {
            text_len
        };

        (from < to).then_some(from..to)
    }

    /// Updates `row_index` fields after rows shift (e.g. history prepend).
    /// Returns `false` if either endpoint row no longer exists.
    #[cfg(test)]
    pub fn reconcile_row_indices(&mut self, rows: &[Rc<PreparedRow>]) -> bool {
        let anchor_ix = rows
            .iter()
            .position(|row| row.key() == &self.anchor.row_key);

        let focus_ix = rows.iter().position(|row| row.key() == &self.focus.row_key);

        match (anchor_ix, focus_ix) {
            (Some(a), Some(f)) => {
                self.anchor.row_index = a;
                self.focus.row_index = f;

                true
            }
            _ => false,
        }
    }

    /// O(1) variant of `reconcile_row_indices` using a precomputed `row_key -> row_index` map.
    pub fn reconcile_row_indices_from_map(
        &mut self,
        index_by_key: &FxHashMap<SharedString, usize>,
    ) -> bool {
        match (
            index_by_key.get(&self.anchor.row_key).copied(),
            index_by_key.get(&self.focus.row_key).copied(),
        ) {
            (Some(a), Some(f)) => {
                self.anchor.row_index = a;
                self.focus.row_index = f;

                true
            }
            _ => false,
        }
    }
}

/// Per-piece geometry inside a wrapped inline-math paragraph line.
#[derive(Clone)]
pub enum InlineMathLayoutPiece {
    Text {
        byte_range: Range<usize>,
        x: Pixels,
        width: Pixels,
        shaped: Box<ShapedLine>,
    },
    Math {
        byte_range: Range<usize>,
        x: Pixels,
        width: Pixels,
    },
}

/// One visual line inside a wrapped inline-math paragraph.
#[derive(Clone)]
pub struct InlineMathLayoutLine {
    pub top: Pixels,
    pub height: Pixels,
    pub pieces: Vec<InlineMathLayoutPiece>,
}

/// Lightweight per-frame layout geometry for a paragraph containing inline math formulas.
#[derive(Clone, Default)]
pub struct InlineMathLayout {
    pub lines: Vec<InlineMathLayoutLine>,
}

impl InlineMathLayout {
    /// Character hit-testing (floor semantics) for link clicks and double/triple-click expansion.
    pub fn index_for_position(&self, pos: Point<Pixels>, text: &str) -> Result<usize, usize> {
        self.position_index(pos, text, false)
    }

    /// Nearest character-boundary hit-testing (midpoint snapping) for drag selection endpoints.
    pub fn closest_index_for_position(
        &self,
        pos: Point<Pixels>,
        text: &str,
    ) -> Result<usize, usize> {
        self.position_index(pos, text, true)
    }

    fn position_index(
        &self,
        pos: Point<Pixels>,
        text: &str,
        closest: bool,
    ) -> Result<usize, usize> {
        let Some(first_line) = self.lines.first() else {
            return Err(0);
        };

        if pos.y < first_line.top {
            return Err(0);
        }

        let Some(last_line) = self.lines.last() else {
            return Err(0);
        };

        if pos.y >= last_line.top + last_line.height {
            return Err(text.len());
        }

        let line = self
            .lines
            .iter()
            .find(|line| pos.y >= line.top && pos.y < line.top + line.height)
            .unwrap_or(last_line);

        let Some(first_piece) = line.pieces.first() else {
            return Err(0);
        };

        if pos.x < piece_x(first_piece) {
            return Err(piece_byte_range(first_piece).start);
        }

        for piece in &line.pieces {
            let x = piece_x(piece);
            let width = piece_width(piece);

            let in_piece = if closest {
                pos.x >= x && pos.x <= x + width
            } else {
                pos.x >= x && pos.x < x + width
            };

            if in_piece {
                return match piece {
                    InlineMathLayoutPiece::Text {
                        byte_range,
                        x,
                        shaped,
                        ..
                    } => {
                        if closest {
                            let local = shaped.closest_index_for_x(pos.x - *x);

                            Ok(text.floor_char_boundary(
                                (byte_range.start + local).min(byte_range.end),
                            ))
                        } else {
                            match shaped.index_for_x(pos.x - *x) {
                                Some(local) => Ok(text.floor_char_boundary(
                                    (byte_range.start + local).min(byte_range.end),
                                )),
                                None => Err(byte_range.end),
                            }
                        }
                    }
                    InlineMathLayoutPiece::Math {
                        byte_range,
                        x,
                        width,
                    } => {
                        if closest && pos.x >= *x + *width * 0.5 {
                            Ok(byte_range.end)
                        } else {
                            Ok(byte_range.start)
                        }
                    }
                };
            }
        }

        let last_piece = line.pieces.last().expect("non-empty line pieces");

        Err(piece_byte_range(last_piece).end)
    }

    pub fn compute_range_rects(&self, text: &str, byte_range: Range<usize>) -> Vec<Bounds<Pixels>> {
        if text.is_empty() || byte_range.start >= byte_range.end {
            return Vec::new();
        }

        let sel_start = text.floor_char_boundary(byte_range.start.min(text.len()));
        let sel_end = text.floor_char_boundary(byte_range.end.min(text.len()));

        if sel_start >= sel_end {
            return Vec::new();
        }

        let mut rects: Vec<Bounds<Pixels>> = Vec::new();

        for line in &self.lines {
            for piece in &line.pieces {
                let piece_range = piece_byte_range(piece);

                if sel_end <= piece_range.start || sel_start >= piece_range.end {
                    continue;
                }

                let (rect_x, rect_w) = match piece {
                    InlineMathLayoutPiece::Text {
                        byte_range,
                        x,
                        shaped,
                        ..
                    } => {
                        let local_start = sel_start.max(byte_range.start) - byte_range.start;
                        let local_end = sel_end.min(byte_range.end) - byte_range.start;

                        let x0 = *x + shaped.x_for_index(local_start);
                        let x1 = *x + shaped.x_for_index(local_end);

                        (x0, (x1 - x0).max(px(2.0)))
                    }
                    InlineMathLayoutPiece::Math { x, width, .. } => (*x, (*width).max(px(2.0))),
                };

                let next = Bounds::new(point(rect_x, line.top), Size::new(rect_w, line.height));

                // Merge adjacent highlight rects on the same visual line into one seamless bar.
                if let Some(prev) = rects.last_mut()
                    && prev.origin.y == next.origin.y
                    && prev.size.height == next.size.height
                    && (f32::from(next.left()) - f32::from(prev.right())).abs() <= 1.5
                {
                    let right = prev.right().max(next.right());

                    prev.size.width = right - prev.left();
                } else {
                    rects.push(next);
                }
            }
        }

        rects
    }
}

fn piece_x(piece: &InlineMathLayoutPiece) -> Pixels {
    match piece {
        InlineMathLayoutPiece::Text { x, .. } | InlineMathLayoutPiece::Math { x, .. } => *x,
    }
}

fn piece_width(piece: &InlineMathLayoutPiece) -> Pixels {
    match piece {
        InlineMathLayoutPiece::Text { width, .. } | InlineMathLayoutPiece::Math { width, .. } => {
            *width
        }
    }
}

fn piece_byte_range(piece: &InlineMathLayoutPiece) -> &Range<usize> {
    match piece {
        InlineMathLayoutPiece::Text { byte_range, .. }
        | InlineMathLayoutPiece::Math { byte_range, .. } => byte_range,
    }
}

/// Layout representation captured for one visible selectable segment.
pub enum SegmentLayout {
    Text(TextLayout),
    InlineMath(InlineMathLayout),
}

impl SegmentLayout {
    fn index_for_position(&self, pos: Point<Pixels>, text: &str) -> Result<usize, usize> {
        match self {
            Self::Text(layout) => layout.index_for_position(pos),
            Self::InlineMath(layout) => layout.index_for_position(pos, text),
        }
    }

    fn closest_index_for_position(&self, pos: Point<Pixels>, text: &str) -> Result<usize, usize> {
        match self {
            Self::Text(layout) => layout.closest_index_for_position(pos),
            Self::InlineMath(layout) => layout.closest_index_for_position(pos, text),
        }
    }

    pub fn compute_range_rects(&self, text: &str, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        match self {
            Self::Text(layout) => compute_range_rects(layout, text, range),
            Self::InlineMath(layout) => layout.compute_range_rects(text, range),
        }
    }
}

/// Geometry and layout metadata captured for one visible text segment during prepaint.
pub struct RegisteredTextSegment {
    pub id: TextSegmentId,
    pub row_index: usize,
    pub layout: SegmentLayout,
    pub text: SharedString,
    pub bounds: Bounds<Pixels>,
    pub clipped: bool,
    pub links: Vec<(Range<usize>, SharedString)>,
    pub code_language: Option<SharedString>,
    pub min_fade_alpha: Option<f32>,
}

/// Per-frame registry of visible selectable text segments inside `ChatView`.
#[derive(Default)]
pub struct SelectionRegistry {
    segments: Vec<RegisteredTextSegment>,
}

impl SelectionRegistry {
    pub fn clear(&mut self) {
        self.segments.clear();
    }

    pub fn push(&mut self, segment: RegisteredTextSegment) {
        self.segments.push(segment);
    }

    pub fn segments(&self) -> &[RegisteredTextSegment] {
        &self.segments
    }

    /// Resolves a window-space pointer position to the nearest logical `SelectionPoint`.
    pub fn hit_test_point(&self, pos: Point<Pixels>) -> Option<SelectionPoint> {
        if self.segments.is_empty() {
            return None;
        }

        // First prefer an exact bounding-box hit (handles multi-column table cells cleanly).
        if let Some(seg) = self.segments.iter().find(|seg| seg.bounds.contains(&pos)) {
            let offset = clamped_closest_index_for_position(&seg.layout, &seg.text, pos);

            return Some(SelectionPoint {
                row_key: seg.id.row_key.clone(),
                row_index: seg.row_index,
                segment_index: seg.id.segment_index,
                byte_offset: offset,
            });
        }

        // Check segments whose vertical band contains `pos.y`, picking the horizontally closest one.
        let mut same_band: Option<(&RegisteredTextSegment, f32)> = None;

        for seg in &self.segments {
            if pos.y >= seg.bounds.top() && pos.y <= seg.bounds.bottom() {
                let dx = if pos.x < seg.bounds.left() {
                    f32::from(seg.bounds.left() - pos.x)
                } else if pos.x > seg.bounds.right() {
                    f32::from(pos.x - seg.bounds.right())
                } else {
                    0.0
                };

                if same_band.is_none_or(|(_, best_dx)| dx < best_dx) {
                    same_band = Some((seg, dx));
                }
            }
        }

        if let Some((seg, _)) = same_band {
            let offset = if pos.x < seg.bounds.left() {
                let probe = point(seg.bounds.left(), pos.y);

                clamped_closest_index_for_position(&seg.layout, &seg.text, probe)
            } else {
                let probe = point(seg.bounds.right(), pos.y);

                clamped_closest_index_for_position(&seg.layout, &seg.text, probe)
            };

            return Some(SelectionPoint {
                row_key: seg.id.row_key.clone(),
                row_index: seg.row_index,
                segment_index: seg.id.segment_index,
                byte_offset: offset,
            });
        }

        // Pointer sits in vertical space above, below, or between segments.
        let mut above: Option<&RegisteredTextSegment> = None;
        let mut below: Option<&RegisteredTextSegment> = None;

        for seg in &self.segments {
            if seg.bounds.bottom() < pos.y {
                if above.is_none_or(|prev| seg.bounds.bottom() > prev.bounds.bottom()) {
                    above = Some(seg);
                }
            } else if seg.bounds.top() > pos.y
                && below.is_none_or(|prev| seg.bounds.top() < prev.bounds.top())
            {
                below = Some(seg);
            }
        }

        match (above, below) {
            (None, Some(first)) => Some(SelectionPoint {
                row_key: first.id.row_key.clone(),
                row_index: first.row_index,
                segment_index: first.id.segment_index,
                byte_offset: 0,
            }),
            (Some(last), None) => Some(SelectionPoint {
                row_key: last.id.row_key.clone(),
                row_index: last.row_index,
                segment_index: last.id.segment_index,
                byte_offset: last.text.len(),
            }),
            (Some(prev), Some(next)) => {
                let dist_prev = f32::from(pos.y - prev.bounds.bottom());
                let dist_next = f32::from(next.bounds.top() - pos.y);

                if dist_prev <= dist_next {
                    Some(SelectionPoint {
                        row_key: prev.id.row_key.clone(),
                        row_index: prev.row_index,
                        segment_index: prev.id.segment_index,
                        byte_offset: prev.text.len(),
                    })
                } else {
                    Some(SelectionPoint {
                        row_key: next.id.row_key.clone(),
                        row_index: next.row_index,
                        segment_index: next.id.segment_index,
                        byte_offset: 0,
                    })
                }
            }
            (None, None) => None,
        }
    }

    /// Checks whether a pointer click hit an inline Markdown link directly.
    pub fn hit_test_link(&self, pos: Point<Pixels>) -> Option<(SharedString, Bounds<Pixels>)> {
        for seg in &self.segments {
            if seg.links.is_empty() || !seg.bounds.contains(&pos) {
                continue;
            }

            let Ok(byte_ix) = seg.layout.index_for_position(pos, seg.text.as_ref()) else {
                continue;
            };

            for (range, href) in &seg.links {
                if range.contains(&byte_ix) {
                    let anchor_bounds = union_bounds(
                        &seg.layout
                            .compute_range_rects(seg.text.as_ref(), range.clone()),
                    )
                    .unwrap_or(seg.bounds);

                    return Some((href.clone(), anchor_bounds));
                }
            }
        }

        None
    }

    /// Returns `true` when every registered segment intersecting `selection` belongs to a
    /// shell fenced code block (e.g. `sh`, `bash`, `zsh`, `powershell`, `cmd`).
    pub fn selection_in_shell_code_block(&self, selection: &TranscriptSelection) -> bool {
        let mut matched_any = false;

        for seg in &self.segments {
            if selection
                .range_for_segment(seg.row_index, seg.id.segment_index, seg.text.len())
                .is_none()
            {
                continue;
            }

            matched_any = true;

            if !seg
                .code_language
                .as_deref()
                .is_some_and(is_shell_code_language)
            {
                return false;
            }
        }

        matched_any
    }

    /// Expands a click point to word boundaries (double-click) or line/paragraph (triple-click).
    pub fn expand_click_selection(
        &self,
        pos: Point<Pixels>,
        click_count: usize,
    ) -> Option<TranscriptSelection> {
        let seg = self.segments.iter().find(|seg| seg.bounds.contains(&pos))?;
        let offset = clamped_index_for_position(&seg.layout, &seg.text, pos);

        let (start_byte, end_byte) = if click_count >= 3 {
            expand_line_range(seg.text.as_ref(), offset)
        } else {
            expand_word_range(seg.text.as_ref(), offset)
        };

        if start_byte >= end_byte {
            return None;
        }

        Some(TranscriptSelection {
            anchor: SelectionPoint {
                row_key: seg.id.row_key.clone(),
                row_index: seg.row_index,
                segment_index: seg.id.segment_index,
                byte_offset: start_byte,
            },
            focus: SelectionPoint {
                row_key: seg.id.row_key.clone(),
                row_index: seg.row_index,
                segment_index: seg.id.segment_index,
                byte_offset: end_byte,
            },
        })
    }

    /// Computes the window-space bounding box covering all visible highlighted quads.
    pub fn selection_anchor_bounds(
        &self,
        selection: &TranscriptSelection,
    ) -> Option<Bounds<Pixels>> {
        let mut rects = Vec::new();

        for seg in &self.segments {
            if let Some(range) =
                selection.range_for_segment(seg.row_index, seg.id.segment_index, seg.text.len())
            {
                let seg_rects = seg.layout.compute_range_rects(seg.text.as_ref(), range);

                if seg.clipped {
                    for rect in seg_rects {
                        let clipped = rect.intersect(&seg.bounds);

                        if clipped.size.width > px(0.0) && clipped.size.height > px(0.0) {
                            rects.push(clipped);
                        }
                    }
                } else {
                    rects.extend(seg_rects);
                }
            }
        }

        union_bounds(&rects)
    }
}

/// Selects whether a segment looks up full-text or truncated-preview find highlights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindSegmentLookup {
    Full(FindSegmentKey),
    Preview(FindSegmentKey),
}

/// Selection and in-chat find status for a rasterized/non-text block (display math, Mermaid
/// diagram, inline HTML preview).
pub struct NonTextSegmentState {
    pub is_selected: bool,
    pub has_find_match: bool,
    pub is_active_find: bool,
    /// Populated only when `is_active_find` is `true` so callers can report card bounds for
    /// viewport centering with zero overhead on non-active blocks.
    pub active_rect_out: Option<Rc<Cell<Option<Bounds<Pixels>>>>>,
}

/// In-chat find highlight parameters threaded through `SelectionRenderContext` for a matching row.
pub struct FindHighlightSpec {
    pub row_highlights: Arc<RowFindHighlights>,
    pub active_match: Option<(FindSegmentKey, usize)>,
    pub match_bg: Hsla,
    pub active_match_bg: Hsla,
    pub active_rect_out: Rc<Cell<Option<Bounds<Pixels>>>>,
}

pub(crate) struct FindPaintConfig {
    pub(crate) ranges: Vec<(Range<usize>, bool)>,
    pub(crate) match_bg: Hsla,
    pub(crate) active_match_bg: Hsla,
    pub(crate) active_rect_out: Rc<Cell<Option<Bounds<Pixels>>>>,
}

/// Allocated per-segment selection/find state handed to custom text elements
/// (`InlineMathTextElement`, `CollapsibleUserTextElement`).
pub(crate) struct TextSelectionBinding {
    pub(crate) segment_id: TextSegmentId,
    pub(crate) row_index: usize,
    pub(crate) selection_range: Option<Range<usize>>,
    pub(crate) selection_bg: Hsla,
    pub(crate) find_paint: Option<FindPaintConfig>,
    pub(crate) registry: Rc<RefCell<SelectionRegistry>>,
}

impl TextSelectionBinding {
    /// Materializes a `SelectableTextElement` for `display_text` (which may be a byte-identical
    /// prefix of the full message when collapsed) with an optional vertical clip height.
    pub(crate) fn into_selectable_text(
        self,
        display_text: SharedString,
        max_visible_height: Option<Pixels>,
    ) -> SelectableTextElement {
        let max_len = display_text.len();

        let selection_range = self.selection_range.and_then(|range| {
            let start = range.start.min(max_len);
            let end = range.end.min(max_len);

            (start < end).then_some(start..end)
        });

        let find_paint = self.find_paint.and_then(|mut cfg| {
            cfg.ranges.retain(|(range, _)| range.end <= max_len);

            (!cfg.ranges.is_empty()).then_some(cfg)
        });

        SelectableTextElement {
            styled_text: StyledText::new(display_text.clone()),
            base_highlights: None,
            stream_fade: None,
            min_fade_alpha: None,
            segment_id: self.segment_id,
            row_index: self.row_index,
            text: display_text,
            links: Vec::new(),
            code_language: None,
            selection_range,
            selection_bg: self.selection_bg,
            find_paint,
            max_visible_height,
            registry: self.registry,
        }
    }
}

/// Per-row context threaded through row renderers to allocate monotonic segment indices and
/// project active selection and in-chat find highlight ranges onto `SelectableTextElement`s.
pub struct SelectionRenderContext<'a> {
    pub row_key: SharedString,
    pub row_index: usize,
    pub selection: Option<&'a TranscriptSelection>,
    pub selection_bg: Hsla,
    pub registry: Rc<RefCell<SelectionRegistry>>,
    find: Option<FindHighlightSpec>,
    next_segment: Cell<u32>,
}

impl<'a> SelectionRenderContext<'a> {
    pub fn new(
        row_key: SharedString,
        row_index: usize,
        selection: Option<&'a TranscriptSelection>,
        selection_bg: Hsla,
        registry: Rc<RefCell<SelectionRegistry>>,
    ) -> Self {
        Self {
            row_key,
            row_index,
            selection,
            selection_bg,
            registry,
            find: None,
            next_segment: Cell::new(0),
        }
    }

    pub fn with_find(mut self, find: Option<FindHighlightSpec>) -> Self {
        self.find = find;

        self
    }

    fn collect_find_paint(
        &self,
        lookup: Option<FindSegmentLookup>,
        rendered_len: usize,
    ) -> Option<FindPaintConfig> {
        let spec = self.find.as_ref()?;
        let lookup = lookup?;

        let (segment_key, use_preview) = match lookup {
            FindSegmentLookup::Full(key) => (key, false),
            FindSegmentLookup::Preview(key) => (key, true),
        };

        let seg = spec.row_highlights.get(segment_key)?;

        let (raw_ranges, base_match_index) = if use_preview {
            let preview = seg.preview.as_ref()?;

            (preview.ranges.as_ref(), preview.base_match_index)
        } else {
            (seg.full_ranges.as_ref(), 0)
        };

        if raw_ranges.is_empty() {
            return None;
        }

        let mut ranges = Vec::with_capacity(raw_ranges.len());

        for (local_idx, range) in raw_ranges.iter().enumerate() {
            if range.end > rendered_len {
                continue;
            }

            let is_active = spec.active_match == Some((segment_key, base_match_index + local_idx));

            ranges.push((range.clone(), is_active));
        }

        if ranges.is_empty() {
            return None;
        }

        Some(FindPaintConfig {
            ranges,
            match_bg: spec.match_bg,
            active_match_bg: spec.active_match_bg,
            active_rect_out: Rc::clone(&spec.active_rect_out),
        })
    }

    /// Advances the selection segment counter and looks up find status for a rasterized/preview
    /// block (display math, Mermaid diagram, HTML preview) so subsequent paragraphs retain exact
    /// selection indices and active non-text hits can report card bounds for centering.
    pub fn reserve_non_text_segment(
        &self,
        find_key: FindSegmentKey,
        searchable_text: &str,
    ) -> NonTextSegmentState {
        let segment_index = self.next_segment.get();

        self.next_segment.set(segment_index + 1);

        let is_selected = self.selection.is_some_and(|sel| {
            sel.range_for_segment(self.row_index, segment_index, searchable_text.len())
                .is_some()
        });

        let mut has_find_match = false;
        let mut is_active_find = false;
        let mut active_rect_out = None;

        if let Some(spec) = self.find.as_ref()
            && !searchable_text.is_empty()
            && let Some(seg) = spec.row_highlights.get(find_key)
            && !seg.full_ranges.is_empty()
        {
            has_find_match = true;

            if let Some((active_key, active_idx)) = spec.active_match
                && active_key == find_key
                && active_idx < seg.full_ranges.len()
            {
                is_active_find = true;
                active_rect_out = Some(Rc::clone(&spec.active_rect_out));
            }
        }

        NonTextSegmentState {
            is_selected,
            has_find_match,
            is_active_find,
            active_rect_out,
        }
    }

    /// Allocates a monotonic segment index and projects active selection/find state onto a
    /// custom text element without duplicating `SelectionRenderContext` bookkeeping.
    pub(crate) fn allocate_text_binding(
        &self,
        text: &str,
        find_lookup: Option<FindSegmentLookup>,
    ) -> TextSelectionBinding {
        let segment_index = self.next_segment.get();

        self.next_segment.set(segment_index + 1);

        let selection_range = self
            .selection
            .and_then(|sel| sel.range_for_segment(self.row_index, segment_index, text.len()));

        let find_paint = self.collect_find_paint(find_lookup, text.len());

        TextSelectionBinding {
            segment_id: TextSegmentId {
                row_key: self.row_key.clone(),
                segment_index,
            },
            row_index: self.row_index,
            selection_range,
            selection_bg: self.selection_bg,
            find_paint,
            registry: Rc::clone(&self.registry),
        }
    }

    pub fn wrap_plain_text(
        &self,
        text: SharedString,
        find_lookup: Option<FindSegmentLookup>,
    ) -> SelectableTextElement {
        self.wrap_text(
            StyledText::new(text.clone()),
            text,
            Vec::new(),
            None,
            find_lookup,
        )
    }

    pub fn wrap_text(
        &self,
        styled_text: StyledText,
        text: SharedString,
        links: Vec<(Range<usize>, SharedString)>,
        code_language: Option<SharedString>,
        find_lookup: Option<FindSegmentLookup>,
    ) -> SelectableTextElement {
        let segment_index = self.next_segment.get();

        self.next_segment.set(segment_index + 1);

        let selection_range = self
            .selection
            .and_then(|sel| sel.range_for_segment(self.row_index, segment_index, text.len()));

        let find_paint = self.collect_find_paint(find_lookup, text.len());

        SelectableTextElement {
            styled_text,
            base_highlights: None,
            stream_fade: None,
            min_fade_alpha: None,
            segment_id: TextSegmentId {
                row_key: self.row_key.clone(),
                segment_index,
            },
            row_index: self.row_index,
            text,
            links,
            code_language,
            selection_range,
            selection_bg: self.selection_bg,
            find_paint,
            max_visible_height: None,
            registry: Rc::clone(&self.registry),
        }
    }

    pub fn wrap_streaming_text(
        &self,
        text: SharedString,
        base_highlights: Vec<(Range<usize>, HighlightStyle)>,
        links: Vec<(Range<usize>, SharedString)>,
        code_language: Option<SharedString>,
        stream_fade: Option<StreamFadeSpec<'_>>,
        find_lookup: Option<FindSegmentLookup>,
    ) -> SelectableTextElement {
        self.wrap_streaming_text_inner(
            text,
            base_highlights.into(),
            links,
            code_language,
            stream_fade,
            find_lookup,
        )
    }

    pub fn wrap_streaming_text_shared(
        &self,
        text: SharedString,
        base_highlights: Option<&[(Range<usize>, HighlightStyle)]>,
        links: Vec<(Range<usize>, SharedString)>,
        code_language: Option<SharedString>,
        stream_fade: Option<StreamFadeSpec<'_>>,
        find_lookup: Option<FindSegmentLookup>,
    ) -> SelectableTextElement {
        let source = match base_highlights {
            Some(spans) => HighlightSource::Borrowed(spans),
            None => HighlightSource::Owned(Vec::new()),
        };

        self.wrap_streaming_text_inner(text, source, links, code_language, stream_fade, find_lookup)
    }

    fn wrap_streaming_text_inner(
        &self,
        text: SharedString,
        base_highlights: HighlightSource<'_>,
        links: Vec<(Range<usize>, SharedString)>,
        code_language: Option<SharedString>,
        stream_fade: Option<StreamFadeSpec<'_>>,
        find_lookup: Option<FindSegmentLookup>,
    ) -> SelectableTextElement {
        let segment_index = self.next_segment.get();

        self.next_segment.set(segment_index + 1);

        let selection_range = self
            .selection
            .and_then(|sel| sel.range_for_segment(self.row_index, segment_index, text.len()));

        let find_paint = self.collect_find_paint(find_lookup, text.len());

        let resolved_fade = stream_fade.map(|spec| match spec {
            StreamFadeSpec::Auto(binding) => StreamFadeConfig {
                item_id: binding.item_id.clone(),
                segment: StreamFadeSegmentKey::Auto(segment_index),
                params: binding.params,
                states: Rc::clone(binding.states),
            },
            StreamFadeSpec::Keyed { segment, binding } => StreamFadeConfig {
                item_id: binding.item_id.clone(),
                segment: StreamFadeSegmentKey::Keyed(segment),
                params: binding.params,
                states: Rc::clone(binding.states),
            },
        });

        let (styled_text, pending_highlights) = if resolved_fade.is_some() {
            (
                StyledText::new(text.clone()),
                Some(base_highlights.into_vec()),
            )
        } else {
            let styled = match base_highlights {
                HighlightSource::Owned(v) if v.is_empty() => StyledText::new(text.clone()),
                HighlightSource::Owned(v) => StyledText::new(text.clone()).with_highlights(v),
                HighlightSource::Borrowed([]) => StyledText::new(text.clone()),
                HighlightSource::Borrowed(spans) => {
                    StyledText::new(text.clone()).with_highlights(spans.iter().cloned())
                }
            };

            (styled, None)
        };

        SelectableTextElement {
            styled_text,
            base_highlights: pending_highlights,
            stream_fade: resolved_fade,
            min_fade_alpha: None,
            segment_id: TextSegmentId {
                row_key: self.row_key.clone(),
                segment_index,
            },
            row_index: self.row_index,
            text,
            links,
            code_language,
            selection_range,
            selection_bg: self.selection_bg,
            find_paint,
            max_visible_height: None,
            registry: Rc::clone(&self.registry),
        }
    }
}

enum HighlightSource<'a> {
    Owned(Vec<(Range<usize>, HighlightStyle)>),
    Borrowed(&'a [(Range<usize>, HighlightStyle)]),
}

impl From<Vec<(Range<usize>, HighlightStyle)>> for HighlightSource<'_> {
    fn from(v: Vec<(Range<usize>, HighlightStyle)>) -> Self {
        Self::Owned(v)
    }
}

impl HighlightSource<'_> {
    fn into_vec(self) -> Vec<(Range<usize>, HighlightStyle)> {
        match self {
            Self::Owned(v) => v,
            Self::Borrowed(spans) => spans.to_vec(),
        }
    }
}

/// Custom GPUI `Element` wrapping `StyledText` to register frame text geometry, show native
/// text/link cursors, and paint pixel-accurate multi-line selection backgrounds beneath glyphs.
pub struct SelectableTextElement {
    styled_text: StyledText,
    base_highlights: Option<Vec<(Range<usize>, HighlightStyle)>>,
    stream_fade: Option<StreamFadeConfig>,
    min_fade_alpha: Option<f32>,
    segment_id: TextSegmentId,
    row_index: usize,
    text: SharedString,
    links: Vec<(Range<usize>, SharedString)>,
    code_language: Option<SharedString>,
    selection_range: Option<Range<usize>>,
    selection_bg: Hsla,
    find_paint: Option<FindPaintConfig>,
    max_visible_height: Option<Pixels>,
    registry: Rc<RefCell<SelectionRegistry>>,
}

pub struct SelectableTextPrepaint {
    text_hitbox: Hitbox,
    link_hitboxes: Vec<Hitbox>,
    find_rects: Vec<(Bounds<Pixels>, Hsla)>,
    selection_rects: Vec<Bounds<Pixels>>,
    clip_bounds: Option<Bounds<Pixels>>,
}

impl Element for SelectableTextElement {
    type RequestLayoutState = ();

    type PrepaintState = SelectableTextPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.min_fade_alpha = None;

        if let Some(cfg) = &self.stream_fade {
            let now = cx.background_executor().now();
            let text = self.text.as_ref();
            let params = cfg.params;

            let frame =
                cfg.states
                    .borrow_mut()
                    .advance(&cfg.item_id, &cfg.segment, text, now, params);

            if frame.needs_next_frame {
                if let Some(interval) = params.frame_interval {
                    nmd_ui::schedule_view_frame_tick(window, cx, interval);
                } else {
                    window.request_animation_frame();
                }
            }

            if !frame.ranges.is_empty() {
                self.min_fade_alpha = frame
                    .ranges
                    .iter()
                    .map(|(_, alpha)| *alpha)
                    .reduce(f32::min);

                let base = self.base_highlights.take().unwrap_or_default();
                let merged = apply_stream_fade_to_highlights(text, base, &frame.ranges);

                self.styled_text = StyledText::new(self.text.clone()).with_highlights(merged);
            } else if let Some(base) = self.base_highlights.take()
                && !base.is_empty()
            {
                self.styled_text = StyledText::new(self.text.clone()).with_highlights(base);
            }
        } else if let Some(base) = self.base_highlights.take()
            && !base.is_empty()
        {
            self.styled_text = StyledText::new(self.text.clone()).with_highlights(base);
        }

        self.styled_text
            .request_layout(None, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.styled_text
            .prepaint(None, inspector_id, bounds, layout_state, window, cx);

        let layout = self.styled_text.layout().clone();

        let (visible_bounds, clipped) = match self.max_visible_height {
            Some(max_h) if bounds.size.height > max_h => (
                Bounds::new(bounds.origin, Size::new(bounds.size.width, max_h)),
                true,
            ),
            _ => (bounds, false),
        };

        let text_hitbox = window.insert_hitbox(visible_bounds, HitboxBehavior::Normal);

        let mut link_hitboxes = Vec::new();

        if !self.links.is_empty() {
            for (range, _) in &self.links {
                for rect in compute_range_rects(&layout, self.text.as_ref(), range.clone()) {
                    let rect = if clipped {
                        let c = rect.intersect(&visible_bounds);

                        if c.size.width <= px(0.0) || c.size.height <= px(0.0) {
                            continue;
                        }

                        c
                    } else {
                        rect
                    };

                    link_hitboxes.push(window.insert_hitbox(rect, HitboxBehavior::Normal));
                }
            }
        }

        let mut find_rects = Vec::new();

        if let Some(cfg) = &self.find_paint {
            for (range, is_active) in &cfg.ranges {
                let rects = compute_range_rects(&layout, self.text.as_ref(), range.clone());

                let color = if *is_active {
                    cfg.active_match_bg
                } else {
                    cfg.match_bg
                };

                let mut active_recorded = false;

                for rect in rects {
                    let rect = if clipped {
                        let c = rect.intersect(&visible_bounds);

                        if c.size.width <= px(0.0) || c.size.height <= px(0.0) {
                            continue;
                        }

                        c
                    } else {
                        rect
                    };

                    if *is_active && !active_recorded {
                        cfg.active_rect_out.set(Some(rect));

                        active_recorded = true;
                    }

                    find_rects.push((rect, color));
                }
            }
        }

        let selection_rects = self
            .selection_range
            .as_ref()
            .map(|range| {
                let mut rects = compute_range_rects(&layout, self.text.as_ref(), range.clone());

                if clipped {
                    rects.retain_mut(|rect| {
                        *rect = rect.intersect(&visible_bounds);

                        rect.size.width > px(0.0) && rect.size.height > px(0.0)
                    });
                }

                rects
            })
            .unwrap_or_default();

        self.registry.borrow_mut().push(RegisteredTextSegment {
            id: TextSegmentId {
                row_key: mem::take(&mut self.segment_id.row_key),
                segment_index: self.segment_id.segment_index,
            },
            row_index: self.row_index,
            layout: SegmentLayout::Text(layout),
            text: mem::take(&mut self.text),
            bounds: visible_bounds,
            clipped,
            links: mem::take(&mut self.links),
            code_language: self.code_language.take(),
            min_fade_alpha: self.min_fade_alpha,
        });

        SelectableTextPrepaint {
            text_hitbox,
            link_hitboxes,
            find_rects,
            selection_rects,
            clip_bounds: clipped.then_some(visible_bounds),
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _layout_state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.set_cursor_style(CursorStyle::IBeam, &prepaint.text_hitbox);

        for link_hitbox in &prepaint.link_hitboxes {
            window.set_cursor_style(CursorStyle::PointingHand, link_hitbox);
        }

        let paint_inner = |window: &mut Window, cx: &mut App| {
            let layout = self.styled_text.layout();
            let _ = layout.paint_background(window, cx);

            for (rect, color) in &prepaint.find_rects {
                window.paint_quad(fill(*rect, *color).corner_radii(Corners::all(px(3.0))));
            }

            for rect in &prepaint.selection_rects {
                window
                    .paint_quad(fill(*rect, self.selection_bg).corner_radii(Corners::all(px(3.0))));
            }

            let _ = layout.paint_foreground(window, cx);
        };

        if let Some(clip) = prepaint.clip_bounds {
            window.with_content_mask(Some(ContentMask::new(clip)), |window| {
                paint_inner(window, cx);
            });
        } else {
            paint_inner(window, cx);
        }
    }
}

/// Computes exact per-visual-line highlight rectangles for `byte_range` inside `layout`.
pub fn compute_range_rects(
    layout: &TextLayout,
    text: &str,
    byte_range: Range<usize>,
) -> Vec<Bounds<Pixels>> {
    if text.is_empty() || byte_range.start >= byte_range.end {
        return Vec::new();
    }

    let sel_start = text.floor_char_boundary(byte_range.start.min(text.len()));
    let sel_end = text.floor_char_boundary(byte_range.end.min(text.len()));

    if sel_start >= sel_end {
        return Vec::new();
    }

    let bounds = layout.bounds();
    let line_height = layout.line_height();
    let line_layouts = layout.line_layouts();

    let mut rects = Vec::new();
    let mut logical_origin_y = bounds.origin.y;
    let mut logical_start_byte = 0usize;

    for wrapped_line in &line_layouts {
        let logical_len = wrapped_line.len();
        let logical_end_byte = logical_start_byte + logical_len;
        let wrap_count = wrapped_line.wrap_boundaries.len();

        if sel_end > logical_start_byte && sel_start <= logical_end_byte {
            let local_start = sel_start.saturating_sub(logical_start_byte);
            let local_end = (sel_end - logical_start_byte).min(logical_len);
            let includes_trailing_newline = sel_end > logical_end_byte;

            for vis_ix in 0..=wrap_count {
                let (vis_start_idx, vis_start_x) = if vis_ix == 0 {
                    (0usize, Pixels::ZERO)
                } else {
                    let boundary = wrapped_line.wrap_boundaries[vis_ix - 1];

                    match wrapped_line
                        .unwrapped_layout
                        .runs
                        .get(boundary.run_ix)
                        .and_then(|run| run.glyphs.get(boundary.glyph_ix))
                    {
                        Some(glyph) => (glyph.index, glyph.position.x),
                        None => (0, Pixels::ZERO),
                    }
                };

                let (vis_end_idx, vis_end_x) = if vis_ix < wrap_count {
                    let boundary = wrapped_line.wrap_boundaries[vis_ix];

                    match wrapped_line
                        .unwrapped_layout
                        .runs
                        .get(boundary.run_ix)
                        .and_then(|run| run.glyphs.get(boundary.glyph_ix))
                    {
                        Some(glyph) => (glyph.index, glyph.position.x),
                        None => (logical_len, wrapped_line.unwrapped_layout.width),
                    }
                } else {
                    (logical_len, wrapped_line.unwrapped_layout.width)
                };

                let hl_start = local_start.max(vis_start_idx);
                let hl_end = local_end.min(vis_end_idx);
                let vis_y = logical_origin_y + line_height * (vis_ix as f32);

                if hl_start < hl_end {
                    let start_x = wrapped_line.unwrapped_layout.x_for_index(hl_start) - vis_start_x;

                    let end_x = if hl_end == vis_end_idx {
                        vis_end_x - vis_start_x
                    } else {
                        wrapped_line.unwrapped_layout.x_for_index(hl_end) - vis_start_x
                    };

                    let width = (end_x - start_x).max(px(2.0));

                    rects.push(Bounds::new(
                        point(bounds.origin.x + start_x, vis_y),
                        Size::new(width, line_height),
                    ));
                } else if logical_len == 0 && vis_ix == 0 && includes_trailing_newline {
                    rects.push(Bounds::new(
                        point(bounds.origin.x, vis_y),
                        Size::new(px(6.0), line_height),
                    ));
                }
            }
        }

        logical_origin_y += wrapped_line.size(line_height).height;
        logical_start_byte = logical_end_byte + 1;
    }

    rects
}

fn union_bounds(rects: &[Bounds<Pixels>]) -> Option<Bounds<Pixels>> {
    let first = *rects.first()?;

    let mut left = f32::from(first.left());
    let mut top = f32::from(first.top());
    let mut right = f32::from(first.right());
    let mut bottom = f32::from(first.bottom());

    for rect in &rects[1..] {
        left = left.min(f32::from(rect.left()));
        top = top.min(f32::from(rect.top()));
        right = right.max(f32::from(rect.right()));
        bottom = bottom.max(f32::from(rect.bottom()));
    }

    Some(Bounds::from_corners(
        point(px(left), px(top)),
        point(px(right), px(bottom)),
    ))
}

fn clamped_index_for_position(layout: &SegmentLayout, text: &str, pos: Point<Pixels>) -> usize {
    let raw = match layout.index_for_position(pos, text) {
        Ok(ix) | Err(ix) => ix,
    };

    text.floor_char_boundary(raw.min(text.len()))
}

fn clamped_closest_index_for_position(
    layout: &SegmentLayout,
    text: &str,
    pos: Point<Pixels>,
) -> usize {
    let raw = match layout.closest_index_for_position(pos, text) {
        Ok(ix) | Err(ix) => ix,
    };

    text.floor_char_boundary(raw.min(text.len()))
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || is_cjk(ch)
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

pub fn expand_word_range(text: &str, byte_offset: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }

    let offset = text.floor_char_boundary(byte_offset.min(text.len()));

    let pivot_char = text[offset..]
        .chars()
        .next()
        .or_else(|| text[..offset].chars().next_back());

    let Some(pivot) = pivot_char else {
        return (0, 0);
    };

    let target_word = is_word_char(pivot);
    let target_cjk = is_cjk(pivot);

    let mut start = offset;

    if text[offset..].is_empty()
        && let Some(prev) = text[..offset].chars().next_back()
    {
        start = offset - prev.len_utf8();
    }

    while start > 0 {
        let Some(prev) = text[..start].chars().next_back() else {
            break;
        };

        let matches = if target_cjk {
            is_cjk(prev)
        } else if target_word {
            is_word_char(prev) && !is_cjk(prev)
        } else {
            !is_word_char(prev) && !prev.is_whitespace()
        };

        if !matches {
            break;
        }

        start -= prev.len_utf8();
    }

    let mut end = start;

    for ch in text[start..].chars() {
        let matches = if target_cjk {
            is_cjk(ch)
        } else if target_word {
            is_word_char(ch) && !is_cjk(ch)
        } else {
            !is_word_char(ch) && !ch.is_whitespace()
        };

        if !matches {
            break;
        }

        end += ch.len_utf8();
    }

    if start == end && offset < text.len() {
        let ch_len = text[offset..].chars().next().map_or(0, char::len_utf8);

        return (offset, offset + ch_len);
    }

    (start, end)
}

pub fn expand_line_range(text: &str, byte_offset: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }

    let offset = text.floor_char_boundary(byte_offset.min(text.len()));
    let start = text[..offset].rfind('\n').map_or(0, |pos| pos + 1);

    let end = text[offset..]
        .find('\n')
        .map_or(text.len(), |rel| offset + rel);

    (start, end)
}

/// Extracted selectable text piece mirroring the exact render order inside a `PreparedRow`.
#[derive(Clone, Debug)]
struct RowTextPiece {
    text: SharedString,
    join_before: &'static str,
}

trait DisclosureMountLookup {
    fn is_mounted(&self, key: &SharedString) -> bool;
}

impl DisclosureMountLookup for AnimatedDisclosureSet {
    fn is_mounted(&self, key: &SharedString) -> bool {
        AnimatedDisclosureSet::is_mounted(self, key)
    }
}

impl DisclosureMountLookup for DisclosureMountSnapshot {
    fn is_mounted(&self, key: &SharedString) -> bool {
        DisclosureMountSnapshot::is_mounted(self, key)
    }
}

/// Returns how many rows `selection` spans within `row_count` (0 when collapsed or empty).
pub fn selection_row_span(selection: &TranscriptSelection, row_count: usize) -> usize {
    if selection.is_collapsed() || row_count == 0 {
        return 0;
    }

    let (start, end) = selection.ordered();
    let row_from = start.row_index.min(row_count - 1);
    let row_to = end.row_index.min(row_count - 1);

    row_to.saturating_sub(row_from) + 1
}

fn visit_selected_row_slices<'a, R, D1, D2, D3, F>(
    rows: impl Iterator<Item = (usize, &'a PreparedRow)>,
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    expanded_work_groups: &D1,
    semantic_groups: &D2,
    expanded_tool_steps: &D3,
    mut visit: F,
) where
    D1: DisclosureMountLookup,
    D2: DisclosureMountLookup,
    D3: DisclosureMountLookup,
    F: FnMut(&str, &str) -> ControlFlow<R>,
{
    let mut emitted_any = false;

    for (row_idx, row) in rows {
        let pieces = collect_row_text_pieces(
            row,
            expanded_code_blocks,
            expanded_work_groups,
            semantic_groups,
            expanded_tool_steps,
        );

        let mut row_started = false;

        for (seg_idx, piece) in pieces.iter().enumerate() {
            let Some(range) =
                selection.range_for_segment(row_idx, seg_idx as u32, piece.text.len())
            else {
                continue;
            };

            let slice_start = piece
                .text
                .floor_char_boundary(range.start.min(piece.text.len()));

            let slice_end = piece
                .text
                .floor_char_boundary(range.end.min(piece.text.len()));

            if slice_start >= slice_end {
                continue;
            }

            let sep = if emitted_any {
                if row_started {
                    piece.join_before
                } else {
                    "\n\n"
                }
            } else {
                ""
            };

            if visit(sep, &piece.text[slice_start..slice_end]).is_break() {
                return;
            }

            emitted_any = true;
            row_started = true;
        }
    }
}

/// Returns whether `selection` contains at least one non-whitespace character, stopping on the
/// first matching character without concatenating the full selection.
pub fn has_non_whitespace_selection(
    rows: &[Rc<PreparedRow>],
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    expanded_work_groups: &AnimatedDisclosureSet,
    semantic_groups: &AnimatedDisclosureSet,
    expanded_tool_steps: &AnimatedDisclosureSet,
) -> bool {
    if selection.is_collapsed() || rows.is_empty() {
        return false;
    }

    let (start, end) = selection.ordered();
    let row_from = start.row_index.min(rows.len() - 1);
    let row_to = end.row_index.min(rows.len() - 1);

    let mut found = false;

    visit_selected_row_slices(
        rows.iter()
            .enumerate()
            .take(row_to + 1)
            .skip(row_from)
            .map(|(idx, row)| (idx, row.as_ref())),
        selection,
        expanded_code_blocks,
        expanded_work_groups,
        semantic_groups,
        expanded_tool_steps,
        |_sep, slice| {
            if slice.chars().any(|ch| !ch.is_whitespace()) {
                found = true;

                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    );

    found
}

/// Extracts a trimmed single-line bounded prefix of `selection` without concatenating large
/// selections. Returns `None` if the trimmed selection is empty, exceeds `max_chars`, or contains
/// an interior line break.
pub fn extract_selected_text_prefix(
    rows: &[Rc<PreparedRow>],
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    expanded_work_groups: &AnimatedDisclosureSet,
    semantic_groups: &AnimatedDisclosureSet,
    expanded_tool_steps: &AnimatedDisclosureSet,
    max_chars: usize,
) -> Option<String> {
    if selection.is_collapsed() || rows.is_empty() || max_chars == 0 {
        return None;
    }

    let (start, end) = selection.ordered();
    let row_from = start.row_index.min(rows.len() - 1);
    let row_to = end.row_index.min(rows.len() - 1);

    let mut output = String::new();
    let mut output_chars = 0usize;
    let mut pending_ws = String::new();
    let mut pending_ws_chars = 0usize;
    let mut pending_ws_has_newline = false;
    let mut aborted = false;

    visit_selected_row_slices(
        rows.iter()
            .enumerate()
            .take(row_to + 1)
            .skip(row_from)
            .map(|(idx, row)| (idx, row.as_ref())),
        selection,
        expanded_code_blocks,
        expanded_work_groups,
        semantic_groups,
        expanded_tool_steps,
        |sep, slice| {
            for ch in sep.chars().chain(slice.chars()) {
                if ch.is_whitespace() {
                    if output_chars == 0 {
                        continue;
                    }

                    if ch == '\n' || ch == '\r' {
                        pending_ws_has_newline = true;
                    }

                    pending_ws.push(ch);

                    pending_ws_chars += 1;

                    // Any non-whitespace following a too-long whitespace gap would exceed `max_chars`.
                    if output_chars + pending_ws_chars > max_chars + 1 {
                        // Keep scanning only to detect whether any non-whitespace follows.
                        pending_ws.clear();
                    }
                } else {
                    if pending_ws_has_newline || output_chars + pending_ws_chars + 1 > max_chars {
                        aborted = true;

                        return ControlFlow::Break(());
                    }

                    if pending_ws_chars > 0 {
                        output.push_str(&pending_ws);

                        output_chars += pending_ws_chars;

                        pending_ws.clear();

                        pending_ws_chars = 0;
                        pending_ws_has_newline = false;
                    }

                    output.push(ch);

                    output_chars += 1;
                }
            }

            ControlFlow::Continue(())
        },
    );

    (!aborted && !output.is_empty()).then_some(output)
}

/// Self-contained `Send` snapshot for extracting a large (> 64 row) selection off the UI thread.
pub struct SelectionExtractionJob {
    rows: Vec<(usize, PreparedRow)>,
    selection: TranscriptSelection,
    expanded_code_blocks: HashSet<SharedString>,
    expanded_work_groups: DisclosureMountSnapshot,
    semantic_groups: DisclosureMountSnapshot,
    expanded_tool_steps: DisclosureMountSnapshot,
}

impl SelectionExtractionJob {
    pub fn prepare(
        rows: &[Rc<PreparedRow>],
        selection: &TranscriptSelection,
        expanded_code_blocks: &HashSet<SharedString>,
        expanded_work_groups: &AnimatedDisclosureSet,
        semantic_groups: &AnimatedDisclosureSet,
        expanded_tool_steps: &AnimatedDisclosureSet,
    ) -> Option<Self> {
        if selection.is_collapsed() || rows.is_empty() {
            return None;
        }

        let (start, end) = selection.ordered();
        let row_from = start.row_index.min(rows.len() - 1);
        let row_to = end.row_index.min(rows.len() - 1);

        let mut captured = Vec::with_capacity(row_to - row_from + 1);

        for (row_idx, row) in rows.iter().enumerate().take(row_to + 1).skip(row_from) {
            let selectable = match row.as_ref() {
                PreparedRow::UserMessage(_)
                | PreparedRow::AssistantMarkdown(_)
                | PreparedRow::Notice(_)
                | PreparedRow::QuestionAnswer(_) => true,
                PreparedRow::WorkGroup(group) => expanded_work_groups.is_mounted(&group.key),
                _ => false,
            };

            if selectable {
                captured.push((row_idx, row.as_ref().clone()));
            }
        }

        Some(Self {
            rows: captured,
            selection: selection.clone(),
            expanded_code_blocks: expanded_code_blocks.clone(),
            expanded_work_groups: expanded_work_groups.mount_snapshot(),
            semantic_groups: semantic_groups.mount_snapshot(),
            expanded_tool_steps: expanded_tool_steps.mount_snapshot(),
        })
    }

    pub fn run(self) -> String {
        let mut output = String::new();

        visit_selected_row_slices(
            self.rows.iter().map(|(idx, row)| (*idx, row)),
            &self.selection,
            &self.expanded_code_blocks,
            &self.expanded_work_groups,
            &self.semantic_groups,
            &self.expanded_tool_steps,
            |sep, slice| {
                output.push_str(sep);
                output.push_str(slice);

                ControlFlow::<()>::Continue(())
            },
        );

        output
    }
}

/// Extracts complete text for `selection` directly from `PreparedRow` entries, even when
/// intermediate rows or endpoints have scrolled out of the `ListState` viewport.
pub fn extract_selected_text(
    rows: &[Rc<PreparedRow>],
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    expanded_work_groups: &AnimatedDisclosureSet,
    semantic_groups: &AnimatedDisclosureSet,
    expanded_tool_steps: &AnimatedDisclosureSet,
) -> String {
    if selection.is_collapsed() || rows.is_empty() {
        return String::new();
    }

    let (start, end) = selection.ordered();
    let row_from = start.row_index.min(rows.len() - 1);
    let row_to = end.row_index.min(rows.len() - 1);

    let mut output = String::new();

    visit_selected_row_slices(
        rows.iter()
            .enumerate()
            .take(row_to + 1)
            .skip(row_from)
            .map(|(idx, row)| (idx, row.as_ref())),
        selection,
        expanded_code_blocks,
        expanded_work_groups,
        semantic_groups,
        expanded_tool_steps,
        |sep, slice| {
            output.push_str(sep);
            output.push_str(slice);

            ControlFlow::<()>::Continue(())
        },
    );

    output
}

fn collect_row_text_pieces<D1, D2, D3>(
    row: &PreparedRow,
    expanded_code_blocks: &HashSet<SharedString>,
    expanded_work_groups: &D1,
    semantic_groups: &D2,
    expanded_tool_steps: &D3,
) -> Vec<RowTextPiece>
where
    D1: DisclosureMountLookup,
    D2: DisclosureMountLookup,
    D3: DisclosureMountLookup,
{
    let mut pieces = Vec::new();

    match row {
        PreparedRow::UserMessage(user) => {
            if !user.text.is_empty() {
                pieces.push(RowTextPiece {
                    text: user.text.clone(),
                    join_before: "\n\n",
                });
            }
        }
        PreparedRow::AssistantMarkdown(assistant) => {
            for (block_idx, block) in assistant.blocks.iter().enumerate() {
                collect_markdown_block_pieces(
                    block,
                    block_idx,
                    assistant.key.as_ref(),
                    expanded_code_blocks,
                    &mut pieces,
                );
            }
        }
        PreparedRow::WorkGroup(group) => {
            if expanded_work_groups.is_mounted(&group.key) {
                for semantic in &group.semantic_groups {
                    if !semantic_groups.is_mounted(&semantic.id) {
                        continue;
                    }

                    for step in &semantic.steps {
                        match step {
                            WorkStep::Thought { text, .. } => {
                                if !text.is_empty() {
                                    pieces.push(RowTextPiece {
                                        text: text.clone(),
                                        join_before: "\n\n",
                                    });
                                }
                            }
                            WorkStep::Command {
                                id,
                                input,
                                input_display,
                                output,
                                output_display,
                                ..
                            }
                            | WorkStep::GenericTool {
                                id,
                                input,
                                input_display,
                                output,
                                output_display,
                                ..
                            } if expanded_tool_steps.is_mounted(id) => {
                                if let Some(display) = input_display
                                    .clone()
                                    .or_else(|| input.as_ref().map(format_tool_input_display))
                                    && !display.is_empty()
                                {
                                    pieces.push(RowTextPiece {
                                        text: display,
                                        join_before: "\n\n",
                                    });
                                }

                                if let Some(display) = output_display
                                    .clone()
                                    .or_else(|| output.as_ref().map(format_command_output_display))
                                    && !display.is_empty()
                                {
                                    pieces.push(RowTextPiece {
                                        text: display,
                                        join_before: "\n\n",
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        PreparedRow::Notice(notice) => {
            if notice.notice_type != NoticeType::ContextCompacted && !notice.message.is_empty() {
                pieces.push(RowTextPiece {
                    text: notice.message.clone(),
                    join_before: "\n\n",
                });
            }
        }
        PreparedRow::QuestionAnswer(qa) => {
            for entry in &qa.entries {
                if !entry.question.is_empty() {
                    pieces.push(RowTextPiece {
                        text: SharedString::from(entry.question.clone()),
                        join_before: "\n",
                    });
                }

                if !entry.answer.is_empty() {
                    pieces.push(RowTextPiece {
                        text: SharedString::from(entry.answer.clone()),
                        join_before: ": ",
                    });
                }
            }
        }
        PreparedRow::ForkBanner(_)
        | PreparedRow::ForkBoundary(_)
        | PreparedRow::PlanCard(_)
        | PreparedRow::PlanChip(_)
        | PreparedRow::TurnInterrupted(_)
        | PreparedRow::TurnFooter(_)
        | PreparedRow::SubagentGroup(_)
        | PreparedRow::BackgroundTaskGroup(_)
        | PreparedRow::Artifact(_)
        | PreparedRow::PendingStatus(_) => {}
    }

    pieces
}

fn collect_markdown_block_pieces(
    block: &MarkdownBlock,
    block_idx: usize,
    row_key: &str,
    expanded_code_blocks: &HashSet<SharedString>,
    out: &mut Vec<RowTextPiece>,
) {
    match block {
        MarkdownBlock::Heading { spans, .. } | MarkdownBlock::Paragraph(spans) => {
            out.push(RowTextPiece {
                text: spans.text.clone(),
                join_before: "\n\n",
            });
        }
        MarkdownBlock::CodeBlock {
            code,
            collapsed_preview,
            line_count,
            is_closed,
            ..
        } => {
            let block_key = SharedString::from(format!("{row_key}-code-{block_idx}"));
            let is_expanded = expanded_code_blocks.contains(&block_key);

            let visible_code =
                if *is_closed && !is_expanded && *line_count > INITIAL_VISIBLE_CODE_LINES {
                    collapsed_preview.clone().unwrap_or_else(|| {
                        let truncated: String = code
                            .lines()
                            .take(INITIAL_VISIBLE_CODE_LINES)
                            .collect::<Vec<_>>()
                            .join("\n");

                        SharedString::from(truncated)
                    })
                } else if !*is_closed && *line_count > INITIAL_VISIBLE_CODE_LINES {
                    collapsed_preview
                        .clone()
                        .or_else(|| build_streaming_code_tail_preview(code, *line_count))
                        .unwrap_or_else(|| code.clone())
                } else {
                    code.clone()
                };

            out.push(RowTextPiece {
                text: visible_code,
                join_before: "\n\n",
            });
        }
        MarkdownBlock::MathBlock { latex, .. } => {
            if !latex.is_empty() {
                out.push(RowTextPiece {
                    text: SharedString::from(format!("$$\n{latex}\n$$")),
                    join_before: "\n\n",
                });
            }
        }
        MarkdownBlock::List { items, .. } => {
            for (item_idx, item) in items.iter().enumerate() {
                collect_list_item_pieces(
                    item,
                    block_idx,
                    item_idx,
                    row_key,
                    expanded_code_blocks,
                    out,
                );
            }
        }
        MarkdownBlock::BlockQuote(children) => {
            for (idx, child) in children.iter().enumerate() {
                collect_markdown_block_pieces(
                    child,
                    blockquote_child_block_idx(block_idx, idx),
                    row_key,
                    expanded_code_blocks,
                    out,
                );
            }
        }
        MarkdownBlock::Table { headers, rows, .. } => {
            let table_key = SharedString::from(format!("{row_key}-table-{block_idx}"));
            let is_expanded = expanded_code_blocks.contains(&table_key);

            let visible_rows = if !is_expanded && rows.len() > INITIAL_VISIBLE_TABLE_ROWS {
                &rows[..INITIAL_VISIBLE_TABLE_ROWS]
            } else {
                rows.as_slice()
            };

            for (col_idx, header) in headers.iter().enumerate() {
                out.push(RowTextPiece {
                    text: header.text.clone(),
                    join_before: if col_idx == 0 { "\n\n" } else { "\t" },
                });
            }

            for row in visible_rows {
                for (col_idx, cell) in row.iter().enumerate() {
                    out.push(RowTextPiece {
                        text: cell.text.clone(),
                        join_before: if col_idx == 0 { "\n" } else { "\t" },
                    });
                }
            }
        }
        MarkdownBlock::Footnotes(items) => {
            for (item_idx, item) in items.iter().enumerate() {
                for (child_idx, child) in item.blocks.iter().enumerate() {
                    collect_markdown_block_pieces(
                        child,
                        footnote_child_block_idx(block_idx, item_idx, child_idx),
                        row_key,
                        expanded_code_blocks,
                        out,
                    );
                }
            }
        }
        MarkdownBlock::Image { .. } | MarkdownBlock::ThematicBreak => {}
    }
}

fn collect_list_item_pieces(
    item: &ListItemBlock,
    block_idx: usize,
    item_idx: usize,
    row_key: &str,
    expanded_code_blocks: &HashSet<SharedString>,
    out: &mut Vec<RowTextPiece>,
) {
    if !item.spans.is_empty() {
        out.push(RowTextPiece {
            text: item.spans.text.clone(),
            join_before: "\n",
        });
    }

    for (child_idx, child) in item.children.iter().enumerate() {
        collect_markdown_block_pieces(
            child,
            list_item_child_block_idx(block_idx, item_idx, child_idx),
            row_key,
            expanded_code_blocks,
            out,
        );
    }
}

/// Formats selected text as a standard Markdown blockquote ready for Composer insertion.
pub fn format_quote_block(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();

    if trimmed.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(trimmed.len() + 16);

    for (idx, line) in trimmed.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }

        if line.trim().is_empty() {
            out.push('>');
        } else {
            out.push_str("> ");
            out.push_str(line);
        }
    }

    out.push_str("\n\n");

    out
}

/// Appends a formatted Markdown blockquote for `raw_text` onto an existing composer draft,
/// normalizing blank-line separation. Returns `None` when `raw_text` is empty or whitespace-only.
pub fn append_quote_block(current: &str, raw_text: &str) -> Option<String> {
    let formatted = format_quote_block(raw_text);

    if formatted.is_empty() {
        return None;
    }

    let next = if current.trim().is_empty() {
        formatted
    } else if current.ends_with("\n\n") {
        format!("{current}{formatted}")
    } else if current.ends_with('\n') {
        format!("{current}\n{formatted}")
    } else {
        format!("{current}\n\n{formatted}")
    };

    Some(next)
}

/// Contextual target detected from either a Markdown link `href` or selected transcript text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetectedTarget {
    LocalFile {
        raw: SharedString,
        file_path: SharedString,
        display_path: SharedString,
        line: Option<u32>,
        column: Option<u32>,
    },
    ExternalUrl {
        url: SharedString,
        is_mailto: bool,
    },
}

/// Classifies an inline Markdown link `href` into either an external URL/mailto or a local path.
pub fn classify_markdown_href(raw_href: &str) -> Option<DetectedTarget> {
    let trimmed = raw_href.trim();

    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    if starts_with_ignore_ascii_case(trimmed, "http://")
        || starts_with_ignore_ascii_case(trimmed, "https://")
    {
        return Some(DetectedTarget::ExternalUrl {
            url: SharedString::from(trimmed.to_string()),
            is_mailto: false,
        });
    }

    if starts_with_ignore_ascii_case(trimmed, "mailto:") {
        return Some(DetectedTarget::ExternalUrl {
            url: SharedString::from(trimmed.to_string()),
            is_mailto: true,
        });
    }

    parse_local_file_target(trimmed, true)
}

/// Inspects selected plain text to detect a single external URL, email, or local file path.
pub fn detect_target_from_selection(raw_text: &str) -> Option<DetectedTarget> {
    let candidate = strip_selection_wrappers(raw_text);

    if candidate.len() < 2
        || candidate.len() > MAX_DETECTION_CANDIDATE_CHARS
        || candidate.contains('\n')
        || candidate.contains('\r')
    {
        return None;
    }

    if (starts_with_ignore_ascii_case(candidate, "http://")
        || starts_with_ignore_ascii_case(candidate, "https://"))
        && !candidate.chars().any(char::is_whitespace)
    {
        return Some(DetectedTarget::ExternalUrl {
            url: SharedString::from(candidate.to_string()),
            is_mailto: false,
        });
    }

    if starts_with_ignore_ascii_case(candidate, "mailto:")
        && !candidate.chars().any(char::is_whitespace)
    {
        return Some(DetectedTarget::ExternalUrl {
            url: SharedString::from(candidate.to_string()),
            is_mailto: true,
        });
    }

    if looks_like_email(candidate) {
        return Some(DetectedTarget::ExternalUrl {
            url: SharedString::from(format!("mailto:{candidate}")),
            is_mailto: true,
        });
    }

    parse_local_file_target(candidate, false)
}

fn strip_selection_wrappers(raw: &str) -> &str {
    let mut value = raw.trim();

    for (open, close) in [
        ('`', '`'),
        ('"', '"'),
        ('\'', '\''),
        ('(', ')'),
        ('[', ']'),
        ('<', '>'),
    ] {
        if value.len() > 2 && value.starts_with(open) && value.ends_with(close) {
            value = value[1..value.len() - 1].trim();

            break;
        }
    }

    value
        .trim_end_matches([',', ';', '。', '，', '；', '、'])
        .trim()
}

fn looks_like_email(candidate: &str) -> bool {
    if candidate.chars().any(char::is_whitespace) || candidate.contains('/') {
        return false;
    }

    let Some((local, domain)) = candidate.split_once('@') else {
        return false;
    };

    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

fn parse_local_file_target(candidate: &str, from_href: bool) -> Option<DetectedTarget> {
    if candidate.len() > MAX_DETECTION_CANDIDATE_CHARS {
        return None;
    }

    let is_file_uri = starts_with_ignore_ascii_case(candidate, "file://");

    let (base_path, line, column) = if is_file_uri {
        let (raw_base, line, column) = split_location_suffix(candidate);
        let uri_clean = raw_base.split(['?', '#']).next().unwrap_or(raw_base);
        let decoded = parse_file_uri_to_local_path(uri_clean)?;

        (decoded, line, column)
    } else {
        // Reject other URI schemes (e.g. javascript:, data:) while keeping Windows drive letters.
        if let Some(colon) = candidate.find(':') {
            let prefix = &candidate[..colon];

            let is_win_drive = prefix.len() == 1
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && candidate[colon + 1..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch == '\\' || ch == '/');

            let is_scheme = !prefix.is_empty()
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'));

            // Allow bare filename:line like `main.rs:42` where prefix contains a dot.
            if is_scheme && !is_win_drive && !prefix.contains('.') {
                return None;
            }
        }

        let (raw_base, line, column) = split_location_suffix(candidate);
        let cleaned = strip_windows_drive_leading_slash(raw_base);

        (cleaned.to_string(), line, column)
    };

    if base_path.is_empty()
        || base_path
            .chars()
            .any(|ch| matches!(ch, '<' | '>' | '"' | '|' | '?' | '*' | '`'))
    {
        return None;
    }

    let has_location = line.is_some();

    if !from_href && !looks_like_local_path(&base_path, has_location) {
        return None;
    }

    let display_path = match (line, column) {
        (Some(l), Some(c)) => format!("{base_path}:{l}:{c}"),
        (Some(l), None) => format!("{base_path}:{l}"),
        _ => base_path.clone(),
    };

    Some(DetectedTarget::LocalFile {
        raw: SharedString::from(candidate.to_string()),
        file_path: SharedString::from(base_path),
        display_path: SharedString::from(display_path),
        line,
        column,
    })
}

fn split_location_suffix(input: &str) -> (&str, Option<u32>, Option<u32>) {
    if let Some((base, fragment)) = input.split_once('#')
        && !base.is_empty()
    {
        let clean = fragment.trim_start_matches(['L', 'l']);

        if let Some((line_part, rest)) = clean.split_once(['C', 'c', ':']) {
            if let Ok(line) = line_part.parse::<u32>() {
                let col_str = rest.split('-').next().unwrap_or(rest);
                let col = col_str.parse::<u32>().ok();

                return (base, Some(line), col);
            }
        } else {
            let line_str = clean.split('-').next().unwrap_or(clean);

            if let Ok(line) = line_str.parse::<u32>() {
                return (base, Some(line), None);
            }
        }
    }

    // Parse trailing `:line` or `:line:col` (e.g. `src/main.rs:42:8`).
    if let Some((before_last, last_seg)) = input.rsplit_once(':')
        && !before_last.is_empty()
        && !before_last.ends_with('/')
        && !before_last.ends_with('\\')
    {
        let last_clean = last_seg.split('-').next().unwrap_or(last_seg);

        if let Ok(last_num) = last_clean.parse::<u32>() {
            if let Some((base, prev_seg)) = before_last.rsplit_once(':')
                && !base.is_empty()
                && !base.ends_with('/')
                && !base.ends_with('\\')
                && let Ok(line_num) = prev_seg.parse::<u32>()
            {
                return (base, Some(line_num), Some(last_num));
            }

            return (before_last, Some(last_num), None);
        }
    }

    (input, None, None)
}

fn looks_like_local_path(base_path: &str, has_location: bool) -> bool {
    let is_win_abs = base_path.len() >= 4
        && base_path.as_bytes()[0].is_ascii_alphabetic()
        && base_path.as_bytes()[1] == b':'
        && matches!(base_path.as_bytes()[2], b'\\' | b'/');

    if is_win_abs {
        return true;
    }

    if base_path.chars().any(char::is_whitespace) {
        return false;
    }

    // Dot-relative or home-relative paths (`./README.md`, `../src/lib.rs`, `~/foo`).
    if base_path.starts_with("./") || base_path.starts_with("../") || base_path.starts_with("~/") {
        return base_path.len() > 2;
    }

    // POSIX absolute path (reject single-segment slash commands like `/help` unless it has ext/line).
    if base_path.starts_with('/') && !base_path.starts_with("//") {
        let mut count = 0usize;
        let mut last = "";

        for seg in base_path.split('/').filter(|s| !s.is_empty()) {
            count += 1;
            last = seg;
        }

        if count == 0 {
            return false;
        }

        return count >= 2 || has_known_extension(last) || has_location;
    }

    // Relative path with path separators (`crates/chat_ui/src/minimap.rs`).
    if base_path.contains('/') || base_path.contains('\\') {
        let mut count = 0usize;
        let mut last = "";
        let mut all_numeric = true;

        for seg in base_path.split(['/', '\\']).filter(|s| !s.is_empty()) {
            count += 1;
            last = seg;

            if all_numeric && !seg.bytes().all(|b| b.is_ascii_digit()) {
                all_numeric = false;
            }
        }

        if count < 2 || all_numeric {
            return false;
        }

        return has_known_extension(last) || has_location || count >= 3;
    }

    // Bare filename (`Cargo.toml`, `README.md`, `minimap.rs:42`).
    const JS_FRAMEWORK_NAMES: &[&str] = &[
        "node.js",
        "next.js",
        "react.js",
        "vue.js",
        "nuxt.js",
        "three.js",
        "d3.js",
        "express.js",
        "electron.js",
    ];

    if JS_FRAMEWORK_NAMES
        .iter()
        .any(|name| base_path.eq_ignore_ascii_case(name))
    {
        return false;
    }

    has_known_extension(base_path)
}

const KNOWN_FILE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "json", "jsonc", "toml", "yaml",
    "yml", "md", "mdx", "css", "scss", "html", "htm", "svg", "png", "jpg", "jpeg", "webp", "gif",
    "pdf", "sql", "sh", "bash", "zsh", "py", "go", "java", "kt", "cpp", "cc", "cxx", "hpp", "h",
    "c", "cs", "rb", "php", "swift", "vue", "svelte", "txt", "xml", "ini", "cfg", "conf", "lock",
    "env", "zig", "lua", "wgsl",
];

fn has_known_extension(filename: &str) -> bool {
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };

    if stem.is_empty() || ext.is_empty() || ext.len() > 12 {
        return false;
    }

    KNOWN_FILE_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

#[cfg(test)]
mod tests {
    use nmd_base::id::TranscriptItemId;

    use super::*;
    use crate::grouper::{AssistantRow, UserRow};
    use crate::markdown::parse_markdown_blocks;

    #[test]
    fn word_and_line_expansion_handle_ascii_and_cjk() {
        let text = "hello_world 你好世界\nsecond line here";

        let (s, e) = expand_word_range(text, 3);

        assert_eq!(&text[s..e], "hello_world");

        let cjk_pos = text.find('好').expect("cjk char");
        let (cs, ce) = expand_word_range(text, cjk_pos);

        assert_eq!(&text[cs..ce], "你好世界");

        let line2_pos = text.find("line").expect("second line");
        let (ls, le) = expand_line_range(text, line2_pos);

        assert_eq!(&text[ls..le], "second line here");
    }

    #[test]
    fn format_quote_block_prefixes_lines_and_appends_blank_line() {
        assert_eq!(
            format_quote_block("hello\n\nworld"),
            "> hello\n>\n> world\n\n"
        );
        assert_eq!(format_quote_block("   "), "");
    }

    #[test]
    fn append_quote_block_normalizes_separators_and_ignores_blank_input() {
        assert_eq!(append_quote_block("", "   \n "), None);
        assert_eq!(
            append_quote_block("   ", "line 1\nline 2").as_deref(),
            Some("> line 1\n> line 2\n\n")
        );
        assert_eq!(
            append_quote_block("existing", "quoted").as_deref(),
            Some("existing\n\n> quoted\n\n")
        );
        assert_eq!(
            append_quote_block("existing\n", "quoted").as_deref(),
            Some("existing\n\n> quoted\n\n")
        );
        assert_eq!(
            append_quote_block("existing\n\n", "quoted").as_deref(),
            Some("existing\n\n> quoted\n\n")
        );
    }

    #[test]
    fn smart_detector_classifies_urls_emails_and_local_paths() {
        assert_eq!(
            detect_target_from_selection("`crates/chat_ui/src/minimap.rs:120:4`"),
            Some(DetectedTarget::LocalFile {
                raw: SharedString::from("crates/chat_ui/src/minimap.rs:120:4"),
                file_path: SharedString::from("crates/chat_ui/src/minimap.rs"),
                display_path: SharedString::from("crates/chat_ui/src/minimap.rs:120:4"),
                line: Some(120),
                column: Some(4),
            })
        );

        assert_eq!(
            detect_target_from_selection("https://zed.dev/docs"),
            Some(DetectedTarget::ExternalUrl {
                url: SharedString::from("https://zed.dev/docs"),
                is_mailto: false,
            })
        );

        assert_eq!(
            detect_target_from_selection("dev@example.com"),
            Some(DetectedTarget::ExternalUrl {
                url: SharedString::from("mailto:dev@example.com"),
                is_mailto: true,
            })
        );

        assert_eq!(detect_target_from_selection("/help"), None);
        assert_eq!(detect_target_from_selection("Node.js"), None);
        assert_eq!(detect_target_from_selection("2026/12/05"), None);
        assert_eq!(
            detect_target_from_selection("plain selected sentence"),
            None
        );

        assert_eq!(
            classify_markdown_href(
                "file:///C:/Projects/Demo/crates/chat_ui/src/diff_card.rs#L41-L52"
            ),
            Some(DetectedTarget::LocalFile {
                raw: SharedString::from(
                    "file:///C:/Projects/Demo/crates/chat_ui/src/diff_card.rs#L41-L52"
                ),
                file_path: SharedString::from("C:/Projects/Demo/crates/chat_ui/src/diff_card.rs"),
                display_path: SharedString::from(
                    "C:/Projects/Demo/crates/chat_ui/src/diff_card.rs:41"
                ),
                line: Some(41),
                column: None,
            })
        );

        assert_eq!(
            classify_markdown_href("file://localhost/c%3A/Projects/My%20Repo/a.rs#L10"),
            Some(DetectedTarget::LocalFile {
                raw: SharedString::from("file://localhost/c%3A/Projects/My%20Repo/a.rs#L10"),
                file_path: SharedString::from("c:/Projects/My Repo/a.rs"),
                display_path: SharedString::from("c:/Projects/My Repo/a.rs:10"),
                line: Some(10),
                column: None,
            })
        );

        assert_eq!(
            detect_target_from_selection("/C:/Projects/Demo/src/lib.rs:12"),
            Some(DetectedTarget::LocalFile {
                raw: SharedString::from("/C:/Projects/Demo/src/lib.rs:12"),
                file_path: SharedString::from("C:/Projects/Demo/src/lib.rs"),
                display_path: SharedString::from("C:/Projects/Demo/src/lib.rs:12"),
                line: Some(12),
                column: None,
            })
        );

        assert_eq!(
            classify_markdown_href("file://remote.example/share/secret.txt"),
            None
        );

        assert_eq!(detect_target_from_selection("横向滚动"), None);
        assert_eq!(detect_target_from_selection("单行文本选区"), None);
    }

    #[test]
    fn extract_selected_text_spans_user_bubble_paragraphs_and_code_block() {
        let user_row = Rc::new(PreparedRow::UserMessage(UserRow {
            key: SharedString::from("u-1"),
            item_id: TranscriptItemId::from("u-1"),
            turn: 1,
            text: SharedString::from("Inspect foo()"),
            attachments: Vec::new(),
            references: Vec::new(),
            created_at_ms: 1000,
        }));

        let md = "First paragraph.\n\n```rust\nfn foo() {}\n```\n\nClosing note.";

        let blocks = parse_markdown_blocks(md, false)
            .into_iter()
            .map(Arc::new)
            .collect();

        let assistant_row = Rc::new(PreparedRow::AssistantMarkdown(AssistantRow {
            key: SharedString::from("a-1"),
            item_id: TranscriptItemId::from("a-1"),
            turn: 1,
            preview_text: Some(SharedString::from("First paragraph.")),
            blocks,
            stable_block_count: 0,
            images: Vec::new(),
            async_questions: None,
            streaming: false,
            created_at_ms: 1500,
        }));

        let rows = vec![user_row, assistant_row];

        let selection = TranscriptSelection {
            anchor: SelectionPoint {
                row_key: SharedString::from("u-1"),
                row_index: 0,
                segment_index: 0,
                byte_offset: 8,
            },
            focus: SelectionPoint {
                row_key: SharedString::from("a-1"),
                row_index: 1,
                segment_index: 2,
                byte_offset: 7,
            },
        };

        let extracted = extract_selected_text(
            &rows,
            &selection,
            &HashSet::new(),
            &AnimatedDisclosureSet::new(),
            &AnimatedDisclosureSet::new(),
            &AnimatedDisclosureSet::new(),
        );

        assert_eq!(
            extracted,
            "foo()\n\nFirst paragraph.\n\nfn foo() {}\n\nClosing"
        );
    }

    #[test]
    fn extract_selected_text_preserves_display_and_inline_math() {
        let md = "Energy $E = mc^2$ satisfies\n\n$$\n\\sum_{i=1}^n i\n$$\n\nEnd.";

        let blocks = parse_markdown_blocks(md, false)
            .into_iter()
            .map(Arc::new)
            .collect();

        let assistant_row = Rc::new(PreparedRow::AssistantMarkdown(AssistantRow {
            key: SharedString::from("a-math"),
            item_id: TranscriptItemId::from("a-math"),
            turn: 1,
            preview_text: Some(SharedString::from("Energy E = mc^2 satisfies")),
            blocks,
            stable_block_count: 3,
            images: Vec::new(),
            async_questions: None,
            streaming: false,
            created_at_ms: 1500,
        }));

        let rows = vec![assistant_row];

        let selection = TranscriptSelection {
            anchor: SelectionPoint {
                row_key: SharedString::from("a-math"),
                row_index: 0,
                segment_index: 0,
                byte_offset: 0,
            },
            focus: SelectionPoint {
                row_key: SharedString::from("a-math"),
                row_index: 0,
                segment_index: 2,
                byte_offset: 4,
            },
        };

        let extracted = extract_selected_text(
            &rows,
            &selection,
            &HashSet::new(),
            &AnimatedDisclosureSet::new(),
            &AnimatedDisclosureSet::new(),
            &AnimatedDisclosureSet::new(),
        );

        assert_eq!(
            extracted,
            "Energy E = mc^2 satisfies\n\n$$\n\\sum_{i=1}^n i\n$$\n\nEnd."
        );
    }

    #[test]
    fn inline_math_layout_hit_tests_and_merges_adjacent_selection_rects() {
        let text = "a E=mc^2 b";

        let layout = InlineMathLayout {
            lines: vec![InlineMathLayoutLine {
                top: px(10.0),
                height: px(24.0),
                pieces: vec![
                    InlineMathLayoutPiece::Math {
                        byte_range: 2..8,
                        x: px(20.0),
                        width: px(50.0),
                    },
                    InlineMathLayoutPiece::Math {
                        byte_range: 8..10,
                        x: px(70.5),
                        width: px(16.0),
                    },
                ],
            }],
        };

        assert_eq!(
            layout.closest_index_for_position(point(px(30.0), px(20.0)), text),
            Ok(2)
        );
        assert_eq!(
            layout.closest_index_for_position(point(px(60.0), px(20.0)), text),
            Ok(8)
        );
        assert_eq!(
            layout.closest_index_for_position(point(px(10.0), px(20.0)), text),
            Err(2)
        );

        // Character hit-testing keeps hits inside the formula's range even on its right half.
        assert_eq!(
            layout.index_for_position(point(px(30.0), px(20.0)), text),
            Ok(2)
        );
        assert_eq!(
            layout.index_for_position(point(px(60.0), px(20.0)), text),
            Ok(2)
        );
        assert_eq!(
            layout.index_for_position(point(px(10.0), px(20.0)), text),
            Err(2)
        );

        let rects = layout.compute_range_rects(text, 2..10);

        assert_eq!(rects.len(), 1, "adjacent rects on one line should merge");
        assert_eq!(rects[0].left(), px(20.0));
        assert_eq!(rects[0].right(), px(86.5));
        assert_eq!(rects[0].top(), px(10.0));
        assert_eq!(rects[0].size.height, px(24.0));
    }

    #[test]
    fn non_whitespace_probe_and_prefix_handle_whitespace_bounds_and_multiline() {
        let rows = vec![
            Rc::new(PreparedRow::UserMessage(UserRow {
                key: SharedString::from("u-ws"),
                item_id: TranscriptItemId::from("u-ws"),
                turn: 1,
                text: SharedString::from("   \t  "),
                attachments: Vec::new(),
                references: Vec::new(),
                created_at_ms: 1000,
            })),
            Rc::new(PreparedRow::UserMessage(UserRow {
                key: SharedString::from("u-one"),
                item_id: TranscriptItemId::from("u-one"),
                turn: 1,
                text: SharedString::from("  src/main.rs:42  "),
                attachments: Vec::new(),
                references: Vec::new(),
                created_at_ms: 1100,
            })),
            Rc::new(PreparedRow::UserMessage(UserRow {
                key: SharedString::from("u-two"),
                item_id: TranscriptItemId::from("u-two"),
                turn: 2,
                text: SharedString::from("second line"),
                attachments: Vec::new(),
                references: Vec::new(),
                created_at_ms: 1200,
            })),
        ];

        let empty_set = HashSet::new();
        let empty_disclosures = AnimatedDisclosureSet::new();

        let ws_only = TranscriptSelection {
            anchor: SelectionPoint {
                row_key: SharedString::from("u-ws"),
                row_index: 0,
                segment_index: 0,
                byte_offset: 0,
            },
            focus: SelectionPoint {
                row_key: SharedString::from("u-ws"),
                row_index: 0,
                segment_index: 0,
                byte_offset: 6,
            },
        };

        assert!(!has_non_whitespace_selection(
            &rows,
            &ws_only,
            &empty_set,
            &empty_disclosures,
            &empty_disclosures,
            &empty_disclosures,
        ));
        assert_eq!(
            extract_selected_text_prefix(
                &rows,
                &ws_only,
                &empty_set,
                &empty_disclosures,
                &empty_disclosures,
                &empty_disclosures,
                64,
            ),
            None
        );

        let single_line = TranscriptSelection {
            anchor: SelectionPoint {
                row_key: SharedString::from("u-one"),
                row_index: 1,
                segment_index: 0,
                byte_offset: 0,
            },
            focus: SelectionPoint {
                row_key: SharedString::from("u-one"),
                row_index: 1,
                segment_index: 0,
                byte_offset: 18,
            },
        };

        assert!(has_non_whitespace_selection(
            &rows,
            &single_line,
            &empty_set,
            &empty_disclosures,
            &empty_disclosures,
            &empty_disclosures,
        ));
        assert_eq!(
            extract_selected_text_prefix(
                &rows,
                &single_line,
                &empty_set,
                &empty_disclosures,
                &empty_disclosures,
                &empty_disclosures,
                64,
            ),
            Some("src/main.rs:42".to_string())
        );
        assert_eq!(
            extract_selected_text_prefix(
                &rows,
                &single_line,
                &empty_set,
                &empty_disclosures,
                &empty_disclosures,
                &empty_disclosures,
                8,
            ),
            None
        );

        let cross_row = TranscriptSelection {
            anchor: SelectionPoint {
                row_key: SharedString::from("u-one"),
                row_index: 1,
                segment_index: 0,
                byte_offset: 0,
            },
            focus: SelectionPoint {
                row_key: SharedString::from("u-two"),
                row_index: 2,
                segment_index: 0,
                byte_offset: 6,
            },
        };

        assert_eq!(
            extract_selected_text_prefix(
                &rows,
                &cross_row,
                &empty_set,
                &empty_disclosures,
                &empty_disclosures,
                &empty_disclosures,
                64,
            ),
            None
        );
    }

    #[test]
    fn selection_extraction_job_matches_sync_extract_across_large_row_span() {
        use nmd_protocol::chat::ToolCallStatus;

        use crate::grouper::{SemanticWorkGroup, WorkGroupRow, WorkStep};

        let mut rows = Vec::with_capacity(80);
        let mut work_groups = AnimatedDisclosureSet::new();
        let mut semantic_groups = AnimatedDisclosureSet::new();
        let mut tool_steps = AnimatedDisclosureSet::new();

        for idx in 0..80usize {
            let key = SharedString::from(format!("row-{idx}"));

            if idx == 10 || idx == 50 {
                let semantic_id = SharedString::from(format!("sem-{idx}"));
                let step_id = SharedString::from(format!("step-{idx}"));

                if idx == 10 {
                    work_groups.open_immediately(key.clone());
                    semantic_groups.open_immediately(semantic_id.clone());
                    tool_steps.open_immediately(step_id.clone());
                }

                rows.push(Rc::new(PreparedRow::WorkGroup(WorkGroupRow {
                    key,
                    turn: idx as u32 + 1,
                    streaming: false,
                    waiting_approval: false,
                    outcome: None,
                    started_at_ms: 1000,
                    ended_at_ms: Some(1200),
                    focus_label: SharedString::from("working"),
                    semantic_groups: vec![SemanticWorkGroup {
                        id: semantic_id,
                        summary: SharedString::from("step"),
                        steps: vec![
                            WorkStep::Thought {
                                id: SharedString::from(format!("thought-{idx}")),
                                item_id: TranscriptItemId::from(format!("t-{idx}")),
                                text: SharedString::from(format!("thought body {idx}")),
                            },
                            WorkStep::Command {
                                id: step_id,
                                summary: SharedString::from("run"),
                                status: ToolCallStatus::Completed,
                                exit_code: Some(0),
                                input: Some(SharedString::from("echo hi")),
                                input_display: Some(SharedString::from("echo hi")),
                                output: Some(SharedString::from("hi")),
                                output_display: Some(SharedString::from("hi")),
                                images: Vec::new(),
                            },
                        ],
                    }],
                    viewed_images: Vec::new(),
                    html_renders: Vec::new(),
                    plan_completed: 0,
                    plan_total: 0,
                    plan_steps: Vec::new(),
                })));
            } else {
                rows.push(Rc::new(PreparedRow::UserMessage(UserRow {
                    key,
                    item_id: TranscriptItemId::from(format!("u-{idx}")),
                    turn: idx as u32 + 1,
                    text: SharedString::from(format!("Line {idx}")),
                    attachments: Vec::new(),
                    references: Vec::new(),
                    created_at_ms: 1000 + idx as u64,
                })));
            }
        }

        let selection = TranscriptSelection {
            anchor: SelectionPoint {
                row_key: SharedString::from("row-0"),
                row_index: 0,
                segment_index: 0,
                byte_offset: 0,
            },
            focus: SelectionPoint {
                row_key: SharedString::from("row-79"),
                row_index: 79,
                segment_index: 0,
                byte_offset: 7,
            },
        };

        assert!(selection_row_span(&selection, rows.len()) > ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD);

        let expected = extract_selected_text(
            &rows,
            &selection,
            &HashSet::new(),
            &work_groups,
            &semantic_groups,
            &tool_steps,
        );

        let job = SelectionExtractionJob::prepare(
            &rows,
            &selection,
            &HashSet::new(),
            &work_groups,
            &semantic_groups,
            &tool_steps,
        )
        .expect("large selection should build a background job");

        let actual = job.run();

        assert_eq!(actual, expected);
        assert!(actual.contains("thought body 10"));
        assert!(actual.contains("echo hi"));
        assert!(!actual.contains("thought body 50"));
    }
}
