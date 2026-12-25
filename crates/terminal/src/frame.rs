use std::mem;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::ghostty::{
    ColorsSnapshot, CursorSnapshot, LiveScrollbackSnapshot, RawPalette, ScrollbarInfo,
    SnapshotPlacement, SnapshotRow, TerminalModes, TerminalPalette,
};

/// Immutable published snapshot of the live terminal viewport.
#[derive(Clone, Debug)]
pub struct PublishedFrame {
    pub revision: u64,
    pub theme_revision: u64,
    pub cols: u16,
    pub rows: u16,
    pub viewport_top: Option<u32>,
    pub rows_data: Vec<Arc<SnapshotRow>>,
    pub live_scrollback: Arc<LiveScrollbackSnapshot>,
    pub cursor: CursorSnapshot,
    pub colors: ColorsSnapshot,
    pub scrollbar: ScrollbarInfo,
    pub placements: Vec<SnapshotPlacement>,
    pub palette: RawPalette,
    pub title: String,
    pub cwd: Option<String>,
    pub alt_screen: bool,
    pub modes: TerminalModes,
}

impl PublishedFrame {
    pub fn empty(cols: u16, rows: u16, palette: &TerminalPalette) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let blank_row = Arc::new(SnapshotRow::default());

        Self {
            revision: 0,
            theme_revision: 0,
            cols,
            rows,
            viewport_top: Some(0),
            rows_data: vec![blank_row; rows as usize],
            live_scrollback: Arc::new(LiveScrollbackSnapshot::default()),
            cursor: CursorSnapshot {
                col: 0,
                row: 0,
                visible: true,
                in_viewport: true,
                shape: Default::default(),
            },
            colors: ColorsSnapshot {
                fg: palette.foreground,
                bg: palette.background,
                cursor: Some(palette.cursor),
                bg_override: None,
            },
            scrollbar: ScrollbarInfo {
                total: u64::from(rows),
                offset: 0,
                len: u64::from(rows),
            },
            placements: Vec::new(),
            palette: palette.to_256_palette(),
            title: String::new(),
            cwd: None,
            alt_screen: false,
            modes: TerminalModes::SHOW_CURSOR | TerminalModes::LINE_WRAP,
        }
    }

    pub fn row(&self, index: usize) -> Option<&SnapshotRow> {
        self.rows_data.get(index).map(Arc::as_ref)
    }

    /// Number of live scrollback rows above the active viewport tracked in `live_scrollback`.
    /// Returns `0` in ClassicGrid / alternate-screen mode.
    pub fn live_scrollback_rows(&self) -> usize {
        self.live_scrollback.total_scrollback_rows
    }

    /// Total rows addressable in the live block (`live_scrollback_rows() + rows_data.len()`).
    pub fn live_block_row_count(&self) -> usize {
        self.live_scrollback
            .total_scrollback_rows
            .saturating_add(self.rows_data.len())
    }

    /// Reads a row from the live block in block-local coordinates
    /// (`0..live_scrollback_rows()` reads from `live_scrollback`; above that reads from `rows_data`).
    pub fn live_block_row(&self, local_row: usize) -> Option<&SnapshotRow> {
        let scrollback = self.live_scrollback.total_scrollback_rows;

        if local_row < scrollback {
            self.live_scrollback.row(local_row)
        } else {
            self.row(local_row - scrollback)
        }
    }

    /// Exports visible rows as plain text with soft wraps joined and trailing
    /// spaces trimmed per hard line.
    pub fn plain_text(&self) -> String {
        let mut out = String::new();

        for (index, row) in self.rows_data.iter().enumerate() {
            let text = row.plain_text(self.cols);

            if row.meta.wrapped {
                out.push_str(&text);
            } else {
                out.push_str(text.trim_end());
                if index + 1 < self.rows_data.len() {
                    out.push('\n');
                }
            }
        }

        out.trim_end_matches('\n').to_string()
    }

    /// Estimates Rust-side heap bytes held by this published frame and its live scrollback window.
    pub fn estimated_bytes(&self) -> usize {
        let viewport_rows: usize = self.rows_data.iter().map(|row| row.estimated_bytes()).sum();

        let scrollback_rows: usize = self
            .live_scrollback
            .rows
            .iter()
            .map(|row| row.estimated_bytes())
            .sum();

        let placements = self.placements.capacity() * mem::size_of::<SnapshotPlacement>();
        let title = self.title.capacity();
        let cwd = self.cwd.as_ref().map_or(0, String::capacity);

        mem::size_of::<Self>()
            + self.rows_data.capacity() * mem::size_of::<Arc<SnapshotRow>>()
            + self.live_scrollback.rows.len() * mem::size_of::<Arc<SnapshotRow>>()
            + viewport_rows
            + scrollback_rows
            + placements
            + title
            + cwd
    }
}

/// Shared single-slot atomic snapshot publication store (`O(1)` `Arc` load/swap).
pub struct SnapshotSlot<T> {
    current: Mutex<Arc<T>>,
}

impl<T> SnapshotSlot<T> {
    pub fn new(initial: T) -> Self {
        Self {
            current: Mutex::new(Arc::new(initial)),
        }
    }

    pub fn load(&self) -> Arc<T> {
        Arc::clone(&self.current.lock())
    }

    pub fn publish(&self, next: Arc<T>) {
        // Drop the previous snapshot outside the mutex so heap deallocation never blocks readers.
        let previous = mem::replace(&mut *self.current.lock(), next);
        drop(previous);
    }
}

/// Shared single-slot atomic frame publication store (`O(1)` `Arc` load/swap).
pub type FrameStore = SnapshotSlot<PublishedFrame>;
