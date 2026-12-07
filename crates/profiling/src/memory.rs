//! Live resident memory inspection for the current process.

#[cfg(test)]
#[path = "memory/tests.rs"]
mod tests;

/// Resident memory sample for the current desktop process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub resident_bytes: u64,
}

/// Reads the current resident set size (RSS) from the operating system.
pub fn read_process_memory() -> Option<MemorySnapshot> {
    read_platform_resident_bytes().map(|resident_bytes| MemorySnapshot { resident_bytes })
}

#[cfg(target_os = "macos")]
fn read_platform_resident_bytes() -> Option<u64> {
    use std::mem::MaybeUninit;

    use mach2::kern_return::KERN_SUCCESS;
    use mach2::task::task_info;
    use mach2::task_info::{
        MACH_TASK_BASIC_INFO, MACH_TASK_BASIC_INFO_COUNT, mach_task_basic_info, task_info_t,
    };
    use mach2::traps::mach_task_self;

    let mut info = MaybeUninit::<mach_task_basic_info>::uninit();
    let mut count = MACH_TASK_BASIC_INFO_COUNT;

    let status = unsafe {
        task_info(
            mach_task_self(),
            MACH_TASK_BASIC_INFO,
            info.as_mut_ptr() as task_info_t,
            &mut count,
        )
    };

    if status != KERN_SUCCESS {
        return None;
    }

    let info = unsafe { info.assume_init() };

    Some(info.resident_size)
}

#[cfg(target_os = "linux")]
fn read_platform_resident_bytes() -> Option<u64> {
    use std::fs;

    use libc::{_SC_PAGESIZE, sysconf};

    let statm = fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;

    let page_size = unsafe { sysconf(_SC_PAGESIZE) };

    if page_size <= 0 {
        return None;
    }

    resident_pages.checked_mul(page_size as u64)
}

#[cfg(target_os = "windows")]
fn read_platform_resident_bytes() -> Option<u64> {
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};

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

    unsafe {
        (*counters.as_mut_ptr()).cb = size;
    }

    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), counters.as_mut_ptr(), size) };

    if ok == 0 {
        return None;
    }

    let counters = unsafe { counters.assume_init() };

    u64::try_from(counters.WorkingSetSize).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn read_platform_resident_bytes() -> Option<u64> {
    None
}
