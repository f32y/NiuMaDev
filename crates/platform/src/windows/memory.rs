//! Windows resident memory (WorkingSetSize) query via `K32GetProcessMemoryInfo`.

use std::ffi::c_void;
use std::mem::{MaybeUninit, size_of};
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

use crate::memory::ProcessMemoryEntry;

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

struct OwnedProcessHandle(HANDLE);

impl Drop for OwnedProcessHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` was opened exclusively by `OpenProcess` and is non-null.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn query_handle_working_set(process: *mut c_void) -> Option<u64> {
    let size = u32::try_from(size_of::<ProcessMemoryCounters>()).ok()?;

    let mut counters = MaybeUninit::<ProcessMemoryCounters>::zeroed();

    // SAFETY: `counters` is properly aligned and `cb` is initialized to the struct size.
    unsafe {
        (*counters.as_mut_ptr()).cb = size;

        if K32GetProcessMemoryInfo(process, counters.as_mut_ptr(), size) == 0 {
            return None;
        }

        Some(counters.assume_init().WorkingSetSize as u64)
    }
}

fn query_handle_image_name(process: HANDLE) -> String {
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;

    // SAFETY: `buf` is valid writable storage of `len` UTF-16 code units.
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) };

    if ok == 0 || len == 0 {
        return String::new();
    }

    let full = String::from_utf16_lossy(&buf[..len as usize]);

    Path::new(&full)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&full)
        .to_string()
}

pub(crate) fn read_resident_bytes() -> Option<u64> {
    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle requiring no close.
    query_handle_working_set(unsafe { GetCurrentProcess() })
}

pub(crate) fn read_pid_memory(pid: u32) -> Option<ProcessMemoryEntry> {
    // SAFETY: `OpenProcess` returns a new handle or null on access/exit error.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };

    if raw.is_null() {
        return None;
    }

    let handle = OwnedProcessHandle(raw);
    let resident_bytes = query_handle_working_set(handle.0)?;

    let mut name = query_handle_image_name(handle.0);

    if name.is_empty() {
        name = format!("pid-{pid}");
    }

    Some(ProcessMemoryEntry {
        pid,
        name,
        resident_bytes,
    })
}
