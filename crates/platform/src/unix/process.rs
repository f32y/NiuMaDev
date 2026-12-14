//! Unix process-group signaling and process-tree PID enumeration helpers.

#[cfg(not(target_os = "macos"))]
use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(not(target_os = "macos"))]
use std::fs;
use std::io;

/// Sends `signal` to the entire Unix process group led by `pid`.
pub fn send_process_group_signal(pid: u32, signal: libc::c_int) {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return;
    };

    // Negative PID targets the entire process group created via `process_group(0)`.
    unsafe {
        libc::kill(-pgid, signal);
    }
}

/// Enumerates live process IDs belonging to a Unix process group or rooted at `root_pid`.
pub fn collect_tree_pids(root_pid: Option<u32>, pgid: Option<u32>) -> io::Result<Vec<u32>> {
    #[cfg(target_os = "macos")]
    {
        macos_collect_tree_pids(root_pid, pgid)
    }

    #[cfg(not(target_os = "macos"))]
    {
        linux_collect_tree_pids(root_pid, pgid)
    }
}

#[cfg(target_os = "macos")]
fn macos_collect_tree_pids(root_pid: Option<u32>, pgid: Option<u32>) -> io::Result<Vec<u32>> {
    use std::collections::{HashSet, VecDeque};
    use std::mem::size_of_val;
    use std::os::raw::{c_int, c_void};

    unsafe extern "C" {
        fn proc_listpgrppids(pgrpid: c_int, buffer: *mut c_void, buffersize: c_int) -> c_int;

        fn proc_listchildpids(ppid: c_int, buffer: *mut c_void, buffersize: c_int) -> c_int;
    }

    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();

    if let Some(root) = root_pid
        && root != 0
        && seen.insert(root)
    {
        queue.push_back(root);
    }

    if let Some(group_id) = pgid
        && let Ok(raw_pgid) = c_int::try_from(group_id)
    {
        let mut buf: Vec<c_int> = vec![0; 32];

        loop {
            let bytes = c_int::try_from(size_of_val(buf.as_slice()))
                .map_err(|_| io::Error::other("process list exceeds buffer limit"))?;

            let count = unsafe { proc_listpgrppids(raw_pgid, buf.as_mut_ptr().cast(), bytes) };

            if count < 0 {
                break;
            }

            let count = count as usize;

            if count < buf.len() {
                for &pid in &buf[..count] {
                    if let Ok(u) = u32::try_from(pid)
                        && u != 0
                        && seen.insert(u)
                    {
                        queue.push_back(u);
                    }
                }

                break;
            }

            buf.resize(buf.len() * 2, 0);
        }
    }

    // Walk child PIDs recursively so processes that detached via `setsid()` are still accounted for.
    while let Some(parent) = queue.pop_front() {
        let Ok(raw_parent) = c_int::try_from(parent) else {
            continue;
        };

        let mut buf: Vec<c_int> = vec![0; 16];

        loop {
            let bytes = c_int::try_from(size_of_val(buf.as_slice()))
                .map_err(|_| io::Error::other("child process list exceeds buffer limit"))?;

            let count = unsafe { proc_listchildpids(raw_parent, buf.as_mut_ptr().cast(), bytes) };

            if count < 0 {
                break;
            }

            let count = count as usize;

            if count < buf.len() {
                for &pid in &buf[..count] {
                    if let Ok(u) = u32::try_from(pid)
                        && u != 0
                        && seen.insert(u)
                    {
                        queue.push_back(u);
                    }
                }

                break;
            }

            buf.resize(buf.len() * 2, 0);
        }
    }

    Ok(seen.into_iter().collect())
}

#[cfg(not(target_os = "macos"))]
fn linux_collect_tree_pids(root_pid: Option<u32>, pgid: Option<u32>) -> io::Result<Vec<u32>> {
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();

    if let Some(root) = root_pid
        && root != 0
        && seen.insert(root)
    {
        queue.push_back(root);
    }

    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };

            let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };

            let Some(close_paren) = stat.rfind(')') else {
                continue;
            };

            let mut fields = stat[close_paren + 1..].split_whitespace();

            let _state = fields.next();
            let ppid = fields.next().and_then(|v| v.parse::<u32>().ok());
            let proc_pgid = fields.next().and_then(|v| v.parse::<u32>().ok());

            if let Some(ppid) = ppid {
                children_by_ppid.entry(ppid).or_default().push(pid);
            }

            if let (Some(target_pgid), Some(actual_pgid)) = (pgid, proc_pgid)
                && actual_pgid == target_pgid
                && seen.insert(pid)
            {
                queue.push_back(pid);
            }
        }
    }

    while let Some(parent) = queue.pop_front() {
        if let Some(children) = children_by_ppid.get(&parent) {
            for &child in children {
                if seen.insert(child) {
                    queue.push_back(child);
                }
            }
        }
    }

    Ok(seen.into_iter().collect())
}
