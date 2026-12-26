//! Cross-paragraph and cross-code-block transcript selection model, `SelectableTextElement`,
//! smart link/file path detection, and document-level text extraction.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::mem;
use std::ops::{ControlFlow, Range};
use std::panic::Location;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, AvailableSpace, Bounds, ContentMask, Corners, CursorStyle, Element, ElementId, Font,
    GlobalElementId, HighlightStyle, Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId,
    Pixels, Point, ShapedLine, SharedString, Size, StyledText, TextLayout, TextRun, Window,
    WrappedLineLayout, fill, point, px,
};
use nmd_base::id::TranscriptItemId;
use nmd_base::path::{
    is_windows_drive_path, parse_file_uri_to_local_path, starts_with_ignore_ascii_case,
    strip_windows_drive_leading_slash,
};
use nmd_base::text::is_cjk;
use nmd_ui::{
    AnimatedDisclosureSet, DisclosureMountSnapshot, StreamFadeConfig, StreamFadeSegmentKey,
    StreamFadeSpec, apply_stream_fade_to_highlights, schedule_view_frame_tick,
};
use rustc_hash::FxHashMap;

use crate::cache_util::ContentDigest;
use crate::chat_find::{
    FindSegmentKey, PreparedRowSegment, RowFindHighlights, visit_prepared_row_segments,
};
use crate::disclosures::{DisclosureKind, DisclosureMountQuery};
use crate::grouper::{PreparedRow, WorkStep};
use crate::markdown::{
    INITIAL_VISIBLE_TABLE_ROWS, MarkdownTreeNode, code_block_key, resolve_visible_code_slice,
    table_block_key,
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

const KNOWN_FILE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "json", "jsonc", "toml", "yaml",
    "yml", "md", "mdx", "css", "scss", "html", "htm", "svg", "png", "jpg", "jpeg", "webp", "gif",
    "pdf", "sql", "sh", "bash", "zsh", "py", "go", "java", "kt", "cpp", "cc", "cxx", "hpp", "h",
    "c", "cs", "rb", "php", "swift", "vue", "svelte", "txt", "xml", "ini", "cfg", "conf", "lock",
    "env", "zig", "lua", "wgsl",
];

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
        self.apply_reconciled_indices(anchor_ix, focus_ix)
    }

    /// O(1) variant of `reconcile_row_indices` using a precomputed `row_key -> row_index` map.
    pub fn reconcile_row_indices_from_map(
        &mut self,
        index_by_key: &FxHashMap<SharedString, usize>,
    ) -> bool {
        let anchor_ix = index_by_key.get(&self.anchor.row_key).copied();
        let focus_ix = index_by_key.get(&self.focus.row_key).copied();
        self.apply_reconciled_indices(anchor_ix, focus_ix)
    }

    fn apply_reconciled_indices(
        &mut self,
        anchor_ix: Option<usize>,
        focus_ix: Option<usize>,
    ) -> bool {
        match (anchor_ix, focus_ix) {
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

impl InlineMathLayoutPiece {
    fn span(&self) -> (Pixels, Pixels, &Range<usize>) {
        match self {
            Self::Text {
                byte_range,
                x,
                width,
                ..
            }
            | Self::Math {
                byte_range,
                x,
                width,
            } => (*x, *width, byte_range),
        }
    }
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

        let last_line = self.lines.last().expect("non-empty lines");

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

        let (first_x, _, first_range) = first_piece.span();

        if pos.x < first_x {
            return Err(first_range.start);
        }

        for piece in &line.pieces {
            let (x, width, _) = piece.span();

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
                        let local = if closest {
                            Some(shaped.closest_index_for_x(pos.x - *x))
                        } else {
                            shaped.index_for_x(pos.x - *x)
                        };

                        match local {
                            Some(ix) => Ok(text
                                .floor_char_boundary((byte_range.start + ix).min(byte_range.end))),
                            None => Err(byte_range.end),
                        }
                    }
                    InlineMathLayoutPiece::Math {
                        byte_range,
                        x,
                        width,
                    } => Ok(if closest && pos.x >= *x + *width * 0.5 {
                        byte_range.end
                    } else {
                        byte_range.start
                    }),
                };
            }
        }

        let (_, _, last_range) = line.pieces.last().expect("non-empty line pieces").span();
        Err(last_range.end)
    }

    pub fn compute_range_rects(&self, text: &str, byte_range: Range<usize>) -> Vec<Bounds<Pixels>> {
        let Some(clamped) = clamp_text_range(text, byte_range) else {
            return Vec::new();
        };

        let mut rects: Vec<Bounds<Pixels>> = Vec::new();

        for line in &self.lines {
            for piece in &line.pieces {
                let (_, _, piece_range) = piece.span();

                if clamped.end <= piece_range.start || clamped.start >= piece_range.end {
                    continue;
                }

                let (rect_x, rect_w) = match piece {
                    InlineMathLayoutPiece::Text {
                        byte_range,
                        x,
                        shaped,
                        ..
                    } => {
                        let local_start = clamped.start.max(byte_range.start) - byte_range.start;
                        let local_end = clamped.end.min(byte_range.end) - byte_range.start;
                        let x0 = *x + shaped.x_for_index(local_start);
                        let x1 = *x + shaped.x_for_index(local_end);
                        (x0, (x1 - x0).max(px(2.0)))
                    }
                    InlineMathLayoutPiece::Math { x, width, .. } => (*x, (*width).max(px(2.0))),
                };

                let next = Bounds::new(point(rect_x, line.top), Size::new(rect_w, line.height));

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

impl RegisteredTextSegment {
    fn point_at(&self, byte_offset: usize) -> SelectionPoint {
        SelectionPoint {
            row_key: self.id.row_key.clone(),
            row_index: self.row_index,
            segment_index: self.id.segment_index,
            byte_offset,
        }
    }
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

        if let Some(seg) = self.segments.iter().find(|seg| seg.bounds.contains(&pos)) {
            let offset = clamped_position_index(&seg.layout, &seg.text, pos, true);
            return Some(seg.point_at(offset));
        }

        if let Some(seg) = self
            .segments
            .iter()
            .filter(|s| pos.y >= s.bounds.top() && pos.y <= s.bounds.bottom())
            .min_by(|a, b| {
                let dx = |s: &RegisteredTextSegment| {
                    f32::from(
                        (s.bounds.left() - pos.x)
                            .max(pos.x - s.bounds.right())
                            .max(px(0.0)),
                    )
                };

                dx(a).total_cmp(&dx(b))
            })
        {
            let probe_x = pos.x.clamp(seg.bounds.left(), seg.bounds.right());
            let offset =
                clamped_position_index(&seg.layout, &seg.text, point(probe_x, pos.y), true);
            return Some(seg.point_at(offset));
        }

        let above = self
            .segments
            .iter()
            .filter(|s| s.bounds.bottom() < pos.y)
            .max_by(|a, b| f32::from(a.bounds.bottom()).total_cmp(&f32::from(b.bounds.bottom())));

        let below = self
            .segments
            .iter()
            .filter(|s| s.bounds.top() > pos.y)
            .min_by(|a, b| f32::from(a.bounds.top()).total_cmp(&f32::from(b.bounds.top())));

        match (above, below) {
            (None, Some(first)) => Some(first.point_at(0)),
            (Some(last), None) => Some(last.point_at(last.text.len())),
            (Some(prev), Some(next)) => {
                if f32::from(pos.y - prev.bounds.bottom()) <= f32::from(next.bounds.top() - pos.y) {
                    Some(prev.point_at(prev.text.len()))
                } else {
                    Some(next.point_at(0))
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
        let offset = clamped_position_index(&seg.layout, &seg.text, pos, false);

        let (start_byte, end_byte) = if click_count >= 3 {
            expand_line_range(seg.text.as_ref(), offset)
        } else {
            expand_word_range(seg.text.as_ref(), offset)
        };

        (start_byte < end_byte).then(|| TranscriptSelection {
            anchor: seg.point_at(start_byte),
            focus: seg.point_at(end_byte),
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
                for rect in seg.layout.compute_range_rects(seg.text.as_ref(), range) {
                    if let Some(visible) = clip_rect(rect, seg.bounds, seg.clipped) {
                        rects.push(visible);
                    }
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
/// (`SelectableTextElement`, `InlineMathTextElement`, `CollapsibleUserTextElement`).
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
        mut self,
        display_text: SharedString,
        max_visible_height: Option<Pixels>,
    ) -> SelectableTextElement {
        let max_len = display_text.len();

        self.selection_range = self.selection_range.and_then(|range| {
            let start = range.start.min(max_len);
            let end = range.end.min(max_len);
            (start < end).then_some(start..end)
        });

        self.find_paint = self.find_paint.and_then(|mut cfg| {
            cfg.ranges.retain(|(range, _)| range.end <= max_len);
            (!cfg.ranges.is_empty()).then_some(cfg)
        });

        let mut el = SelectableTextElement::from_binding(
            StyledText::new(display_text.clone()),
            display_text,
            self,
        );
        el.max_visible_height = max_visible_height;

        el
    }
}

/// Captured hitboxes, highlight rectangles, and clip bounds shared by selectable text elements.
pub(crate) struct SelectableRunPaintState {
    text_hitbox: Hitbox,
    link_hitboxes: Vec<Hitbox>,
    find_rects: Vec<(Bounds<Pixels>, Hsla)>,
    selection_rects: Vec<Bounds<Pixels>>,
    selection_bg: Hsla,
    clip_bounds: Option<Bounds<Pixels>>,
}

/// Shared prepaint, highlight painting, and layout-measurement helpers for selectable text runs
/// across `SelectableTextElement`, `InlineMathTextElement`, and `CollapsibleUserTextElement`.
pub(crate) struct SelectableRunPaintHelper;

impl SelectableRunPaintHelper {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepaint_segment(
        binding: TextSelectionBinding,
        layout: SegmentLayout,
        bounds: Bounds<Pixels>,
        max_visible_height: Option<Pixels>,
        text: SharedString,
        links: Vec<(Range<usize>, SharedString)>,
        code_language: Option<SharedString>,
        min_fade_alpha: Option<f32>,
        window: &mut Window,
    ) -> SelectableRunPaintState {
        let (visible_bounds, clipped) = match max_visible_height {
            Some(max_h) if bounds.size.height > max_h => (
                Bounds::new(bounds.origin, Size::new(bounds.size.width, max_h)),
                true,
            ),
            _ => (bounds, false),
        };

        let text_hitbox = window.insert_hitbox(visible_bounds, HitboxBehavior::Normal);
        let mut link_hitboxes = Vec::new();

        for (range, _) in &links {
            for rect in layout.compute_range_rects(text.as_ref(), range.clone()) {
                if let Some(visible) = clip_rect(rect, visible_bounds, clipped) {
                    link_hitboxes.push(window.insert_hitbox(visible, HitboxBehavior::Normal));
                }
            }
        }

        let mut find_rects = Vec::new();

        if let Some(cfg) = &binding.find_paint {
            for (range, is_active) in &cfg.ranges {
                let color = if *is_active {
                    cfg.active_match_bg
                } else {
                    cfg.match_bg
                };

                let mut active_recorded = false;

                for rect in layout.compute_range_rects(text.as_ref(), range.clone()) {
                    let Some(visible) = clip_rect(rect, visible_bounds, clipped) else {
                        continue;
                    };
                    if *is_active && !active_recorded {
                        cfg.active_rect_out.set(Some(visible));
                        active_recorded = true;
                    }

                    find_rects.push((visible, color));
                }
            }
        }

        let selection_rects = binding
            .selection_range
            .as_ref()
            .map(|range| {
                layout
                    .compute_range_rects(text.as_ref(), range.clone())
                    .into_iter()
                    .filter_map(|rect| clip_rect(rect, visible_bounds, clipped))
                    .collect()
            })
            .unwrap_or_default();

        let selection_bg = binding.selection_bg;
        let registry = binding.registry;

        registry.borrow_mut().push(RegisteredTextSegment {
            id: binding.segment_id,
            row_index: binding.row_index,
            layout,
            text,
            bounds: visible_bounds,
            clipped,
            links,
            code_language,
            min_fade_alpha,
        });

        SelectableRunPaintState {
            text_hitbox,
            link_hitboxes,
            find_rects,
            selection_rects,
            selection_bg,
            clip_bounds: clipped.then_some(visible_bounds),
        }
    }

    pub(crate) fn paint_layers(
        state: Option<&SelectableRunPaintState>,
        window: &mut Window,
        cx: &mut App,
        paint_bg: impl FnOnce(&mut Window, &mut App),
        paint_fg: impl FnOnce(&mut Window, &mut App),
    ) {
        let Some(state) = state else {
            paint_bg(window, cx);
            paint_fg(window, cx);
            return;
        };

        window.set_cursor_style(CursorStyle::IBeam, &state.text_hitbox);

        for link_hitbox in &state.link_hitboxes {
            window.set_cursor_style(CursorStyle::PointingHand, link_hitbox);
        }

        let paint_inner = |window: &mut Window, cx: &mut App| {
            paint_bg(window, cx);

            for (rect, color) in &state.find_rects {
                window.paint_quad(fill(*rect, *color).corner_radii(Corners::all(px(3.0))));
            }

            for rect in &state.selection_rects {
                window.paint_quad(
                    fill(*rect, state.selection_bg).corner_radii(Corners::all(px(3.0))),
                );
            }

            paint_fg(window, cx);
        };

        if let Some(clip) = state.clip_bounds {
            window.with_content_mask(Some(ContentMask::new(clip)), |window| {
                paint_inner(window, cx);
            });
        } else {
            paint_inner(window, cx);
        }
    }

    pub(crate) fn widths_approx_equal(a: Pixels, b: Pixels) -> bool {
        let (af, bf) = (f32::from(a), f32::from(b));
        (af.is_infinite() && bf.is_infinite()) || (af - bf).abs() < 0.5
    }

    pub(crate) fn resolve_definite_wrap_width(
        known: Option<Pixels>,
        available: AvailableSpace,
    ) -> Option<Pixels> {
        known
            .or(match available {
                AvailableSpace::Definite(w) => Some(w),
                _ => None,
            })
            .map(|w| w.max(px(1.0)))
    }

    pub(crate) fn shape_single_run_line(
        window: &Window,
        text: SharedString,
        font: &Font,
        font_size: Pixels,
        color: Hsla,
    ) -> ShapedLine {
        let run = TextRun {
            len: text.len(),
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        window
            .text_system()
            .shape_line(text, font_size, &[run], None)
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

        let (segment_key, use_preview) = match lookup? {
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

        let ranges: Vec<(Range<usize>, bool)> = raw_ranges
            .iter()
            .enumerate()
            .filter(|(_, range)| range.end <= rendered_len)
            .map(|(local_idx, range)| {
                let is_active =
                    spec.active_match == Some((segment_key, base_match_index + local_idx));
                (range.clone(), is_active)
            })
            .collect();

        (!ranges.is_empty()).then(|| FindPaintConfig {
            ranges,
            match_bg: spec.match_bg,
            active_match_bg: spec.active_match_bg,
            active_rect_out: Rc::clone(&spec.active_rect_out),
        })
    }

    fn next_segment_index(&self) -> u32 {
        let idx = self.next_segment.get();
        self.next_segment.set(idx + 1);
        idx
    }

    /// Advances the selection segment counter and looks up find status for a rasterized/preview
    /// block (display math, Mermaid diagram, HTML preview) so subsequent paragraphs retain exact
    /// selection indices and active non-text hits can report card bounds for centering.
    pub fn reserve_non_text_segment(
        &self,
        find_key: FindSegmentKey,
        searchable_text: &str,
    ) -> NonTextSegmentState {
        let segment_index = self.next_segment_index();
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
        let segment_index = self.next_segment_index();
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
        let binding = self.allocate_text_binding(&text, find_lookup);
        let mut el = SelectableTextElement::from_binding(styled_text, text, binding);
        el.links = links;
        el.code_language = code_language;
        el
    }

    pub fn wrap_streaming_text(
        &self,
        text: SharedString,
        base_highlights: Vec<(Range<usize>, HighlightStyle)>,
        links: Vec<(Range<usize>, SharedString)>,
        code_language: Option<SharedString>,
        stream_fade: Option<StreamFadeSpec<'_, TranscriptItemId>>,
        find_lookup: Option<FindSegmentLookup>,
    ) -> SelectableTextElement {
        self.wrap_streaming_text_inner(
            text,
            Cow::Owned(base_highlights),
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
        stream_fade: Option<StreamFadeSpec<'_, TranscriptItemId>>,
        find_lookup: Option<FindSegmentLookup>,
    ) -> SelectableTextElement {
        self.wrap_streaming_text_inner(
            text,
            Cow::Borrowed(base_highlights.unwrap_or(&[])),
            links,
            code_language,
            stream_fade,
            find_lookup,
        )
    }

    fn wrap_streaming_text_inner(
        &self,
        text: SharedString,
        base_highlights: Cow<'_, [(Range<usize>, HighlightStyle)]>,
        links: Vec<(Range<usize>, SharedString)>,
        code_language: Option<SharedString>,
        stream_fade: Option<StreamFadeSpec<'_, TranscriptItemId>>,
        find_lookup: Option<FindSegmentLookup>,
    ) -> SelectableTextElement {
        let binding = self.allocate_text_binding(&text, find_lookup);
        let segment_index = binding.segment_id.segment_index;

        let resolved_fade = stream_fade.map(|spec| {
            let (segment, fade_binding) = match spec {
                StreamFadeSpec::Auto(b) => (StreamFadeSegmentKey::Auto(segment_index), b),
                StreamFadeSpec::Keyed { segment, binding } => {
                    (StreamFadeSegmentKey::Keyed(segment), binding)
                }
            };

            StreamFadeConfig {
                item_id: fade_binding.item_id.clone(),
                segment,
                params: fade_binding.params,
                states: Rc::clone(fade_binding.states),
            }
        });

        let (styled_text, pending_highlights) = if resolved_fade.is_some() {
            (
                StyledText::new(text.clone()),
                Some(base_highlights.into_owned()),
            )
        } else if !base_highlights.is_empty() {
            let styled = match base_highlights {
                Cow::Owned(v) => StyledText::new(text.clone()).with_highlights(v),
                Cow::Borrowed(spans) => {
                    StyledText::new(text.clone()).with_highlights(spans.iter().cloned())
                }
            };

            (styled, None)
        } else {
            (StyledText::new(text.clone()), None)
        };

        let mut el = SelectableTextElement::from_binding(styled_text, text, binding);
        el.base_highlights = pending_highlights;
        el.stream_fade = resolved_fade;
        el.links = links;
        el.code_language = code_language;

        el
    }
}

/// Custom GPUI `Element` wrapping `StyledText` to register frame text geometry, show native
/// text/link cursors, and paint pixel-accurate multi-line selection backgrounds beneath glyphs.
pub struct SelectableTextElement {
    styled_text: StyledText,
    base_highlights: Option<Vec<(Range<usize>, HighlightStyle)>>,
    stream_fade: Option<StreamFadeConfig<TranscriptItemId>>,
    min_fade_alpha: Option<f32>,
    text: SharedString,
    links: Vec<(Range<usize>, SharedString)>,
    code_language: Option<SharedString>,
    max_visible_height: Option<Pixels>,
    binding: Option<TextSelectionBinding>,
}

impl SelectableTextElement {
    fn from_binding(
        styled_text: StyledText,
        text: SharedString,
        binding: TextSelectionBinding,
    ) -> Self {
        Self {
            styled_text,
            base_highlights: None,
            stream_fade: None,
            min_fade_alpha: None,
            text,
            links: Vec::new(),
            code_language: None,
            max_visible_height: None,
            binding: Some(binding),
        }
    }
}

pub struct SelectableTextPrepaint(Option<SelectableRunPaintState>);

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
        let mut applied_fade = false;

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
                    schedule_view_frame_tick(window, cx, interval);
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
                applied_fade = true;
            }
        }

        if !applied_fade
            && let Some(base) = self.base_highlights.take()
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

        let state = self.binding.take().map(|binding| {
            SelectableRunPaintHelper::prepaint_segment(
                binding,
                SegmentLayout::Text(layout),
                bounds,
                self.max_visible_height,
                mem::take(&mut self.text),
                mem::take(&mut self.links),
                self.code_language.take(),
                self.min_fade_alpha,
                window,
            )
        });

        SelectableTextPrepaint(state)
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
        let layout = self.styled_text.layout();

        SelectableRunPaintHelper::paint_layers(
            prepaint.0.as_ref(),
            window,
            cx,
            |window, cx| {
                let _ = layout.paint_background(window, cx);
            },
            |window, cx| {
                let _ = layout.paint_foreground(window, cx);
            },
        );
    }
}

fn clamp_text_range(text: &str, byte_range: Range<usize>) -> Option<Range<usize>> {
    if text.is_empty() || byte_range.start >= byte_range.end {
        return None;
    }
    let start = text.floor_char_boundary(byte_range.start.min(text.len()));
    let end = text.floor_char_boundary(byte_range.end.min(text.len()));
    (start < end).then_some(start..end)
}

fn clip_rect(
    rect: Bounds<Pixels>,
    visible_bounds: Bounds<Pixels>,
    clipped: bool,
) -> Option<Bounds<Pixels>> {
    if !clipped {
        return Some(rect);
    }
    let c = rect.intersect(&visible_bounds);
    (c.size.width > px(0.0) && c.size.height > px(0.0)).then_some(c)
}

fn wrap_boundary_pos(
    wrapped_line: &WrappedLineLayout,
    boundary_ix: usize,
    fallback: (usize, Pixels),
) -> (usize, Pixels) {
    let boundary = wrapped_line.wrap_boundaries[boundary_ix];

    wrapped_line
        .unwrapped_layout
        .runs
        .get(boundary.run_ix)
        .and_then(|run| run.glyphs.get(boundary.glyph_ix))
        .map_or(fallback, |glyph| (glyph.index, glyph.position.x))
}

/// Computes exact per-visual-line highlight rectangles for `byte_range` inside `layout`.
pub fn compute_range_rects(
    layout: &TextLayout,
    text: &str,
    byte_range: Range<usize>,
) -> Vec<Bounds<Pixels>> {
    let Some(clamped) = clamp_text_range(text, byte_range) else {
        return Vec::new();
    };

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

        if clamped.end > logical_start_byte && clamped.start <= logical_end_byte {
            let local_start = clamped.start.saturating_sub(logical_start_byte);
            let local_end = (clamped.end - logical_start_byte).min(logical_len);
            let includes_trailing_newline = clamped.end > logical_end_byte;
            let full_end = (logical_len, wrapped_line.unwrapped_layout.width);

            for vis_ix in 0..=wrap_count {
                let (vis_start_idx, vis_start_x) = if vis_ix == 0 {
                    (0, Pixels::ZERO)
                } else {
                    wrap_boundary_pos(wrapped_line, vis_ix - 1, (0, Pixels::ZERO))
                };

                let (vis_end_idx, vis_end_x) = if vis_ix < wrap_count {
                    wrap_boundary_pos(wrapped_line, vis_ix, full_end)
                } else {
                    full_end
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

                    rects.push(Bounds::new(
                        point(bounds.origin.x + start_x, vis_y),
                        Size::new((end_x - start_x).max(px(2.0)), line_height),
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

    let (mut left, mut top, mut right, mut bottom) = (
        f32::from(first.left()),
        f32::from(first.top()),
        f32::from(first.right()),
        f32::from(first.bottom()),
    );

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

fn clamped_position_index(
    layout: &SegmentLayout,
    text: &str,
    pos: Point<Pixels>,
    closest: bool,
) -> usize {
    let result = if closest {
        layout.closest_index_for_position(pos, text)
    } else {
        layout.index_for_position(pos, text)
    };

    let raw = match result {
        Ok(ix) | Err(ix) => ix,
    };

    text.floor_char_boundary(raw.min(text.len()))
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || is_cjk(ch)
}

pub fn expand_word_range(text: &str, byte_offset: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }

    let offset = text.floor_char_boundary(byte_offset.min(text.len()));

    let Some(pivot) = text[offset..]
        .chars()
        .next()
        .or_else(|| text[..offset].chars().next_back())
    else {
        return (0, 0);
    };

    let target_word = is_word_char(pivot);
    let target_cjk = is_cjk(pivot);

    let matches_kind = |ch: char| {
        if target_cjk {
            is_cjk(ch)
        } else if target_word {
            is_word_char(ch) && !is_cjk(ch)
        } else {
            !is_word_char(ch) && !ch.is_whitespace()
        }
    };

    let mut start = offset;

    if text[offset..].is_empty()
        && let Some(prev) = text[..offset].chars().next_back()
    {
        start = offset - prev.len_utf8();
    }

    while let Some(prev) = text[..start].chars().next_back() {
        if !matches_kind(prev) {
            break;
        }
        start -= prev.len_utf8();
    }

    let mut end = start;

    for ch in text[start..].chars() {
        if !matches_kind(ch) {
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

#[derive(Clone, Debug)]
struct RowTextPiece {
    text: SharedString,
    join_before: &'static str,
}

fn selected_row_bounds(
    selection: &TranscriptSelection,
    row_count: usize,
) -> Option<(usize, usize)> {
    if selection.is_collapsed() || row_count == 0 {
        return None;
    }

    let (start, end) = selection.ordered();
    let row_from = start.row_index.min(row_count - 1);
    let row_to = end.row_index.min(row_count - 1);
    Some((row_from, row_to))
}

/// Returns how many rows `selection` spans within `row_count` (0 when collapsed or empty).
pub fn selection_row_span(selection: &TranscriptSelection, row_count: usize) -> usize {
    selected_row_bounds(selection, row_count).map_or(0, |(from, to)| to.saturating_sub(from) + 1)
}

fn visit_selected_row_slices<'a, R, D, F>(
    rows: impl Iterator<Item = (usize, &'a PreparedRow)>,
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    disclosures: &D,
    mut visit: F,
) where
    D: DisclosureMountQuery,
    F: FnMut(&str, &str) -> ControlFlow<R>,
{
    let mut emitted_any = false;

    for (row_idx, row) in rows {
        let pieces = collect_row_text_pieces(row, expanded_code_blocks, disclosures);
        let mut row_started = false;

        for (seg_idx, piece) in pieces.iter().enumerate() {
            let Some(range) =
                selection.range_for_segment(row_idx, seg_idx as u32, piece.text.len())
            else {
                continue;
            };
            let Some(clamped) = clamp_text_range(piece.text.as_ref(), range) else {
                continue;
            };

            let sep = if emitted_any {
                if row_started {
                    piece.join_before
                } else {
                    "\n\n"
                }
            } else {
                ""
            };

            if visit(sep, &piece.text[clamped]).is_break() {
                return;
            }

            emitted_any = true;
            row_started = true;
        }
    }
}

fn visit_selected_slice_range<R, F>(
    rows: &[Rc<PreparedRow>],
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    disclosures: &AnimatedDisclosureSet,
    visit: F,
) where
    F: FnMut(&str, &str) -> ControlFlow<R>,
{
    let Some((row_from, row_to)) = selected_row_bounds(selection, rows.len()) else {
        return;
    };

    visit_selected_row_slices(
        rows.iter()
            .enumerate()
            .take(row_to + 1)
            .skip(row_from)
            .map(|(idx, row)| (idx, row.as_ref())),
        selection,
        expanded_code_blocks,
        disclosures,
        visit,
    );
}

/// Returns whether `selection` contains at least one non-whitespace character, stopping on the
/// first matching character without concatenating the full selection.
pub fn has_non_whitespace_selection(
    rows: &[Rc<PreparedRow>],
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    disclosures: &AnimatedDisclosureSet,
) -> bool {
    let mut found = false;

    visit_selected_slice_range(
        rows,
        selection,
        expanded_code_blocks,
        disclosures,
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
    disclosures: &AnimatedDisclosureSet,
    max_chars: usize,
) -> Option<String> {
    if max_chars == 0 {
        return None;
    }

    let mut output = String::new();
    let mut output_chars = 0usize;
    let mut pending_ws = String::new();
    let mut pending_ws_chars = 0usize;
    let mut pending_ws_has_newline = false;
    let mut aborted = false;

    visit_selected_slice_range(
        rows,
        selection,
        expanded_code_blocks,
        disclosures,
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

                    if output_chars + pending_ws_chars > max_chars + 1 {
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
    disclosures: DisclosureMountSnapshot,
}

impl SelectionExtractionJob {
    pub fn prepare(
        rows: &[Rc<PreparedRow>],
        selection: &TranscriptSelection,
        expanded_code_blocks: &HashSet<SharedString>,
        disclosures: &AnimatedDisclosureSet,
    ) -> Option<Self> {
        let (row_from, row_to) = selected_row_bounds(selection, rows.len())?;
        let mut captured = Vec::with_capacity(row_to - row_from + 1);

        for (row_idx, row) in rows.iter().enumerate().take(row_to + 1).skip(row_from) {
            let selectable = match row.as_ref() {
                PreparedRow::UserMessage(_)
                | PreparedRow::AssistantMarkdown(_)
                | PreparedRow::Notice(_)
                | PreparedRow::QuestionAnswer(_) => true,
                PreparedRow::WorkGroup(group) => {
                    disclosures.is_kind_mounted(DisclosureKind::WorkGroup, group.key.as_ref())
                }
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
            disclosures: disclosures.mount_snapshot(),
        })
    }

    pub fn run(self) -> String {
        collect_selected_slices(
            self.rows.iter().map(|(idx, row)| (*idx, row)),
            &self.selection,
            &self.expanded_code_blocks,
            &self.disclosures,
        )
    }
}

fn collect_selected_slices<'a, D: DisclosureMountQuery>(
    rows: impl Iterator<Item = (usize, &'a PreparedRow)>,
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    disclosures: &D,
) -> String {
    let mut output = String::new();

    visit_selected_row_slices(
        rows,
        selection,
        expanded_code_blocks,
        disclosures,
        |sep, slice| {
            output.push_str(sep);
            output.push_str(slice);
            ControlFlow::<()>::Continue(())
        },
    );

    output
}

/// Extracts complete text for `selection` directly from `PreparedRow` entries, even when
/// intermediate rows or endpoints have scrolled out of the `ListState` viewport.
pub fn extract_selected_text(
    rows: &[Rc<PreparedRow>],
    selection: &TranscriptSelection,
    expanded_code_blocks: &HashSet<SharedString>,
    disclosures: &AnimatedDisclosureSet,
) -> String {
    let Some((row_from, row_to)) = selected_row_bounds(selection, rows.len()) else {
        return String::new();
    };

    collect_selected_slices(
        rows.iter()
            .enumerate()
            .take(row_to + 1)
            .skip(row_from)
            .map(|(idx, row)| (idx, row.as_ref())),
        selection,
        expanded_code_blocks,
        disclosures,
    )
}

fn push_piece(out: &mut Vec<RowTextPiece>, text: SharedString, join_before: &'static str) {
    out.push(RowTextPiece { text, join_before });
}

fn collect_row_text_pieces<D: DisclosureMountQuery>(
    row: &PreparedRow,
    expanded_code_blocks: &HashSet<SharedString>,
    disclosures: &D,
) -> Vec<RowTextPiece> {
    let mut pieces = Vec::new();

    visit_prepared_row_segments(row, |seg| match seg {
        PreparedRowSegment::UserMessage { text, .. } => {
            push_piece(&mut pieces, text.clone(), "\n\n")
        }
        PreparedRowSegment::Markdown { row_key, node } => {
            collect_markdown_node_pieces(node, row_key.as_ref(), expanded_code_blocks, &mut pieces);
        }
        PreparedRowSegment::Notice { message } => push_piece(&mut pieces, message.clone(), "\n\n"),
        PreparedRowSegment::QaQuestion { text, .. } => {
            push_piece(&mut pieces, SharedString::from(text.to_string()), "\n");
        }
        PreparedRowSegment::QaAnswer { text, .. } => {
            push_piece(&mut pieces, SharedString::from(text.to_string()), ": ");
        }
        PreparedRowSegment::WorkGroup(group) => {
            if !disclosures.is_kind_mounted(DisclosureKind::WorkGroup, group.key.as_ref()) {
                return;
            }

            for semantic in &group.semantic_groups {
                if !disclosures.is_kind_mounted(DisclosureKind::SemanticGroup, semantic.id.as_ref())
                {
                    continue;
                }

                for step in &semantic.steps {
                    match step {
                        WorkStep::Thought { text, .. } if !text.is_empty() => {
                            push_piece(&mut pieces, text.clone(), "\n\n");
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
                        } if disclosures.is_kind_mounted(DisclosureKind::ToolStep, id.as_ref()) => {
                            if let Some(display) = input_display
                                .clone()
                                .or_else(|| input.as_ref().map(format_tool_input_display))
                                && !display.is_empty()
                            {
                                push_piece(&mut pieces, display, "\n\n");
                            }

                            if let Some(display) = output_display
                                .clone()
                                .or_else(|| output.as_ref().map(format_command_output_display))
                                && !display.is_empty()
                            {
                                push_piece(&mut pieces, display, "\n\n");
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    pieces
}

fn collect_markdown_node_pieces(
    node: MarkdownTreeNode<'_>,
    row_key: &str,
    expanded_code_blocks: &HashSet<SharedString>,
    out: &mut Vec<RowTextPiece>,
) {
    match node {
        MarkdownTreeNode::HeadingOrParagraph { spans, .. } => {
            push_piece(out, spans.text.clone(), "\n\n");
        }
        MarkdownTreeNode::ListItemSpans { spans, .. } => {
            push_piece(out, spans.text.clone(), "\n");
        }
        MarkdownTreeNode::CodeBlock {
            block_idx,
            code,
            collapsed_preview,
            line_count,
            is_closed,
            ..
        } => {
            let is_expanded = expanded_code_blocks.contains(&code_block_key(row_key, block_idx));

            let visible = resolve_visible_code_slice(
                code,
                collapsed_preview,
                ContentDigest::ZERO,
                None,
                line_count,
                is_closed,
                is_expanded,
            );
            push_piece(out, visible.text, "\n\n");
        }
        MarkdownTreeNode::MathBlock { latex, .. } => {
            if !latex.is_empty() {
                push_piece(out, SharedString::from(format!("$$\n{latex}\n$$")), "\n\n");
            }
        }
        MarkdownTreeNode::Table {
            block_idx,
            headers,
            rows,
            ..
        } => {
            let is_expanded = expanded_code_blocks.contains(&table_block_key(row_key, block_idx));

            let visible_rows = if !is_expanded && rows.len() > INITIAL_VISIBLE_TABLE_ROWS {
                &rows[..INITIAL_VISIBLE_TABLE_ROWS]
            } else {
                rows
            };

            for (col_idx, header) in headers.iter().enumerate() {
                push_piece(
                    out,
                    header.text.clone(),
                    if col_idx == 0 { "\n\n" } else { "\t" },
                );
            }

            for row in visible_rows {
                for (col_idx, cell) in row.iter().enumerate() {
                    push_piece(
                        out,
                        cell.text.clone(),
                        if col_idx == 0 { "\n" } else { "\t" },
                    );
                }
            }
        }
        MarkdownTreeNode::Image { .. } => {}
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

fn detect_external_url(candidate: &str, reject_whitespace: bool) -> Option<DetectedTarget> {
    if reject_whitespace && candidate.chars().any(char::is_whitespace) {
        return None;
    }

    if starts_with_ignore_ascii_case(candidate, "http://")
        || starts_with_ignore_ascii_case(candidate, "https://")
    {
        return Some(DetectedTarget::ExternalUrl {
            url: SharedString::from(candidate.to_string()),
            is_mailto: false,
        });
    }
    if starts_with_ignore_ascii_case(candidate, "mailto:") {
        return Some(DetectedTarget::ExternalUrl {
            url: SharedString::from(candidate.to_string()),
            is_mailto: true,
        });
    }

    None
}

/// Classifies an inline Markdown link `href` into either an external URL/mailto or a local path.
pub fn classify_markdown_href(raw_href: &str) -> Option<DetectedTarget> {
    let trimmed = raw_href.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    detect_external_url(trimmed, false).or_else(|| parse_local_file_target(trimmed, true))
}

/// Inspects selected plain text to detect a single external URL, email, or local file path.
pub fn detect_target_from_selection(raw_text: &str) -> Option<DetectedTarget> {
    let candidate = strip_selection_wrappers(raw_text);

    if candidate.len() < 2
        || candidate.len() > MAX_DETECTION_CANDIDATE_CHARS
        || candidate.contains(['\n', '\r'])
    {
        return None;
    }
    if let Some(target) = detect_external_url(candidate, true) {
        return Some(target);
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

    let (base_path, line, column) = if starts_with_ignore_ascii_case(candidate, "file://") {
        let (raw_base, line, column) = split_location_suffix(candidate);
        let uri_clean = raw_base.split(['?', '#']).next().unwrap_or(raw_base);
        (parse_file_uri_to_local_path(uri_clean)?, line, column)
    } else {
        if let Some(colon) = candidate.find(':') {
            let prefix = &candidate[..colon];
            let is_win_drive = is_windows_drive_path(candidate) && candidate.len() >= 3;

            let is_scheme = !prefix.is_empty()
                && prefix.as_bytes()[0].is_ascii_alphabetic()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'));

            if is_scheme && !is_win_drive && !prefix.contains('.') {
                return None;
            }
        }

        let (raw_base, line, column) = split_location_suffix(candidate);

        (
            strip_windows_drive_leading_slash(raw_base).to_string(),
            line,
            column,
        )
    };

    if base_path.is_empty()
        || base_path
            .chars()
            .any(|ch| matches!(ch, '<' | '>' | '"' | '|' | '?' | '*' | '`'))
    {
        return None;
    }
    if !from_href && !looks_like_local_path(&base_path, line.is_some()) {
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
                let col = rest.split('-').next().unwrap_or(rest).parse::<u32>().ok();
                return (base, Some(line), col);
            }
        } else if let Ok(line) = clean.split('-').next().unwrap_or(clean).parse::<u32>() {
            return (base, Some(line), None);
        }
    }

    let valid_base = |s: &str| !s.is_empty() && !s.ends_with('/') && !s.ends_with('\\');

    if let Some((before_last, last_seg)) = input.rsplit_once(':')
        && valid_base(before_last)
        && let Ok(last_num) = last_seg
            .split('-')
            .next()
            .unwrap_or(last_seg)
            .parse::<u32>()
    {
        if let Some((base, prev_seg)) = before_last.rsplit_once(':')
            && valid_base(base)
            && let Ok(line_num) = prev_seg.parse::<u32>()
        {
            return (base, Some(line_num), Some(last_num));
        }

        return (before_last, Some(last_num), None);
    }

    (input, None, None)
}

fn looks_like_local_path(base_path: &str, has_location: bool) -> bool {
    if base_path.len() >= 4 && is_windows_drive_path(base_path) {
        return true;
    }
    if base_path.chars().any(char::is_whitespace) {
        return false;
    }
    if base_path.starts_with("./") || base_path.starts_with("../") || base_path.starts_with("~/") {
        return base_path.len() > 2;
    }

    if base_path.starts_with('/') && !base_path.starts_with("//") {
        let (count, last) = base_path
            .split('/')
            .filter(|s| !s.is_empty())
            .fold((0usize, ""), |(c, _), seg| (c + 1, seg));
        return count > 0 && (count >= 2 || has_known_extension(last) || has_location);
    }

    if base_path.contains(['/', '\\']) {
        let (count, last, all_numeric) = base_path
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .fold((0usize, "", true), |(c, _, num), seg| {
                (c + 1, seg, num && seg.bytes().all(|b| b.is_ascii_digit()))
            });

        return count >= 2
            && !all_numeric
            && (has_known_extension(last) || has_location || count >= 3);
    }

    !JS_FRAMEWORK_NAMES
        .iter()
        .any(|name| base_path.eq_ignore_ascii_case(name))
        && has_known_extension(base_path)
}

fn has_known_extension(filename: &str) -> bool {
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };

    !stem.is_empty()
        && !ext.is_empty()
        && ext.len() <= 12
        && KNOWN_FILE_EXTENSIONS
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
}

#[cfg(test)]
mod tests {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::ToolCallStatus;

    use super::*;
    use crate::grouper::{AssistantRow, SemanticWorkGroup, UserRow, WorkGroupRow, WorkStep};
    use crate::markdown::parse_markdown_blocks;

    fn user_row(key: &str, turn: u32, text: &str, ts: u64) -> Rc<PreparedRow> {
        Rc::new(PreparedRow::UserMessage(UserRow {
            key: SharedString::from(key.to_string()),
            item_id: TranscriptItemId::from(key),
            turn,
            text: SharedString::from(text.to_string()),
            attachments: Vec::new(),
            references: Vec::new(),
            created_at_ms: ts,
        }))
    }

    fn assistant_row(key: &str, md: &str, stable_block_count: usize) -> Rc<PreparedRow> {
        let blocks = parse_markdown_blocks(md, false)
            .into_iter()
            .map(Arc::new)
            .collect();

        Rc::new(PreparedRow::AssistantMarkdown(AssistantRow {
            key: SharedString::from(key.to_string()),
            item_id: TranscriptItemId::from(key),
            turn: 1,
            preview_text: None,
            blocks,
            stable_block_count,
            images: Vec::new(),
            async_questions: None,
            streaming: false,
            created_at_ms: 1500,
        }))
    }

    fn sel_pt(
        row_key: &str,
        row_index: usize,
        segment_index: u32,
        byte_offset: usize,
    ) -> SelectionPoint {
        SelectionPoint {
            row_key: SharedString::from(row_key.to_string()),
            row_index,
            segment_index,
            byte_offset,
        }
    }

    fn make_selection(anchor: SelectionPoint, focus: SelectionPoint) -> TranscriptSelection {
        TranscriptSelection { anchor, focus }
    }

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

        for existing in ["existing", "existing\n", "existing\n\n"] {
            assert_eq!(
                append_quote_block(existing, "quoted").as_deref(),
                Some("existing\n\n> quoted\n\n")
            );
        }
    }

    #[test]
    fn smart_detector_classifies_urls_emails_and_local_paths() {
        let local = |raw: &str, file_path: &str, display_path: &str, line, column| {
            Some(DetectedTarget::LocalFile {
                raw: SharedString::from(raw.to_string()),
                file_path: SharedString::from(file_path.to_string()),
                display_path: SharedString::from(display_path.to_string()),
                line,
                column,
            })
        };

        assert_eq!(
            detect_target_from_selection("`crates/chat_ui/src/minimap.rs:120:4`"),
            local(
                "crates/chat_ui/src/minimap.rs:120:4",
                "crates/chat_ui/src/minimap.rs",
                "crates/chat_ui/src/minimap.rs:120:4",
                Some(120),
                Some(4),
            )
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

        for rejected in [
            "/help",
            "Node.js",
            "2026/12/05",
            "plain selected sentence",
            "横向滚动",
            "单行文本选区",
        ] {
            assert_eq!(detect_target_from_selection(rejected), None);
        }

        assert_eq!(
            classify_markdown_href(
                "file:///C:/Projects/Demo/crates/chat_ui/src/diff_card.rs#L41-L52"
            ),
            local(
                "file:///C:/Projects/Demo/crates/chat_ui/src/diff_card.rs#L41-L52",
                "C:/Projects/Demo/crates/chat_ui/src/diff_card.rs",
                "C:/Projects/Demo/crates/chat_ui/src/diff_card.rs:41",
                Some(41),
                None,
            )
        );
        assert_eq!(
            classify_markdown_href("file://localhost/c%3A/Projects/My%20Repo/a.rs#L10"),
            local(
                "file://localhost/c%3A/Projects/My%20Repo/a.rs#L10",
                "c:/Projects/My Repo/a.rs",
                "c:/Projects/My Repo/a.rs:10",
                Some(10),
                None,
            )
        );
        assert_eq!(
            detect_target_from_selection("/C:/Projects/Demo/src/lib.rs:12"),
            local(
                "/C:/Projects/Demo/src/lib.rs:12",
                "C:/Projects/Demo/src/lib.rs",
                "C:/Projects/Demo/src/lib.rs:12",
                Some(12),
                None,
            )
        );
        assert_eq!(
            classify_markdown_href("file://remote.example/share/secret.txt"),
            None
        );
    }

    #[test]
    fn extract_selected_text_spans_user_bubble_paragraphs_and_code_block() {
        let rows = vec![
            user_row("u-1", 1, "Inspect foo()", 1000),
            assistant_row(
                "a-1",
                "First paragraph.\n\n```rust\nfn foo() {}\n```\n\nClosing note.",
                0,
            ),
        ];

        let selection = make_selection(sel_pt("u-1", 0, 0, 8), sel_pt("a-1", 1, 2, 7));

        let extracted = extract_selected_text(
            &rows,
            &selection,
            &HashSet::new(),
            &AnimatedDisclosureSet::new(),
        );

        assert_eq!(
            extracted,
            "foo()\n\nFirst paragraph.\n\nfn foo() {}\n\nClosing"
        );
    }

    #[test]
    fn extract_selected_text_preserves_display_and_inline_math() {
        let rows = vec![assistant_row(
            "a-math",
            "Energy $E = mc^2$ satisfies\n\n$$\n\\sum_{i=1}^n i\n$$\n\nEnd.",
            3,
        )];

        let selection = make_selection(sel_pt("a-math", 0, 0, 0), sel_pt("a-math", 0, 2, 4));

        let extracted = extract_selected_text(
            &rows,
            &selection,
            &HashSet::new(),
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
            user_row("u-ws", 1, "   \t  ", 1000),
            user_row("u-one", 1, "  src/main.rs:42  ", 1100),
            user_row("u-two", 2, "second line", 1200),
        ];

        let empty_set = HashSet::new();
        let empty_disclosures = AnimatedDisclosureSet::new();

        let ws_only = make_selection(sel_pt("u-ws", 0, 0, 0), sel_pt("u-ws", 0, 0, 6));

        assert!(!has_non_whitespace_selection(
            &rows,
            &ws_only,
            &empty_set,
            &empty_disclosures
        ));
        assert_eq!(
            extract_selected_text_prefix(&rows, &ws_only, &empty_set, &empty_disclosures, 64),
            None
        );

        let single_line = make_selection(sel_pt("u-one", 1, 0, 0), sel_pt("u-one", 1, 0, 18));

        assert!(has_non_whitespace_selection(
            &rows,
            &single_line,
            &empty_set,
            &empty_disclosures
        ));
        assert_eq!(
            extract_selected_text_prefix(&rows, &single_line, &empty_set, &empty_disclosures, 64),
            Some("src/main.rs:42".to_string())
        );
        assert_eq!(
            extract_selected_text_prefix(&rows, &single_line, &empty_set, &empty_disclosures, 8),
            None
        );

        let cross_row = make_selection(sel_pt("u-one", 1, 0, 0), sel_pt("u-two", 2, 0, 6));
        assert_eq!(
            extract_selected_text_prefix(&rows, &cross_row, &empty_set, &empty_disclosures, 64),
            None
        );
    }

    #[test]
    fn selection_extraction_job_matches_sync_extract_across_large_row_span() {
        let mut rows = Vec::with_capacity(80);
        let mut disclosures = AnimatedDisclosureSet::new();

        for idx in 0..80usize {
            let key = SharedString::from(format!("row-{idx}"));

            if idx == 10 || idx == 50 {
                let semantic_id = SharedString::from(format!("sem-{idx}"));
                let step_id = SharedString::from(format!("step-{idx}"));

                if idx == 10 {
                    disclosures.open_immediately(DisclosureKind::WorkGroup.encode(key.as_ref()));
                    disclosures.open_immediately(
                        DisclosureKind::SemanticGroup.encode(semantic_id.as_ref()),
                    );
                    disclosures.open_immediately(DisclosureKind::ToolStep.encode(step_id.as_ref()));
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
                rows.push(user_row(
                    &format!("row-{idx}"),
                    idx as u32 + 1,
                    &format!("Line {idx}"),
                    1000 + idx as u64,
                ));
            }
        }

        let selection = make_selection(sel_pt("row-0", 0, 0, 0), sel_pt("row-79", 79, 0, 7));
        assert!(selection_row_span(&selection, rows.len()) > ASYNC_SELECTION_EXTRACT_ROW_THRESHOLD);

        let expected = extract_selected_text(&rows, &selection, &HashSet::new(), &disclosures);
        let job = SelectionExtractionJob::prepare(&rows, &selection, &HashSet::new(), &disclosures)
            .expect("large selection should build a background job");
        let actual = job.run();

        assert_eq!(actual, expected);
        assert!(actual.contains("thought body 10"));
        assert!(actual.contains("echo hi"));
        assert!(!actual.contains("thought body 50"));
    }
}
