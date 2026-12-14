//! Live resident memory (RSS) inspection for the current process and external child PIDs.

use std::collections::HashSet;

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

/// Live memory sample for one external OS process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessMemoryEntry {
    pub pid: u32,
    pub name: String,
    pub resident_bytes: u64,
}

/// Reads the current resident set size (RSS) from the operating system.
pub fn read_process_memory() -> Option<MemorySnapshot> {
    read_platform_resident_bytes().map(|resident_bytes| MemorySnapshot { resident_bytes })
}

/// Reads the live memory usage and executable name of another OS process by PID.
pub fn read_pid_memory(pid: u32) -> Option<ProcessMemoryEntry> {
    if pid == 0 {
        return None;
    }

    read_platform_pid_memory(pid)
}

/// Reads live memory samples for a deduplicated list of external OS process IDs.
pub fn read_pids_memory(pids: &[u32]) -> Vec<ProcessMemoryEntry> {
    let mut seen = HashSet::with_capacity(pids.len());
    let mut entries = Vec::with_capacity(pids.len());

    for &pid in pids {
        if pid == 0 || !seen.insert(pid) {
            continue;
        }

        if let Some(entry) = read_pid_memory(pid) {
            entries.push(entry);
        }
    }

    entries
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

fn read_platform_pid_memory(pid: u32) -> Option<ProcessMemoryEntry> {
    #[cfg(windows)]
    {
        windows_memory::read_pid_memory(pid)
    }

    #[cfg(target_os = "macos")]
    {
        macos_memory::read_pid_memory(pid)
    }

    #[cfg(target_os = "linux")]
    {
        unix_memory::read_pid_memory(pid)
    }

    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;

        None
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    use std::process;

    use super::{read_pid_memory, read_process_memory};

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn reads_positive_resident_memory() {
        let snapshot = read_process_memory().expect("resident memory sample available");

        assert!(snapshot.resident_bytes > 0);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn reads_current_pid_memory_and_name() {
        let pid = process::id();
        let entry = read_pid_memory(pid).expect("current pid memory sample available");

        assert_eq!(entry.pid, pid);
        assert!(entry.resident_bytes > 0);
        assert!(!entry.name.is_empty());
    }
}
