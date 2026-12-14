//! Windows resident memory (WorkingSetSize) query via `K32GetProcessMemoryInfo`.

use std::ffi::c_void;
use std::mem::{MaybeUninit, size_of};

pub(crate) fn read_resident_bytes() -> Option<u64> {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCounters {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;

        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let size = u32::try_from(size_of::<ProcessMemoryCounters>()).ok()?;

    let mut counters = MaybeUninit::<ProcessMemoryCounters>::zeroed();

    // SAFETY: `counters` is properly aligned and `cb` is initialized to the struct size.
    unsafe {
        (*counters.as_mut_ptr()).cb = size;

        if K32GetProcessMemoryInfo(GetCurrentProcess(), counters.as_mut_ptr(), size) == 0 {
            return None;
        }

        let counters = counters.assume_init();

        Some(counters.WorkingSetSize as u64)
    }
}
