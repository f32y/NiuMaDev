use std::ops::Range;
use std::time::Duration;

use gpui::Hsla;
use nmd_terminal::{BlockEntry, BlockMeta, BlockStore};

use crate::config::TerminalTheme;

/// Vertical padding above and below each block item, measured in cell rows.
pub const ITEM_PAD_ROWS: f32 = 0.4;

/// Pixel position inside a `ListState`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ListPosition {
    pub item_ix: usize,
    pub offset_px: f32,
}

/// Incremental list mutation plan emitted by `BlockListMirror::sync`.
#[derive(Clone, Debug, PartialEq)]
pub enum ListOp {
    Reset(usize),
    Splice(Range<usize>, usize),
    RemeasureAll,
    Remeasure(Range<usize>),
    ScrollTo(ListPosition),
    ScrollToEnd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListReconcile {
    Reset,
    Patch {
        front_evict: usize,
        tail_splice: Option<(Range<usize>, usize)>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemeasureScope {
    All,
    Tail,
    None,
}

/// Snapshot of block-list metrics used to reconcile `ListState` without full resets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockListMeasureKey {
    pub cols: u16,
    pub cell_h_bits: u32,
    pub store_len: usize,
    pub evicted_items: u64,
    pub last_item_px_bits: u32,
    pub tail_px_bits: u32,
    pub live_rows: usize,
}

/// Pure GPUI-free mirror tracking the mirrored item count and eviction count
/// of GPUI's `ListState` so budget evictions splice cleanly without resetting scroll.
#[derive(Debug)]
pub struct BlockListMirror {
    pub item_count: usize,
    pub evicted_items: u64,
    last_measure_key: Option<BlockListMeasureKey>,
}

impl Default for BlockListMirror {
    fn default() -> Self {
        Self {
            item_count: 1,
            evicted_items: 0,
            last_measure_key: None,
        }
    }
}

impl BlockListMirror {
    pub fn sync(
        &mut self,
        store: &BlockStore,
        cols: u16,
        cell_h: f32,
        live_rows: usize,
    ) -> Vec<ListOp> {
        let mut ops = Vec::new();

        let store_len = store.entries().len();
        let item_count = store_len + 1;
        let evicted_delta = store.evicted_items().saturating_sub(self.evicted_items) as usize;

        match plan_list_reconcile(self.item_count, evicted_delta, item_count) {
            ListReconcile::Reset => ops.push(ListOp::Reset(item_count)),
            ListReconcile::Patch {
                front_evict,
                tail_splice,
            } => {
                if front_evict > 0 {
                    ops.push(ListOp::Splice(0..front_evict, 0));
                }

                if let Some((range, count)) = tail_splice {
                    ops.push(ListOp::Splice(range, count));
                }
            }
        }

        let last_item_px = store
            .entries()
            .last()
            .map_or(0.0, |entry| block_item_px(entry.rows, cell_h));

        let tail_px = live_item_px(live_rows, cell_h);

        let next_key = BlockListMeasureKey {
            cols,
            cell_h_bits: cell_h.to_bits(),
            store_len,
            evicted_items: store.evicted_items(),
            last_item_px_bits: last_item_px.to_bits(),
            tail_px_bits: tail_px.to_bits(),
            live_rows,
        };

        match plan_remeasure(self.last_measure_key, next_key) {
            RemeasureScope::All => ops.push(ListOp::RemeasureAll),
            RemeasureScope::Tail => {
                ops.push(ListOp::Remeasure(store_len.saturating_sub(1)..item_count));
            }
            RemeasureScope::None => {}
        }

        self.last_measure_key = Some(next_key);
        self.item_count = item_count;
        self.evicted_items = store.evicted_items();

        ops
    }

    pub fn scroll_to_px(
        store: &BlockStore,
        live_rows: usize,
        cell_h: f32,
        target_px: f32,
    ) -> ListOp {
        let mut y = 0.0f32;

        for (ix, entry) in store.entries().iter().enumerate() {
            let h = block_item_px(entry.rows, cell_h);

            if target_px < y + h {
                return ListOp::ScrollTo(ListPosition {
                    item_ix: ix,
                    offset_px: (target_px - y).max(0.0),
                });
            }

            y += h;
        }

        let live_h = live_item_px(live_rows, cell_h);

        if target_px < y + live_h {
            ListOp::ScrollTo(ListPosition {
                item_ix: store.entries().len(),
                offset_px: (target_px - y).max(0.0),
            })
        } else {
            ListOp::ScrollToEnd
        }
    }
}

pub fn plan_list_reconcile(
    mirrored_count: usize,
    evicted_delta: usize,
    item_count: usize,
) -> ListReconcile {
    let mut mirrored = mirrored_count;
    let mut front_evict = 0;

    if evicted_delta > 0 {
        let old_frozen = mirrored.saturating_sub(1);

        if evicted_delta > old_frozen {
            return ListReconcile::Reset;
        }

        front_evict = evicted_delta;
        mirrored -= evicted_delta;
    }

    if item_count < mirrored {
        return ListReconcile::Reset;
    }

    let tail_splice = (item_count != mirrored).then(|| {
        let old_live = mirrored.saturating_sub(1);

        (old_live..mirrored, item_count - old_live)
    });

    ListReconcile::Patch {
        front_evict,
        tail_splice,
    }
}

pub fn plan_remeasure(
    prev: Option<BlockListMeasureKey>,
    next: BlockListMeasureKey,
) -> RemeasureScope {
    let Some(prev) = prev else {
        return RemeasureScope::None;
    };

    if prev.cols != next.cols || prev.cell_h_bits != next.cell_h_bits {
        RemeasureScope::All
    } else if prev != next {
        RemeasureScope::Tail
    } else {
        RemeasureScope::None
    }
}

/// Total pixel height of one frozen block list item including vertical padding.
pub fn block_item_px(rows: usize, cell_h: f32) -> f32 {
    let content = rows.max(1) as f32 * cell_h;

    content + (ITEM_PAD_ROWS * 2.0 * cell_h)
}

/// Total pixel height of the trailing live item.
pub fn live_item_px(live_rows: usize, cell_h: f32) -> f32 {
    let content = live_rows.max(1) as f32 * cell_h;

    content + (ITEM_PAD_ROWS * 2.0 * cell_h)
}

/// Computes the half-open row range visible inside a potentially huge block
/// (`item_top_in_viewport` may be negative when scrolled partway past the top).
pub fn visible_rows(
    total_rows: usize,
    item_top_in_viewport: f32,
    viewport_height: f32,
    cell_h: f32,
) -> Range<usize> {
    if total_rows == 0 || cell_h <= 0.0 || viewport_height <= 0.0 {
        return 0..0;
    }

    let pad_px = ITEM_PAD_ROWS * cell_h;
    let content_top = item_top_in_viewport + pad_px;

    let first = if content_top < 0.0 {
        ((-content_top) / cell_h).floor() as usize
    } else {
        0
    };

    let visible_bottom = viewport_height - content_top;

    let last = if visible_bottom <= 0.0 {
        0
    } else {
        ((visible_bottom / cell_h).ceil() as usize).min(total_rows)
    };

    first.min(total_rows)..last.min(total_rows)
}

/// Chrome descriptor recorded for one visible block item (painted outside the list clip).
#[derive(Clone, Debug)]
pub struct BlockChrome {
    pub block_id: Option<u64>,
    pub item_ix: usize,
    pub top: f32,
    pub bottom: f32,
    pub header_y: f32,
    pub accent: Hsla,
    pub header: Option<String>,
}

pub fn frozen_item_accent(meta: &BlockMeta, theme: &TerminalTheme) -> Hsla {
    match meta.exit_code {
        None => theme.block_running,
        Some(0) => theme.block_success,
        Some(_) => theme.block_failure,
    }
}

pub fn format_block_header(entry: &BlockEntry) -> Option<String> {
    let command = entry.meta.command.as_deref()?;

    let duration = entry
        .meta
        .started_at
        .zip(entry.meta.ended_at)
        .and_then(|(start, end)| end.duration_since(start).ok())
        .map(format_duration);

    let status = match (entry.meta.exit_code, duration) {
        (Some(0), Some(dur)) => format!("✓ {dur}"),
        (Some(0), None) => "✓".to_string(),
        (Some(code), Some(dur)) => format!("✗ {code} · {dur}"),
        (Some(code), None) => format!("✗ {code}"),
        (None, Some(dur)) => format!("? · {dur}"),
        (None, None) => "?".to_string(),
    };

    Some(format!("{} · {status}", truncate_command(command, 32)))
}

pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();

    if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs >= 1 {
        format!("{:.1}s", duration.as_secs_f32())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

pub fn truncate_command(command: &str, max_chars: usize) -> String {
    let single_line = command.trim().replace(['\r', '\n'], " ");

    let mut chars = single_line.chars();

    let prefix: String = chars.by_ref().take(max_chars).collect();

    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_reconcile_splices_evictions_and_appends_without_resetting() {
        assert_eq!(
            plan_list_reconcile(5, 2, 4),
            ListReconcile::Patch {
                front_evict: 2,
                tail_splice: Some((2..3, 2)),
            }
        );

        // Clearing history resets the mirror wholesale.
        assert_eq!(plan_list_reconcile(5, 0, 1), ListReconcile::Reset);
    }

    #[test]
    fn visible_rows_paginates_large_blocks_to_viewport_window() {
        let range = visible_rows(10_000, -1600.0, 320.0, 16.0);

        assert!(range.start >= 98 && range.start <= 100);
        assert!(range.end - range.start <= 22);
    }
}
