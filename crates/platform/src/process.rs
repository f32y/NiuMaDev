//! Cross-platform OS process creation flags, process groups, and Windows Job Objects.

use std::process::Command;

#[cfg(unix)]
pub use crate::unix::process::send_process_group_signal;
#[cfg(windows)]
pub use crate::windows::process::{KillOnCloseJob, ProcessTree};

/// Configures platform-specific creation flags for headless background child processes.
///
/// Windows release builds of the desktop binary use `windows_subsystem = "windows"` and have no
/// attached console. Passing `CREATE_NO_WINDOW` attaches the child to a hidden console instead of
/// popping up a visible console window for the child or any console grandchildren it spawns.
pub fn configure_no_window(_command: &mut Command) {
    #[cfg(windows)]
    crate::windows::process::configure_no_window(_command);
}
