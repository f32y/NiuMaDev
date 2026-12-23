use std::mem::size_of;
use std::sync::Arc;

use nmd_terminal::{CursorShape, PublishedFrame, Rgb};

use crate::config::TerminalTheme;
use crate::display_line::{DisplayLine, build_display_line};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowCacheKey {
    row_version: u64,
    cursor_block_col: Option<u16>,
    cursor_bg: Option<Rgb>,
    theme_epoch: u64,
    default_fg: Rgb,
    default_bg: Rgb,
}

/// Stale-while-fresh cache of `DisplayLine`s for the live terminal viewport.
/// Unchanged rows skip `LineBuilder` work completely across frames.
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

    pub fn estimated_bytes(&self) -> usize {
        let keys = self.cached_keys.capacity() * size_of::<RowCacheKey>();

        self.cached_lines_bytes.saturating_add(keys)
    }

    /// Synchronizes cached display lines with `frame`, rebuilding only rows whose
    /// version, cursor-block position, or theme changed.
    pub fn sync_frame(
        &mut self,
        frame: &Arc<PublishedFrame>,
        theme: &TerminalTheme,
        focused: bool,
    ) -> &[DisplayLine] {
        let row_count = frame.rows_data.len();

        if self.cached_lines.len() != row_count {
            self.cached_lines.clear();

            self.cached_lines_bytes = 0;

            self.cached_keys.clear();
        }

        let default_fg = frame.colors.fg;
        let default_bg = frame.colors.bg;
        let cursor_bg = frame.colors.cursor.unwrap_or(theme.palette.cursor);
        let cursor_fg = default_bg;

        let cursor_block_pos = (focused
            && frame.cursor.visible
            && frame.cursor.in_viewport
            && frame.cursor.shape == CursorShape::Block)
            .then_some((frame.cursor.row as usize, frame.cursor.col));

        for (y, snapshot_row) in frame.rows_data.iter().enumerate() {
            let cursor_col = cursor_block_pos.and_then(|(cy, cx)| (cy == y).then_some(cx));

            let key = RowCacheKey {
                row_version: snapshot_row.version,
                cursor_block_col: cursor_col,
                cursor_bg: cursor_col.map(|_| cursor_bg),
                theme_epoch: self.theme_epoch,
                default_fg,
                default_bg,
            };

            if self.cached_keys.get(y) == Some(&key) {
                continue;
            }

            let built = build_display_line(
                snapshot_row,
                frame.cols,
                default_fg,
                default_bg,
                cursor_col,
                (cursor_fg, cursor_bg),
            );

            let next_bytes = built.estimated_bytes();

            if y < self.cached_lines.len() {
                let prev_bytes = self.cached_lines[y].estimated_bytes();

                self.cached_lines_bytes = self
                    .cached_lines_bytes
                    .saturating_sub(prev_bytes)
                    .saturating_add(next_bytes);

                self.cached_lines[y] = built;
                self.cached_keys[y] = key;
            } else {
                self.cached_lines_bytes = self.cached_lines_bytes.saturating_add(next_bytes);

                self.cached_lines.push(built);
                self.cached_keys.push(key);
            }
        }

        &self.cached_lines
    }
}
