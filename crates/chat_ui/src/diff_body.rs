//! Single-node custom GPUI `Element` for diff code bodies with `O(1)` viewport row culling,
//! cross-frame `ShapedLine` LRU caching, and chunked background syntax highlighting.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::panic::Location;

use gpui::{
    App, Bounds, ContentMask, Element, ElementId, Font, FontFeatures, FontStyle, FontWeight,
    GlobalElementId, Hsla, InspectorElementId, LayoutId, Pixels, ShapedLine, SharedString, Style,
    TextAlign, TextRun, Window, fill, point, px, relative, size,
};
use nmd_i18n::tr;
use nmd_ui::Theme;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use two_face::theme::EmbeddedThemeName;

use crate::diff_stats::{DiffLineKind, DiffPreviewLine, FileDiffSummary};
use crate::highlight::{
    DIFF_HIGHLIGHT_CHUNK_LINES, DiffHighlightLookup, HighlightRequest, HighlightRun,
    HighlightedDiffLines, dispatch_highlight_requests_for_window,
    peek_or_queue_diff_chunk_highlight, resolve_syntax_theme,
};

pub const DIFF_ROW_HEIGHT_PX: f32 = 18.0;
pub const DIFF_BODY_PADDING_Y_PX: f32 = 4.0;
pub const DIFF_SHAPED_LINE_CACHE_CAPACITY: usize = 2_048;

const DIFF_SHAPED_CODE_GEN_LIMIT: usize = DIFF_SHAPED_LINE_CACHE_CAPACITY / 2;
const DIFF_GUTTER_CACHE_GEN_LIMIT: usize = 512;
const DIFF_SEPARATOR_CACHE_LIMIT: usize = 64;

const MAX_SHAPED_CODE_LINE_BYTES: usize = 4 * 1024;
const DIFF_PAD_X_PX: f32 = 8.0;
const DIFF_COL_GAP_PX: f32 = 6.0;
const DIFF_MARKER_WIDTH_PX: f32 = 12.0;
const DIFF_GUTTER_RIGHT_PAD_PX: f32 = 4.0;
const DIFF_GUTTER_FONT_SIZE_PX: f32 = 11.0;
const DIFF_SEPARATOR_PAD_X_PX: f32 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DiffShapedLineKey {
    content_hash: u64,
    line_idx: u32,
    theme_key: u64,
    font_hash: u64,
    font_size_bits: u32,
    scale_bits: u32,
    has_highlights: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DiffGutterKey {
    style_key: u64,
    font_hash: u64,
    font_size_bits: u32,
    scale_bits: u32,
    value: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DiffMarkerKey {
    theme_key: u64,
    font_hash: u64,
    font_size_bits: u32,
    scale_bits: u32,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct DiffSeparatorKey {
    theme_key: u64,
    font_hash: u64,
    font_size_bits: u32,
    scale_bits: u32,
    is_label: bool,
    text: SharedString,
}

#[derive(Default)]
struct DiffShapedLineCache {
    code_current: FxHashMap<DiffShapedLineKey, ShapedLine>,
    code_previous: FxHashMap<DiffShapedLineKey, ShapedLine>,
    gutter_current: FxHashMap<DiffGutterKey, ShapedLine>,
    gutter_previous: FxHashMap<DiffGutterKey, ShapedLine>,
    separators: FxHashMap<DiffSeparatorKey, ShapedLine>,
    markers: [Option<(DiffMarkerKey, ShapedLine)>; 2],
}

impl DiffShapedLineCache {
    fn get_or_shape_code(
        &mut self,
        key: DiffShapedLineKey,
        text: &SharedString,
        highlights: Option<&[HighlightRun]>,
        base_font: &Font,
        font_size: Pixels,
        default_fg: Hsla,
        window: &mut Window,
    ) -> &ShapedLine {
        if self.code_current.contains_key(&key) {
            return self.code_current.get(&key).expect("verified cache hit");
        }

        if let Some(promoted) = self.code_previous.remove(&key) {
            if self.code_current.len() >= DIFF_SHAPED_CODE_GEN_LIMIT {
                self.code_previous = std::mem::take(&mut self.code_current);
            }

            return self
                .code_current
                .entry(key)
                .insert_entry(promoted)
                .into_mut();
        }

        let display_text = cap_code_line_text(text);
        let runs = build_code_text_runs(display_text.as_ref(), highlights, base_font, default_fg);

        let shaped = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        if self.code_current.len() >= DIFF_SHAPED_CODE_GEN_LIMIT {
            self.code_previous = std::mem::take(&mut self.code_current);
        }

        self.code_current.entry(key).insert_entry(shaped).into_mut()
    }

    fn get_or_shape_gutter(
        &mut self,
        key: DiffGutterKey,
        line_num: usize,
        font: &Font,
        color: Hsla,
        window: &mut Window,
    ) -> &ShapedLine {
        if self.gutter_current.contains_key(&key) {
            return self.gutter_current.get(&key).expect("verified gutter hit");
        }

        if let Some(promoted) = self.gutter_previous.remove(&key) {
            if self.gutter_current.len() >= DIFF_GUTTER_CACHE_GEN_LIMIT {
                self.gutter_previous = std::mem::take(&mut self.gutter_current);
            }

            return self
                .gutter_current
                .entry(key)
                .insert_entry(promoted)
                .into_mut();
        }

        let shaped = shape_single_run(
            SharedString::from(line_num.to_string()),
            px(f32::from_bits(key.font_size_bits)),
            font,
            color,
            window,
        );

        if self.gutter_current.len() >= DIFF_GUTTER_CACHE_GEN_LIMIT {
            self.gutter_previous = std::mem::take(&mut self.gutter_current);
        }

        self.gutter_current
            .entry(key)
            .insert_entry(shaped)
            .into_mut()
    }

    fn get_or_shape_marker(
        &mut self,
        slot: usize,
        key: DiffMarkerKey,
        symbol: &'static str,
        font: &Font,
        color: Hsla,
        window: &mut Window,
    ) -> &ShapedLine {
        let hit = self.markers[slot]
            .as_ref()
            .is_some_and(|(cached_key, _)| *cached_key == key);

        if !hit {
            let shaped = shape_single_run(
                SharedString::new_static(symbol),
                px(f32::from_bits(key.font_size_bits)),
                font,
                color,
                window,
            );

            self.markers[slot] = Some((key, shaped));
        }

        &self.markers[slot].as_ref().expect("populated marker").1
    }

    fn get_or_shape_separator(
        &mut self,
        key: DiffSeparatorKey,
        font: &Font,
        color: Hsla,
        window: &mut Window,
    ) -> &ShapedLine {
        if self.separators.contains_key(&key) {
            return self.separators.get(&key).expect("verified separator hit");
        }

        if self.separators.len() >= DIFF_SEPARATOR_CACHE_LIMIT {
            self.separators.clear();
        }

        let shaped = shape_single_run(
            key.text.clone(),
            px(f32::from_bits(key.font_size_bits)),
            font,
            color,
            window,
        );

        self.separators.entry(key).insert_entry(shaped).into_mut()
    }

    fn clear(&mut self) {
        self.code_current.clear();
        self.code_previous.clear();
        self.gutter_current.clear();
        self.gutter_previous.clear();
        self.separators.clear();
        self.markers = [None, None];
    }

    fn code_len(&self) -> usize {
        self.code_current.len() + self.code_previous.len()
    }
}

thread_local! {
    static DIFF_SHAPED_LINE_CACHE: RefCell<DiffShapedLineCache> =
        RefCell::new(DiffShapedLineCache::default());
}

/// Clears the UI-thread diff `ShapedLine` cache (useful for deterministic tests).
pub fn clear_diff_shaped_line_cache() {
    DIFF_SHAPED_LINE_CACHE.with(|cache| cache.borrow_mut().clear());
}

/// Returns the current number of cached shaped code lines on the calling thread.
pub fn diff_shaped_line_cache_len() -> usize {
    DIFF_SHAPED_LINE_CACHE.with(|cache| cache.borrow().code_len())
}

/// Computes the exact fixed layout height for `line_count` visible diff rows.
pub fn compute_diff_body_height(line_count: usize) -> f32 {
    line_count as f32 * DIFF_ROW_HEIGHT_PX + DIFF_BODY_PADDING_Y_PX * 2.0
}

/// Computes the inclusive-start, exclusive-end row slice intersecting `[clip_top, clip_bottom]`
/// in `O(1)` time.
pub fn compute_visible_row_range(
    body_origin_y: f32,
    clip_top: f32,
    clip_bottom: f32,
    total_rows: usize,
) -> Range<usize> {
    if total_rows == 0 || clip_bottom <= clip_top {
        return 0..0;
    }

    let body_top = body_origin_y + DIFF_BODY_PADDING_Y_PX;

    if clip_bottom <= body_top {
        return 0..0;
    }

    let first_row = if clip_top <= body_top {
        0
    } else {
        ((clip_top - body_top) / DIFF_ROW_HEIGHT_PX).floor() as usize
    };

    if first_row >= total_rows {
        return 0..0;
    }

    let last_row =
        (((clip_bottom - body_top) / DIFF_ROW_HEIGHT_PX).ceil() as usize).min(total_rows);

    if first_row >= last_row {
        0..0
    } else {
        first_row..last_row
    }
}

/// Estimates gutter column width in `O(1)` from the largest trailing line number.
pub fn compute_gutter_width(lines: &[DiffPreviewLine], visible_limit: usize) -> f32 {
    let count = lines.len().min(visible_limit);

    let mut max_num = 0usize;

    for line in lines[..count].iter().rev().take(16) {
        if let Some(n) = line.old_line {
            max_num = max_num.max(n);
        }

        if let Some(n) = line.new_line {
            max_num = max_num.max(n);
        }
    }

    if max_num >= 100_000 {
        50.0
    } else if max_num >= 10_000 {
        42.0
    } else {
        34.0
    }
}

#[derive(Clone)]
struct DiffBodyTheme {
    mono_font_family: SharedString,
    code_font_size: f32,
    fg_primary: Hsla,
    fg_secondary: Hsla,
    fg_muted: Hsla,
    bg_control: Hsla,
    border_subtle: Hsla,
    add_bg: Hsla,
    add_fg: Hsla,
    del_bg: Hsla,
    del_fg: Hsla,
    syntax_theme: EmbeddedThemeName,
    theme_key: u64,
    font_hash: u64,
}

impl DiffBodyTheme {
    fn from_theme(theme: &Theme) -> Self {
        let code_font_size = theme.typography.code_font_size.min(12.0);
        let syntax_theme = resolve_syntax_theme(theme);

        let mut theme_hasher = DefaultHasher::new();

        hash_hsla(theme.fg_primary, &mut theme_hasher);
        hash_hsla(theme.fg_secondary, &mut theme_hasher);
        hash_hsla(theme.fg_muted, &mut theme_hasher);
        hash_hsla(theme.diff.add_fg, &mut theme_hasher);
        hash_hsla(theme.diff.del_fg, &mut theme_hasher);

        syntax_theme.hash(&mut theme_hasher);

        let mut font_hasher = DefaultHasher::new();

        theme.mono_font_family.hash(&mut font_hasher);

        Self {
            mono_font_family: theme.mono_font_family.clone(),
            code_font_size,
            fg_primary: theme.fg_primary,
            fg_secondary: theme.fg_secondary,
            fg_muted: theme.fg_muted,
            bg_control: theme.bg_control,
            border_subtle: theme.border_subtle,
            add_bg: theme.diff.add_bg,
            add_fg: theme.diff.add_fg,
            del_bg: theme.diff.del_bg,
            del_fg: theme.diff.del_fg,
            syntax_theme,
            theme_key: theme_hasher.finish(),
            font_hash: font_hasher.finish(),
        }
    }

    fn base_font(&self) -> Font {
        Font {
            family: self.mono_font_family.clone(),
            features: FontFeatures::default(),
            fallbacks: None,
            weight: FontWeight::NORMAL,
            style: FontStyle::Normal,
        }
    }
}

/// Custom single-node GPUI element painting a bounded diff preview with viewport culling.
pub struct DiffBodyElement {
    file: FileDiffSummary,
    visible_limit: usize,
    highlighted_lines: Option<HighlightedDiffLines>,
    enable_chunked_highlight: bool,
    theme: DiffBodyTheme,
}

impl DiffBodyElement {
    pub fn new(
        file: FileDiffSummary,
        visible_limit: usize,
        highlight_lookup: DiffHighlightLookup,
        theme: &Theme,
    ) -> Self {
        let clamped_limit = file.lines.len().min(visible_limit);

        let (highlighted_lines, enable_chunked_highlight) = match highlight_lookup {
            DiffHighlightLookup::Ready(lines) => (Some(lines), false),
            DiffHighlightLookup::Pending => (None, false),
            DiffHighlightLookup::UseChunked => (None, true),
        };

        Self {
            file,
            visible_limit: clamped_limit,
            highlighted_lines,
            enable_chunked_highlight,
            theme: DiffBodyTheme::from_theme(theme),
        }
    }
}

impl Element for DiffBodyElement {
    type RequestLayoutState = ();

    type PrepaintState = ();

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
        let total_height = compute_diff_body_height(self.visible_limit);

        let style = Style {
            size: size(relative(1.0).into(), px(total_height).into()),
            flex_shrink: 0.0,
            ..Style::default()
        };

        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.visible_limit == 0 {
            return;
        }

        let mask = window.content_mask().bounds;

        let Some(visible) = intersect_bounds(bounds, mask) else {
            return;
        };

        let origin_x = f32::from(bounds.origin.x);
        let origin_y = f32::from(bounds.origin.y);
        let width = f32::from(bounds.size.width);

        let clip_top = f32::from(visible.origin.y);
        let clip_bottom = f32::from(visible.origin.y + visible.size.height);

        let row_range =
            compute_visible_row_range(origin_y, clip_top, clip_bottom, self.visible_limit);

        if row_range.is_empty() {
            return;
        }

        // For oversized expanded diffs (> 128 KiB), highlight only visible 128-line chunks lazily.
        let mut visible_chunks: SmallVec<[(usize, HighlightedDiffLines); 3]> = SmallVec::new();

        if self.enable_chunked_highlight {
            let first_chunk = row_range.start / DIFF_HIGHLIGHT_CHUNK_LINES;
            let last_chunk = (row_range.end - 1) / DIFF_HIGHLIGHT_CHUNK_LINES;

            let mut chunk_reqs: Vec<HighlightRequest> = Vec::new();

            for chunk_idx in first_chunk..=last_chunk {
                let start = chunk_idx * DIFF_HIGHLIGHT_CHUNK_LINES;
                let end = (start + DIFF_HIGHLIGHT_CHUNK_LINES).min(self.visible_limit);

                if let Some(chunk_runs) = peek_or_queue_diff_chunk_highlight(
                    &self.file,
                    start,
                    end,
                    self.theme.syntax_theme,
                    &mut chunk_reqs,
                ) {
                    visible_chunks.push((start, chunk_runs));
                }
            }

            if !chunk_reqs.is_empty() {
                dispatch_highlight_requests_for_window(chunk_reqs, window.window_handle(), cx);
            }
        }

        let gutter_w = compute_gutter_width(&self.file.lines, self.visible_limit);
        let old_gutter_left = origin_x + DIFF_PAD_X_PX;
        let old_gutter_right = old_gutter_left + gutter_w;
        let new_gutter_left = old_gutter_right + DIFF_COL_GAP_PX;
        let new_gutter_right = new_gutter_left + gutter_w - DIFF_GUTTER_RIGHT_PAD_PX;
        let divider_x = new_gutter_left + gutter_w;
        let marker_x = divider_x + DIFF_COL_GAP_PX;
        let code_x = marker_x + DIFF_MARKER_WIDTH_PX + DIFF_COL_GAP_PX;
        let code_right = (origin_x + width - DIFF_PAD_X_PX).max(code_x);

        let base_font = self.theme.base_font();
        let gutter_color = with_alpha_scale(self.theme.fg_muted, 0.75);
        let scale_bits = window.scale_factor().to_bits();
        let gutter_size_bits = DIFF_GUTTER_FONT_SIZE_PX.to_bits();
        let code_size_bits = self.theme.code_font_size.to_bits();

        // Single thread-local cache borrow spanning both paint passes so each visible row pays
        // zero RefCell overhead and returns `&ShapedLine` without cloning.
        DIFF_SHAPED_LINE_CACHE.with(|cache_cell| {
            let mut cache = cache_cell.borrow_mut();

            // Pass 1: row backgrounds, coalesced gutter divider, hunk separators,
            // line numbers, and +/- markers.
            let mut divider_run_start: Option<f32> = None;

            let flush_divider_run = |start: &mut Option<f32>, end_y: f32, window: &mut Window| {
                if let Some(top_y) = start.take() {
                    let h = end_y - top_y;
                    if h > 0.5 {
                        window.paint_quad(fill(
                            Bounds::new(point(px(divider_x), px(top_y)), size(px(1.0), px(h))),
                            self.theme.border_subtle,
                        ));
                    }
                }
            };

            for row_idx in row_range.clone() {
                let line = &self.file.lines[row_idx];
                let row_y = origin_y + DIFF_BODY_PADDING_Y_PX + row_idx as f32 * DIFF_ROW_HEIGHT_PX;

                match line.kind {
                    DiffLineKind::HunkSeparator { omitted } => {
                        flush_divider_run(&mut divider_run_start, row_y, window);

                        window.paint_quad(fill(
                            Bounds::new(
                                point(px(origin_x), px(row_y + 1.0)),
                                size(px(width), px(DIFF_ROW_HEIGHT_PX - 2.0)),
                            ),
                            self.theme.bg_control,
                        ));

                        let header_key = DiffSeparatorKey {
                            theme_key: self.theme.theme_key,
                            font_hash: self.theme.font_hash,
                            font_size_bits: gutter_size_bits,
                            scale_bits,
                            is_label: false,
                            text: line.text.clone(),
                        };

                        let header_shaped = cache.get_or_shape_separator(
                            header_key,
                            &base_font,
                            gutter_color,
                            window,
                        );

                        let header_w = f32::from(header_shaped.width);

                        let header_x =
                            (origin_x + width - DIFF_SEPARATOR_PAD_X_PX - header_w).max(origin_x);

                        let _ = header_shaped.paint(
                            point(px(header_x), px(row_y)),
                            px(DIFF_ROW_HEIGHT_PX),
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );

                        let left_x = origin_x + DIFF_SEPARATOR_PAD_X_PX;
                        let left_max_w = (header_x - left_x - 10.0).max(0.0);

                        if left_max_w > 4.0 {
                            let sep_clip = Bounds::new(
                                point(px(left_x), px(row_y)),
                                size(px(left_max_w), px(DIFF_ROW_HEIGHT_PX)),
                            );

                            if let Some(clamped_sep) = intersect_bounds(sep_clip, visible) {
                                let omitted_label = if omitted > 0 {
                                    SharedString::from(format!(
                                        "⋯ {}",
                                        tr!(cx, "chat.unchanged_lines", count = omitted)
                                    ))
                                } else {
                                    SharedString::from(format!("⋯ {}", line.text))
                                };

                                let label_key = DiffSeparatorKey {
                                    theme_key: self.theme.theme_key,
                                    font_hash: self.theme.font_hash,
                                    font_size_bits: gutter_size_bits,
                                    scale_bits,
                                    is_label: true,
                                    text: omitted_label,
                                };

                                let label_shaped = cache.get_or_shape_separator(
                                    label_key,
                                    &base_font,
                                    self.theme.fg_muted,
                                    window,
                                );

                                window.with_content_mask(
                                    Some(ContentMask {
                                        bounds: clamped_sep,
                                    }),
                                    |window| {
                                        let _ = label_shaped.paint(
                                            point(px(left_x), px(row_y)),
                                            px(DIFF_ROW_HEIGHT_PX),
                                            TextAlign::Left,
                                            None,
                                            window,
                                            cx,
                                        );
                                    },
                                );
                            }
                        }
                    }
                    DiffLineKind::Context | DiffLineKind::Added | DiffLineKind::Removed => {
                        if divider_run_start.is_none() {
                            divider_run_start = Some(row_y);
                        }

                        let row_bg = match line.kind {
                            DiffLineKind::Added => Some(self.theme.add_bg),
                            DiffLineKind::Removed => Some(self.theme.del_bg),
                            DiffLineKind::Context => None,
                            DiffLineKind::HunkSeparator { .. } => unreachable!(),
                        };

                        if let Some(bg) = row_bg {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(px(origin_x), px(row_y)),
                                    size(px(width), px(DIFF_ROW_HEIGHT_PX)),
                                ),
                                bg,
                            ));
                        }

                        if let Some(old_num) = line.old_line {
                            let key = DiffGutterKey {
                                style_key: self.theme.theme_key ^ 0x1111_2222_3333_4444,
                                font_hash: self.theme.font_hash,
                                font_size_bits: gutter_size_bits,
                                scale_bits,
                                value: old_num.min(u32::MAX as usize) as u32,
                            };

                            let shaped = cache.get_or_shape_gutter(
                                key,
                                old_num,
                                &base_font,
                                gutter_color,
                                window,
                            );

                            let x =
                                (old_gutter_right - f32::from(shaped.width)).max(old_gutter_left);

                            let _ = shaped.paint(
                                point(px(x), px(row_y)),
                                px(DIFF_ROW_HEIGHT_PX),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }

                        if let Some(new_num) = line.new_line {
                            let key = DiffGutterKey {
                                style_key: self.theme.theme_key ^ 0x1111_2222_3333_4444,
                                font_hash: self.theme.font_hash,
                                font_size_bits: gutter_size_bits,
                                scale_bits,
                                value: new_num.min(u32::MAX as usize) as u32,
                            };

                            let shaped = cache.get_or_shape_gutter(
                                key,
                                new_num,
                                &base_font,
                                gutter_color,
                                window,
                            );

                            let x =
                                (new_gutter_right - f32::from(shaped.width)).max(new_gutter_left);

                            let _ = shaped.paint(
                                point(px(x), px(row_y)),
                                px(DIFF_ROW_HEIGHT_PX),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }

                        let marker_spec = match line.kind {
                            DiffLineKind::Added => Some((0usize, "+", self.theme.add_fg)),
                            DiffLineKind::Removed => Some((1usize, "-", self.theme.del_fg)),
                            DiffLineKind::Context => None,
                            DiffLineKind::HunkSeparator { .. } => unreachable!(),
                        };

                        if let Some((slot, symbol, fg)) = marker_spec {
                            let key = DiffMarkerKey {
                                theme_key: self.theme.theme_key,
                                font_hash: self.theme.font_hash,
                                font_size_bits: code_size_bits,
                                scale_bits,
                            };

                            let shaped = cache
                                .get_or_shape_marker(slot, key, symbol, &base_font, fg, window);

                            let _ = shaped.paint(
                                point(px(marker_x), px(row_y)),
                                px(DIFF_ROW_HEIGHT_PX),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }
                    }
                }
            }

            let final_y =
                origin_y + DIFF_BODY_PADDING_Y_PX + row_range.end as f32 * DIFF_ROW_HEIGHT_PX;
            flush_divider_run(&mut divider_run_start, final_y, window);

            // Pass 2: paint visible code lines under one shared horizontal clip mask.
            let code_clip_raw = Bounds::new(
                point(px(code_x), visible.origin.y),
                size(px((code_right - code_x).max(0.0)), visible.size.height),
            );

            let Some(code_clip) = intersect_bounds(code_clip_raw, visible) else {
                return;
            };

            window.with_content_mask(Some(ContentMask { bounds: code_clip }), |window| {
                for row_idx in row_range {
                    let line = &self.file.lines[row_idx];

                    if matches!(line.kind, DiffLineKind::HunkSeparator { .. })
                        || line.text.is_empty()
                    {
                        continue;
                    }

                    let row_y =
                        origin_y + DIFF_BODY_PADDING_Y_PX + row_idx as f32 * DIFF_ROW_HEIGHT_PX;

                    let default_fg = match line.kind {
                        DiffLineKind::Context => self.theme.fg_secondary,
                        DiffLineKind::Added | DiffLineKind::Removed => self.theme.fg_primary,
                        DiffLineKind::HunkSeparator { .. } => unreachable!(),
                    };

                    let line_runs: Option<&[HighlightRun]> = self
                        .highlighted_lines
                        .as_deref()
                        .and_then(|lines| lines.get(row_idx).map(Vec::as_slice))
                        .or_else(|| {
                            visible_chunks.iter().find_map(|(chunk_start, runs)| {
                                row_idx
                                    .checked_sub(*chunk_start)
                                    .and_then(|offset| runs.get(offset).map(Vec::as_slice))
                            })
                        });

                    let has_highlights = line_runs.is_some_and(|runs| !runs.is_empty());

                    let cache_key = DiffShapedLineKey {
                        content_hash: self.file.content_hash,
                        line_idx: row_idx as u32,
                        theme_key: self.theme.theme_key,
                        font_hash: self.theme.font_hash,
                        font_size_bits: code_size_bits,
                        scale_bits,
                        has_highlights,
                    };

                    let shaped = cache.get_or_shape_code(
                        cache_key,
                        &line.text,
                        line_runs,
                        &base_font,
                        px(self.theme.code_font_size),
                        default_fg,
                        window,
                    );

                    let _ = shaped.paint(
                        point(px(code_x), px(row_y)),
                        px(DIFF_ROW_HEIGHT_PX),
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }
            });
        });
    }
}

fn intersect_bounds(a: Bounds<Pixels>, b: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    let left = f32::from(a.origin.x).max(f32::from(b.origin.x));
    let top = f32::from(a.origin.y).max(f32::from(b.origin.y));
    let right = f32::from(a.origin.x + a.size.width).min(f32::from(b.origin.x + b.size.width));
    let bottom = f32::from(a.origin.y + a.size.height).min(f32::from(b.origin.y + b.size.height));

    if right <= left || bottom <= top {
        return None;
    }

    Some(Bounds::new(
        point(px(left), px(top)),
        size(px(right - left), px(bottom - top)),
    ))
}

fn with_alpha_scale(color: Hsla, scale: f32) -> Hsla {
    Hsla {
        a: (color.a * scale).clamp(0.0, 1.0),
        ..color
    }
}

fn hash_hsla(color: Hsla, state: &mut DefaultHasher) {
    color.h.to_bits().hash(state);
    color.s.to_bits().hash(state);
    color.l.to_bits().hash(state);
    color.a.to_bits().hash(state);
}

fn shape_single_run(
    text: SharedString,
    font_size: Pixels,
    font: &Font,
    color: Hsla,
    window: &mut Window,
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

fn cap_code_line_text(text: &SharedString) -> SharedString {
    if text.len() <= MAX_SHAPED_CODE_LINE_BYTES {
        return text.clone();
    }

    let raw = text.as_ref();

    let mut end = MAX_SHAPED_CODE_LINE_BYTES;

    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }

    SharedString::from(raw[..end].to_string())
}

fn build_code_text_runs(
    text: &str,
    highlights: Option<&[HighlightRun]>,
    base_font: &Font,
    default_fg: Hsla,
) -> Vec<TextRun> {
    let total_len = text.len();

    if total_len == 0 {
        return Vec::new();
    }

    let Some(hl_runs) = highlights.filter(|runs| !runs.is_empty()) else {
        return vec![TextRun {
            len: total_len,
            font: base_font.clone(),
            color: default_fg,
            background_color: None,
            underline: None,
            strikethrough: None,
        }];
    };

    let mut out = Vec::with_capacity(hl_runs.len() * 2 + 1);
    let mut cursor = 0usize;

    for (range, hl) in hl_runs {
        let start = range.start.max(cursor).min(total_len);
        let end = range.end.max(start).min(total_len);

        if start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }

        if start > cursor {
            out.push(TextRun {
                len: start - cursor,
                font: base_font.clone(),
                color: default_fg,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }

        let mut font = base_font.clone();

        if let Some(weight) = hl.font_weight {
            font.weight = weight;
        }

        if let Some(style) = hl.font_style {
            font.style = style;
        }

        out.push(TextRun {
            len: end - start,
            font,
            color: hl.color.unwrap_or(default_fg),
            background_color: hl.background_color,
            underline: hl.underline,
            strikethrough: hl.strikethrough,
        });

        cursor = end;
    }

    if cursor < total_len {
        out.push(TextRun {
            len: total_len - cursor,
            font: base_font.clone(),
            color: default_fg,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use gpui::{HighlightStyle, hsla};

    use super::*;

    #[test]
    fn visible_row_range_culls_offscreen_rows_in_o1() {
        let body_y = 100.0;
        let total = 2_000;

        // Completely above viewport.
        assert_eq!(compute_visible_row_range(body_y, 0.0, 90.0, total), 0..0);

        // Completely below viewport.
        assert_eq!(
            compute_visible_row_range(body_y, 50_000.0, 50_800.0, total),
            0..0
        );

        // Partially intersecting top rows (body_top = 104.0; 104 + 10 * 18 = 284).
        assert_eq!(
            compute_visible_row_range(body_y, 100.0, 284.0, total),
            0..10
        );

        // Scrolled deep into middle (rows 500..520).
        let mid_top = 104.0 + 500.0 * DIFF_ROW_HEIGHT_PX;
        let mid_bottom = mid_top + 20.0 * DIFF_ROW_HEIGHT_PX;

        assert_eq!(
            compute_visible_row_range(body_y, mid_top, mid_bottom, total),
            500..520
        );

        // Clamped at end of file.
        let tail_top = 104.0 + 1_995.0 * DIFF_ROW_HEIGHT_PX;

        assert_eq!(
            compute_visible_row_range(body_y, tail_top, tail_top + 500.0, total),
            1_995..2_000
        );
    }

    #[test]
    fn gutter_width_scales_with_large_line_numbers() {
        let make_line = |n| DiffPreviewLine {
            old_line: Some(n),
            new_line: Some(n),
            kind: DiffLineKind::Context,
            text: SharedString::new_static("x"),
        };

        assert_eq!(compute_gutter_width(&[make_line(42)], 1), 34.0);
        assert_eq!(compute_gutter_width(&[make_line(12_345)], 1), 42.0);
        assert_eq!(compute_gutter_width(&[make_line(120_000)], 1), 50.0);
    }

    #[test]
    fn build_code_text_runs_covers_full_utf8_byte_length() {
        let text = "let s = \"你好\";";

        let base_font = Font {
            family: SharedString::new_static("monospace"),
            features: FontFeatures::default(),
            fallbacks: None,
            weight: FontWeight::NORMAL,
            style: FontStyle::Normal,
        };

        let default_fg = hsla(0.0, 0.0, 0.9, 1.0);
        let keyword_fg = hsla(0.6, 0.8, 0.7, 1.0);

        let highlights = vec![(
            0..3,
            HighlightStyle {
                color: Some(keyword_fg),
                font_weight: Some(FontWeight::SEMIBOLD),
                ..HighlightStyle::default()
            },
        )];

        let runs = build_code_text_runs(text, Some(&highlights), &base_font, default_fg);
        let covered: usize = runs.iter().map(|r| r.len).sum();

        assert_eq!(covered, text.len());
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].color, keyword_fg);
        assert_eq!(runs[0].font.weight, FontWeight::SEMIBOLD);
        assert_eq!(runs[1].color, default_fg);
    }
}
