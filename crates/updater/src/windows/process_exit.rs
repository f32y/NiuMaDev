//! Waiting for another Windows process to exit using `OpenProcess` and `WaitForSingleObject`.

use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

/// Blocks until `pid` exits or `timeout` elapses, returning `true` when the process has exited.
pub(crate) fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    // SAFETY: PROCESS_SYNCHRONIZE is sufficient to wait on the handle; failure returns null.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };

    if handle.is_null() {
        return true;
    }

    let milliseconds = timeout.as_millis().try_into().unwrap_or(u32::MAX);

    // SAFETY: `handle` came from `OpenProcess` above and is closed once immediately after waiting.
    let signalled = unsafe { WaitForSingleObject(handle, milliseconds) } == WAIT_OBJECT_0;

    unsafe { CloseHandle(handle) };

    signalled
}
