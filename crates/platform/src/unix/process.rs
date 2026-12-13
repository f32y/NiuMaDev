//! Unix process-group signaling helpers.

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
