use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui::{
    FontStyle, FontWeight, Pixels, ShapedLine, SharedString, StrikethroughStyle, TextRun,
    UnderlineStyle as GpuiUnderlineStyle, Window, px, rgb,
};
use nmd_terminal::{CellFlags, CellWide, PLACEHOLDER, Rgb, SnapshotRow, UnderlineStyle};
use rustc_hash::{FxHashMap, FxHasher};

use crate::config::rgb_to_u32;

const SHAPED_LINE_CACHE_CAPACITY: usize = 2048;
const SHAPED_LINE_CACHE_GENERATION_LIMIT: usize = SHAPED_LINE_CACHE_CAPACITY / 2;

type ShapedLineCacheKey = (u64, u32, u32, u64);

/// Contiguous run of characters sharing foreground and SGR text decoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StyleRun {
    pub len: usize,
    pub fg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub underline: UnderlineStyle,
    pub underline_color: Option<Rgb>,
    pub strikethrough: bool,
    pub overline: bool,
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

/// Explicit SGR decoration span (curly/double/dotted/dashed underline, custom SGR 58 color, overline).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecorationSpan {
    pub start_col: u16,
    pub end_col: u16,
    pub underline: UnderlineStyle,
    pub underline_color: Rgb,
    pub overline: bool,
    pub overline_color: Rgb,
}

/// Render-ready immutable terminal row.
#[derive(Clone)]
pub struct DisplayLine(Arc<DisplayLineData>);

struct DisplayLineData {
    text: SharedString,
    text_hash: u64,
    backgrounds: Box<[BgCell]>,
    runs: Box<[StyleRun]>,
    vector_glyphs: Box<[VectorGlyph]>,
    decorations: Box<[DecorationSpan]>,
}

impl DisplayLine {
    pub fn text(&self) -> &SharedString {
        &self.0.text
    }

    pub fn text_hash(&self) -> u64 {
        self.0.text_hash
    }

    pub fn backgrounds(&self) -> &[BgCell] {
        &self.0.backgrounds
    }

    pub fn runs(&self) -> &[StyleRun] {
        &self.0.runs
    }

    pub fn vector_glyphs(&self) -> &[VectorGlyph] {
        &self.0.vector_glyphs
    }

    pub fn decorations(&self) -> &[DecorationSpan] {
        &self.0.decorations
    }
}

/// Returns true for box-drawing (`U+2500..=U+257F`), block elements (`U+2580..=U+259F`),
/// and Powerline separators (`U+E0B0..=U+E0B3`) drawn procedurally to avoid font gaps.
pub fn is_vector_glyph(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{259F}' | '\u{E0B0}'..='\u{E0B3}')
}

/// Builds a `DisplayLine` from a `SnapshotRow`, resolving SGR inverse/faint/invisible,
/// Kitty virtual placeholder blanking, wide-char NBSP spacing, and procedural vector extraction.
pub fn build_display_line(
    row: &SnapshotRow,
    cols: u16,
    default_fg: Rgb,
    default_bg: Rgb,
    cursor_block_col: Option<u16>,
    cursor_fg_bg: (Rgb, Rgb),
) -> DisplayLine {
    let mut text = String::with_capacity(cols as usize);
    let mut runs: Vec<StyleRun> = Vec::new();
    let mut backgrounds: Vec<BgCell> = Vec::new();
    let mut vector_glyphs: Vec<VectorGlyph> = Vec::new();
    let mut decorations: Vec<DecorationSpan> = Vec::new();

    let push_run = |runs: &mut Vec<StyleRun>, seg_len: usize, style: StyleRun| {
        if seg_len == 0 {
            return;
        }

        match runs.last_mut() {
            Some(last)
                if StyleRun {
                    len: last.len,
                    ..style
                } == *last =>
            {
                last.len += seg_len;
            }
            _ => runs.push(StyleRun {
                len: seg_len,
                ..style
            }),
        }
    };

    let push_bg = |bgs: &mut Vec<BgCell>, col: u16, width: u16, color: Rgb| {
        if let Some(last) = bgs.last_mut()
            && last.color == color
            && last.col + last.width == col
        {
            last.width += width;

            return;
        }

        bgs.push(BgCell { col, width, color });
    };

    let default_run = StyleRun {
        len: 0,
        fg: default_fg,
        bold: false,
        italic: false,
        faint: false,
        underline: UnderlineStyle::None,
        underline_color: None,
        strikethrough: false,
        overline: false,
    };

    let mut col = 0u16;

    for cell in &row.cells {
        if matches!(cell.wide, CellWide::SpacerTail | CellWide::SpacerHead) {
            continue;
        }

        if cell.col > col {
            let gap = (cell.col - col) as usize;
            let start = text.len();

            for _ in 0..gap {
                text.push('\u{00A0}');
            }

            push_run(&mut runs, text.len() - start, default_run);
        }

        let is_wide = cell.wide == CellWide::Wide;

        let width = if is_wide { 2u16 } else { 1u16 };

        let flags = cell.style.flags;
        let inverse = flags.contains(CellFlags::INVERSE);

        let mut fg = cell.style.fg.unwrap_or(default_fg);
        let mut bg = cell.style.bg;

        if inverse {
            let resolved_bg = bg.unwrap_or(default_bg);

            bg = Some(fg);
            fg = resolved_bg;
        }

        if flags.contains(CellFlags::FAINT) {
            let base_bg = bg.unwrap_or(default_bg);

            fg = blend_rgb(fg, base_bg, 0.55);
        }

        if flags.contains(CellFlags::INVISIBLE) {
            fg = bg.unwrap_or(default_bg);
        }

        if cursor_block_col == Some(cell.col) {
            fg = cursor_fg_bg.0;
            bg = Some(cursor_fg_bg.1);
        }

        if let Some(bg_color) = bg {
            push_bg(&mut backgrounds, cell.col, width, bg_color);
        }

        let raw_text = cell.text.as_str();
        let first_char = raw_text.chars().next();
        let is_kitty_placeholder = first_char == Some(PLACEHOLDER);

        let is_vector =
            !is_wide && raw_text.chars().count() == 1 && first_char.is_some_and(is_vector_glyph);

        let start = text.len();

        if is_kitty_placeholder || raw_text.is_empty() {
            text.push('\u{00A0}');
        } else if is_vector && let Some(ch) = first_char {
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
                    text.push(ch);
                }
            }
        }

        // GPUI's `force_width` assigns one glyph advance per cell; appending
        // an NBSP placeholder keeps double-width characters from overlapping.
        if is_wide {
            text.push('\u{00A0}');
        }

        let underline = cell.style.underline;
        let overline = flags.contains(CellFlags::OVERLINE);
        let native_single_underline =
            underline == UnderlineStyle::Single && cell.style.underline_color.is_none();
        let custom_underline = if native_single_underline {
            UnderlineStyle::None
        } else {
            underline
        };

        if custom_underline != UnderlineStyle::None || overline {
            let underline_color = cell.style.underline_color.unwrap_or(fg);

            if let Some(last) = decorations.last_mut()
                && last.end_col == cell.col
                && last.underline == custom_underline
                && last.underline_color == underline_color
                && last.overline == overline
                && last.overline_color == fg
            {
                last.end_col = cell.col + width;
            } else {
                decorations.push(DecorationSpan {
                    start_col: cell.col,
                    end_col: cell.col + width,
                    underline: custom_underline,
                    underline_color,
                    overline,
                    overline_color: fg,
                });
            }
        }

        let run_style = StyleRun {
            len: 0,
            fg,
            bold: flags.contains(CellFlags::BOLD),
            italic: flags.contains(CellFlags::ITALIC),
            faint: flags.contains(CellFlags::FAINT),
            // Simple single underlines without custom SGR 58 color are drawn by GPUI
            // text shaping; styled/colored underlines paint via `decorations` in `paint.rs`.
            underline: if native_single_underline {
                UnderlineStyle::Single
            } else {
                UnderlineStyle::None
            },
            underline_color: cell.style.underline_color,
            strikethrough: flags.contains(CellFlags::STRIKETHROUGH),
            overline,
        };

        push_run(&mut runs, text.len() - start, run_style);

        col = cell.col.saturating_add(width);
    }

    let text_hash = hash_display_line(&text, &runs);

    DisplayLine(Arc::new(DisplayLineData {
        text: text.into(),
        text_hash,
        backgrounds: backgrounds.into_boxed_slice(),
        runs: runs.into_boxed_slice(),
        vector_glyphs: vector_glyphs.into_boxed_slice(),
        decorations: decorations.into_boxed_slice(),
    }))
}

fn blend_rgb(fg: Rgb, bg: Rgb, weight: f32) -> Rgb {
    let mix = |a: u8, b: u8| -> u8 {
        (f32::from(a) * weight + f32::from(b) * (1.0 - weight)).round() as u8
    };

    Rgb::new(mix(fg.r, bg.r), mix(fg.g, bg.g), mix(fg.b, bg.b))
}

fn hash_display_line(text: &str, runs: &[StyleRun]) -> u64 {
    let mut hasher = FxHasher::default();

    text.hash(&mut hasher);
    runs.hash(&mut hasher);

    hasher.finish()
}

/// Bounded two-generation per-pane cache of GPUI `ShapedLine`s keyed by
/// `(text_hash, cell_width_bits, font_size_bits, font_epoch)`.
/// Promotes hot hits from the previous generation in O(1) while verifying text
/// equality to prevent hash-collision corruption.
#[derive(Default)]
pub struct ShapedLineCache {
    current: FxHashMap<ShapedLineCacheKey, (SharedString, ShapedLine)>,
    previous: FxHashMap<ShapedLineCacheKey, (SharedString, ShapedLine)>,
    font_epoch: u64,
}

impl ShapedLineCache {
    pub fn invalidate_font(&mut self) {
        self.font_epoch = self.font_epoch.wrapping_add(1);

        self.current.clear();
        self.previous.clear();
    }

    fn insert_current(&mut self, key: ShapedLineCacheKey, text: SharedString, shaped: ShapedLine) {
        if self.current.len() >= SHAPED_LINE_CACHE_GENERATION_LIMIT {
            self.previous = std::mem::take(&mut self.current);
        }

        self.current.insert(key, (text, shaped));
    }

    pub fn shape_line(
        &mut self,
        line: &DisplayLine,
        cell_width_px: f32,
        font_size: Pixels,
        base_run: &TextRun,
        window: &mut Window,
    ) -> ShapedLine {
        let key = (
            line.text_hash(),
            cell_width_px.to_bits(),
            f32::from(font_size).to_bits(),
            self.font_epoch,
        );

        if let Some((cached_text, cached_line)) = self.current.get(&key)
            && cached_text == line.text()
        {
            return cached_line.clone();
        }

        if let Some((cached_text, cached_line)) = self.previous.remove(&key)
            && cached_text == *line.text()
        {
            self.insert_current(key, cached_text, cached_line.clone());

            return cached_line;
        }

        let runs = build_gpui_runs(line, base_run);

        let shaped = window.text_system().shape_line(
            line.text().clone(),
            font_size,
            &runs,
            Some(px(cell_width_px)),
        );

        self.insert_current(key, line.text().clone(), shaped.clone());

        shaped
    }
}

fn build_gpui_runs(line: &DisplayLine, base: &TextRun) -> Vec<TextRun> {
    if line.runs().is_empty() {
        let mut run = base.clone();

        run.len = line.text().len();

        return vec![run];
    }

    line.runs()
        .iter()
        .map(|run| {
            let mut text_run = base.clone();

            text_run.len = run.len;
            text_run.color = rgb(rgb_to_u32(run.fg)).into();

            if run.bold {
                text_run.font.weight = FontWeight::BOLD;
            }

            if run.italic {
                text_run.font.style = FontStyle::Italic;
            }

            if run.underline == UnderlineStyle::Single {
                text_run.underline = Some(GpuiUnderlineStyle {
                    thickness: px(1.0),
                    color: None,
                    wavy: false,
                    dashed: false,
                });
            }

            if run.strikethrough {
                text_run.strikethrough = Some(StrikethroughStyle {
                    thickness: px(1.0),
                    color: None,
                });
            }

            text_run
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use nmd_terminal::{CellStyle, CellText, RowMeta, TerminalCell};

    use super::*;

    #[test]
    fn line_builder_adds_wide_nbsp_blanks_placeholders_and_extracts_box_glyphs() {
        let row = SnapshotRow {
            cells: vec![
                TerminalCell {
                    col: 0,
                    text: CellText::from('─'),
                    wide: CellWide::Narrow,
                    style: CellStyle::default(),
                },
                TerminalCell {
                    col: 1,
                    text: CellText::from('界'),
                    wide: CellWide::Wide,
                    style: CellStyle::default(),
                },
                TerminalCell {
                    col: 2,
                    text: CellText::default(),
                    wide: CellWide::SpacerTail,
                    style: CellStyle::default(),
                },
                TerminalCell {
                    col: 3,
                    text: CellText::from(PLACEHOLDER),
                    wide: CellWide::Narrow,
                    style: CellStyle::default(),
                },
            ],
            meta: RowMeta::default(),
            version: 1,
        };

        let line = build_display_line(
            &row,
            4,
            Rgb::new(255, 255, 255),
            Rgb::new(0, 0, 0),
            None,
            (Rgb::new(0, 0, 0), Rgb::new(255, 255, 255)),
        );

        assert_eq!(line.vector_glyphs().len(), 1);
        assert_eq!(line.vector_glyphs()[0].ch, '─');
        assert!(!line.text().contains(PLACEHOLDER));
        // Col 0 NBSP (box glyph) + '界' + NBSP (wide tail) + NBSP (placeholder).
        assert_eq!(line.text().chars().count(), 4);
    }
}
