use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::sync::Arc;

use gpui::{
    Font, FontStyle, FontWeight, Hsla, Pixels, ShapedLine, ShapedRun, SharedString,
    StrikethroughStyle, TextRun, UnderlineStyle as GpuiUnderlineStyle, Window, px, rgb,
};
use nmd_terminal::{CellFlags, CellWide, PLACEHOLDER, Rgb, SnapshotRow, UnderlineStyle};
use nmd_ui::TwoGenCache;
use rustc_hash::{FxHashMap, FxHasher};

use crate::config::rgb_to_u32;

const SHAPED_LINE_CACHE_CAPACITY: usize = 2048;
const SHAPED_LINE_CACHE_GENERATION_LIMIT: usize = SHAPED_LINE_CACHE_CAPACITY / 2;
const HEADER_CACHE_LIMIT: usize = 64;

type ShapedLineCacheKey = (u64, u32, u32);

type HeaderCacheKey = (SharedString, u32, u32, u32, u32);

/// Contiguous run of characters sharing foreground and SGR text decoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StyleRun {
    pub len: usize,
    pub fg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub underline: UnderlineStyle,
    pub underline_color: Option<Rgb>,
    pub strikethrough: bool,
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

/// Render-ready immutable terminal row (`Send + Sync` so frozen rows can be built off-thread).
#[derive(Clone)]
pub struct DisplayLine(Arc<DisplayLineData>);

struct DisplayLineData {
    text: SharedString,
    text_hash: u64,
    has_visible_text: bool,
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

    pub fn has_visible_text(&self) -> bool {
        self.0.has_visible_text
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

    pub fn estimated_bytes(&self) -> usize {
        size_of::<DisplayLineData>()
            + self.0.text.len()
            + self.0.backgrounds.len() * size_of::<BgCell>()
            + self.0.runs.len() * size_of::<StyleRun>()
            + self.0.vector_glyphs.len() * size_of::<VectorGlyph>()
            + self.0.decorations.len() * size_of::<DecorationSpan>()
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
    // Spaces are emitted as 2-byte UTF-8 NBSP (`\u{00A0}`), so reserve `cols * 2` upfront.
    let mut text = String::with_capacity(cols as usize * 2);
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

            fg = fg.blend(base_bg, 0.55);
        }

        if flags.contains(CellFlags::INVISIBLE) {
            fg = bg.unwrap_or(default_bg);
        }

        if cursor_block_col == Some(cell.col) {
            fg = cursor_fg_bg.0;
            bg = Some(cursor_fg_bg.1);
        }

        if let Some(bg_color) = bg
            && (bg_color != default_bg || cursor_block_col == Some(cell.col))
        {
            push_bg(&mut backgrounds, cell.col, width, bg_color);
        }

        let raw_text = cell.text.as_str();

        let mut raw_chars = raw_text.chars();

        let first_char = raw_chars.next();
        let is_kitty_placeholder = first_char == Some(PLACEHOLDER);

        let is_vector =
            !is_wide && first_char.is_some_and(is_vector_glyph) && raw_chars.next().is_none();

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
                    if ch != '\u{00A0}' {
                        has_visible_text = true;
                    }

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

        // Route single, curly (wavy), and dashed underlines (including custom SGR 58 colors)
        // directly through GPUI's GPU underline shader instead of CPU `PathBuilder` tessellation.
        let native_gpu_underline = matches!(
            underline,
            UnderlineStyle::Single | UnderlineStyle::Curly | UnderlineStyle::Dashed
        );

        let custom_underline = if native_gpu_underline {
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

        let strikethrough = flags.contains(CellFlags::STRIKETHROUGH);

        if native_gpu_underline || strikethrough {
            has_visible_text = true;
        }

        let run_style = StyleRun {
            len: 0,
            fg,
            bold: flags.contains(CellFlags::BOLD),
            italic: flags.contains(CellFlags::ITALIC),
            underline: if native_gpu_underline {
                underline
            } else {
                UnderlineStyle::None
            },
            underline_color: if native_gpu_underline {
                cell.style.underline_color
            } else {
                None
            },
            strikethrough,
        };

        push_run(&mut runs, text.len() - start, run_style);

        col = cell.col.saturating_add(width);
    }

    let text_hash = hash_display_line(&text, &runs);

    DisplayLine(Arc::new(DisplayLineData {
        text: text.into(),
        text_hash,
        has_visible_text,
        backgrounds: backgrounds.into_boxed_slice(),
        runs: runs.into_boxed_slice(),
        vector_glyphs: vector_glyphs.into_boxed_slice(),
        decorations: decorations.into_boxed_slice(),
    }))
}

fn hash_display_line(text: &str, runs: &[StyleRun]) -> u64 {
    let mut hasher = FxHasher::default();

    text.hash(&mut hasher);
    runs.hash(&mut hasher);

    hasher.finish()
}

fn shaped_line_bytes(line: &ShapedLine) -> usize {
    size_of::<ShapedLine>() + line.text.len() + line.runs.len() * size_of::<ShapedRun>()
}

/// Bounded two-generation per-pane cache of GPUI `ShapedLine`s keyed by
/// `(text_hash, cell_width_bits, font_size_bits)`.
/// Promotes hot hits from the previous generation in O(1) while verifying text
/// equality to prevent hash-collision corruption, and returns `&ShapedLine` without cloning.
pub struct ShapedLineCache {
    lines: TwoGenCache<ShapedLineCacheKey, ShapedLine>,
    headers: FxHashMap<HeaderCacheKey, ShapedLine>,
    headers_bytes: usize,
}

impl Default for ShapedLineCache {
    fn default() -> Self {
        Self {
            lines: TwoGenCache::with_byte_estimator(
                SHAPED_LINE_CACHE_GENERATION_LIMIT,
                shaped_line_bytes,
            ),
            headers: FxHashMap::default(),
            headers_bytes: 0,
        }
    }
}

impl ShapedLineCache {
    pub fn invalidate_font(&mut self) {
        self.lines.clear();
        self.headers.clear();

        self.headers_bytes = 0;
    }

    pub fn estimated_bytes(&self) -> usize {
        self.lines
            .estimated_bytes()
            .saturating_add(self.headers_bytes)
    }

    pub fn shape_line(
        &mut self,
        line: &DisplayLine,
        cell_width_px: f32,
        font_size: Pixels,
        base_run: &TextRun,
        window: &mut Window,
    ) -> &ShapedLine {
        let key = (
            line.text_hash(),
            cell_width_px.to_bits(),
            f32::from(font_size).to_bits(),
        );

        self.lines.get_or_insert_matching(
            key,
            |cached| cached.text == *line.text(),
            || {
                let runs = build_gpui_runs(line, base_run);

                window.text_system().shape_line(
                    line.text().clone(),
                    font_size,
                    &runs,
                    Some(px(cell_width_px)),
                )
            },
        )
    }

    /// Shapes and caches a static command-block header pill label across frames.
    pub fn shape_header(
        &mut self,
        header: &SharedString,
        fg: Hsla,
        font: &Font,
        font_size: Pixels,
        window: &mut Window,
    ) -> &ShapedLine {
        let key: HeaderCacheKey = (
            header.clone(),
            fg.h.to_bits(),
            fg.s.to_bits(),
            fg.l.to_bits(),
            fg.a.to_bits(),
        );

        if self.headers.contains_key(&key) {
            return self.headers.get(&key).expect("verified header cache hit");
        }

        if self.headers.len() >= HEADER_CACHE_LIMIT {
            self.headers.clear();

            self.headers_bytes = 0;
        }

        let run = TextRun {
            len: header.len(),
            font: font.clone(),
            color: fg,
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        let shaped = window
            .text_system()
            .shape_line(header.clone(), font_size, &[run], None);

        self.headers_bytes = self
            .headers_bytes
            .saturating_add(shaped_line_bytes(&shaped));

        self.headers.entry(key).insert_entry(shaped).into_mut()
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

            if matches!(
                run.underline,
                UnderlineStyle::Single | UnderlineStyle::Curly | UnderlineStyle::Dashed
            ) {
                text_run.underline = Some(GpuiUnderlineStyle {
                    thickness: px(1.0),
                    color: run.underline_color.map(|c| rgb(rgb_to_u32(c)).into()),
                    wavy: run.underline == UnderlineStyle::Curly,
                    dashed: run.underline == UnderlineStyle::Dashed,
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
