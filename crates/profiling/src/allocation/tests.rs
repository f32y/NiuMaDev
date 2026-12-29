use std::alloc::{GlobalAlloc, Layout, System};

use super::ProfilingAllocator;

#[test]
fn allocator_wrapper_delegates_alloc_and_dealloc() {
    let allocator = ProfilingAllocator::new(System);
    let layout = Layout::from_size_align(64, 8).expect("valid layout");
    let ptr = unsafe { allocator.alloc_zeroed(layout) };
    assert!(!ptr.is_null());

    unsafe {
        allocator.dealloc(ptr, layout);
    }
}
