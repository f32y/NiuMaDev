use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static THREAD_COUNTS: Cell<ThreadCounts> = const { Cell::new(ThreadCounts::new()) };
}

/// Global allocator wrapper that records per-thread allocation traffic inside
/// active `AllocationScope` regions.
pub struct ProfilingAllocator<A> {
    inner: A,
}

impl<A> ProfilingAllocator<A> {
    pub const fn new(inner: A) -> Self {
        Self { inner }
    }
}

/// Successful allocator requests observed on the calling thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocationCounts {
    pub allocations: u64,
    pub reallocations: u64,
    pub deallocations: u64,
    pub allocated_bytes: u64,
    pub reallocated_bytes: u64,
    pub deallocated_bytes: u64,
}

impl AllocationCounts {
    pub fn accumulate(&mut self, other: Self) {
        self.allocations = self.allocations.wrapping_add(other.allocations);
        self.reallocations = self.reallocations.wrapping_add(other.reallocations);
        self.deallocations = self.deallocations.wrapping_add(other.deallocations);
        self.allocated_bytes = self.allocated_bytes.wrapping_add(other.allocated_bytes);
        self.reallocated_bytes = self.reallocated_bytes.wrapping_add(other.reallocated_bytes);
        self.deallocated_bytes = self.deallocated_bytes.wrapping_add(other.deallocated_bytes);
    }

    fn since(self, before: Self) -> Self {
        Self {
            allocations: self.allocations.wrapping_sub(before.allocations),
            reallocations: self.reallocations.wrapping_sub(before.reallocations),
            deallocations: self.deallocations.wrapping_sub(before.deallocations),
            allocated_bytes: self.allocated_bytes.wrapping_sub(before.allocated_bytes),
            reallocated_bytes: self
                .reallocated_bytes
                .wrapping_sub(before.reallocated_bytes),
            deallocated_bytes: self
                .deallocated_bytes
                .wrapping_sub(before.deallocated_bytes),
        }
    }
}

#[derive(Clone, Copy)]
struct ThreadCounts {
    depth: usize,
    counts: AllocationCounts,
}

impl ThreadCounts {
    const fn new() -> Self {
        Self {
            depth: 0,
            counts: AllocationCounts {
                allocations: 0,
                reallocations: 0,
                deallocations: 0,
                allocated_bytes: 0,
                reallocated_bytes: 0,
                deallocated_bytes: 0,
            },
        }
    }
}

/// Thread-local measurement region. `!Send` keeps begin and end on one thread.
pub struct AllocationScope {
    before: AllocationCounts,
    _not_send: PhantomData<Rc<()>>,
}

impl AllocationScope {
    pub fn enter() -> Self {
        let before = THREAD_COUNTS
            .try_with(|cell| {
                let mut state = cell.get();

                state.depth = state.depth.saturating_add(1);

                cell.set(state);

                state.counts
            })
            .unwrap_or_default();

        Self {
            before,
            _not_send: PhantomData,
        }
    }

    pub fn finish(self) -> AllocationCounts {
        let after = THREAD_COUNTS
            .try_with(|cell| cell.get().counts)
            .unwrap_or(self.before);

        after.since(self.before)
    }
}

impl Drop for AllocationScope {
    fn drop(&mut self) {
        let _ = THREAD_COUNTS.try_with(|cell| {
            let mut state = cell.get();

            state.depth = state.depth.saturating_sub(1);

            cell.set(state);
        });
    }
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

#[inline(always)]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

#[inline]
fn record_alloc(size: usize) {
    if !enabled() {
        return;
    }

    let _ = THREAD_COUNTS.try_with(|cell| {
        let mut state = cell.get();

        if state.depth == 0 {
            return;
        }

        state.counts.allocations = state.counts.allocations.wrapping_add(1);
        state.counts.allocated_bytes = state.counts.allocated_bytes.wrapping_add(size as u64);

        cell.set(state);
    });
}

#[inline]
fn record_realloc(new_size: usize) {
    if !enabled() {
        return;
    }

    let _ = THREAD_COUNTS.try_with(|cell| {
        let mut state = cell.get();

        if state.depth == 0 {
            return;
        }

        state.counts.reallocations = state.counts.reallocations.wrapping_add(1);

        state.counts.reallocated_bytes =
            state.counts.reallocated_bytes.wrapping_add(new_size as u64);

        cell.set(state);
    });
}

#[inline]
fn record_dealloc(size: usize) {
    if !enabled() {
        return;
    }

    let _ = THREAD_COUNTS.try_with(|cell| {
        let mut state = cell.get();

        if state.depth == 0 {
            return;
        }

        state.counts.deallocations = state.counts.deallocations.wrapping_add(1);
        state.counts.deallocated_bytes = state.counts.deallocated_bytes.wrapping_add(size as u64);

        cell.set(state);
    });
}

unsafe impl<A: GlobalAlloc> GlobalAlloc for ProfilingAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.inner.alloc(layout) };

        if !ptr.is_null() {
            record_alloc(layout.size());
        }

        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.inner.alloc_zeroed(layout) };

        if !ptr.is_null() {
            record_alloc(layout.size());
        }

        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let resized = unsafe { self.inner.realloc(ptr, layout, new_size) };

        if !resized.is_null() {
            record_realloc(new_size);
        }

        resized
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_dealloc(layout.size());

        unsafe { self.inner.dealloc(ptr, layout) };
    }
}
