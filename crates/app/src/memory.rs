//! Allocator page reclamation and readable memory formatting helpers.

const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;

unsafe extern "C" {
    fn mi_collect(force: bool);
}

/// Forces mimalloc to purge unused heap pages back to the operating system.
pub fn reclaim_unused_memory() {
    unsafe {
        mi_collect(true);
    }
}

/// Formats a byte count as mebibytes with one decimal digit.
pub fn format_mib(bytes: u64) -> String {
    let mib = bytes as f64 / BYTES_PER_MIB;

    format!("{mib:.1} MiB")
}
