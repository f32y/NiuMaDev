//! macOS resident memory (RSS) query via `mach2::task::task_info` and `libproc`.

use std::ffi::CStr;
use std::mem::{MaybeUninit, size_of};
use std::os::raw::{c_int, c_void};

use mach2::kern_return::KERN_SUCCESS;
use mach2::task::task_info;
use mach2::task_info::{
    MACH_TASK_BASIC_INFO, MACH_TASK_BASIC_INFO_COUNT, mach_task_basic_info, task_info_t,
};
use mach2::traps::mach_task_self;

use crate::memory::ProcessMemoryEntry;

pub(crate) fn read_resident_bytes() -> Option<u64> {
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

pub(crate) fn read_pid_memory(pid: u32) -> Option<ProcessMemoryEntry> {
    let raw_pid = c_int::try_from(pid).ok()?;

    let mut info = MaybeUninit::<libc::proc_taskinfo>::zeroed();

    let info_size = c_int::try_from(size_of::<libc::proc_taskinfo>()).ok()?;

    unsafe extern "C" {
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;

        fn proc_name(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    }

    // SAFETY: `info` matches `PROC_PIDTASKINFO` (`libc::proc_taskinfo`) layout on macOS.
    let written = unsafe {
        proc_pidinfo(
            raw_pid,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast::<c_void>(),
            info_size,
        )
    };

    if written < info_size {
        return None;
    }

    let info = unsafe { info.assume_init() };

    let mut name_buf = [0u8; 256];

    let name_len = unsafe {
        proc_name(
            raw_pid,
            name_buf.as_mut_ptr().cast::<c_void>(),
            name_buf.len() as u32,
        )
    };

    let name = if name_len > 0 {
        CStr::from_bytes_until_nul(&name_buf)
            .ok()
            .and_then(|s| s.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("pid-{pid}"))
    } else {
        format!("pid-{pid}")
    };

    Some(ProcessMemoryEntry {
        pid,
        name,
        resident_bytes: info.pti_resident_size,
    })
}
