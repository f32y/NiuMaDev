pub use libghostty_vt_sys::BlockHandle;

use std::sync::Arc;
use std::{ptr, slice};

use libghostty_vt_sys::{
    BlockFormatOptions as VtBlockFormatOptions, BlockRef as VtBlockRef, ColorRgb as VtColorRgb,
    GridRef as VtGridRef, KittyGraphics as VtKittyGraphics, Result as VtResultCode,
    Terminal as VtTerminal, ghostty_block_ref_bytes, ghostty_block_ref_cols,
    ghostty_block_ref_format_alloc, ghostty_block_ref_grid_ref, ghostty_block_ref_kitty_graphics,
    ghostty_block_ref_release, ghostty_block_ref_row_count, ghostty_free,
    ghostty_kitty_graphics_image, ghostty_terminal_block_acquire, sized as vt_sized,
};
use parking_lot::{Condvar, Mutex, RwLock};

use crate::ghostty::error::{VtError, VtResult};
use crate::ghostty::grid_read::read_grid_ref_row;
use crate::ghostty::kitty::{GraphicData, kitty_image_graphic_data};
use crate::ghostty::types::{RawPalette, SnapshotRow};

struct LifetimeState {
    terminal: Option<usize>,
    active_refs: usize,
}

/// Coordinates lock-free `BlockRef` acquisition across threads with terminal teardown.
/// `GhosttyTerminal::drop` clears `terminal` and waits for active short-lived
/// `BlockRef`s to drop before calling `ghostty_terminal_free`.
pub(crate) struct BlockSetLifetime {
    state: Mutex<LifetimeState>,
    drained: Condvar,
    palette: RwLock<RawPalette>,
}

impl BlockSetLifetime {
    pub(crate) fn new(terminal: VtTerminal, initial_palette: RawPalette) -> Self {
        Self {
            state: Mutex::new(LifetimeState {
                terminal: Some(terminal as usize),
                active_refs: 0,
            }),
            drained: Condvar::new(),
            palette: RwLock::new(initial_palette),
        }
    }

    pub(crate) fn update_palette(&self, palette: RawPalette) {
        *self.palette.write() = palette;
    }

    pub(crate) fn close_and_wait(&self) {
        let mut guard = self.state.lock();

        guard.terminal = None;

        while guard.active_refs > 0 {
            self.drained.wait(&mut guard);
        }
    }

    fn release_ref(&self) {
        let mut guard = self.state.lock();

        debug_assert!(guard.active_refs > 0);

        guard.active_refs = guard.active_refs.saturating_sub(1);

        if guard.active_refs == 0 && guard.terminal.is_none() {
            self.drained.notify_all();
        }
    }
}

/// Thread-safe handle allowing UI paint, selection copy, and background search
/// to acquire short-lived `BlockRef` snapshots directly without round-tripping
/// through the `Termio` actor.
#[derive(Clone)]
pub struct BlockReader {
    lifetime: Arc<BlockSetLifetime>,
}

impl BlockReader {
    pub(crate) fn new(lifetime: Arc<BlockSetLifetime>) -> Self {
        Self { lifetime }
    }

    /// Acquires an immutable refcounted view of a frozen command block.
    /// Returns `None` if the block was evicted, the terminal closed, or a
    /// resize reflow is in progress on that block (callers retry next frame).
    pub fn acquire(&self, handle: BlockHandle) -> Option<BlockRef> {
        let raw_terminal = {
            let mut guard = self.lifetime.state.lock();

            let ptr_val = guard.terminal?;

            guard.active_refs += 1;

            ptr_val as VtTerminal
        };

        let mut raw_ref: VtBlockRef = ptr::null_mut();

        let rc = unsafe { ghostty_terminal_block_acquire(raw_terminal, handle, &mut raw_ref) };

        if rc != VtResultCode::SUCCESS || raw_ref.is_null() {
            self.lifetime.release_ref();

            return None;
        }

        let mut cols: u16 = 0;

        unsafe {
            let _ = ghostty_block_ref_cols(raw_ref, &mut cols);
        }

        Some(BlockRef {
            raw: raw_ref,
            cols,
            lifetime: Some(Arc::clone(&self.lifetime)),
        })
    }

    /// Current 256-color palette used to resolve styled cells in frozen blocks.
    pub fn palette(&self) -> RawPalette {
        *self.lifetime.palette.read()
    }
}

/// Short-lived RAII reference to an immutable frozen command block.
/// Safe to read from any thread without locking the terminal; drop promptly
/// after each read pass so concurrent resizes do not wait.
pub struct BlockRef {
    pub(crate) raw: VtBlockRef,
    cols: u16,
    lifetime: Option<Arc<BlockSetLifetime>>,
}

unsafe impl Send for BlockRef {}

unsafe impl Sync for BlockRef {}

impl BlockRef {
    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn row_count(&self) -> usize {
        let mut count: usize = 0;

        if unsafe { ghostty_block_ref_row_count(self.raw, &mut count) } == VtResultCode::SUCCESS {
            count
        } else {
            0
        }
    }

    pub fn bytes(&self) -> usize {
        let mut total: usize = 0;

        if unsafe { ghostty_block_ref_bytes(self.raw, &mut total) } == VtResultCode::SUCCESS {
            total
        } else {
            0
        }
    }

    /// Reads one styled row from the frozen block without touching the live engine.
    pub fn read_row(
        &self,
        row: usize,
        palette: &[VtColorRgb; 256],
    ) -> VtResult<Option<SnapshotRow>> {
        let mut grid_ref = VtGridRef::default();

        match unsafe { ghostty_block_ref_grid_ref(self.raw, row, &mut grid_ref) } {
            VtResultCode::SUCCESS => {}
            VtResultCode::INVALID_VALUE | VtResultCode::NO_VALUE => return Ok(None),
            other => {
                VtError::from_code(other)?;

                return Ok(None);
            }
        }

        read_grid_ref_row(grid_ref, self.cols, palette, 0).map(Some)
    }

    /// Reads decoded pixels for a Kitty image stored inside this frozen block.
    pub fn image_pixels(&self, image_id: u32) -> Option<GraphicData> {
        let graphics = self.kitty_graphics_raw()?;

        let image = unsafe { ghostty_kitty_graphics_image(graphics, image_id) };

        if image.is_null() {
            return None;
        }

        unsafe { kitty_image_graphic_data(image, image_id) }
    }

    pub(crate) fn kitty_graphics_raw(&self) -> Option<VtKittyGraphics> {
        let mut graphics: VtKittyGraphics = ptr::null_mut();

        (unsafe { ghostty_block_ref_kitty_graphics(self.raw, &mut graphics) }
            == VtResultCode::SUCCESS
            && !graphics.is_null())
        .then_some(graphics)
    }

    /// Exports an inclusive `(row, col)` range as unwrapped plain text, clamping
    /// endpoints to block bounds. Returns `Ok(None)` when the block has zero rows.
    pub fn format_range_clamped(
        &self,
        start: Option<(usize, u32)>,
        end: Option<(usize, u32)>,
    ) -> VtResult<Option<String>> {
        let rows = self.row_count();

        if rows == 0 {
            return Ok(None);
        }

        let last_col = u32::from(self.cols.saturating_sub(1));

        let clamp = |(row, col): (usize, u32)| {
            (
                row.min(rows - 1),
                col.min(last_col).min(u32::from(u16::MAX)) as u16,
            )
        };

        let tl = clamp(start.unwrap_or((0, 0)));
        let br = clamp(end.unwrap_or((rows - 1, last_col)));

        self.format_range(tl, br, true, true).map(Some)
    }

    /// Exports the full block as plain text with soft wraps rejoined.
    pub fn format_plain(&self) -> VtResult<String> {
        Ok(self.format_range_clamped(None, None)?.unwrap_or_default())
    }

    pub fn format_range(
        &self,
        tl: (usize, u16),
        br: (usize, u16),
        unwrap: bool,
        trim: bool,
    ) -> VtResult<String> {
        self.format_alloc(tl, br, unwrap, trim, false)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Exports the full block as styled VT sequences with soft wraps rejoined.
    pub fn format_vt(&self) -> VtResult<Vec<u8>> {
        let rows = self.row_count();

        if rows == 0 {
            return Ok(Vec::new());
        }

        self.format_alloc(
            (0, 0),
            (rows - 1, self.cols.saturating_sub(1)),
            true,
            false,
            true,
        )
    }

    fn format_alloc(
        &self,
        tl: (usize, u16),
        br: (usize, u16),
        unwrap: bool,
        trim: bool,
        vt: bool,
    ) -> VtResult<Vec<u8>> {
        let mut opts = vt_sized!(VtBlockFormatOptions);

        opts.tl_row = tl.0;
        opts.tl_col = tl.1;
        opts.br_row = br.0;
        opts.br_col = br.1;
        opts.unwrap = unwrap;
        opts.trim = trim;
        opts.vt = vt;

        let mut out_ptr: *mut u8 = ptr::null_mut();
        let mut out_len: usize = 0;

        VtError::from_code(unsafe {
            ghostty_block_ref_format_alloc(self.raw, ptr::null(), opts, &mut out_ptr, &mut out_len)
        })?;

        let bytes = if out_ptr.is_null() || out_len == 0 {
            Vec::new()
        } else {
            unsafe { slice::from_raw_parts(out_ptr, out_len) }.to_vec()
        };

        if !out_ptr.is_null() {
            unsafe { ghostty_free(ptr::null(), out_ptr, out_len) };
        }

        Ok(bytes)
    }
}

impl Drop for BlockRef {
    fn drop(&mut self) {
        // Release the native refcount before signalling lifetime drain so
        // `BlockSet::deinit` observes `refs == 0`.
        unsafe { ghostty_block_ref_release(self.raw) };

        if let Some(lifetime) = self.lifetime.take() {
            lifetime.release_ref();
        }
    }
}
