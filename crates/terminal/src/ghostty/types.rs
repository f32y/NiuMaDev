use std::mem::size_of;
use std::ops::Deref;
use std::str;

use bitflags::bitflags;
use libghostty_vt_sys::{
    CellWide as VtCellWide, ColorRgb as VtColorRgb, SgrUnderline as VtSgrUnderline,
    ghostty_color_palette_default, ghostty_color_rgb_get,
};
use nmd_protocol::terminal::{TerminalColorScheme, normalize_hex_color};

/// 24-bit sRGB color triple.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn from_hex(raw: &str) -> Option<Self> {
        let normalized = normalize_hex_color(raw)?;
        let r = u8::from_str_radix(&normalized[1..3], 16).ok()?;
        let g = u8::from_str_radix(&normalized[3..5], 16).ok()?;
        let b = u8::from_str_radix(&normalized[5..7], 16).ok()?;
        Some(Self { r, g, b })
    }

    /// Linearly blends `self` toward `bg` with `weight` in `[0.0, 1.0]` (`1.0` = `self`, `0.0` = `bg`).
    pub fn blend(self, bg: Self, weight: f32) -> Self {
        let mix = |a: u8, b: u8| -> u8 {
            (f32::from(a) * weight + f32::from(b) * (1.0 - weight)).round() as u8
        };
        Self::new(mix(self.r, bg.r), mix(self.g, bg.g), mix(self.b, bg.b))
    }

    pub(crate) fn from_vt(value: VtColorRgb) -> Self {
        let mut r = 0;
        let mut g = 0;
        let mut b = 0;

        unsafe {
            ghostty_color_rgb_get(&value, &mut r, &mut g, &mut b);
        }

        Self { r, g, b }
    }

    pub(crate) const fn to_vt(self) -> VtColorRgb {
        VtColorRgb {
            r: self.r,
            g: self.g,
            b: self.b,
        }
    }
}

/// Host terminal palette pushed into the VT engine for SGR/OSC color resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalPalette {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    pub ansi: [Rgb; 16],
}

impl TerminalPalette {
    /// Converts a protocol color scheme into an engine palette.
    pub fn from_color_scheme(scheme: &TerminalColorScheme) -> Self {
        let fallback = Self::default();
        let parse = |hex: &str, default: Rgb| Rgb::from_hex(hex).unwrap_or(default);

        Self {
            foreground: parse(&scheme.foreground, fallback.foreground),
            background: parse(&scheme.background, fallback.background),
            cursor: parse(&scheme.cursor_color, fallback.cursor),
            ansi: [
                parse(&scheme.black, fallback.ansi[0]),
                parse(&scheme.red, fallback.ansi[1]),
                parse(&scheme.green, fallback.ansi[2]),
                parse(&scheme.yellow, fallback.ansi[3]),
                parse(&scheme.blue, fallback.ansi[4]),
                parse(&scheme.purple, fallback.ansi[5]),
                parse(&scheme.cyan, fallback.ansi[6]),
                parse(&scheme.white, fallback.ansi[7]),
                parse(&scheme.bright_black, fallback.ansi[8]),
                parse(&scheme.bright_red, fallback.ansi[9]),
                parse(&scheme.bright_green, fallback.ansi[10]),
                parse(&scheme.bright_yellow, fallback.ansi[11]),
                parse(&scheme.bright_blue, fallback.ansi[12]),
                parse(&scheme.bright_purple, fallback.ansi[13]),
                parse(&scheme.bright_cyan, fallback.ansi[14]),
                parse(&scheme.bright_white, fallback.ansi[15]),
            ],
        }
    }

    /// Expands the 16 ANSI slots into a full 256-entry palette using Ghostty's
    /// standard 6x6x6 cube and grayscale ramp for indices 16..256.
    pub fn to_256_vt_palette(&self) -> [VtColorRgb; 256] {
        let mut palette = [VtColorRgb::default(); 256];

        unsafe {
            ghostty_color_palette_default(palette.as_mut_ptr());
        }

        for (slot, rgb) in self.ansi.iter().enumerate() {
            palette[slot] = rgb.to_vt();
        }

        palette
    }

    pub(crate) fn to_256_palette(self) -> RawPalette {
        self.to_256_vt_palette().map(Rgb::from_vt)
    }
}

impl Default for TerminalPalette {
    fn default() -> Self {
        let mut vt_palette = [VtColorRgb::default(); 256];

        unsafe {
            ghostty_color_palette_default(vt_palette.as_mut_ptr());
        }

        let mut ansi = [Rgb::default(); 16];

        for (slot, target) in ansi.iter_mut().enumerate() {
            *target = Rgb::from_vt(vt_palette[slot]);
        }

        Self {
            foreground: Rgb::new(0xD8, 0xDE, 0xE9),
            background: Rgb::new(0x1A, 0x1B, 0x26),
            cursor: Rgb::new(0xD8, 0xDE, 0xE9),
            ansi,
        }
    }
}

pub type RawPalette = [Rgb; 256];

/// Underline decoration style mirroring Ghostty SGR underline variants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl From<VtSgrUnderline::Type> for UnderlineStyle {
    fn from(value: VtSgrUnderline::Type) -> Self {
        match value {
            v if v == VtSgrUnderline::SINGLE => Self::Single,
            v if v == VtSgrUnderline::DOUBLE => Self::Double,
            v if v == VtSgrUnderline::CURLY => Self::Curly,
            v if v == VtSgrUnderline::DOTTED => Self::Dotted,
            v if v == VtSgrUnderline::DASHED => Self::Dashed,
            _ => Self::None,
        }
    }
}

/// Width role of a terminal cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CellWide {
    #[default]
    Narrow,
    Wide,
    SpacerTail,
    SpacerHead,
}

impl From<VtCellWide::Type> for CellWide {
    fn from(value: VtCellWide::Type) -> Self {
        match value {
            v if v == VtCellWide::WIDE => Self::Wide,
            v if v == VtCellWide::SPACER_TAIL => Self::SpacerTail,
            v if v == VtCellWide::SPACER_HEAD => Self::SpacerHead,
            _ => Self::Narrow,
        }
    }
}

bitflags! {
    /// Boolean SGR attributes packed into one byte per styled cell.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct CellFlags: u8 {
        const BOLD          = 1 << 0;
        const ITALIC        = 1 << 1;
        const FAINT         = 1 << 2;
        const BLINK         = 1 << 3;
        const INVERSE       = 1 << 4;
        const INVISIBLE     = 1 << 5;
        const STRIKETHROUGH = 1 << 6;
        const OVERLINE      = 1 << 7;
    }
}

/// Resolved concrete cell style. `None` color means terminal default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellStyle {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub underline_color: Option<Rgb>,
    pub underline: UnderlineStyle,
    pub flags: CellFlags,
}

/// Inline small-string storage for cell grapheme clusters (up to 22 UTF-8 bytes
/// without heap allocation).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CellText(CellTextRepr);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CellTextRepr {
    Inline { len: u8, buf: [u8; 22] },
    Heap(String),
}

impl CellText {
    pub fn as_str(&self) -> &str {
        match &self.0 {
            CellTextRepr::Inline { len, buf } => unsafe {
                str::from_utf8_unchecked(&buf[..*len as usize])
            },
            CellTextRepr::Heap(text) => text,
        }
    }

    pub fn is_empty(&self) -> bool {
        match &self.0 {
            CellTextRepr::Inline { len, .. } => *len == 0,
            CellTextRepr::Heap(text) => text.is_empty(),
        }
    }
}

impl Default for CellText {
    fn default() -> Self {
        Self(CellTextRepr::Inline {
            len: 0,
            buf: [0; 22],
        })
    }
}

impl From<char> for CellText {
    fn from(ch: char) -> Self {
        let mut buf = [0u8; 22];
        let len = ch.encode_utf8(&mut buf).len() as u8;
        Self(CellTextRepr::Inline { len, buf })
    }
}

impl From<&str> for CellText {
    fn from(text: &str) -> Self {
        if text.len() <= 22 {
            let mut buf = [0u8; 22];
            buf[..text.len()].copy_from_slice(text.as_bytes());
            Self(CellTextRepr::Inline {
                len: text.len() as u8,
                buf,
            })
        } else {
            Self(CellTextRepr::Heap(text.to_string()))
        }
    }
}

impl From<String> for CellText {
    fn from(text: String) -> Self {
        if text.len() <= 22 {
            text.as_str().into()
        } else {
            Self(CellTextRepr::Heap(text))
        }
    }
}

impl Deref for CellText {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

/// One non-default sparse cell inside a `SnapshotRow`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalCell {
    pub col: u16,
    pub text: CellText,
    pub wide: CellWide,
    pub style: CellStyle,
}

/// One inclusive column span with an OSC 8 hyperlink URI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HyperlinkSpan {
    pub start_col: u16,
    pub end_col: u16,
    pub uri: String,
}

/// Row-level metadata extracted from a live viewport row or frozen block row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowMeta {
    pub wrapped: bool,
    pub prompt_start: bool,
    pub virtual_placeholder: bool,
    pub hyperlinks: Vec<HyperlinkSpan>,
}

/// Immutable snapshot of one terminal row. Shared across frames via `Arc` when
/// the engine reports the row clean (`ROW_DIRTY == false`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotRow {
    pub cells: Vec<TerminalCell>,
    pub meta: RowMeta,
    pub version: u64,
}

impl SnapshotRow {
    /// Iterates sparse cells in grid order, filling empty column gaps with `" "` and skipping
    /// wide-char spacer cells. Returns the final column cursor after the last cell.
    pub(crate) fn expand_cells(&self, mut emit: impl FnMut(u16, &str)) -> u16 {
        let mut cursor_col = 0u16;

        for cell in &self.cells {
            while cursor_col < cell.col {
                emit(cursor_col, " ");
                cursor_col += 1;
            }

            if matches!(cell.wide, CellWide::SpacerTail | CellWide::SpacerHead) {
                cursor_col = cell.col.saturating_add(1);
                continue;
            }

            let piece = if cell.text.is_empty() {
                " "
            } else {
                cell.text.as_str()
            };

            emit(cell.col, piece);
            let width = if cell.wide == CellWide::Wide { 2 } else { 1 };
            cursor_col = cell.col.saturating_add(width);
        }

        cursor_col
    }

    /// Materializes a grid-width plain string (one char per narrow column,
    /// skipping spacer tails) for link and search matching.
    pub fn plain_text(&self, cols: u16) -> String {
        let mut out = String::with_capacity(cols as usize);
        let mut cursor_col = self.expand_cells(|_, piece| out.push_str(piece));

        while cursor_col < cols {
            out.push(' ');
            cursor_col += 1;
        }

        out
    }

    /// Estimates heap bytes owned by this snapshot row (sparse cells, heap graphemes, hyperlinks).
    pub fn estimated_bytes(&self) -> usize {
        let cells_buf = self.cells.capacity() * size_of::<TerminalCell>();

        let cell_text_heap: usize = self
            .cells
            .iter()
            .map(|cell| match &cell.text.0 {
                CellTextRepr::Inline { .. } => 0,
                CellTextRepr::Heap(s) => s.capacity(),
            })
            .sum();

        let links_buf = self.meta.hyperlinks.capacity() * size_of::<HyperlinkSpan>();

        let links_uri: usize = self
            .meta
            .hyperlinks
            .iter()
            .map(|span| span.uri.capacity())
            .sum();

        size_of::<Self>() + cells_buf + cell_text_heap + links_buf + links_uri
    }
}

/// Visual cursor style controlled by DECSCUSR and host defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorShape {
    #[default]
    Block,
    Bar,
    Underline,
    Hidden,
}

/// Viewport-relative cursor snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CursorSnapshot {
    pub col: u16,
    pub row: u16,
    pub visible: bool,
    pub in_viewport: bool,
    pub shape: CursorShape,
}

/// Effective terminal colors from the render state, including OSC 10/11/12 overrides.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorsSnapshot {
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Option<Rgb>,
    pub bg_override: Option<Rgb>,
}

/// Top-anchored scrollbar geometry reported by the VT engine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollbarInfo {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

/// OSC 52 / OSC 1337 clipboard target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardType {
    Standard,
    Selection,
}

/// OSC 9;4 progress indicator state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

/// Decoded OSC 9;4 progress report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProgressReport {
    pub state: ProgressState,
    pub progress: Option<u8>,
}

bitflags! {
    /// Lock-free atomic snapshot of active DEC, ANSI, mouse, and Kitty keyboard modes.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct TerminalModes: u32 {
        const SHOW_CURSOR            = 1 << 0;
        const APP_CURSOR             = 1 << 1;
        const APP_KEYPAD             = 1 << 2;
        const MOUSE_REPORT_CLICK     = 1 << 3;
        const MOUSE_DRAG             = 1 << 4;
        const MOUSE_MOTION           = 1 << 5;
        const SGR_MOUSE              = 1 << 6;
        const UTF8_MOUSE             = 1 << 7;
        const URXVT_MOUSE            = 1 << 8;
        const SGR_PIXELS_MOUSE       = 1 << 9;
        const ALTERNATE_SCROLL       = 1 << 10;
        const BRACKETED_PASTE        = 1 << 11;
        const FOCUS_IN_OUT           = 1 << 12;
        const LINE_WRAP              = 1 << 13;
        const INSERT                 = 1 << 14;
        const ALT_SCREEN             = 1 << 15;
        const ALT_ESC_PREFIX         = 1 << 16;
        const MODIFY_OTHER_KEYS_2    = 1 << 17;
        const DISAMBIGUATE_ESC_CODES = 1 << 18;
        const REPORT_EVENT_TYPES     = 1 << 19;
        const REPORT_ALTERNATE_KEYS  = 1 << 20;
        const REPORT_ALL_KEYS_AS_ESC = 1 << 21;
        const REPORT_ASSOCIATED_TEXT = 1 << 22;
        const SYNC_OUTPUT            = 1 << 23;
    }
}

impl TerminalModes {
    pub fn mouse_reporting_active(self) -> bool {
        self.intersects(Self::MOUSE_REPORT_CLICK | Self::MOUSE_DRAG | Self::MOUSE_MOTION)
    }
}
