//! Isolated asynchronous shell precheck and trigger-script runner using `nmd_platform::process`
//! for hidden headless execution, login-shell environment injection, timeout process-tree
//! termination, mode-aware bounded output capture, and 3-state outcome evaluation.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use nmd_agent_core::utils::parse_embedded_json_object;
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_platform::login_env::LoginShellEnv;
use nmd_platform::path::expand_leading_tilde;
#[cfg(windows)]
use nmd_platform::process::KillOnCloseJob;
use nmd_platform::process::configure_no_window;
#[cfg(unix)]
use nmd_platform::process::send_process_group_signal;
use nmd_platform::process_stdio::{SpawnedProcessStdio, spawn_with_async_stdio};
use nmd_protocol::bot::{
    BOT_SCRIPT_SCHEMA_VERSION, BotAutomationPrecheck, BotAutomationPrecheckResult, BotScriptAction,
    BotScriptErrorEntry, BotScriptItem, BotScriptMode, BotScriptOutput,
    MAX_BOT_PRECHECK_TIMEOUT_SECS,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::timeout;

use crate::service::trim_non_empty;

/// Maximum captured stdout/stderr bytes retained for `ExitCode` prechecks and stderr logs (tail kept).
pub const MAX_PRECHECK_OUTPUT_BYTES: usize = 8 * 1024;

/// Maximum captured stdout bytes retained for `JsonFanOut` trigger scripts (head kept).
pub const MAX_JSON_SCRIPT_STDOUT_BYTES: usize = 128 * 1024;

pub const MIN_PRECHECK_TIMEOUT_SECS: u32 = 1;
pub const MAX_PRECHECK_TIMEOUT_SECS: u32 = MAX_BOT_PRECHECK_TIMEOUT_SECS;

/// Exit code convention indicating an expected no-op in `BotScriptMode::JsonFanOut`.
pub const SCRIPT_EXIT_NOOP: i32 = 2;

/// Maximum error snippet length extracted from stderr/stdout for diagnostic messages.
const MAX_ERROR_SNIPPET_CHARS: usize = 240;

/// Evaluated trigger decision produced from a completed `BotAutomationPrecheckResult`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptEvaluation {
    /// Proceed with execution; `items` is empty in `ExitCode` mode and non-empty in
    /// `JsonFanOut` mode. Non-fatal script error entries are preserved in `script_errors`.
    Dispatch {
        root: Option<String>,
        items: Vec<BotScriptItem>,
        script_errors: Vec<String>,
    },
    /// Skip this cycle without invoking any Harness or consuming LLM tokens.
    Noop {
        reason: Option<String>,
        script_errors: Vec<String>,
    },
    /// Script spawning, timeout, exit status, or JSON parsing failed.
    Error {
        message: String,
        script_errors: Vec<String>,
    },
}

/// Resolves the working directory for a trigger script, expanding `~/` and falling back to
/// `default_cwd`.
pub fn resolve_script_cwd(precheck: &BotAutomationPrecheck, default_cwd: &Path) -> PathBuf {
    let Some(override_cwd) = trim_non_empty(precheck.cwd.clone()) else {
        return default_cwd.to_path_buf();
    };

    let candidate = expand_leading_tilde(&override_cwd);

    if candidate.is_absolute() {
        candidate
    } else {
        default_cwd.join(candidate)
    }
}

/// Returns true only when the precheck exited with status 0 without timing out or spawning errors.
pub fn precheck_passed(result: &BotAutomationPrecheckResult) -> bool {
    !result.timed_out && result.error.is_none() && result.exit_code == Some(0)
}

/// Formats one structured `BotScriptErrorEntry` into a compact single-line summary string.
pub fn format_script_error_entry(entry: &BotScriptErrorEntry) -> String {
    let stage = entry
        .stage
        .as_deref()
        .map(str::trim)
        .filter(|val| !val.is_empty());

    let id_label = entry.id.as_ref().and_then(|val| match val {
        Value::Null => None,
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(num) => Some(format!("#{num}")),
        other => Some(other.to_string()),
    });

    let msg = entry.message.trim();

    match (stage, id_label) {
        (Some(stage), Some(id)) => format!("[{stage}] {id}: {msg}"),
        (Some(stage), None) => format!("[{stage}] {msg}"),
        (None, Some(id)) => format!("{id}: {msg}"),
        (None, None) => msg.to_string(),
    }
}

/// Evaluates a completed script run into `Dispatch`, `Noop`, or `Error` according to `mode`.
pub fn evaluate_script_outcome(
    mode: BotScriptMode,
    result: &BotAutomationPrecheckResult,
) -> ScriptEvaluation {
    match mode {
        BotScriptMode::ExitCode => evaluate_exit_code_outcome(result),
        BotScriptMode::JsonFanOut => evaluate_json_fan_out_outcome(result),
    }
}

fn evaluate_exit_code_outcome(result: &BotAutomationPrecheckResult) -> ScriptEvaluation {
    if result.timed_out || result.error.is_some() {
        let message = result
            .error
            .clone()
            .unwrap_or_else(|| "Precheck command timed out".to_string());

        return ScriptEvaluation::Error {
            message,
            script_errors: Vec::new(),
        };
    }

    if result.exit_code == Some(0) {
        return ScriptEvaluation::Dispatch {
            root: None,
            items: Vec::new(),
            script_errors: Vec::new(),
        };
    }

    let reason = result
        .exit_code
        .map(|code| format!("Precheck exited with code {code}"));

    ScriptEvaluation::Noop {
        reason,
        script_errors: Vec::new(),
    }
}

fn evaluate_json_fan_out_outcome(result: &BotAutomationPrecheckResult) -> ScriptEvaluation {
    if result.timed_out {
        let message = result
            .error
            .clone()
            .unwrap_or_else(|| "Trigger script timed out".to_string());

        return ScriptEvaluation::Error {
            message,
            script_errors: Vec::new(),
        };
    }

    if let Some(error) = result.error.as_ref() {
        return ScriptEvaluation::Error {
            message: error.clone(),
            script_errors: Vec::new(),
        };
    }

    if let Some(json_obj) = parse_embedded_json_object(&result.stdout) {
        let output: BotScriptOutput = match serde_json::from_value(Value::Object(json_obj)) {
            Ok(parsed) => parsed,
            Err(err) => {
                return ScriptEvaluation::Error {
                    message: format!("Invalid trigger script JSON output: {err}"),
                    script_errors: Vec::new(),
                };
            }
        };

        if output.schema_version != BOT_SCRIPT_SCHEMA_VERSION {
            return ScriptEvaluation::Error {
                message: format!(
                    "Unsupported trigger script schemaVersion {} (expected {BOT_SCRIPT_SCHEMA_VERSION})",
                    output.schema_version
                ),
                script_errors: Vec::new(),
            };
        }

        let script_errors: Vec<String> = output
            .errors
            .iter()
            .map(format_script_error_entry)
            .filter(|line| !line.is_empty())
            .collect();

        return match output.action {
            BotScriptAction::Noop => ScriptEvaluation::Noop {
                reason: None,
                script_errors,
            },
            BotScriptAction::Error => {
                let message = script_errors
                    .first()
                    .cloned()
                    .or_else(|| compact_error_snippet(&result.stderr))
                    .unwrap_or_else(|| format_exit_error(result.exit_code));

                ScriptEvaluation::Error {
                    message,
                    script_errors,
                }
            }
            BotScriptAction::Dispatch => {
                if result.exit_code != Some(0) {
                    return ScriptEvaluation::Error {
                        message: format!(
                            "Trigger script returned action=dispatch with {}",
                            format_exit_error(result.exit_code)
                        ),
                        script_errors,
                    };
                }

                let mut seen_keys = HashSet::new();
                let mut items = Vec::with_capacity(output.items.len());

                for mut item in output.items {
                    item.key = item.key.trim().to_string();

                    if item.key.is_empty() {
                        return ScriptEvaluation::Error {
                            message: "Trigger script item is missing a non-empty `key`".to_string(),
                            script_errors,
                        };
                    }

                    if seen_keys.insert(item.key.clone()) {
                        items.push(item);
                    }
                }

                if items.is_empty() {
                    ScriptEvaluation::Noop {
                        reason: Some(
                            "Trigger script returned dispatch with zero items".to_string(),
                        ),
                        script_errors,
                    }
                } else {
                    ScriptEvaluation::Dispatch {
                        root: trim_non_empty(output.root),
                        items,
                        script_errors,
                    }
                }
            }
        };
    }

    if result.exit_code == Some(SCRIPT_EXIT_NOOP) && result.stdout.trim().is_empty() {
        return ScriptEvaluation::Noop {
            reason: Some("Trigger script exited with noop status (2)".to_string()),
            script_errors: Vec::new(),
        };
    }

    if result.exit_code != Some(0) {
        let base = format_exit_error(result.exit_code);
        let detail =
            compact_error_snippet(&result.stderr).or_else(|| compact_error_snippet(&result.stdout));

        let message = match detail {
            Some(snippet) => format!("{base}: {snippet}"),
            None => base,
        };

        return ScriptEvaluation::Error {
            message,
            script_errors: Vec::new(),
        };
    }

    ScriptEvaluation::Error {
        message: "Trigger script exited 0 without a JSON object on stdout".to_string(),
        script_errors: Vec::new(),
    }
}

/// Runs `precheck.command` inside the resolved working directory with login-shell environment
/// injection, timeout enforcement, and mode-aware bounded stdout/stderr capture.
pub async fn run_precheck(
    precheck: &BotAutomationPrecheck,
    default_cwd: &Path,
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

    let effective_cwd = resolve_script_cwd(precheck, default_cwd);
    let env = LoginShellEnv::resolve_async().await;

    let timeout_secs = precheck
        .timeout_secs
        .clamp(MIN_PRECHECK_TIMEOUT_SECS, MAX_PRECHECK_TIMEOUT_SECS);
    let mut cmd = build_shell_command(&command_text);

    cmd.current_dir(&effective_cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .env_clear()
        .envs(&env);

    configure_no_window(cmd.as_std_mut());
    #[cfg(unix)]
    cmd.process_group(0);

    let SpawnedProcessStdio {
        mut child,
        stdout: stdout_pipe,
        stderr: stderr_pipe,
        ..
    } = match spawn_with_async_stdio(cmd, false, true, true) {
        Ok(spawned) => spawned,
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
    let script_mode = precheck.mode;

    let stdout_task = tokio::spawn(async move {
        match (stdout_pipe, script_mode) {
            (Some(pipe), BotScriptMode::JsonFanOut) => {
                read_head_bounded(pipe, MAX_JSON_SCRIPT_STDOUT_BYTES).await
            }
            (Some(pipe), BotScriptMode::ExitCode) => {
                read_tail_bounded(pipe, MAX_PRECHECK_OUTPUT_BYTES).await
            }
            (None, _) => (String::new(), false),
        }
    });

    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(pipe) => read_tail_bounded(pipe, MAX_PRECHECK_OUTPUT_BYTES).await,
            None => (String::new(), false),
        }
    });

    let wait_res = timeout(Duration::from_secs(u64::from(timeout_secs)), child.wait()).await;

    let (exit_code, timed_out, mut run_error) = match wait_res {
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

    // Structured JSON payloads cannot be parsed safely when stdout overflows the head cap;
    // verbose stderr truncation alone does not invalidate a complete stdout JSON object.
    if script_mode == BotScriptMode::JsonFanOut && stdout_trunc && run_error.is_none() {
        run_error = Some(format!(
            "Trigger script stdout exceeded {MAX_JSON_SCRIPT_STDOUT_BYTES} bytes limit"
        ));
    }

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

fn format_exit_error(exit_code: Option<i32>) -> String {
    match exit_code {
        Some(code) => format!("exit code {code}"),
        None => "terminated by signal".to_string(),
    }
}

fn compact_error_snippet(raw: &str) -> Option<String> {
    let last_line = raw
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;

    Some(truncate_chars_ascii_ellipsis(
        last_line,
        MAX_ERROR_SNIPPET_CHARS,
    ))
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

async fn read_head_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> (String, bool) {
    let mut collected = Vec::with_capacity(max_bytes.min(4096));
    let mut buf = [0u8; 4096];
    let mut truncated = false;

    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if !truncated {
                    let remaining = max_bytes.saturating_sub(collected.len());

                    if read <= remaining {
                        collected.extend_from_slice(&buf[..read]);
                    } else {
                        collected.extend_from_slice(&buf[..remaining]);
                        truncated = true;
                    }
                }
            }
        }
    }

    (String::from_utf8_lossy(&collected).into_owned(), truncated)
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
