use gpui::{
    Bounds, Font, FontFeatures, FontStyle, FontWeight, Pixels, Point, SharedString, TextRun,
    Window, hsla, point, px, size,
};
use nmt_protocol::terminal::TerminalPromptPosition;
use nmt_terminal::{LinkTarget, PtySize, PublishedFrame, SearchMatchLocation, SelectionPoint};

use crate::block_list::BlockChrome;
use crate::config::TerminalConfig;

/// Horizontal padding inside the terminal viewport canvas.
pub const TERMINAL_PADDING_X: f32 = 12.0;

/// Vertical padding inside the terminal viewport canvas.
pub const TERMINAL_PADDING_Y: f32 = 8.0;

/// Width of the left status accent bar drawn for command blocks.
pub const BLOCK_ACCENT_WIDTH_PX: f32 = 4.0;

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
        let font = terminal_font(config);

        let run = TextRun {
            len: 1,
            font,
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

        let width_px = f32::from(shaped.width).max(4.0);

        let height_px = (font_size * config.line_height.clamp(1.0, 2.5))
            .round()
            .max(8.0);

        Self {
            width_px,
            height_px,
            font_size_px: font_size,
        }
    }

    /// Computes grid columns, rows, and pixel cell dimensions that fit inside `bounds`.
    pub fn grid_size_for_bounds(&self, width: f32, height: f32) -> PtySize {
        let inner_w = (width - TERMINAL_PADDING_X * 2.0).max(self.width_px * 2.0);
        let inner_h = (height - TERMINAL_PADDING_Y * 2.0).max(self.height_px);

        let cols = ((inner_w / self.width_px).floor() as u16).clamp(2, 512);
        let rows = ((inner_h / self.height_px).floor() as u16).clamp(1, 256);

        PtySize {
            cols,
            rows,
            cell_width: self.width_px.round().clamp(1.0, f32::from(u16::MAX)) as u16,
            cell_height: self.height_px.round().clamp(1.0, f32::from(u16::MAX)) as u16,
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

/// Active rendering mode of a `TerminalPane`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewportMode {
    #[default]
    ClassicGrid,
    BlockList,
}

/// Chooses between `BlockList` (primary screen with blocks enabled or frozen history)
/// and `ClassicGrid` (alternate screen or block mode disabled with no frozen blocks).
pub fn resolve_viewport_mode(
    alt_screen: bool,
    command_blocks: bool,
    frozen_block_count: usize,
) -> ViewportMode {
    if alt_screen {
        ViewportMode::ClassicGrid
    } else if command_blocks || frozen_block_count > 0 {
        ViewportMode::BlockList
    } else {
        ViewportMode::ClassicGrid
    }
}

/// Counts live rows in `frame` from row 0 through the last occupied or cursor row.
pub fn used_live_rows(frame: &PublishedFrame) -> usize {
    if frame.rows_data.is_empty() {
        return 1;
    }

    let mut last_non_empty = 0usize;

    for (index, row) in frame.rows_data.iter().enumerate() {
        let has_content = row
            .cells
            .iter()
            .any(|cell| !cell.text.is_empty() && cell.text.as_str() != " ");

        if has_content {
            last_non_empty = index;
        }
    }

    let cursor_row = if frame.cursor.in_viewport {
        frame.cursor.row as usize
    } else {
        0
    };

    (last_non_empty.max(cursor_row) + 1)
        .min(frame.rows_data.len())
        .max(1)
}

/// Computes the vertical offset pushing sparse live rows to the bottom edge when
/// Warp bottom-anchored prompt positioning is active without scrollback overflow.
pub fn bottom_slack(
    prompt_position: TerminalPromptPosition,
    has_scrollback: bool,
    visible_rows: usize,
    used_rows: usize,
    cell_h: f32,
    viewport_h: f32,
) -> f32 {
    if prompt_position == TerminalPromptPosition::Top
        || has_scrollback
        || cell_h <= 0.0
        || viewport_h <= 0.0
    {
        return 0.0;
    }

    if used_rows >= visible_rows {
        return 0.0;
    }

    let content_h = used_rows.max(1) as f32 * cell_h;

    (viewport_h - content_h).max(0.0)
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

/// Resolved hovered link with row-absolute highlight spans in unified line coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoveredLink {
    pub target: LinkTarget,
    pub anchor_line: usize,

    /// `(unified_line, start_col, col_count)` highlight segments.
    pub segments: Vec<(usize, u16, u16)>,
}

/// Per-frame geometry map shared between prepaint and input handlers via `Rc<RefCell<_>>`
/// so block items record hit rows in-place without invoking entity updates during layout.
#[derive(Clone, Debug, Default)]
pub struct FrozenHitMap {
    pub pane_bounds: Option<Bounds<Pixels>>,
    pub content_left: f32,
    pub content_top: f32,
    pub content_width: f32,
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
        self.content_width = (f32::from(bounds.size.width) - TERMINAL_PADDING_X * 2.0).max(1.0);
        self.content_height = (f32::from(bounds.size.height) - TERMINAL_PADDING_Y * 2.0).max(1.0);
        self.live_origin_y = self.content_top;
        self.cell = cell;
        self.mode = mode;

        self.rows.clear();
        self.chrome.clear();
    }

    pub fn push_row(&mut self, row: FrozenHitRow) {
        self.rows.push(row);
    }

    pub fn push_chrome(&mut self, chrome: BlockChrome) {
        self.chrome.push(chrome);
    }

    /// Maps a window point to a unified selection cell, clamping horizontally to row columns
    /// and vertically to the nearest painted row during drag selection.
    pub fn hit_test(&self, pt: Point<Pixels>, clamp_vertical: bool) -> Option<HitTestResult> {
        if self.rows.is_empty() || self.cell.width_px <= 0.0 {
            return None;
        }

        let py = f32::from(pt.y);

        let target_row = self
            .rows
            .iter()
            .find(|row| py >= row.y_top && py < row.y_bottom)
            .or_else(|| {
                if !clamp_vertical {
                    return None;
                }

                let first = self.rows.first()?;
                let last = self.rows.last()?;

                if py < first.y_top {
                    Some(first)
                } else {
                    Some(last)
                }
            })?;

        let rel_x = (f32::from(pt.x) - self.content_left).max(0.0);
        let max_col = target_row.cols.saturating_sub(1);
        let col = ((rel_x / self.cell.width_px).floor() as u16).min(max_col);

        Some(HitTestResult {
            point: SelectionPoint::new(target_row.unified_line, col),
            block_id: target_row.block_id,
            local_row: target_row.local_row,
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

        let rel_x = f32::from(pt.x) - self.content_left;
        let rel_y = f32::from(pt.y) - self.live_origin_y;

        if rel_y < 0.0 {
            return None;
        }

        let col = ((rel_x.max(0.0) / self.cell.width_px).floor() as u16).min(cols - 1);
        let row = (rel_y / self.cell.height_px).floor() as u16;

        (row < rows).then_some((col, row))
    }

    /// Finds the visible frozen command block containing `pt`, if any.
    pub fn hovered_block(&self, pt: Point<Pixels>) -> Option<&BlockChrome> {
        let bounds = self.pane_bounds?;

        if pt.x < bounds.left() || pt.x > bounds.right() {
            return None;
        }

        let py = f32::from(pt.y);

        self.chrome
            .iter()
            .find(|chrome| chrome.block_id.is_some() && py >= chrome.top && py <= chrome.bottom)
    }

    /// Returns the window-space rectangle of the active cursor cell for native IME positioning.
    pub fn cursor_bounds(&self, frame: &PublishedFrame) -> Option<Bounds<Pixels>> {
        let pane_bounds = self.pane_bounds?;

        if self.cell.width_px <= 0.0 || self.cell.height_px <= 0.0 {
            return None;
        }

        let col = f32::from(frame.cursor.col);
        let row = f32::from(frame.cursor.row);

        let x = (self.content_left + col * self.cell.width_px).clamp(
            f32::from(pane_bounds.left()),
            f32::from(pane_bounds.right()) - self.cell.width_px,
        );

        let y = (self.live_origin_y + row * self.cell.height_px).clamp(
            f32::from(pane_bounds.top()),
            f32::from(pane_bounds.bottom()) - self.cell.height_px,
        );

        Some(Bounds::new(
            point(px(x), px(y)),
            size(px(self.cell.width_px), px(self.cell.height_px)),
        ))
    }

    /// Looks up the painted window Y coordinate of a search match row if currently visible.
    pub fn row_y_for_location(&self, location: SearchMatchLocation) -> Option<f32> {
        self.rows
            .iter()
            .find(|row| match location {
                SearchMatchLocation::FrozenBlock {
                    block_id,
                    row: target_row,
                } => row.block_id == Some(block_id) && row.local_row == target_row,
                SearchMatchLocation::LiveViewport { row: target_row } => {
                    row.block_id.is_none() && row.local_row == target_row
                }
            })
            .map(|row| row.y_top)
    }
}

#[cfg(test)]
mod tests {
    use nmt_terminal::TerminalPalette;

    use super::*;

    #[test]
    fn bottom_slack_anchors_sparse_prompts_and_collapses_on_scrollback_or_top_mode() {
        // Bottom mode with 2 used rows out of 20 rows in a 320px viewport (16px cells).
        let slack = bottom_slack(TerminalPromptPosition::Bottom, false, 20, 2, 16.0, 320.0);

        assert!((slack - 288.0).abs() < 1e-3);

        // Top mode always yields zero slack.
        assert_eq!(
            bottom_slack(TerminalPromptPosition::Top, false, 20, 2, 16.0, 320.0),
            0.0
        );

        // Scrollback disables bottom slack so history stays flush with the top edge.
        assert_eq!(
            bottom_slack(TerminalPromptPosition::Bottom, true, 20, 2, 16.0, 320.0),
            0.0
        );

        // Full screen collapses slack to zero.
        assert_eq!(
            bottom_slack(TerminalPromptPosition::Bottom, false, 20, 20, 16.0, 320.0),
            0.0
        );
    }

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

        map.push_row(FrozenHitRow {
            unified_line: 0,
            block_id: None,
            local_row: 0,
            y_top: map.live_origin_y,
            y_bottom: map.live_origin_y + 16.0,
            cols: 40,
        });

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
