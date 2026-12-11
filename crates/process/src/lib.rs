//! Shared OS process-management helpers used by both runtime agents and terminal sessions.

#[cfg(windows)]
pub use windows_job::{KillOnCloseJob, ProcessTree};

#[cfg(windows)]
mod windows_job;

use std::process::Command;

/// Configures platform-specific creation flags for headless background child processes.
///
/// Windows release builds of the desktop binary use `windows_subsystem = "windows"` and have no
/// attached console. Passing `CREATE_NO_WINDOW` attaches the child to a hidden console instead of
/// popping up a visible console window for the child or any console grandchildren it spawns.
pub fn configure_no_window(_command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;

        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        _command.creation_flags(CREATE_NO_WINDOW);
    }
}
