pub use crate::pty::mock::{MockPty, MockPtyController};
pub use crate::pty::ps_compat::PowerShellCompatibility;
#[cfg(unix)]
pub use crate::pty::unix::{ProcessTree, UnixPty as LocalPty};
#[cfg(windows)]
pub use crate::pty::windows::{ProcessTree, WindowsPty as LocalPty};

pub mod mock;
pub mod ps_compat;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_child;
#[cfg(windows)]
mod windows_job;
#[cfg(windows)]
mod windows_pipes;

use std::path::PathBuf;
use std::task::{Context, Poll};
use std::{env, io};

/// True on Windows where local shells run behind bundled Windows Terminal ConPTY.
pub const USES_CONPTY: bool = cfg!(windows);

/// Terminal grid and cell pixel geometry passed to PTY resize and creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl PtySize {
    pub fn new(cols: u16, rows: u16, cell_width: u16, cell_height: u16) -> Self {
        Self {
            cols: cols.max(1),
            rows: rows.max(1),
            cell_width: cell_width.max(1),
            cell_height: cell_height.max(1),
        }
    }

    pub fn pixel_width(self) -> u16 {
        self.cols.saturating_mul(self.cell_width)
    }

    pub fn pixel_height(self) -> u16 {
        self.rows.saturating_mul(self.cell_height)
    }
}

impl Default for PtySize {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        }
    }
}

/// Parameters for launching a local PTY child shell.
#[derive(Clone, Debug)]
pub struct PtySpawnOptions {
    pub shell: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub size: PtySize,
    pub starting_title: Option<String>,
    pub bootstrap: Option<String>,
}

/// Nonblocking PTY transport whose pending operations register the caller's waker.
pub trait AsyncPty: Send + 'static {
    /// Read output bytes, returning `BrokenPipe` once the peer has hung up.
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>>;

    /// Accept input bytes into the underlying pipe or descriptor.
    fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>>;

    /// Wait for submitted native writes to settle before an ordered resize.
    fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    /// Resolve with the child's exit code once the shell process exits.
    fn poll_exit(&mut self, cx: &mut Context<'_>) -> Poll<Option<i32>>;

    /// Complete one size change before accepting the next ordered command.
    fn poll_resize(&mut self, cx: &mut Context<'_>, size: PtySize) -> Poll<io::Result<()>>;

    /// Complete pending control work (such as ConPTY close) before dropping handles.
    fn poll_shutdown(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    /// Live process-tree handle when backed by a local managed PTY.
    fn process_tree(&self) -> Option<ProcessTree> {
        None
    }
}

/// Spawn a managed local PTY whose child process tree is terminated on close.
/// Must be called while a Tokio runtime handle is active (or enter one first).
pub fn spawn_pty(options: &PtySpawnOptions) -> io::Result<LocalPty> {
    #[cfg(windows)]
    {
        windows::spawn_managed_pty(options)
    }

    #[cfg(unix)]
    {
        unix::spawn_managed_pty(options)
    }
}

/// Default login shell for the current platform.
pub fn resolve_default_shell() -> String {
    #[cfg(windows)]
    {
        windows::default_shell()
    }

    #[cfg(unix)]
    {
        unix::default_shell()
    }
}

/// Resolve an initial working directory, falling back to home or process cwd.
pub fn resolve_cwd(preferred: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = preferred
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        && dir.is_dir()
    {
        return Some(dir);
    }

    if let Some(home) = home_directory()
        && home.is_dir()
    {
        return Some(home);
    }

    env::current_dir().ok()
}

pub(crate) fn home_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("USERPROFILE")
            .or_else(|| {
                let drive = env::var_os("HOMEDRIVE")?;
                let path = env::var_os("HOMEPATH")?;

                let mut combined = drive;

                combined.push(path);

                Some(combined)
            })
            .map(PathBuf::from)
    }

    #[cfg(unix)]
    {
        env::var_os("HOME").map(PathBuf::from)
    }
}
