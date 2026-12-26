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
use nmd_ui::{Theme, TwoGenCache};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use two_face::theme::EmbeddedThemeName;

use crate::cache_util::hash_hsla;
use crate::diff_stats::{DiffLineType, DiffPreviewLine, FileDiffSummary};
use crate::diff_theme::DiffThemeColors;
use crate::highlight::{
    DIFF_HIGHLIGHT_CHUNK_LINES, DiffHighlightLookup, HighlightRun, HighlightedDiffLines,
    dispatch_highlight_requests_for_view, peek_or_queue_diff_chunk_highlight, resolve_syntax_theme,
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
const GUTTER_STYLE_SALT: u64 = 0x1111_2222_3333_4444;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ShapedFontKey {
    theme_key: u64,
    font_hash: u64,
    font_size_bits: u32,
    scale_bits: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DiffShapedLineKey {
    content_hash: u64,
    line_idx: u32,
    font: ShapedFontKey,
    has_highlights: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DiffGutterKey {
    font: ShapedFontKey,
    value: u32,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct DiffSeparatorKey {
    font: ShapedFontKey,
    is_label: bool,
    text: SharedString,
}

struct DiffShapedLineCache {
    code: TwoGenCache<DiffShapedLineKey, ShapedLine>,
    gutter: TwoGenCache<DiffGutterKey, ShapedLine>,
    separators: FxHashMap<DiffSeparatorKey, ShapedLine>,
    markers: [Option<(ShapedFontKey, ShapedLine)>; 2],
}

impl Default for DiffShapedLineCache {
    fn default() -> Self {
        Self {
            code: TwoGenCache::new(DIFF_SHAPED_CODE_GEN_LIMIT),
            gutter: TwoGenCache::new(DIFF_GUTTER_CACHE_GEN_LIMIT),
            separators: FxHashMap::default(),
            markers: [None, None],
        }
    }
}

impl DiffShapedLineCache {
    #[allow(clippy::too_many_arguments)]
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
        self.code.get_or_insert_with(key, || {
            let display_text = cap_code_line_text(text);
            let runs =
                build_code_text_runs(display_text.as_ref(), highlights, base_font, default_fg);
            window
                .text_system()
                .shape_line(display_text, font_size, &runs, None)
        })
    }

    fn get_or_shape_gutter(
        &mut self,
        key: DiffGutterKey,
        line_num: usize,
        font: &Font,
        color: Hsla,
        window: &mut Window,
    ) -> &ShapedLine {
        self.gutter.get_or_insert_with(key, || {
            shape_single_run(
                SharedString::from(line_num.to_string()),
                key.font.font_size_bits,
                font,
                color,
                window,
            )
        })
    }

    fn get_or_shape_marker(
        &mut self,
        slot: usize,
        key: ShapedFontKey,
        symbol: &'static str,
        font: &Font,
        color: Hsla,
        window: &mut Window,
    ) -> &ShapedLine {
        if !self.markers[slot]
            .as_ref()
            .is_some_and(|(cached_key, _)| *cached_key == key)
        {
            let shaped = shape_single_run(
                SharedString::new_static(symbol),
                key.font_size_bits,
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
            key.font.font_size_bits,
            font,
            color,
            window,
        );

        self.separators.entry(key).insert_entry(shaped).into_mut()
    }

    fn clear(&mut self) {
        self.code.clear();
        self.gutter.clear();
        self.separators.clear();
        self.markers = [None, None];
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
    DIFF_SHAPED_LINE_CACHE.with(|cache| cache.borrow().code.len())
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
    let body_top = body_origin_y + DIFF_BODY_PADDING_Y_PX;

    if total_rows == 0 || clip_bottom <= clip_top || clip_bottom <= body_top {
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
    let max_num = lines[..lines.len().min(visible_limit)]
        .iter()
        .rev()
        .take(16)
        .fold(0usize, |acc, line| {
            acc.max(line.old_line.unwrap_or(0))
                .max(line.new_line.unwrap_or(0))
        });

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
    fn from_theme(theme: &Theme, diff_theme: DiffThemeColors) -> Self {
        let syntax_theme = resolve_syntax_theme(theme);
        let mut theme_hasher = DefaultHasher::new();

        for color in [
            theme.fg_primary,
            theme.fg_secondary,
            theme.fg_muted,
            diff_theme.add_fg,
            diff_theme.del_fg,
        ] {
            hash_hsla(color, &mut theme_hasher);
        }

        syntax_theme.hash(&mut theme_hasher);

        let mut font_hasher = DefaultHasher::new();
        theme.mono_font_family.hash(&mut font_hasher);

        Self {
            mono_font_family: theme.mono_font_family.clone(),
            code_font_size: theme.typography.code_font_size.min(12.0),
            fg_primary: theme.fg_primary,
            fg_secondary: theme.fg_secondary,
            fg_muted: theme.fg_muted,
            bg_control: theme.bg_control,
            border_subtle: theme.border_subtle,
            add_bg: diff_theme.add_bg,
            add_fg: diff_theme.add_fg,
            del_bg: diff_theme.del_bg,
            del_fg: diff_theme.del_fg,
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
        diff_theme: DiffThemeColors,
    ) -> Self {
        let (highlighted_lines, enable_chunked_highlight) = match highlight_lookup {
            DiffHighlightLookup::Ready(lines) => (Some(lines), false),
            DiffHighlightLookup::Pending => (None, false),
            DiffHighlightLookup::UseChunked => (None, true),
        };

        Self {
            visible_limit: file.lines.len().min(visible_limit),
            file,
            highlighted_lines,
            enable_chunked_highlight,
            theme: DiffBodyTheme::from_theme(theme, diff_theme),
        }
    }

    fn collect_visible_chunks(
        &self,
        row_range: &Range<usize>,
        window: &Window,
        cx: &mut App,
    ) -> SmallVec<[(usize, HighlightedDiffLines); 3]> {
        let mut visible_chunks = SmallVec::new();

        if !self.enable_chunked_highlight {
            return visible_chunks;
        }

        let first_chunk = row_range.start / DIFF_HIGHLIGHT_CHUNK_LINES;
        let last_chunk = (row_range.end - 1) / DIFF_HIGHLIGHT_CHUNK_LINES;
        let mut chunk_reqs = Vec::new();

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
            dispatch_highlight_requests_for_view(chunk_reqs, window.current_view(), cx);
        }

        visible_chunks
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
        let style = Style {
            size: size(
                relative(1.0).into(),
                px(compute_diff_body_height(self.visible_limit)).into(),
            ),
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
        let Some(visible) = intersect_bounds(bounds, window.content_mask().bounds) else {
            return;
        };

        let origin_x = f32::from(bounds.origin.x);
        let origin_y = f32::from(bounds.origin.y);
        let width = f32::from(bounds.size.width);

        let row_range = compute_visible_row_range(
            origin_y,
            f32::from(visible.origin.y),
            f32::from(visible.origin.y + visible.size.height),
            self.visible_limit,
        );

        if row_range.is_empty() {
            return;
        }

        let visible_chunks = self.collect_visible_chunks(&row_range, window, cx);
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
        let gutter_color = self.theme.fg_muted.opacity(0.75);
        let scale_bits = window.scale_factor().to_bits();

        let code_font_key = ShapedFontKey {
            theme_key: self.theme.theme_key,
            font_hash: self.theme.font_hash,
            font_size_bits: self.theme.code_font_size.to_bits(),
            scale_bits,
        };

        let sep_font_key = ShapedFontKey {
            font_size_bits: DIFF_GUTTER_FONT_SIZE_PX.to_bits(),
            ..code_font_key
        };
        let gutter_font_key = ShapedFontKey {
            theme_key: self.theme.theme_key ^ GUTTER_STYLE_SALT,
            ..sep_font_key
        };

        DIFF_SHAPED_LINE_CACHE.with(|cache_cell| {
            let mut cache = cache_cell.borrow_mut();
            let mut divider_run_start: Option<f32> = None;

            let flush_divider_run = |start: &mut Option<f32>, end_y: f32, window: &mut Window| {
                if let Some(top_y) = start.take()
                    && end_y - top_y > 0.5
                {
                    paint_rect(
                        divider_x,
                        top_y,
                        1.0,
                        end_y - top_y,
                        self.theme.border_subtle,
                        window,
                    );
                }
            };

            // Pass 1: row backgrounds, coalesced gutter divider, hunk separators,
            // line numbers, and +/- markers.
            for row_idx in row_range.clone() {
                let line = &self.file.lines[row_idx];
                let y = row_top_y(origin_y, row_idx);

                match line.ty {
                    DiffLineType::HunkSeparator { omitted } => {
                        flush_divider_run(&mut divider_run_start, y, window);

                        paint_rect(
                            origin_x,
                            y + 1.0,
                            width,
                            DIFF_ROW_HEIGHT_PX - 2.0,
                            self.theme.bg_control,
                            window,
                        );

                        let header_shaped = cache.get_or_shape_separator(
                            DiffSeparatorKey {
                                font: sep_font_key,
                                is_label: false,
                                text: line.text.clone(),
                            },
                            &base_font,
                            gutter_color,
                            window,
                        );

                        let header_x = (origin_x + width
                            - DIFF_SEPARATOR_PAD_X_PX
                            - f32::from(header_shaped.width))
                        .max(origin_x);
                        paint_diff_line(header_shaped, header_x, y, window, cx);

                        let left_x = origin_x + DIFF_SEPARATOR_PAD_X_PX;
                        let left_max_w = (header_x - left_x - 10.0).max(0.0);
                        let sep_clip = Bounds::new(
                            point(px(left_x), px(y)),
                            size(px(left_max_w), px(DIFF_ROW_HEIGHT_PX)),
                        );

                        if left_max_w > 4.0
                            && let Some(clamped_sep) = intersect_bounds(sep_clip, visible)
                        {
                            let omitted_label = if omitted > 0 {
                                SharedString::from(format!(
                                    "⋯ {}",
                                    tr!(cx, "chat.unchanged_lines", count = omitted)
                                ))
                            } else {
                                SharedString::from(format!("⋯ {}", line.text))
                            };

                            let label_shaped = cache.get_or_shape_separator(
                                DiffSeparatorKey {
                                    font: sep_font_key,
                                    is_label: true,
                                    text: omitted_label,
                                },
                                &base_font,
                                self.theme.fg_muted,
                                window,
                            );

                            window
                                .with_content_mask(Some(ContentMask::new(clamped_sep)), |window| {
                                    paint_diff_line(label_shaped, left_x, y, window, cx)
                                });
                        }
                    }
                    DiffLineType::Context | DiffLineType::Added | DiffLineType::Removed => {
                        divider_run_start.get_or_insert(y);

                        let row_bg = match line.ty {
                            DiffLineType::Added => Some(self.theme.add_bg),
                            DiffLineType::Removed => Some(self.theme.del_bg),
                            _ => None,
                        };

                        if let Some(bg) = row_bg {
                            paint_rect(origin_x, y, width, DIFF_ROW_HEIGHT_PX, bg, window);
                        }

                        for (num, left, right) in [
                            (line.old_line, old_gutter_left, old_gutter_right),
                            (line.new_line, new_gutter_left, new_gutter_right),
                        ] {
                            if let Some(n) = num {
                                let key = DiffGutterKey {
                                    font: gutter_font_key,
                                    value: n.min(u32::MAX as usize) as u32,
                                };

                                let shaped = cache.get_or_shape_gutter(
                                    key,
                                    n,
                                    &base_font,
                                    gutter_color,
                                    window,
                                );
                                let x = (right - f32::from(shaped.width)).max(left);
                                paint_diff_line(shaped, x, y, window, cx);
                            }
                        }

                        let marker_spec = match line.ty {
                            DiffLineType::Added => Some((0usize, "+", self.theme.add_fg)),
                            DiffLineType::Removed => Some((1usize, "-", self.theme.del_fg)),
                            _ => None,
                        };

                        if let Some((slot, symbol, fg)) = marker_spec {
                            let shaped = cache.get_or_shape_marker(
                                slot,
                                code_font_key,
                                symbol,
                                &base_font,
                                fg,
                                window,
                            );
                            paint_diff_line(shaped, marker_x, y, window, cx);
                        }
                    }
                }
            }

            flush_divider_run(
                &mut divider_run_start,
                row_top_y(origin_y, row_range.end),
                window,
            );

            // Pass 2: paint visible code lines under one shared horizontal clip mask.
            let code_clip_raw = Bounds::new(
                point(px(code_x), visible.origin.y),
                size(px((code_right - code_x).max(0.0)), visible.size.height),
            );

            let Some(code_clip) = intersect_bounds(code_clip_raw, visible) else {
                return;
            };

            window.with_content_mask(Some(ContentMask::new(code_clip)), |window| {
                for row_idx in row_range {
                    let line = &self.file.lines[row_idx];

                    if matches!(line.ty, DiffLineType::HunkSeparator { .. }) || line.text.is_empty()
                    {
                        continue;
                    }

                    let y = row_top_y(origin_y, row_idx);

                    let default_fg = if line.ty == DiffLineType::Context {
                        self.theme.fg_secondary
                    } else {
                        self.theme.fg_primary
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

                    let cache_key = DiffShapedLineKey {
                        content_hash: self.file.content_hash,
                        line_idx: row_idx as u32,
                        font: code_font_key,
                        has_highlights: line_runs.is_some_and(|runs| !runs.is_empty()),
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
                    paint_diff_line(shaped, code_x, y, window, cx);
                }
            });
        });
    }
}

fn row_top_y(origin_y: f32, row_idx: usize) -> f32 {
    origin_y + DIFF_BODY_PADDING_Y_PX + row_idx as f32 * DIFF_ROW_HEIGHT_PX
}

fn paint_rect(x: f32, y: f32, w: f32, h: f32, bg: Hsla, window: &mut Window) {
    window.paint_quad(fill(
        Bounds::new(point(px(x), px(y)), size(px(w), px(h))),
        bg,
    ));
}

fn paint_diff_line(shaped: &ShapedLine, x: f32, y: f32, window: &mut Window, cx: &mut App) {
    let _ = shaped.paint(
        point(px(x), px(y)),
        px(DIFF_ROW_HEIGHT_PX),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

fn intersect_bounds(a: Bounds<Pixels>, b: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    let left = f32::from(a.origin.x).max(f32::from(b.origin.x));
    let top = f32::from(a.origin.y).max(f32::from(b.origin.y));
    let right = f32::from(a.origin.x + a.size.width).min(f32::from(b.origin.x + b.size.width));
    let bottom = f32::from(a.origin.y + a.size.height).min(f32::from(b.origin.y + b.size.height));

    (right > left && bottom > top).then(|| {
        Bounds::new(
            point(px(left), px(top)),
            size(px(right - left), px(bottom - top)),
        )
    })
}

fn plain_text_run(len: usize, font: &Font, color: Hsla) -> TextRun {
    TextRun {
        len,
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

fn shape_single_run(
    text: SharedString,
    font_size_bits: u32,
    font: &Font,
    color: Hsla,
    window: &mut Window,
) -> ShapedLine {
    let run = plain_text_run(text.len(), font, color);
    window
        .text_system()
        .shape_line(text, px(f32::from_bits(font_size_bits)), &[run], None)
}

fn cap_code_line_text(text: &SharedString) -> SharedString {
    if text.len() <= MAX_SHAPED_CODE_LINE_BYTES {
        return text.clone();
    }
    let raw = text.as_ref();
    let end = raw.floor_char_boundary(MAX_SHAPED_CODE_LINE_BYTES);
    SharedString::from(raw[..end].to_string())
}

pub(crate) fn build_code_text_runs(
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
        return vec![plain_text_run(total_len, base_font, default_fg)];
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
            out.push(plain_text_run(start - cursor, base_font, default_fg));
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
        out.push(plain_text_run(total_len - cursor, base_font, default_fg));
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
        let mid_top = 104.0 + 500.0 * DIFF_ROW_HEIGHT_PX;
        let tail_top = 104.0 + 1_995.0 * DIFF_ROW_HEIGHT_PX;

        for (top, bottom, expected) in [
            (0.0, 90.0, 0..0),
            (50_000.0, 50_800.0, 0..0),
            (100.0, 284.0, 0..10),
            (mid_top, mid_top + 20.0 * DIFF_ROW_HEIGHT_PX, 500..520),
            (tail_top, tail_top + 500.0, 1_995..2_000),
        ] {
            assert_eq!(
                compute_visible_row_range(body_y, top, bottom, total),
                expected
            );
        }
    }

    #[test]
    fn gutter_width_scales_with_large_line_numbers() {
        let make_line = |n| DiffPreviewLine {
            old_line: Some(n),
            new_line: Some(n),
            ty: DiffLineType::Context,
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

        assert_eq!(runs.iter().map(|r| r.len).sum::<usize>(), text.len());
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].color, keyword_fg);
        assert_eq!(runs[0].font.weight, FontWeight::SEMIBOLD);
        assert_eq!(runs[1].color, default_fg);
    }
}
