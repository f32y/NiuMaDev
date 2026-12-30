use std::hash::{Hash, Hasher};
use std::iter::repeat_n;
use std::mem::size_of;
use std::ops::Deref;
use std::sync::Arc;

use gpui::{
    Font, FontStyle, FontWeight, Hsla, LineLayout, Pixels, ShapedGlyph, ShapedLine, ShapedRun,
    SharedString, StrikethroughStyle, TextRun, UnderlineStyle as GpuiUnderlineStyle, Window, px,
    rgb,
};
use nmd_terminal::{
    CellFlags, CellWide, CursorShape, PLACEHOLDER, PublishedFrame, Rgb, SnapshotRow, UnderlineStyle,
};
use nmd_ui::TwoGenCache;
use rustc_hash::FxHasher;

use crate::config::{TerminalTheme, rgb_to_u32};

const SHAPED_LINE_CACHE_GEN_LIMIT: usize = 256;
const HEADER_CACHE_GEN_LIMIT: usize = 32;

type ShapedLineCacheKey = (u64, u32, u32);

type HeaderCacheKey = (SharedString, u32, u32, u32, u32);

type RowCacheKey = (u64, Option<(u16, Rgb)>, u64, Rgb, Rgb);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RunStyle {
    fg: Rgb,
    bold: bool,
    italic: bool,
    underline: UnderlineStyle,
    underline_color: Option<Rgb>,
    strikethrough: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct StyleRun {
    len: usize,
    style: RunStyle,
}

/// Cell background record retained for batched quad painting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BgCell {
    pub col: u16,
    pub width: u16,
    pub color: Rgb,
}

/// Procedural vector glyph extracted from box-drawing, block-element, or powerline codepoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorGlyph {
    pub col: u16,
    pub ch: char,
    pub fg: Rgb,
}

/// SGR decoration span painted directly (double/dotted underline and overline).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecorationSpan {
    pub start_col: u16,
    pub end_col: u16,
    pub underline: UnderlineStyle,
    pub underline_color: Rgb,
    pub overline: bool,
    pub overline_color: Rgb,
}

/// Render-ready immutable terminal row (`Send + Sync` so frozen rows can be built off-thread).
#[derive(Clone)]
pub struct DisplayLine(Arc<DisplayLineData>);

pub struct DisplayLineData {
    pub text: SharedString,
    pub text_hash: u64,
    pub has_visible_text: bool,
    pub backgrounds: Box<[BgCell]>,
    runs: Box<[StyleRun]>,
    pub vector_glyphs: Box<[VectorGlyph]>,
    pub decorations: Box<[DecorationSpan]>,
}

impl Deref for DisplayLine {
    type Target = DisplayLineData;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DisplayLine {
    pub fn estimated_bytes(&self) -> usize {
        size_of::<DisplayLineData>()
            + self.text.len()
            + self.backgrounds.len() * size_of::<BgCell>()
            + self.runs.len() * size_of::<StyleRun>()
            + self.vector_glyphs.len() * size_of::<VectorGlyph>()
            + self.decorations.len() * size_of::<DecorationSpan>()
    }
}

fn is_vector_glyph(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{259F}' | '\u{E0B0}'..='\u{E0B3}')
}

/// Builds a `DisplayLine` from a `SnapshotRow`, resolving SGR inverse/faint/invisible,
/// Kitty virtual placeholder blanking, wide-char NBSP spacing, and procedural vector extraction.
pub fn build_display_line(
    row: &SnapshotRow,
    cols: u16,
    default_fg: Rgb,
    default_bg: Rgb,
    cursor: Option<(u16, Rgb, Rgb)>,
) -> DisplayLine {
    // Spaces are emitted as 2-byte UTF-8 NBSP (`\u{00A0}`), so reserve `cols * 2` upfront.
    let mut text = String::with_capacity(cols as usize * 2);
    let mut runs: Vec<StyleRun> = Vec::new();
    let mut backgrounds: Vec<BgCell> = Vec::new();
    let mut vector_glyphs: Vec<VectorGlyph> = Vec::new();
    let mut decorations: Vec<DecorationSpan> = Vec::new();

    let push_run = |runs: &mut Vec<StyleRun>, len: usize, style: RunStyle| {
        if len == 0 {
            return;
        }

        if let Some(last) = runs.last_mut()
            && last.style == style
        {
            last.len += len;
        } else {
            runs.push(StyleRun { len, style });
        }
    };

    let default_style = RunStyle {
        fg: default_fg,
        bold: false,
        italic: false,
        underline: UnderlineStyle::None,
        underline_color: None,
        strikethrough: false,
    };

    let mut has_visible_text = false;
    let mut col = 0u16;

    for cell in &row.cells {
        if matches!(cell.wide, CellWide::SpacerTail | CellWide::SpacerHead) {
            continue;
        }

        if cell.col > col {
            let start = text.len();
            text.extend(repeat_n('\u{00A0}', (cell.col - col) as usize));
            push_run(&mut runs, text.len() - start, default_style);
        }

        let is_wide = cell.wide == CellWide::Wide;
        let width = if is_wide { 2u16 } else { 1u16 };
        let flags = cell.style.flags;
        let mut fg = cell.style.fg.unwrap_or(default_fg);
        let mut bg = cell.style.bg;

        if flags.contains(CellFlags::INVERSE) {
            (fg, bg) = (bg.unwrap_or(default_bg), Some(fg));
        }
        if flags.contains(CellFlags::FAINT) {
            fg = fg.blend(bg.unwrap_or(default_bg), 0.55);
        }
        if flags.contains(CellFlags::INVISIBLE) {
            fg = bg.unwrap_or(default_bg);
        }

        let is_cursor = cursor.is_some_and(|(cc, _, _)| cc == cell.col);

        if let Some((_, c_fg, c_bg)) = cursor
            && is_cursor
        {
            (fg, bg) = (c_fg, Some(c_bg));
        }

        if let Some(color) = bg
            && (color != default_bg || is_cursor)
        {
            if let Some(last) = backgrounds.last_mut()
                && last.color == color
                && last.col + last.width == cell.col
            {
                last.width += width;
            } else {
                backgrounds.push(BgCell {
                    col: cell.col,
                    width,
                    color,
                });
            }
        }

        let raw_text = cell.text.as_str();
        let mut raw_chars = raw_text.chars();
        let first_char = raw_chars.next();
        let start = text.len();

        if first_char == Some(PLACEHOLDER) || raw_text.is_empty() {
            text.push('\u{00A0}');
        } else if !is_wide
            && let Some(ch) = first_char
            && is_vector_glyph(ch)
            && raw_chars.next().is_none()
        {
            vector_glyphs.push(VectorGlyph {
                col: cell.col,
                ch,
                fg,
            });
            text.push('\u{00A0}');
        } else {
            for ch in raw_text.chars() {
                if ch == ' ' || ch == '\0' {
                    text.push('\u{00A0}');
                } else {
                    has_visible_text |= ch != '\u{00A0}';
                    text.push(ch);
                }
            }
        }

        if is_wide {
            text.push('\u{00A0}');
        }

        let u = cell.style.underline;
        let native_u = matches!(
            u,
            UnderlineStyle::Single | UnderlineStyle::Curly | UnderlineStyle::Dashed
        );

        let (run_u, custom_u) = if native_u {
            (u, UnderlineStyle::None)
        } else {
            (UnderlineStyle::None, u)
        };

        let overline = flags.contains(CellFlags::OVERLINE);

        if custom_u != UnderlineStyle::None || overline {
            let u_color = cell.style.underline_color.unwrap_or(fg);

            if let Some(last) = decorations.last_mut()
                && last.end_col == cell.col
                && (
                    last.underline,
                    last.underline_color,
                    last.overline,
                    last.overline_color,
                ) == (custom_u, u_color, overline, fg)
            {
                last.end_col = cell.col + width;
            } else {
                decorations.push(DecorationSpan {
                    start_col: cell.col,
                    end_col: cell.col + width,
                    underline: custom_u,
                    underline_color: u_color,
                    overline,
                    overline_color: fg,
                });
            }
        }

        let strikethrough = flags.contains(CellFlags::STRIKETHROUGH);
        has_visible_text |= native_u || strikethrough;

        let style = RunStyle {
            fg,
            bold: flags.contains(CellFlags::BOLD),
            italic: flags.contains(CellFlags::ITALIC),
            underline: run_u,
            underline_color: native_u.then_some(cell.style.underline_color).flatten(),
            strikethrough,
        };
        push_run(&mut runs, text.len() - start, style);
        col = cell.col.saturating_add(width);
    }

    let mut hasher = FxHasher::default();
    text.hash(&mut hasher);
    runs.hash(&mut hasher);

    DisplayLine(Arc::new(DisplayLineData {
        text: text.into(),
        text_hash: hasher.finish(),
        has_visible_text,
        backgrounds: backgrounds.into_boxed_slice(),
        runs: runs.into_boxed_slice(),
        vector_glyphs: vector_glyphs.into_boxed_slice(),
        decorations: decorations.into_boxed_slice(),
    }))
}

#[allow(clippy::borrowed_box)]
fn shaped_line_bytes(line: &Box<ShapedLine>) -> usize {
    let glyphs_bytes: usize = line
        .runs
        .iter()
        .map(|run| run.glyphs.len().saturating_mul(size_of::<ShapedGlyph>()))
        .sum();

    size_of::<ShapedLine>()
        .saturating_add(size_of::<LineLayout>())
        .saturating_add(line.text.len())
        .saturating_add(line.runs.capacity().saturating_mul(size_of::<ShapedRun>()))
        .saturating_add(glyphs_bytes)
}

/// Bounded two-generation per-pane cache of GPUI `ShapedLine`s for terminal rows and headers.
pub struct ShapedLineCache {
    lines: TwoGenCache<ShapedLineCacheKey, Box<ShapedLine>>,
    headers: TwoGenCache<HeaderCacheKey, Box<ShapedLine>>,
}

impl Default for ShapedLineCache {
    fn default() -> Self {
        Self {
            lines: TwoGenCache::with_byte_estimator(SHAPED_LINE_CACHE_GEN_LIMIT, shaped_line_bytes),
            headers: TwoGenCache::with_byte_estimator(HEADER_CACHE_GEN_LIMIT, shaped_line_bytes),
        }
    }
}

impl ShapedLineCache {
    pub fn invalidate_font(&mut self) {
        self.clear_and_release();
    }

    /// Drops all cached shaped lines and releases the backing hash tables.
    pub fn clear_and_release(&mut self) {
        self.lines.clear_and_release();
        self.headers.clear_and_release();
    }

    pub fn has_allocated_capacity(&self) -> bool {
        self.lines.capacity() > 0 || self.headers.capacity() > 0
    }

    pub fn estimated_bytes(&self) -> usize {
        self.lines
            .estimated_bytes()
            .saturating_add(self.lines.table_capacity_bytes())
            .saturating_add(self.headers.estimated_bytes())
            .saturating_add(self.headers.table_capacity_bytes())
    }

    pub fn shape_line(
        &mut self,
        line: &DisplayLine,
        cell_w: f32,
        font_size: Pixels,
        base_run: &TextRun,
        window: &mut Window,
    ) -> &ShapedLine {
        let key = (
            line.text_hash,
            cell_w.to_bits(),
            f32::from(font_size).to_bits(),
        );

        self.lines
            .get_or_insert_matching(
                key,
                |cached| cached.text == line.text,
                || {
                    let runs = build_gpui_runs(line, base_run);

                    Box::new(window.text_system().shape_line(
                        line.text.clone(),
                        font_size,
                        &runs,
                        Some(px(cell_w)),
                    ))
                },
            )
            .as_ref()
    }

    pub fn shape_header(
        &mut self,
        header: &SharedString,
        fg: Hsla,
        font: &Font,
        font_size: Pixels,
        window: &mut Window,
    ) -> &ShapedLine {
        let key = (
            header.clone(),
            fg.h.to_bits(),
            fg.s.to_bits(),
            fg.l.to_bits(),
            fg.a.to_bits(),
        );

        self.headers
            .get_or_insert_with(key, || {
                let run = TextRun {
                    len: header.len(),
                    font: font.clone(),
                    color: fg,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };

                Box::new(
                    window
                        .text_system()
                        .shape_line(header.clone(), font_size, &[run], None),
                )
            })
            .as_ref()
    }
}

fn build_gpui_runs(line: &DisplayLine, base: &TextRun) -> Vec<TextRun> {
    if line.runs.is_empty() {
        let mut run = base.clone();
        run.len = line.text.len();
        return vec![run];
    }

    line.runs
        .iter()
        .map(|run| {
            let mut tr = base.clone();
            let s = run.style;
            tr.len = run.len;
            tr.color = rgb(rgb_to_u32(s.fg)).into();

            if s.bold {
                tr.font.weight = FontWeight::BOLD;
            }
            if s.italic {
                tr.font.style = FontStyle::Italic;
            }

            if s.underline != UnderlineStyle::None {
                tr.underline = Some(GpuiUnderlineStyle {
                    thickness: px(1.0),
                    color: s.underline_color.map(|c| rgb(rgb_to_u32(c)).into()),
                    wavy: s.underline == UnderlineStyle::Curly,
                    dashed: s.underline == UnderlineStyle::Dashed,
                });
            }

            if s.strikethrough {
                tr.strikethrough = Some(StrikethroughStyle {
                    thickness: px(1.0),
                    color: None,
                });
            }

            tr
        })
        .collect()
}

/// Per-row cache of `DisplayLine`s for the live terminal viewport; unchanged rows skip rebuilds.
#[derive(Default)]
pub struct TerminalFrameCache {
    cached_lines: Vec<DisplayLine>,
    cached_lines_bytes: usize,
    cached_keys: Vec<RowCacheKey>,
    theme_epoch: u64,
}

impl TerminalFrameCache {
    pub fn invalidate_theme(&mut self) {
        self.theme_epoch = self.theme_epoch.wrapping_add(1);
    }

    /// Drops cached viewport `DisplayLine`s and releases backing vector allocations.
    pub fn clear_and_release(&mut self) {
        self.cached_lines = Vec::new();
        self.cached_lines_bytes = 0;
        self.cached_keys = Vec::new();
    }

    pub fn has_allocated_capacity(&self) -> bool {
        self.cached_lines.capacity() > 0 || self.cached_keys.capacity() > 0
    }

    pub fn estimated_bytes(&self) -> usize {
        self.cached_lines_bytes
            .saturating_add(self.cached_keys.capacity() * size_of::<RowCacheKey>())
    }

    pub fn sync_frame(
        &mut self,
        frame: &Arc<PublishedFrame>,
        theme: &TerminalTheme,
        focused: bool,
    ) -> &[DisplayLine] {
        if self.cached_lines.len() != frame.rows_data.len() {
            self.cached_lines.clear();
            self.cached_lines_bytes = 0;
            self.cached_keys.clear();
        }

        let (fg, bg) = (frame.colors.fg, frame.colors.bg);
        let cursor_bg = frame.colors.cursor.unwrap_or(theme.palette.cursor);

        let cursor_pos = (focused
            && frame.cursor.visible
            && frame.cursor.in_viewport
            && frame.cursor.shape == CursorShape::Block)
            .then_some((frame.cursor.row as usize, frame.cursor.col));

        for (y, row) in frame.rows_data.iter().enumerate() {
            let cursor_col = cursor_pos.and_then(|(cy, cx)| (cy == y).then_some(cx));

            let key: RowCacheKey = (
                row.version,
                cursor_col.map(|c| (c, cursor_bg)),
                self.theme_epoch,
                fg,
                bg,
            );

            if self.cached_keys.get(y) == Some(&key) {
                continue;
            }

            let built = build_display_line(
                row,
                frame.cols,
                fg,
                bg,
                cursor_col.map(|c| (c, bg, cursor_bg)),
            );
            let next_bytes = built.estimated_bytes();

            if let Some(slot) = self.cached_lines.get_mut(y) {
                let prev = slot.estimated_bytes();
                *slot = built;
                self.cached_keys[y] = key;
                self.cached_lines_bytes = self
                    .cached_lines_bytes
                    .saturating_sub(prev)
                    .saturating_add(next_bytes);
            } else {
                self.cached_lines.push(built);
                self.cached_keys.push(key);
                self.cached_lines_bytes = self.cached_lines_bytes.saturating_add(next_bytes);
            }
        }

        &self.cached_lines
    }
}

#[cfg(test)]
mod tests {
    use nmd_terminal::{CellStyle, CellText, RowMeta, TerminalCell};

    use super::*;

    #[test]
    fn line_builder_adds_wide_nbsp_blanks_placeholders_and_extracts_box_glyphs() {
        let cell = |col, text, wide| TerminalCell {
            col,
            text,
            wide,
            style: CellStyle::default(),
        };

        let row = SnapshotRow {
            cells: vec![
                cell(0, CellText::from('─'), CellWide::Narrow),
                cell(1, CellText::from('界'), CellWide::Wide),
                cell(2, CellText::default(), CellWide::SpacerTail),
                cell(3, CellText::from(PLACEHOLDER), CellWide::Narrow),
            ],
            meta: RowMeta::default(),
            version: 1,
        };

        let line = build_display_line(&row, 4, Rgb::new(255, 255, 255), Rgb::new(0, 0, 0), None);
        assert_eq!(line.vector_glyphs.len(), 1);
        assert_eq!(line.vector_glyphs[0].ch, '─');
        assert!(!line.text.contains(PLACEHOLDER));
        assert_eq!(line.text.chars().count(), 4);
    }
}
