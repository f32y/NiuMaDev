use std::collections::{BTreeMap, VecDeque};
#[cfg(windows)]
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::thread;
use std::time::Duration;

#[cfg(windows)]
use nmd_platform::KillOnCloseJob;
use nmd_platform::ProcessTracker;
use nmd_platform::login_env::{LoginShellEnv, apply_env_overrides_and_unsets};
#[cfg(unix)]
use nmd_platform::process::send_process_group_signal;
use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::runtime::Handle as TokioHandle;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::warn;

use crate::error::ChatError;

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

    #[cfg(any(test, feature = "test-support"))]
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

impl ProcessLaunchSpec {
    /// Resolves `command` against `env`, applies Windows `.cmd`/`.bat` shim wrapping,
    /// and returns a ready-to-spawn `ProcessLaunchSpec`.
    pub fn prepare_cli(
        command: &str,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
        unset_env: Vec<String>,
        debug_log_path: Option<PathBuf>,
    ) -> Self {
        let trimmed = command.trim();
        let resolved = LoginShellEnv::resolve_executable(trimmed, &env)
            .unwrap_or_else(|| PathBuf::from(trimmed));
        let (program, final_args) =
            LoginShellEnv::prepare_command_with_windows_shim(resolved, args, &env);

        Self {
            program,
            args: final_args,
            cwd,
            env,
            unset_env,
            debug_log_path,
        }
    }

    /// Loads the user login shell environment, applies `env_overrides` and `unset_env`,
    /// resolves `command`, and applies Windows shim wrapping in one shared pipeline.
    pub async fn resolve_cli(
        command: &str,
        args: Vec<String>,
        env_overrides: &BTreeMap<String, String>,
        unset_env: Vec<String>,
        cwd: Option<PathBuf>,
        debug_log_path: Option<PathBuf>,
    ) -> Self {
        let mut env = LoginShellEnv::resolve_async().await;
        apply_env_overrides_and_unsets(&mut env, env_overrides, &unset_env);

        Self::prepare_cli(command, args, env, cwd, unset_env, debug_log_path)
    }
}

/// Child process wrapper with process-group isolation, bounded stderr capture, and graceful tree shutdown.
pub struct ManagedProcess {
    pid: Option<u32>,
    child: Mutex<Option<Child>>,
    #[cfg(windows)]
    windows_job: Mutex<Option<KillOnCloseJob>>,
    stderr_buffer: Arc<Mutex<StderrRingBuffer>>,
    stderr_task: Mutex<Option<JoinHandle<()>>>,
}

impl ManagedProcess {
    /// Spawns a subprocess returning the process handle alongside its piped stdin and stdout.
    pub fn spawn(spec: &ProcessLaunchSpec) -> Result<(Self, ChildStdin, ChildStdout), ChatError> {
        if spec.program.as_os_str().is_empty() {
            return Err(ChatError::invalid_request(
                "Executable path cannot be empty",
            ));
        }

        if let Some(cwd) = &spec.cwd {
            match fs::metadata(cwd) {
                Ok(meta) if !meta.is_dir() => {
                    warn!(
                        program = %spec.program.display(),
                        cwd = %cwd.display(),
                        "cannot spawn managed process: working directory is not a directory"
                    );

                    return Err(ChatError::invalid_request(format!(
                        "Working directory is not a directory: {}",
                        cwd.display()
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    warn!(
                        program = %spec.program.display(),
                        cwd = %cwd.display(),
                        "cannot spawn managed process: working directory does not exist"
                    );

                    return Err(ChatError::not_found(format!(
                        "Working directory does not exist: {}",
                        cwd.display()
                    )));
                }
                _ => {}
            }
        }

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

        nmd_platform::configure_no_window(command.as_std_mut());

        #[cfg(windows)]
        let pending_windows_job = match KillOnCloseJob::new() {
            Ok(job) => Some(job),
            Err(error) => {
                warn!(
                    program = %spec.program.display(),
                    %error,
                    "failed to create Windows Job Object for managed process; falling back to direct child kill"
                );
                None
            }
        };

        let mut child = command.spawn().map_err(|error| {
            warn!(
                program = %spec.program.display(),
                cwd = ?spec.cwd.as_ref().map(|path| path.display().to_string()),
                %error,
                "failed to spawn managed process"
            );

            map_spawn_error(&spec.program, error)
        })?;
        let pid = child.id();

        #[cfg(windows)]
        let windows_job = pending_windows_job.and_then(|job| {
            let raw_handle = child.raw_handle()?;

            match unsafe { job.assign_handle(raw_handle) } {
                Ok(()) => Some(job),
                Err(error) => {
                    warn!(
                        program = %spec.program.display(),
                        ?pid,
                        %error,
                        "failed to assign managed process to Windows Job Object; falling back to direct child kill"
                    );

                    None
                }
            }
        });

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ChatError::internal("child process stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ChatError::internal("child process stdout unavailable"))?;

        let stderr = child.stderr.take();
        let stderr_buffer = Arc::new(Mutex::new(StderrRingBuffer::default()));
        let debug_log_file = spec.debug_log_path.as_deref().and_then(open_debug_log_file);
        let stderr_task = stderr
            .map(|stream| spawn_stderr_reader(stream, Arc::clone(&stderr_buffer), debug_log_file));

        Ok((
            Self {
                pid,
                child: Mutex::new(Some(child)),
                #[cfg(windows)]
                windows_job: Mutex::new(windows_job),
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

    /// Returns a cross-platform tracker for enumerating live OS PIDs in this child's process tree.
    pub fn process_tracker(&self) -> Option<ProcessTracker> {
        #[cfg(windows)]
        {
            if let Some(job) = self.windows_job.lock().as_ref() {
                return Some(ProcessTracker::from_windows_job(job.process_tree()));
            }
            self.pid
                .map(|pid| ProcessTracker::from_pid_and_group(Some(pid), None))
        }

        #[cfg(unix)]
        {
            self.pid
                .map(|pid| ProcessTracker::from_pid_and_group(Some(pid), Some(pid)))
        }

        #[cfg(not(any(windows, unix)))]
        {
            self.pid
                .map(|pid| ProcessTracker::from_pid_and_group(Some(pid), None))
        }
    }

    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_buffer.lock().recent_lines()
    }

    /// Non-blocking check returning the child's exit status if it has already terminated.
    pub fn try_exit_status(&self) -> Option<ExitStatus> {
        let mut guard = self.child.lock();
        guard
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten())
    }

    /// Gracefully terminates the child process tree, escalating to forced kill after `grace`.
    pub async fn terminate(&self, grace: Duration) {
        let Some(mut child) = self.child.lock().take() else {
            return;
        };

        if let Ok(Some(_)) = child.try_wait() {
            self.close_windows_job();
            self.finish_stderr_task().await;
            return;
        }

        if TokioHandle::try_current().is_err() {
            #[cfg(unix)]
            if let Some(pid) = self.pid {
                send_process_group_signal(pid, libc::SIGKILL);
            }

            self.close_windows_job();
            let _ = child.start_kill();
            self.finish_stderr_task().await;

            return;
        }

        #[cfg(unix)]
        if let Some(pid) = self.pid {
            send_process_group_signal(pid, libc::SIGTERM);
        }

        let exited_gracefully = timeout(grace, child.wait()).await.is_ok();

        if !exited_gracefully {
            #[cfg(unix)]
            if let Some(pid) = self.pid {
                send_process_group_signal(pid, libc::SIGKILL);
            }

            // Closing the Windows Job Object first terminates the child and every descendant
            // process immediately via `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
            self.close_windows_job();
            let _ = child.kill().await;
            let _ = child.wait().await;
        } else {
            // Even after the root process exits cleanly, close the job so any lingering
            // descendant processes (such as MCP servers or background tools) are cleaned up.
            self.close_windows_job();
        }

        self.finish_stderr_task().await;
    }

    fn close_windows_job(&self) {
        #[cfg(windows)]
        {
            drop(self.windows_job.lock().take());
        }
    }

    async fn finish_stderr_task(&self) {
        let task = self.stderr_task.lock().take();

        if let Some(handle) = task {
            let abort_handle = handle.abort_handle();

            if TokioHandle::try_current().is_err()
                || timeout(Duration::from_millis(200), handle).await.is_err()
            {
                abort_handle.abort();
            }
        }
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid
            && self.child.get_mut().is_some()
        {
            send_process_group_signal(pid, libc::SIGKILL);
        }

        #[cfg(windows)]
        {
            drop(self.windows_job.get_mut().take());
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
    debug_log: Option<File>,
) -> JoinHandle<()> {
    // Debug logs stay open for the entire child process lifetime, so give them an explicit named
    // OS thread with a bounded channel instead of pinning a Tokio blocking-pool thread.
    let debug_tx = debug_log.and_then(|mut file| {
        let (tx, rx) = sync_channel::<String>(256);

        let spawned = thread::Builder::new()
            .name("nmd-proc-debug-log".to_string())
            .spawn(move || {
                while let Ok(line) = rx.recv() {
                    let _ = writeln!(file, "{line}");
                    let _ = file.flush();
                }
            });

        spawned.ok().map(|_| tx)
    });

    tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();

        loop {
            line.clear();

            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    if let Some(tx) = &debug_tx {
                        let _ = tx.try_send(trimmed.clone());
                    }
                    buffer.lock().push_line(trimmed);
                }
            }
        }
    })
}

fn map_spawn_error(program: &Path, error: io::Error) -> ChatError {
    if error.kind() == io::ErrorKind::NotFound {
        let has_explicit_path = program.is_absolute() || program.components().count() > 1;

        if has_explicit_path && program.is_file() {
            return ChatError::internal(format!(
                "Failed to launch '{}' (missing interpreter or runtime dependency): {error}",
                program.display()
            ));
        }

        return ChatError::not_found(format!(
            "Executable '{}' could not be found (check PATH or Settings -> Providers)",
            program.display()
        ));
    }

    ChatError::internal(format!("Failed to launch '{}': {error}", program.display()))
}

#[cfg(test)]
mod spawn_validation_tests {
    use std::collections::BTreeMap;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use nmd_base::error::DomainErrorCode;
    use tempfile::TempDir;

    use super::{ManagedProcess, ProcessLaunchSpec};

    fn empty_spec(program: PathBuf, cwd: Option<PathBuf>) -> ProcessLaunchSpec {
        ProcessLaunchSpec {
            program,
            args: Vec::new(),
            cwd,
            env: BTreeMap::new(),
            unset_env: Vec::new(),
            debug_log_path: None,
        }
    }

    #[tokio::test]
    async fn spawn_reports_empty_executable_path() {
        let err = match ManagedProcess::spawn(&empty_spec(PathBuf::new(), None)) {
            Ok(_) => panic!("empty executable should fail"),
            Err(err) => err,
        };

        assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
        assert!(
            err.user_message().contains("cannot be empty"),
            "unexpected error: {}",
            err.user_message()
        );
    }

    #[tokio::test]
    async fn spawn_reports_missing_working_directory_with_path() {
        let temp = TempDir::new().expect("temp dir");
        let missing_cwd = temp.path().join("renamed-away-workspace");

        let err = match ManagedProcess::spawn(&empty_spec(
            PathBuf::from("agy"),
            Some(missing_cwd.clone()),
        )) {
            Ok(_) => panic!("missing cwd should fail"),
            Err(err) => err,
        };

        assert_eq!(err.code(), DomainErrorCode::NotFound);
        let message = err.user_message();
        assert!(
            message.contains("Working directory does not exist"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains(&missing_cwd.display().to_string()),
            "error should include missing cwd path: {message}"
        );
    }

    #[tokio::test]
    async fn spawn_reports_file_passed_as_working_directory() {
        let temp = TempDir::new().expect("temp dir");
        let file_path = temp.path().join("not-a-dir.txt");
        fs::write(&file_path, "hello").expect("write file");

        let err =
            match ManagedProcess::spawn(&empty_spec(PathBuf::from("agy"), Some(file_path.clone())))
            {
                Ok(_) => panic!("file cwd should fail"),
                Err(err) => err,
            };

        assert_eq!(err.code(), DomainErrorCode::InvalidRequest);
        let message = err.user_message();
        assert!(
            message.contains("Working directory is not a directory"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains(&file_path.display().to_string()),
            "error should include cwd path: {message}"
        );
    }

    #[tokio::test]
    async fn spawn_reports_missing_executable_distinct_from_missing_cwd() {
        let temp = TempDir::new().expect("temp dir");
        let missing_bin = temp.path().join("nmd-definitely-missing-cli");

        let err = match ManagedProcess::spawn(&empty_spec(
            missing_bin.clone(),
            Some(temp.path().to_path_buf()),
        )) {
            Ok(_) => panic!("missing executable should fail"),
            Err(err) => err,
        };

        assert_eq!(err.code(), DomainErrorCode::NotFound);
        let message = err.user_message();
        assert!(
            message.contains("could not be found"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains(&missing_bin.display().to_string()),
            "error should include program path: {message}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_reports_missing_script_interpreter_distinct_from_missing_executable() {
        let temp = TempDir::new().expect("temp dir");
        let script = temp.path().join("broken-shebang.sh");
        fs::write(&script, "#!/nonexistent/nmd-missing-interpreter\necho hi\n")
            .expect("write script");
        let mut perms = fs::metadata(&script).expect("metadata").permissions();
        perms.set_mode(0o755);

        fs::set_permissions(&script, perms).expect("chmod");

        let err = match ManagedProcess::spawn(&empty_spec(
            script.clone(),
            Some(temp.path().to_path_buf()),
        )) {
            Ok(_) => panic!("broken shebang should fail"),
            Err(err) => err,
        };

        assert_eq!(err.code(), DomainErrorCode::Internal);
        let message = err.user_message();
        assert!(
            message.contains("missing interpreter or runtime dependency"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains(&script.display().to_string()),
            "error should include script path: {message}"
        );
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::collections::BTreeMap;
    use std::process::{Command as StdCommand, Stdio};
    use std::time::Duration;
    use std::{env, thread};

    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::time::timeout;
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    use super::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};

    const CONSOLE_PROBE_ENV: &str = "NMD_TEST_CONSOLE_WINDOW_PROBE";
    const CONSOLE_PROBE_PREFIX: &str = "CONSOLE_HWND=";
    const TREE_PARENT_ENV: &str = "NMD_TEST_JOB_TREE_PARENT";
    const TREE_GRANDCHILD_ENV: &str = "NMD_TEST_JOB_TREE_GRANDCHILD";
    const GRANDCHILD_PID_PREFIX: &str = "GRANDCHILD_PID=";

    #[test]
    #[ignore = "helper entry point spawned by managed_process_spawns_without_console_window_on_windows"]
    fn child_console_window_probe() {
        if env::var_os(CONSOLE_PROBE_ENV).is_none() {
            return;
        }

        // SAFETY: `GetConsoleWindow` takes no pointers and returns null under `CREATE_NO_WINDOW`.
        let hwnd = unsafe { GetConsoleWindow() };
        println!("{CONSOLE_PROBE_PREFIX}{}", hwnd as usize);
    }

    #[test]
    #[ignore = "helper entry point spawned by managed_process_windows_job_cleans_up_descendant_process_tree"]
    fn child_job_tree_parent_probe() {
        if env::var_os(TREE_PARENT_ENV).is_none() {
            return;
        }

        let current_exe = env::current_exe().expect("resolve test executable in child");

        let mut grandchild = StdCommand::new(current_exe)
            .args([
                "--exact",
                "managed_process::tests::child_job_tree_grandchild_sleeper",
                "--ignored",
                "--nocapture",
            ])
            .env(TREE_GRANDCHILD_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn grandchild sleeper");
        println!("{GRANDCHILD_PID_PREFIX}{}", grandchild.id());

        // Block on the grandchild until the parent closes the ManagedProcess job object.
        let _ = grandchild.wait();
    }

    #[test]
    #[ignore = "helper entry point spawned by child_job_tree_parent_probe"]
    fn child_job_tree_grandchild_sleeper() {
        if env::var_os(TREE_GRANDCHILD_ENV).is_none() {
            return;
        }
        thread::sleep(Duration::from_secs(30));
    }

    #[tokio::test]
    async fn managed_process_spawns_without_console_window_on_windows() {
        let current_exe = env::current_exe().expect("resolve test executable");
        let mut child_env = BTreeMap::new();
        child_env.insert(CONSOLE_PROBE_ENV.to_string(), "1".to_string());

        let (process, _stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
            program: current_exe,
            args: vec![
                "--exact".to_string(),
                "managed_process::tests::child_console_window_probe".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            cwd: None,
            env: child_env,
            unset_env: Vec::new(),
            debug_log_path: None,
        })
        .expect("spawn console window probe");
        let mut lines = BufReader::new(stdout).lines();
        let mut observed_hwnd = None;

        while let Ok(Ok(Some(line))) = timeout(Duration::from_secs(5), lines.next_line()).await {
            if let Some(raw_hwnd) = line.strip_prefix(CONSOLE_PROBE_PREFIX) {
                observed_hwnd = raw_hwnd.trim().parse::<usize>().ok();
                break;
            }
        }

        process.terminate(DEFAULT_TERMINATE_GRACE).await;

        assert_eq!(
            observed_hwnd,
            Some(0),
            "ManagedProcess::spawn must pass CREATE_NO_WINDOW so child has no visible console window"
        );
    }

    #[tokio::test]
    async fn managed_process_windows_job_cleans_up_descendant_process_tree() {
        let current_exe = env::current_exe().expect("resolve test executable");
        let mut child_env = BTreeMap::new();
        child_env.insert(TREE_PARENT_ENV.to_string(), "1".to_string());

        let (process, _stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
            program: current_exe,
            args: vec![
                "--exact".to_string(),
                "managed_process::tests::child_job_tree_parent_probe".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            cwd: None,
            env: child_env,
            unset_env: Vec::new(),
            debug_log_path: None,
        })
        .expect("spawn job tree parent probe");
        let mut lines = BufReader::new(stdout).lines();
        let mut grandchild_pid = None;

        while let Ok(Ok(Some(line))) = timeout(Duration::from_secs(5), lines.next_line()).await {
            if let Some(raw_pid) = line.strip_prefix(GRANDCHILD_PID_PREFIX) {
                grandchild_pid = raw_pid.trim().parse::<u32>().ok();
                break;
            }
        }

        let grandchild_pid = grandchild_pid.expect("receive grandchild pid from child probe");

        // Open a waitable handle to the grandchild before teardown so we can verify its exit.
        let grandchild_handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                grandchild_pid,
            )
        };

        assert!(
            !grandchild_handle.is_null(),
            "open grandchild process handle"
        );

        let in_job = {
            let job_guard = process.windows_job.lock();
            let job = job_guard
                .as_ref()
                .expect("ManagedProcess should own a Windows Job Object");
            unsafe { job.contains_process(grandchild_handle) }
                .expect("IsProcessInJob call should succeed")
        };

        assert!(
            in_job,
            "grandchild spawned by ManagedProcess must inherit the session Job Object"
        );

        // Terminating with a short grace closes the Job Object and must kill the grandchild too.
        process.terminate(Duration::from_millis(50)).await;
        let wait_result = unsafe { WaitForSingleObject(grandchild_handle, 5_000) };

        unsafe {
            CloseHandle(grandchild_handle);
        }

        assert_eq!(
            wait_result, WAIT_OBJECT_0,
            "closing ManagedProcess Job Object must terminate descendant processes"
        );
    }

    #[tokio::test]
    async fn managed_process_terminate_without_tokio_reactor_does_not_panic() {
        use std::future::Future;
        use std::pin::pin;
        use std::task::{Context as TaskContext, Poll, Waker};

        let current_exe = env::current_exe().expect("resolve current test executable");
        let mut child_env = BTreeMap::new();
        child_env.insert(TREE_GRANDCHILD_ENV.to_string(), "1".to_string());

        let (process, _stdin, _stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
            program: current_exe,
            args: vec![
                "--exact".to_string(),
                "managed_process::tests::child_job_tree_grandchild_sleeper".to_string(),
                "--ignored".to_string(),
                "--nocapture".to_string(),
            ],
            cwd: None,
            env: child_env,
            unset_env: Vec::new(),
            debug_log_path: None,
        })
        .expect("spawn sleeper child");
        let pid = process.pid().expect("child pid");

        let child_handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };

        assert!(!child_handle.is_null(), "open child process handle");

        // Poll `terminate` on a plain OS thread with no Tokio reactor (mirroring GPUI main thread).
        thread::spawn(move || {
            let fut = pin!(process.terminate(DEFAULT_TERMINATE_GRACE));
            let waker = Waker::noop();
            let mut task_cx = TaskContext::from_waker(waker);
            assert!(
                matches!(fut.poll(&mut task_cx), Poll::Ready(())),
                "fallback terminate without a Tokio reactor must complete synchronously"
            );
        })
        .join()
        .expect("terminate on non-Tokio thread must not panic");

        let wait_result = unsafe { WaitForSingleObject(child_handle, 5_000) };

        unsafe {
            CloseHandle(child_handle);
        }

        assert_eq!(
            wait_result, WAIT_OBJECT_0,
            "synchronous fallback terminate must kill the child process"
        );
    }
}

#[cfg(test)]
mod ring_buffer_tests {
    use super::StderrRingBuffer;

    #[test]
    fn stderr_ring_buffer_evicts_oldest_lines_at_capacity() {
        let mut ring = StderrRingBuffer::new(4, 1024);

        for i in 0..10 {
            ring.push_line(format!("err-line-{i}"));
        }

        assert_eq!(ring.recent_lines().len(), 4);
        assert_eq!(ring.recent_lines()[0], "err-line-6");
    }
}
