use std::ops::Range;
use std::ptr;
use std::sync::Arc;

use libghostty_vt_sys::{
    GridRef as VtGridRef, Point as VtPoint, PointCoordinate as VtPointCoordinate,
    PointTag as VtPointTag, PointValue as VtPointValue, Result as VtResultCode,
    Terminal as VtTerminal, TrackedGridRef as VtTrackedGridRef, ghostty_terminal_grid_ref,
    ghostty_terminal_grid_ref_track, ghostty_tracked_grid_ref_free, ghostty_tracked_grid_ref_point,
    ghostty_tracked_grid_ref_set,
};

use crate::ghostty::grid_read::read_grid_ref_row;
use crate::ghostty::types::{RawPalette, Rgb, SnapshotRow};

/// Default number of scrollback rows kept warm immediately above the active viewport
/// so the first upward scroll gesture renders with zero latency.
const DEFAULT_TAIL_OVERSCAN: usize = 64;

/// Hard upper bound on rows snapshotted in a single live scrollback window.
const MAX_WINDOW_ROWS: usize = 1024;

/// Immutable published slice of live primary-screen scrollback rows
/// (`PointTag::SCREEN` indices `start_row .. start_row + rows.len()`).
#[derive(Clone, Debug)]
pub struct LiveScrollbackSnapshot {
    /// Monotonic epoch bumped whenever cached row coordinates shift or invalidate
    /// (scrollback eviction, resize, clear, block freeze, or palette change).
    pub epoch: u64,
    /// Column width at which these rows were extracted.
    pub cols: u16,
    /// Total live scrollback rows above the active viewport (`scrollbar.total - scrollbar.len`).
    pub total_scrollback_rows: usize,
    /// First `PointTag::SCREEN` row index contained in `rows`.
    pub start_row: usize,
    /// Styled row snapshots for `start_row .. start_row + rows.len()`.
    pub rows: Arc<[Arc<SnapshotRow>]>,
}

impl Default for LiveScrollbackSnapshot {
    fn default() -> Self {
        Self {
            epoch: 0,
            cols: 0,
            total_scrollback_rows: 0,
            start_row: 0,
            rows: Arc::from([]),
        }
    }
}

impl LiveScrollbackSnapshot {
    pub fn end_row(&self) -> usize {
        self.start_row + self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn row(&self, screen_row: usize) -> Option<&SnapshotRow> {
        let idx = screen_row.checked_sub(self.start_row)?;

        self.rows.get(idx).map(Arc::as_ref)
    }

    pub fn row_arc(&self, screen_row: usize) -> Option<&Arc<SnapshotRow>> {
        let idx = screen_row.checked_sub(self.start_row)?;

        self.rows.get(idx)
    }
}

/// Controls how much live scrollback `GhosttyTerminal::extract_frame` snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum LiveScrollbackMode {
    /// ClassicGrid or alternate screen: do not snapshot live scrollback rows.
    #[default]
    Disabled,
    /// BlockList mode: snapshot either the requested scrollback window or a small warm tail.
    Enabled {
        requested_window: Option<Range<usize>>,
    },
}

struct TrackedRowAnchor {
    raw: VtTrackedGridRef,
}

unsafe impl Send for TrackedRowAnchor {}

impl Drop for TrackedRowAnchor {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ghostty_tracked_grid_ref_free(self.raw) };
        }
    }
}

impl TrackedRowAnchor {
    fn track(terminal: VtTerminal, screen_y: u32) -> Option<Self> {
        let mut raw: VtTrackedGridRef = ptr::null_mut();

        let rc =
            unsafe { ghostty_terminal_grid_ref_track(terminal, screen_point(screen_y), &mut raw) };

        (rc == VtResultCode::SUCCESS && !raw.is_null()).then_some(Self { raw })
    }

    fn set(&mut self, terminal: VtTerminal, screen_y: u32) -> bool {
        let rc =
            unsafe { ghostty_tracked_grid_ref_set(self.raw, terminal, screen_point(screen_y)) };

        rc == VtResultCode::SUCCESS
    }

    fn screen_row(&self) -> Option<u32> {
        let mut coord = VtPointCoordinate::default();

        let rc =
            unsafe { ghostty_tracked_grid_ref_point(self.raw, VtPointTag::SCREEN, &mut coord) };

        (rc == VtResultCode::SUCCESS).then_some(coord.y)
    }
}

/// Incremental, anchor-validated window cache of live primary-screen scrollback rows
/// owned exclusively by `GhosttyTerminal` on the `Termio` writer thread.
pub(crate) struct LiveScrollbackCache {
    epoch: u64,
    row_version: u64,
    cols: u16,
    palette: RawPalette,
    cached_start: usize,
    cached_rows: Vec<Arc<SnapshotRow>>,
    start_anchor: Option<TrackedRowAnchor>,
    end_anchor: Option<TrackedRowAnchor>,
    last_published: Arc<LiveScrollbackSnapshot>,
}

impl Default for LiveScrollbackCache {
    fn default() -> Self {
        Self {
            epoch: 0,
            row_version: 0,
            cols: 0,
            palette: [Rgb::new(0, 0, 0); 256],
            cached_start: 0,
            cached_rows: Vec::new(),
            start_anchor: None,
            end_anchor: None,
            last_published: Arc::new(LiveScrollbackSnapshot::default()),
        }
    }
}

impl LiveScrollbackCache {
    /// Drops tracked grid references and clears cached rows (must be called before
    /// `ghostty_terminal_free`, and on resize, clear, or block freeze).
    pub(crate) fn invalidate(&mut self) {
        if !self.cached_rows.is_empty()
            || self.start_anchor.is_some()
            || self.end_anchor.is_some()
            || self.last_published.total_scrollback_rows > 0
        {
            self.epoch = self.epoch.wrapping_add(1);
        }

        self.cached_start = 0;

        self.cached_rows.clear();

        self.start_anchor = None;
        self.end_anchor = None;

        self.last_published = Arc::new(LiveScrollbackSnapshot {
            epoch: self.epoch,
            cols: self.cols,
            total_scrollback_rows: 0,
            start_row: 0,
            rows: Arc::from([]),
        });
    }

    pub(crate) fn sync(
        &mut self,
        terminal: VtTerminal,
        cols: u16,
        palette: &RawPalette,
        scrollback_rows: usize,
        mode: &LiveScrollbackMode,
    ) -> Arc<LiveScrollbackSnapshot> {
        let LiveScrollbackMode::Enabled { requested_window } = mode else {
            if !self.cached_rows.is_empty()
                || self.last_published.total_scrollback_rows != 0
                || self.start_anchor.is_some()
            {
                self.invalidate();
            }

            return Arc::clone(&self.last_published);
        };

        if scrollback_rows == 0 {
            if !self.cached_rows.is_empty()
                || self.last_published.total_scrollback_rows != 0
                || self.start_anchor.is_some()
            {
                self.invalidate();
            }

            return Arc::clone(&self.last_published);
        }

        let (target_start, target_end) = match requested_window {
            Some(req) if req.start < scrollback_rows && req.start < req.end => {
                let start = req.start.min(scrollback_rows);
                let end = req.end.min(scrollback_rows).min(start + MAX_WINDOW_ROWS);

                (start, end)
            }
            _ => {
                let start = scrollback_rows.saturating_sub(DEFAULT_TAIL_OVERSCAN);

                (start, scrollback_rows)
            }
        };

        if self.cols != cols || self.palette != *palette {
            self.invalidate();
        } else if !self.cached_rows.is_empty() {
            let valid_start = self
                .start_anchor
                .as_ref()
                .and_then(TrackedRowAnchor::screen_row);

            let valid_end = self
                .end_anchor
                .as_ref()
                .and_then(TrackedRowAnchor::screen_row);

            let expected_span = self.cached_rows.len() - 1;

            match (valid_start, valid_end) {
                (Some(s), Some(e))
                    if (s as usize).checked_add(expected_span) == Some(e as usize)
                        && (e as usize) < scrollback_rows =>
                {
                    let next_start = s as usize;

                    if next_start != self.cached_start {
                        self.cached_start = next_start;
                        self.epoch = self.epoch.wrapping_add(1);
                    }
                }
                _ => {
                    self.invalidate();
                }
            }
        }

        let cached_end = self.cached_start + self.cached_rows.len();

        // Fast path: requested slice is already cached and unchanged; only `total_scrollback_rows`
        // may have grown while the user is scrolled up reading earlier output.
        if !self.cached_rows.is_empty()
            && self.cached_start == target_start
            && cached_end == target_end
            && self.last_published.rows.len() == self.cached_rows.len()
        {
            if self.last_published.total_scrollback_rows == scrollback_rows
                && self.last_published.epoch == self.epoch
                && self.last_published.start_row == target_start
            {
                return Arc::clone(&self.last_published);
            }

            let snapshot = Arc::new(LiveScrollbackSnapshot {
                epoch: self.epoch,
                cols,
                total_scrollback_rows: scrollback_rows,
                start_row: target_start,
                rows: Arc::clone(&self.last_published.rows),
            });

            self.last_published = Arc::clone(&snapshot);

            return snapshot;
        }

        let target_len = target_end - target_start;

        let mut next_rows: Vec<Arc<SnapshotRow>> = Vec::with_capacity(target_len);

        let overlap_start = target_start.max(self.cached_start);
        let overlap_end = target_end.min(cached_end);
        let has_overlap = !self.cached_rows.is_empty() && overlap_start < overlap_end;

        if has_overlap {
            for screen_y in target_start..overlap_start {
                next_rows.push(self.read_row(terminal, screen_y, cols, palette));
            }

            let slice_start = overlap_start - self.cached_start;
            let slice_end = overlap_end - self.cached_start;

            next_rows.extend(self.cached_rows[slice_start..slice_end].iter().cloned());

            for screen_y in overlap_end..target_end {
                next_rows.push(self.read_row(terminal, screen_y, cols, palette));
            }
        } else {
            for screen_y in target_start..target_end {
                next_rows.push(self.read_row(terminal, screen_y, cols, palette));
            }
        }

        self.cached_start = target_start;
        self.cached_rows = next_rows;
        self.cols = cols;
        self.palette = *palette;

        self.pin_anchors(terminal, target_start, target_end - 1);

        let rows_arc: Arc<[Arc<SnapshotRow>]> = Arc::from(self.cached_rows.as_slice());

        let snapshot = Arc::new(LiveScrollbackSnapshot {
            epoch: self.epoch,
            cols,
            total_scrollback_rows: scrollback_rows,
            start_row: target_start,
            rows: rows_arc,
        });

        self.last_published = Arc::clone(&snapshot);

        snapshot
    }

    fn pin_anchors(&mut self, terminal: VtTerminal, start_y: usize, end_y: usize) {
        let (Ok(start_u32), Ok(end_u32)) = (u32::try_from(start_y), u32::try_from(end_y)) else {
            self.start_anchor = None;
            self.end_anchor = None;

            return;
        };

        pin_or_track(&mut self.start_anchor, terminal, start_u32);
        pin_or_track(&mut self.end_anchor, terminal, end_u32);
    }

    fn read_row(
        &mut self,
        terminal: VtTerminal,
        screen_y: usize,
        cols: u16,
        palette: &RawPalette,
    ) -> Arc<SnapshotRow> {
        self.row_version = self.row_version.wrapping_add(1).max(1);

        let Ok(y_u32) = u32::try_from(screen_y) else {
            return Arc::new(SnapshotRow::default());
        };

        let mut grid_ref = VtGridRef::default();

        if unsafe { ghostty_terminal_grid_ref(terminal, screen_point(y_u32), &mut grid_ref) }
            != VtResultCode::SUCCESS
        {
            return Arc::new(SnapshotRow::default());
        }

        match read_grid_ref_row(grid_ref, cols, palette, self.row_version) {
            Ok(row) => Arc::new(row),
            Err(_) => Arc::new(SnapshotRow::default()),
        }
    }
}

fn pin_or_track(slot: &mut Option<TrackedRowAnchor>, terminal: VtTerminal, screen_y: u32) {
    if let Some(anchor) = slot.as_mut() {
        if !anchor.set(terminal, screen_y) {
            *slot = TrackedRowAnchor::track(terminal, screen_y);
        }
    } else {
        *slot = TrackedRowAnchor::track(terminal, screen_y);
    }
}

fn screen_point(screen_y: u32) -> VtPoint {
    VtPoint {
        tag: VtPointTag::SCREEN,
        value: VtPointValue {
            coordinate: VtPointCoordinate { x: 0, y: screen_y },
        },
    }
}
