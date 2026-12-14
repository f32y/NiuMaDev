//! Cross-platform single-instance coordination and local IPC line transport.

use std::io;

#[cfg(windows)]
use crate::windows::ipc as windows_ipc;

/// Upper bound on one incoming IPC line to keep untrusted local writes bounded.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// Application-supplied OS names for single-instance locking and local IPC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SingleInstanceSpec {
    /// OS mutex identifier (e.g. `Local\MyApp.SingleInstance` on Windows).
    pub mutex_name: &'static str,
    /// Local IPC endpoint name (e.g. `\\.\pipe\MyApp.Ipc` on Windows).
    pub pipe_name: &'static str,
}

/// Attempts to claim the process-wide single-instance mutex.
///
/// Returns `true` when this process is the primary instance (or on platforms without a native
/// single-instance mutex), and `false` when another primary instance is already running.
pub fn try_become_primary_instance(spec: &SingleInstanceSpec) -> bool {
    #[cfg(windows)]
    {
        windows_ipc::try_become_primary_instance(spec)
    }

    #[cfg(not(windows))]
    {
        let _ = spec;

        true
    }
}

/// Sends one single-line IPC message to the running primary instance.
pub fn send_ipc_line(spec: &SingleInstanceSpec, line: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows_ipc::send_ipc_line(spec, line)
    }

    #[cfg(not(windows))]
    {
        let _ = (spec, line);

        Ok(())
    }
}

/// Runs the local IPC listener loop, invoking `on_line` for each validated incoming line.
pub async fn serve_ipc_lines(
    spec: SingleInstanceSpec,
    on_line: impl FnMut(String) + Send + 'static,
) {
    #[cfg(windows)]
    {
        windows_ipc::serve_ipc_lines(spec, on_line).await;
    }

    #[cfg(not(windows))]
    {
        let _ = (spec, on_line);
    }
}
