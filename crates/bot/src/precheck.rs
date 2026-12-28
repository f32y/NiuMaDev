//! Isolated asynchronous shell precheck runner using `nmd_platform::process` for hidden
//! headless execution, timeout process-tree termination, and bounded tail output capture.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

#[cfg(windows)]
use nmd_platform::process::KillOnCloseJob;
use nmd_platform::process::configure_no_window;
#[cfg(unix)]
use nmd_platform::process::send_process_group_signal;
use nmd_protocol::bot::{
    BotAutomationPrecheck, BotAutomationPrecheckResult, MAX_BOT_PRECHECK_TIMEOUT_SECS,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::timeout;

/// Maximum captured stdout/stderr bytes retained per precheck run (tail kept).
pub const MAX_PRECHECK_OUTPUT_BYTES: usize = 8 * 1024;

pub const MIN_PRECHECK_TIMEOUT_SECS: u32 = 1;
pub const MAX_PRECHECK_TIMEOUT_SECS: u32 = MAX_BOT_PRECHECK_TIMEOUT_SECS;

/// Returns true only when the precheck exited with status 0 without timing out or spawning errors.
pub fn precheck_passed(result: &BotAutomationPrecheckResult) -> bool {
    !result.timed_out && result.error.is_none() && result.exit_code == Some(0)
}

/// Runs `precheck.command` inside `cwd` with timeout enforcement and bounded 8 KiB tail capture.
pub async fn run_precheck(
    precheck: &BotAutomationPrecheck,
    cwd: &Path,
) -> BotAutomationPrecheckResult {
    let command_text = precheck.command.trim().to_string();
    let started = Instant::now();

    if command_text.is_empty() {
        return BotAutomationPrecheckResult {
            command: command_text,
            exit_code: None,
            timed_out: false,
            duration_ms: 0,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            error: Some("Precheck command cannot be empty".to_string()),
        };
    }

    let timeout_secs = precheck
        .timeout_secs
        .clamp(MIN_PRECHECK_TIMEOUT_SECS, MAX_PRECHECK_TIMEOUT_SECS);
    let mut cmd = build_shell_command(&command_text);

    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    configure_no_window(cmd.as_std_mut());
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            return BotAutomationPrecheckResult {
                command: command_text,
                exit_code: None,
                timed_out: false,
                duration_ms: started.elapsed().as_millis() as u64,
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
                error: Some(format!("Failed to spawn precheck command: {error}")),
            };
        }
    };

    #[cfg(windows)]
    let _job_guard = attach_windows_kill_job(&child);
    #[cfg(unix)]
    let child_pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(pipe) => read_tail_bounded(pipe, MAX_PRECHECK_OUTPUT_BYTES).await,
            None => (String::new(), false),
        }
    });

    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(pipe) => read_tail_bounded(pipe, MAX_PRECHECK_OUTPUT_BYTES).await,
            None => (String::new(), false),
        }
    });

    let wait_res = timeout(Duration::from_secs(u64::from(timeout_secs)), child.wait()).await;

    let (exit_code, timed_out, run_error) = match wait_res {
        Ok(Ok(status)) => (status.code(), false, None),
        Ok(Err(error)) => (
            None,
            false,
            Some(format!("Failed waiting for precheck command: {error}")),
        ),
        Err(_) => {
            terminate_process_tree(
                &mut child,
                #[cfg(unix)]
                child_pid,
            )
            .await;

            #[cfg(windows)]
            drop(_job_guard);

            (
                None,
                true,
                Some(format!("Precheck timed out after {timeout_secs}s")),
            )
        }
    };

    let (stdout, stdout_trunc) = timeout(Duration::from_secs(1), stdout_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    let (stderr, stderr_trunc) = timeout(Duration::from_secs(1), stderr_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    BotAutomationPrecheckResult {
        command: command_text,
        exit_code,
        timed_out,
        duration_ms: started.elapsed().as_millis() as u64,
        stdout,
        stderr,
        truncated: stdout_trunc || stderr_trunc,
        error: run_error,
    }
}

fn build_shell_command(command: &str) -> Command {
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

#[cfg(windows)]
fn attach_windows_kill_job(child: &Child) -> Option<KillOnCloseJob> {
    let job = KillOnCloseJob::new().ok()?;
    let raw_handle = child.raw_handle()?;

    // SAFETY: `raw_handle` is a live process handle owned by `child`.
    if unsafe { job.assign_handle(raw_handle as _) }.is_ok() {
        Some(job)
    } else {
        None
    }
}

async fn terminate_process_tree(child: &mut Child, #[cfg(unix)] child_pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = child_pid {
        send_process_group_signal(pid, libc::SIGKILL);
    }
    let _ = child.kill().await;
    let _ = timeout(Duration::from_secs(1), child.wait()).await;
}

async fn read_tail_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> (String, bool) {
    let mut ring = VecDeque::with_capacity(max_bytes.min(4096));
    let mut buf = [0u8; 2048];
    let mut truncated = false;

    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                for &byte in &buf[..read] {
                    if ring.len() == max_bytes {
                        ring.pop_front();
                        truncated = true;
                    }
                    ring.push_back(byte);
                }
            }
        }
    }

    let bytes: Vec<u8> = ring.into_iter().collect();
    (String::from_utf8_lossy(&bytes).into_owned(), truncated)
}
