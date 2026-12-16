//! Counting `GhosttyAllocator` for O(1) lock-free tracking of per-terminal native VT heap usage.

use std::alloc::{self, Layout};
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use libghostty_vt_sys::{Allocator as VtAllocator, AllocatorVtable as VtAllocatorVtable};

struct SyncAllocatorVtable(VtAllocatorVtable);

// Function pointers and null reserved slots are immutable and safe to share across threads.
unsafe impl Sync for SyncAllocatorVtable {}

static COUNTING_VTABLE: SyncAllocatorVtable = SyncAllocatorVtable(VtAllocatorVtable {
    alloc: Some(counting_alloc),
    resize: Some(counting_resize),
    remap: Some(counting_remap),
    free: Some(counting_free),
    reserved: [ptr::null_mut(); 4],
});

/// Owns a `libghostty-vt` custom allocator backed by Rust's global allocator with atomic byte counting.
///
/// Must outlive every `VtTerminal` constructed with [`Self::as_ptr`].
pub(crate) struct CountingAllocator {
    bytes: Arc<AtomicUsize>,
    raw_ctx: *const AtomicUsize,
    c_allocator: Box<VtAllocator>,
}

// `raw_ctx` points to an `Arc<AtomicUsize>` whose synchronization is atomic and thread-safe.
unsafe impl Send for CountingAllocator {}

impl CountingAllocator {
    pub(crate) fn new() -> Self {
        let bytes = Arc::new(AtomicUsize::new(0));
        let raw_ctx = Arc::into_raw(Arc::clone(&bytes));

        let c_allocator = Box::new(VtAllocator {
            ctx: raw_ctx.cast_mut().cast::<c_void>(),
            vtable: &raw const COUNTING_VTABLE.0,
        });

        Self {
            bytes,
            raw_ctx,
            c_allocator,
        }
    }

    pub(crate) fn as_ptr(&self) -> *const VtAllocator {
        &raw const *self.c_allocator
    }

    pub(crate) fn counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.bytes)
    }
}

impl Drop for CountingAllocator {
    fn drop(&mut self) {
        // SAFETY: `raw_ctx` was created once via `Arc::into_raw` in `new()` and `VtTerminal`
        // is freed before `CountingAllocator` drops.
        unsafe {
            drop(Arc::from_raw(self.raw_ctx));
        }
    }
}

fn decode_zig_alignment(alignment: u8) -> Option<usize> {
    // `libghostty-vt` passes Zig's `std.mem.Alignment` (log2 exponent) directly across the C ABI.
    1usize.checked_shl(u32::from(alignment))
}

unsafe extern "C" fn counting_alloc(
    ctx: *mut c_void,
    len: usize,
    alignment: u8,
    _ret_addr: usize,
) -> *mut c_void {
    let Some(align) = decode_zig_alignment(alignment) else {
        return ptr::null_mut();
    };

    if len == 0 {
        return align as *mut c_void;
    }

    let Ok(layout) = Layout::from_size_align(len, align) else {
        return ptr::null_mut();
    };

    // SAFETY: `layout` has non-zero size and power-of-two alignment.
    let ptr = unsafe { alloc::alloc(layout) };

    if !ptr.is_null() {
        // SAFETY: `ctx` points to the live `AtomicUsize` owned by `CountingAllocator`.
        let counter = unsafe { &*(ctx.cast::<AtomicUsize>()) };

        counter.fetch_add(len, Ordering::Relaxed);
    }

    ptr.cast()
}

unsafe extern "C" fn counting_resize(
    _ctx: *mut c_void,
    _memory: *mut c_void,
    _memory_len: usize,
    _alignment: u8,
    _new_len: usize,
    _ret_addr: usize,
) -> bool {
    false
}

unsafe extern "C" fn counting_remap(
    _ctx: *mut c_void,
    _memory: *mut c_void,
    _memory_len: usize,
    _alignment: u8,
    _new_len: usize,
    _ret_addr: usize,
) -> *mut c_void {
    ptr::null_mut()
}

unsafe extern "C" fn counting_free(
    ctx: *mut c_void,
    memory: *mut c_void,
    memory_len: usize,
    alignment: u8,
    _ret_addr: usize,
) {
    if memory.is_null() || memory_len == 0 {
        return;
    }

    let Some(align) = decode_zig_alignment(alignment) else {
        return;
    };

    let Ok(layout) = Layout::from_size_align(memory_len, align) else {
        return;
    };

    // SAFETY: `memory` was allocated by `counting_alloc` with the matching layout.
    unsafe {
        alloc::dealloc(memory.cast(), layout);
    }

    // SAFETY: `ctx` points to the live `AtomicUsize` owned by `CountingAllocator`.
    let counter = unsafe { &*(ctx.cast::<AtomicUsize>()) };

    counter.fetch_sub(memory_len, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use crate::ghostty::{GhosttyTerminal, TerminalInitConfig};

    #[test]
    fn counting_allocator_tracks_terminal_heap_and_returns_to_zero_on_drop() {
        let mut term = GhosttyTerminal::new(TerminalInitConfig::default()).expect("terminal init");

        let counter = term.vt_bytes_counter();
        let initial = counter.load(Ordering::Relaxed);

        assert!(initial > 0, "expected positive initial VT allocation");

        let line = "hello scrollback line 0123456789abcdefghijklmnopqrstuvwxyz\r\n";

        for _ in 0..500 {
            term.write_vt(line.as_bytes());
        }

        let after_write = counter.load(Ordering::Relaxed);

        assert!(
            after_write >= initial,
            "expected VT bytes not to shrink after feeding scrollback ({after_write} vs {initial})"
        );

        drop(term);

        assert_eq!(
            counter.load(Ordering::Relaxed),
            0,
            "all libghostty-vt allocations must be released on drop"
        );
    }
}
