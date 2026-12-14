//! Linux resident memory (RSS) query via `/proc`.

use std::fs;

use libc::{_SC_PAGESIZE, sysconf};

use crate::memory::ProcessMemoryEntry;

fn read_statm_resident_bytes(statm_path: &str) -> Option<u64> {
    let statm = fs::read_to_string(statm_path).ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;

    let page_size = unsafe { sysconf(_SC_PAGESIZE) };

    if page_size <= 0 {
        return None;
    }

    resident_pages.checked_mul(page_size as u64)
}

pub(crate) fn read_resident_bytes() -> Option<u64> {
    read_statm_resident_bytes("/proc/self/statm")
}

pub(crate) fn read_pid_memory(pid: u32) -> Option<ProcessMemoryEntry> {
    let resident_bytes = read_statm_resident_bytes(&format!("/proc/{pid}/statm"))?;

    let name = fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("pid-{pid}"));

    Some(ProcessMemoryEntry {
        pid,
        name,
        resident_bytes,
    })
}
