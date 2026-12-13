//! Linux resident memory (RSS) query via `/proc/self/statm`.

use std::fs;

use libc::{_SC_PAGESIZE, sysconf};

pub(crate) fn read_resident_bytes() -> Option<u64> {
    let statm = fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;

    let page_size = unsafe { sysconf(_SC_PAGESIZE) };

    if page_size <= 0 {
        return None;
    }

    resident_pages.checked_mul(page_size as u64)
}
