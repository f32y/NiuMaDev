//! Cross-platform OS process creation flags, process groups, and Windows Job Objects.

#[cfg(unix)]
pub use crate::unix::process::{collect_tree_pids, send_process_group_signal};
#[cfg(windows)]
pub use crate::windows::process::{KillOnCloseJob, ProcessTree};

#[cfg(windows)]
use std::env;
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
#[cfg(windows)]
use std::os::windows::io::RawHandle;
use std::process::Command;

use tokio::process::Child as TokioChild;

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

/// Signal strategy used when a [`ManagedChildTree`] is dropped while still armed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildTreeDropPolicy {
    /// Sends `SIGTERM` on Unix (graceful) and closes the Job Object on Windows.
    Terminate,
    /// Sends `SIGKILL` on Unix (forced) and closes the Job Object on Windows.
    Kill,
}

/// Pre-allocated OS process-tree container created before spawning a child process.
pub struct PendingChildTree {
    #[cfg(windows)]
    job: KillOnCloseJob,
}

impl PendingChildTree {
    /// Pre-allocates a Windows `KillOnCloseJob` (or returns a zero-cost handle on Unix).
    pub fn prepare() -> io::Result<Self> {
        #[cfg(windows)]
        {
            Ok(Self {
                job: KillOnCloseJob::new()?,
            })
        }

        #[cfg(not(windows))]
        {
            Ok(Self {})
        }
    }

    /// Attaches a newly spawned child process to the prepared process-tree container.
    pub fn attach(
        self,
        child: &TokioChild,
        drop_policy: ChildTreeDropPolicy,
    ) -> io::Result<ManagedChildTree> {
        #[cfg(windows)]
        {
            let _ = drop_policy;
            let raw_handle: RawHandle = child
                .raw_handle()
                .ok_or_else(|| io::Error::other("child process handle unavailable"))?;

            // SAFETY: `child` owns a live Win32 process handle during `attach`.
            unsafe { self.job.assign_handle(raw_handle.cast()) }?;

            Ok(ManagedChildTree {
                job: Some(self.job),
            })
        }

        #[cfg(unix)]
        {
            Ok(ManagedChildTree {
                pgid: child.id(),
                drop_policy,
                armed: true,
            })
        }

        #[cfg(not(any(windows, unix)))]
        {
            let _ = (child, drop_policy);
            Ok(ManagedChildTree {})
        }
    }
}

/// Cross-platform RAII guard owning a child's process-tree isolation (Windows `KillOnCloseJob`
/// or Unix process group `pgid`).
pub struct ManagedChildTree {
    #[cfg(windows)]
    job: Option<KillOnCloseJob>,
    #[cfg(unix)]
    pgid: Option<u32>,
    #[cfg(unix)]
    drop_policy: ChildTreeDropPolicy,
    #[cfg(unix)]
    armed: bool,
}

impl ManagedChildTree {
    /// Creates an unarmed placeholder when pre-allocation or attachment failed.
    pub fn empty(drop_policy: ChildTreeDropPolicy) -> Self {
        #[cfg(windows)]
        {
            let _ = drop_policy;
            Self { job: None }
        }

        #[cfg(unix)]
        {
            Self {
                pgid: None,
                drop_policy,
                armed: false,
            }
        }

        #[cfg(not(any(windows, unix)))]
        {
            let _ = drop_policy;
            Self {}
        }
    }

    /// Best-effort attaches a newly spawned child process to an isolated process-tree guard.
    pub fn attach_best_effort(child: &TokioChild, drop_policy: ChildTreeDropPolicy) -> Self {
        match PendingChildTree::prepare().and_then(|pending| pending.attach(child, drop_policy)) {
            Ok(tree) => tree,
            Err(_) => Self::empty(drop_policy),
        }
    }

    /// Builds a [`ProcessTracker`] covering this child's process tree, falling back to `pid`.
    pub fn tracker(&self, pid: Option<u32>) -> Option<ProcessTracker> {
        #[cfg(windows)]
        {
            if let Some(job) = self.job.as_ref() {
                return Some(ProcessTracker::from_windows_job(job.process_tree()));
            }
            pid.map(|id| ProcessTracker::from_pid_and_group(Some(id), None))
        }

        #[cfg(unix)]
        {
            let group = self.pgid.or(pid);
            pid.map(|id| ProcessTracker::from_pid_and_group(Some(id), group))
        }

        #[cfg(not(any(windows, unix)))]
        {
            pid.map(|id| ProcessTracker::from_pid_and_group(Some(id), None))
        }
    }

    /// Requests graceful termination of the process group (`SIGTERM` on Unix; no-op on Windows).
    pub fn signal_graceful(&self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            send_process_group_signal(pgid, libc::SIGTERM);
        }
    }

    /// Force-terminates the entire process tree (`SIGKILL` on Unix; closes Job Object on Windows).
    pub fn terminate_now(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            send_process_group_signal(pgid, libc::SIGKILL);
            self.armed = false;
        }

        #[cfg(windows)]
        {
            drop(self.job.take());
        }
    }

    /// Releases the Windows Job Object after a child exits so lingering descendants terminate,
    /// and disarms Unix drop signaling.
    pub fn close_after_exit(&mut self) {
        #[cfg(windows)]
        {
            drop(self.job.take());
        }

        #[cfg(unix)]
        {
            self.armed = false;
        }
    }

    /// Disarms drop-time termination (for example when a bounded probe finishes normally).
    pub fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.armed = false;
        }
    }

    /// Returns the underlying Windows Job Object, if attached.
    #[cfg(windows)]
    pub fn windows_job(&self) -> Option<&KillOnCloseJob> {
        self.job.as_ref()
    }
}

impl Drop for ManagedChildTree {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.armed
            && let Some(pgid) = self.pgid
        {
            let signal = match self.drop_policy {
                ChildTreeDropPolicy::Terminate => libc::SIGTERM,
                ChildTreeDropPolicy::Kill => libc::SIGKILL,
            };

            send_process_group_signal(pgid, signal);
        }

        #[cfg(windows)]
        {
            drop(self.job.take());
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

/// Places a child process into its own process group (`process_group(0)` on Unix; no-op on
/// Windows where Job Objects track descendants).
pub fn configure_isolated_process_group(_command: &mut Command) {
    #[cfg(unix)]
    {
        _command.process_group(0);
    }
}

/// Removes an environment variable from `command`, matching case-insensitively against inherited
/// process variables on Windows.
pub fn remove_env_var_case_aware(command: &mut Command, key: &str) {
    command.env_remove(key);

    #[cfg(windows)]
    {
        for (existing_key, _) in env::vars_os() {
            if let Some(existing_str) = existing_key.to_str()
                && existing_str.eq_ignore_ascii_case(key)
            {
                command.env_remove(&existing_key);
            }
        }
    }
}

/// Builds a platform shell command (`cmd.exe /D /S /C <cmd>` on Windows, `sh -c <cmd>` on Unix).
pub fn build_shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/D").arg("/S").arg("/C").arg(command);
        cmd
    }

    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}
