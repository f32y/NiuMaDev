pub use nmd_terminal::{
    HoveredLink, ViewportMode, bottom_slack, resolve_viewport_mode, used_live_rows,
};

use std::ops::Range;

use gpui::{
    Bounds, Font, FontFeatures, FontStyle, FontWeight, Hsla, Pixels, Point, SharedString, TextRun,
    Window, hsla, point, px, size,
};
use nmd_terminal::{BlockMeta, PtySize, PublishedFrame, SelectionPoint};

use crate::config::{TerminalConfig, TerminalTheme};

/// Horizontal padding inside the terminal viewport canvas.
pub const TERMINAL_PADDING_X: f32 = 12.0;

/// Vertical padding inside the terminal viewport canvas.
pub const TERMINAL_PADDING_Y: f32 = 8.0;

/// Width of the left status accent bar drawn for command blocks.
pub const BLOCK_ACCENT_WIDTH_PX: f32 = 4.0;

/// Chrome descriptor recorded for one visible block item (painted outside the list clip).
#[derive(Clone, Debug)]
pub struct BlockChrome {
    pub block_id: Option<u64>,
    pub item_ix: usize,
    pub top: f32,
    pub bottom: f32,
    pub accent: Hsla,
    pub header: Option<SharedString>,
}

pub fn frozen_item_accent(meta: &BlockMeta, theme: &TerminalTheme) -> Hsla {
    match meta.exit_code {
        None => theme.block_running,
        Some(0) => theme.block_success,
        Some(_) => theme.block_failure,
    }
}

/// Measured monospace cell geometry for the current terminal font settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellMetrics {
    pub width_px: f32,
    pub height_px: f32,
    pub font_size_px: f32,
}

impl Default for CellMetrics {
    fn default() -> Self {
        Self {
            width_px: 8.4,
            height_px: 18.0,
            font_size_px: 13.0,
        }
    }
}

impl CellMetrics {
    /// Measures one monospace cell (`M`) using GPUI's text system so grid columns
    /// and hit-testing align with rendered glyph advances.
    pub fn measure(config: &TerminalConfig, window: &mut Window) -> Self {
        let font_size = config.font_size.clamp(8.0, 48.0);

        let run = TextRun {
            len: 1,
            font: terminal_font(config),
            color: hsla(0.0, 0.0, 1.0, 1.0),
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        let shaped = window.text_system().shape_line(
            SharedString::new_static("M"),
            px(font_size),
            &[run],
            None,
        );

        Self {
            width_px: f32::from(shaped.width).max(4.0),
            height_px: (font_size * config.line_height.clamp(1.0, 2.5))
                .round()
                .max(8.0),
            font_size_px: font_size,
        }
    }

    pub fn cell_size_u16(&self) -> (u16, u16) {
        (
            self.width_px.round().clamp(1.0, f32::from(u16::MAX)) as u16,
            self.height_px.round().clamp(1.0, f32::from(u16::MAX)) as u16,
        )
    }

    /// Computes grid columns, rows, and pixel cell dimensions that fit inside `bounds`.
    pub fn grid_size_for_bounds(&self, width: f32, height: f32) -> PtySize {
        let inner_w = (width - TERMINAL_PADDING_X * 2.0).max(self.width_px * 2.0);
        let inner_h = (height - TERMINAL_PADDING_Y * 2.0).max(self.height_px);
        let (cell_width, cell_height) = self.cell_size_u16();

        PtySize {
            cols: ((inner_w / self.width_px).floor() as u16).clamp(2, 512),
            rows: ((inner_h / self.height_px).floor() as u16).clamp(1, 256),
            cell_width,
            cell_height,
        }
    }
}

/// Builds the GPUI `Font` matching `config`.
pub fn terminal_font(config: &TerminalConfig) -> Font {
    Font {
        family: config.font_family.clone(),
        features: FontFeatures::default(),
        fallbacks: Some(config.font_fallbacks.clone()),
        weight: FontWeight::NORMAL,
        style: FontStyle::Normal,
    }
}

/// One painted row's window-space geometry recorded for lock-free mouse hit testing.
#[derive(Clone, Copy, Debug)]
pub struct FrozenHitRow {
    pub unified_line: usize,
    pub block_id: Option<u64>,
    pub local_row: usize,
    pub y_top: f32,
    pub y_bottom: f32,
    pub cols: u16,
}

/// Result of resolving a pointer position against the latest painted frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HitTestResult {
    pub point: SelectionPoint,
    pub block_id: Option<u64>,
    pub local_row: usize,
}

/// Per-frame geometry map shared between prepaint and input handlers via `Rc<RefCell<_>>`.
#[derive(Clone, Debug, Default)]
pub struct FrozenHitMap {
    pub pane_bounds: Option<Bounds<Pixels>>,
    pub content_left: f32,
    pub content_top: f32,
    pub content_height: f32,
    pub live_origin_y: f32,
    pub cell: CellMetrics,
    pub mode: ViewportMode,
    pub rows: Vec<FrozenHitRow>,
    pub chrome: Vec<BlockChrome>,
}

impl FrozenHitMap {
    pub fn reset_for_frame(
        &mut self,
        bounds: Bounds<Pixels>,
        cell: CellMetrics,
        mode: ViewportMode,
    ) {
        self.pane_bounds = Some(bounds);
        self.content_left = f32::from(bounds.left()) + TERMINAL_PADDING_X;
        self.content_top = f32::from(bounds.top()) + TERMINAL_PADDING_Y;
        self.content_height = (f32::from(bounds.size.height) - TERMINAL_PADDING_Y * 2.0).max(1.0);
        self.live_origin_y = self.content_top;
        self.cell = cell;
        self.mode = mode;
        self.rows.clear();
        self.chrome.clear();
    }

    pub fn push_rows(
        &mut self,
        row_range: Range<usize>,
        origin_y: f32,
        unified_start: usize,
        block_id: Option<u64>,
        cols: u16,
    ) {
        let cell_h = self.cell.height_px;

        self.rows.extend(row_range.map(|local_row| {
            let y_top = origin_y + local_row as f32 * cell_h;

            FrozenHitRow {
                unified_line: unified_start + local_row,
                block_id,
                local_row,
                y_top,
                y_bottom: y_top + cell_h,
                cols,
            }
        }));
    }

    pub fn pane_top(&self, fallback: f32) -> f32 {
        self.pane_bounds.map_or(fallback, |b| f32::from(b.top()))
    }

    pub fn pane_height(&self, fallback: f32) -> f32 {
        self.pane_bounds
            .map_or(fallback, |b| f32::from(b.size.height))
    }

    pub fn chrome_for_block(&self, block_id: u64) -> Option<(BlockChrome, f32)> {
        let pane_top = self.pane_top(0.0);
        self.chrome
            .iter()
            .find(|chrome| chrome.block_id == Some(block_id))
            .cloned()
            .map(|chrome| (chrome, pane_top))
    }

    /// Maps a window point to a unified selection cell, clamping horizontally to row columns
    /// and vertically to the nearest painted row during drag selection.
    pub fn hit_test(&self, pt: Point<Pixels>, clamp_vertical: bool) -> Option<HitTestResult> {
        if self.rows.is_empty() || self.cell.width_px <= 0.0 {
            return None;
        }

        let py = f32::from(pt.y);

        let row = self
            .rows
            .iter()
            .find(|r| py >= r.y_top && py < r.y_bottom)
            .or_else(|| {
                if !clamp_vertical {
                    return None;
                }
                let (first, last) = (self.rows.first()?, self.rows.last()?);
                Some(if py < first.y_top { first } else { last })
            })?;

        let rel_x = (f32::from(pt.x) - self.content_left).max(0.0);
        let col = ((rel_x / self.cell.width_px).floor() as u16).min(row.cols.saturating_sub(1));

        Some(HitTestResult {
            point: SelectionPoint::new(row.unified_line, col),
            block_id: row.block_id,
            local_row: row.local_row,
        })
    }

    /// Maps a window point to `(col, row)` in the live terminal grid for VT mouse reporting.
    pub fn hit_test_live_cell(
        &self,
        pt: Point<Pixels>,
        cols: u16,
        rows: u16,
    ) -> Option<(u16, u16)> {
        if cols == 0 || rows == 0 || self.cell.width_px <= 0.0 || self.cell.height_px <= 0.0 {
            return None;
        }

        let rel_y = f32::from(pt.y) - self.live_origin_y;

        if rel_y < 0.0 {
            return None;
        }

        let rel_x = (f32::from(pt.x) - self.content_left).max(0.0);
        let col = ((rel_x / self.cell.width_px).floor() as u16).min(cols - 1);
        let row = (rel_y / self.cell.height_px).floor() as u16;
        (row < rows).then_some((col, row))
    }

    /// Finds the visible frozen command block ID containing `pt`, if any.
    pub fn hovered_block_id(&self, pt: Point<Pixels>) -> Option<u64> {
        let bounds = self.pane_bounds?;

        if pt.x < bounds.left() || pt.x > bounds.right() {
            return None;
        }

        let py = f32::from(pt.y);
        self.chrome
            .iter()
            .find(|c| c.block_id.is_some() && py >= c.top && py <= c.bottom)
            .and_then(|c| c.block_id)
    }

    /// Returns the window-space rectangle of the active cursor cell for native IME positioning.
    pub fn cursor_bounds(&self, frame: &PublishedFrame) -> Option<Bounds<Pixels>> {
        let b = self.pane_bounds?;

        if self.cell.width_px <= 0.0 || self.cell.height_px <= 0.0 {
            return None;
        }

        let x = (self.content_left + f32::from(frame.cursor.col) * self.cell.width_px).clamp(
            f32::from(b.left()),
            f32::from(b.right()) - self.cell.width_px,
        );
        let y = (self.live_origin_y + f32::from(frame.cursor.row) * self.cell.height_px).clamp(
            f32::from(b.top()),
            f32::from(b.bottom()) - self.cell.height_px,
        );

        Some(Bounds::new(
            point(px(x), px(y)),
            size(px(self.cell.width_px), px(self.cell.height_px)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use nmd_terminal::TerminalPalette;

    use super::*;

    #[test]
    fn hit_map_resolves_cells_and_cursor_ime_bounds_with_bottom_slack() {
        let mut map = FrozenHitMap::default();
        let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(400.0), px(300.0)));

        let cell = CellMetrics {
            width_px: 8.0,
            height_px: 16.0,
            font_size_px: 13.0,
        };
        map.reset_for_frame(bounds, cell, ViewportMode::ClassicGrid);
        map.live_origin_y = map.content_top + 160.0;
        map.push_rows(0..1, map.live_origin_y, 0, None, 40);

        let hit = map
            .hit_test(
                point(px(map.content_left + 20.0), px(map.live_origin_y + 4.0)),
                false,
            )
            .expect("should hit live row 0");
        assert_eq!(hit.point, SelectionPoint::new(0, 2));
        assert_eq!(hit.block_id, None);

        let mut frame = PublishedFrame::empty(40, 16, &TerminalPalette::default());
        frame.cursor.col = 5;
        frame.cursor.row = 0;
        let cursor_rect = map.cursor_bounds(&frame).expect("cursor bounds");
        assert!((f32::from(cursor_rect.origin.x) - (map.content_left + 40.0)).abs() < 1e-3);
        assert!((f32::from(cursor_rect.origin.y) - map.live_origin_y).abs() < 1e-3);
        assert!((f32::from(cursor_rect.size.width) - 8.0).abs() < 1e-3);
        assert!((f32::from(cursor_rect.size.height) - 16.0).abs() < 1e-3);
    }
}
