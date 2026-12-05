use std::alloc::{GlobalAlloc, Layout};

/// Transparent allocator wrapper that compiles to direct calls when profiling
/// is off.
pub struct ProfilingAllocator<A> {
    inner: A,
}

impl<A> ProfilingAllocator<A> {
    pub const fn new(inner: A) -> Self {
        Self { inner }
    }
}

/// Zero-size placeholder scope returned when profiling is compiled out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocationCounts {
    pub allocations: u64,
    pub reallocations: u64,
    pub deallocations: u64,
    pub allocated_bytes: u64,
    pub reallocated_bytes: u64,
    pub deallocated_bytes: u64,
}

/// No-op measurement guard when compiled without `--cfg enable_profiling`.
pub struct AllocationScope;

impl AllocationScope {
    #[inline(always)]
    pub fn enter() -> Self {
        Self
    }

    #[inline(always)]
    pub fn finish(self) -> AllocationCounts {
        AllocationCounts::default()
    }
}

#[inline(always)]
pub fn set_enabled(_enabled: bool) {}

#[inline(always)]
pub fn enabled() -> bool {
    false
}

unsafe impl<A: GlobalAlloc> GlobalAlloc for ProfilingAllocator<A> {
    #[inline(always)]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { self.inner.alloc(layout) }
    }

    #[inline(always)]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe { self.inner.alloc_zeroed(layout) }
    }

    #[inline(always)]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe { self.inner.realloc(ptr, layout, new_size) }
    }

    #[inline(always)]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.inner.dealloc(ptr, layout) }
    }
}
