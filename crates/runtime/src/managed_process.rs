use std::collections::{BTreeMap, VecDeque};
#[cfg(windows)]
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::error::RuntimeError;

pub const DEFAULT_STDERR_MAX_LINES: usize = 200;
pub const DEFAULT_STDERR_MAX_BYTES: usize = 64 * 1024;
pub const DEFAULT_TERMINATE_GRACE: Duration = Duration::from_millis(1500);

/// Bounded ring buffer retaining recent stderr lines without unbounded memory growth.
pub struct StderrRingBuffer {
    lines: VecDeque<String>,
    total_bytes: usize,
    max_lines: usize,
    max_bytes: usize,
}

impl StderrRingBuffer {
    pub fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            total_bytes: 0,
            max_lines: max_lines.max(1),
            max_bytes: max_bytes.max(1024),
        }
    }

    pub fn push_line(&mut self, mut line: String) {
        if line.len() > self.max_bytes {
            let mut cutoff = self.max_bytes;

            while cutoff > 0 && !line.is_char_boundary(cutoff) {
                cutoff -= 1;
            }

            line.truncate(cutoff);
        }

        self.total_bytes += line.len();

        self.lines.push_back(line);

        while self.lines.len() > self.max_lines || self.total_bytes > self.max_bytes {
            let Some(removed) = self.lines.pop_front() else {
                break;
            };

            self.total_bytes = self.total_bytes.saturating_sub(removed.len());
        }
    }

    pub fn recent_lines(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

impl Default for StderrRingBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_STDERR_MAX_LINES, DEFAULT_STDERR_MAX_BYTES)
    }
}

#[derive(Clone, Debug)]
pub struct ProcessLaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub debug_log_path: Option<PathBuf>,
}

/// Child process wrapper with process-group isolation, bounded stderr capture, and graceful tree shutdown.
pub struct ManagedProcess {
    pid: Option<u32>,
    child: Mutex<Option<Child>>,
    stderr_buffer: Arc<Mutex<StderrRingBuffer>>,
    stderr_task: Mutex<Option<JoinHandle<()>>>,
}

impl ManagedProcess {
    /// Spawns a subprocess returning the process handle alongside its piped stdin and stdout.
    pub fn spawn(
        spec: &ProcessLaunchSpec,
    ) -> Result<(Self, ChildStdin, ChildStdout), RuntimeError> {
        let mut command = Command::new(&spec.program);

        command
            .args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }

        for key in &spec.unset_env {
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

        for (key, value) in &spec.env {
            command.env(key, value);
        }

        #[cfg(unix)]
        {
            command.process_group(0);
        }

        let mut child = command.spawn()?;

        let pid = child.id();

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RuntimeError::internal("child process stdin unavailable"))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RuntimeError::internal("child process stdout unavailable"))?;

        let stderr = child.stderr.take();
        let stderr_buffer = Arc::new(Mutex::new(StderrRingBuffer::default()));
        let debug_log_file = spec.debug_log_path.as_deref().and_then(open_debug_log_file);

        let stderr_task = stderr
            .map(|stream| spawn_stderr_reader(stream, Arc::clone(&stderr_buffer), debug_log_file));

        Ok((
            Self {
                pid,
                child: Mutex::new(Some(child)),
                stderr_buffer,
                stderr_task: Mutex::new(stderr_task),
            },
            stdin,
            stdout,
        ))
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_buffer.lock().recent_lines()
    }

    /// Gracefully terminates the child process tree, escalating to forced kill after `grace`.
    pub async fn terminate(&self, grace: Duration) {
        let Some(mut child) = self.child.lock().take() else {
            return;
        };

        if let Ok(Some(_)) = child.try_wait() {
            self.finish_stderr_task().await;

            return;
        }

        #[cfg(unix)]
        if let Some(pid) = self.pid {
            send_unix_group_signal(pid, libc::SIGTERM);
        }

        let exited_gracefully = timeout(grace, child.wait()).await.is_ok();

        if !exited_gracefully {
            #[cfg(unix)]
            if let Some(pid) = self.pid {
                send_unix_group_signal(pid, libc::SIGKILL);
            }

            let _ = child.kill().await;
            let _ = child.wait().await;
        }

        self.finish_stderr_task().await;
    }

    async fn finish_stderr_task(&self) {
        let task = self.stderr_task.lock().take();

        if let Some(handle) = task {
            let _ = timeout(Duration::from_millis(200), handle).await;
        }
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid
            && self.child.get_mut().is_some()
        {
            send_unix_group_signal(pid, libc::SIGKILL);
        }

        if let Some(handle) = self.stderr_task.get_mut().take() {
            handle.abort();
        }
    }
}

fn open_debug_log_file(path: &Path) -> Option<File> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    OpenOptions::new().create(true).append(true).open(path).ok()
}

fn spawn_stderr_reader(
    stderr: ChildStderr,
    buffer: Arc<Mutex<StderrRingBuffer>>,
    mut debug_log: Option<File>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();

        loop {
            line.clear();

            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();

                    if let Some(file) = debug_log.as_mut() {
                        let _ = writeln!(file, "{trimmed}");
                        let _ = file.flush();
                    }

                    buffer.lock().push_line(trimmed);
                }
            }
        }
    })
}

#[cfg(unix)]
fn send_unix_group_signal(pid: u32, signal: libc::c_int) {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return;
    };

    // Negative PID targets the entire process group created via `process_group(0)`.
    unsafe {
        libc::kill(-pgid, signal);
    }
}
