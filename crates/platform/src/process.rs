//! Cross-platform OS process creation flags, process groups, and Windows Job Objects.

#[cfg(unix)]
pub use crate::unix::process::{collect_tree_pids, send_process_group_signal};
#[cfg(windows)]
pub use crate::windows::process::{KillOnCloseJob, ProcessTree};

use std::process::Command;

#[cfg(windows)]
use crate::windows::process as windows_process;

/// Cross-platform non-owning handle for enumerating live OS PIDs owned by a tab or subprocess.
#[derive(Clone)]
pub enum ProcessTracker {
    #[cfg(windows)]
    WindowsJob(ProcessTree),
    PidTree {
        root_pid: Option<u32>,
        pgid: Option<u32>,
    },
}

impl ProcessTracker {
    #[cfg(windows)]
    pub fn from_windows_job(tree: ProcessTree) -> Self {
        Self::WindowsJob(tree)
    }

    pub fn from_pid_and_group(root_pid: Option<u32>, pgid: Option<u32>) -> Self {
        Self::PidTree { root_pid, pgid }
    }

    /// Returns all currently active OS PIDs belonging to this tracked process tree.
    pub fn pids(&self) -> Vec<u32> {
        match self {
            #[cfg(windows)]
            Self::WindowsJob(tree) => tree.pids().unwrap_or_default(),
            Self::PidTree { root_pid, pgid } => {
                #[cfg(unix)]
                {
                    collect_tree_pids(*root_pid, *pgid).unwrap_or_default()
                }

                #[cfg(not(unix))]
                {
                    let _ = pgid;

                    (*root_pid).into_iter().filter(|&pid| pid != 0).collect()
                }
            }
        }
    }
}

/// Configures platform-specific creation flags for headless background child processes.
///
/// Windows release builds of the desktop binary use `windows_subsystem = "windows"` and have no
/// attached console. Passing `CREATE_NO_WINDOW` attaches the child to a hidden console instead of
/// popping up a visible console window for the child or any console grandchildren it spawns.
pub fn configure_no_window(_command: &mut Command) {
    #[cfg(windows)]
    windows_process::configure_no_window(_command);
}
