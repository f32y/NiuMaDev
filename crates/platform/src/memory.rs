//! Live resident memory (RSS) inspection for the current process.

#[cfg(target_os = "macos")]
use crate::macos::memory as macos_memory;
#[cfg(target_os = "linux")]
use crate::unix::memory as unix_memory;
#[cfg(windows)]
use crate::windows::memory as windows_memory;

/// Resident memory sample for the current process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub resident_bytes: u64,
}

/// Reads the current resident set size (RSS) from the operating system.
pub fn read_process_memory() -> Option<MemorySnapshot> {
    read_platform_resident_bytes().map(|resident_bytes| MemorySnapshot { resident_bytes })
}

fn read_platform_resident_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        windows_memory::read_resident_bytes()
    }

    #[cfg(target_os = "macos")]
    {
        macos_memory::read_resident_bytes()
    }

    #[cfg(target_os = "linux")]
    {
        unix_memory::read_resident_bytes()
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::read_process_memory;

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn reads_positive_resident_memory() {
        let snapshot = read_process_memory().expect("resident memory sample available");

        assert!(snapshot.resident_bytes > 0);
    }
}
