use std::alloc::{GlobalAlloc, Layout, System};

use super::{AllocationCounts, AllocationScope, ProfilingAllocator, enabled, set_enabled};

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

#[test]
fn disabled_scope_reports_zero_counts() {
    set_enabled(false);

    let scope = AllocationScope::enter();
    let counts = scope.finish();

    assert!(!enabled());
    assert_eq!(counts, AllocationCounts::default());
}
