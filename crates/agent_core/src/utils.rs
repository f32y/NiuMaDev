//! Shared internal utilities used across multiple `nmd_chat` modules.

use std::collections::BTreeMap;
use std::io::{Error as IoError, ErrorKind as IoErrorKind};
#[cfg(windows)]
use std::os::windows::io::RawHandle;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nmd_base::url::is_loopback_host as is_loopback_host_str;
#[cfg(windows)]
use nmd_platform::KillOnCloseJob;
use nmd_platform::configure_no_window;
use nmd_platform::login_env::LoginShellEnv;
#[cfg(unix)]
use nmd_platform::process::send_process_group_signal;
use nmd_platform::process_stdio::{SpawnedProcessStdio, spawn_with_async_stdio};
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use url::Url;

use crate::error::ChatError;

/// Parameters for running a headless short-lived CLI probe with bounded output pipes.
pub struct BoundedCommandSpec<'a> {
    pub label: &'a str,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub cwd: &'a Path,
    pub env: &'a BTreeMap<String, String>,
    pub timeout: Duration,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedCommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

#[derive(Debug)]
pub enum BoundedCommandError {
    NotFound,
    SpawnFailed(ChatError),
    TimedOut(ChatError),
    Failed(ChatError),
}

impl BoundedCommandError {
    pub fn into_chat_error(self) -> ChatError {
        match self {
            Self::NotFound => ChatError::not_ready("Command executable not found"),
            Self::SpawnFailed(err) | Self::TimedOut(err) | Self::Failed(err) => err,
        }
    }
}

/// Drop guard that terminates an entire subprocess tree when a probe times out or is aborted.
struct ChildTreeGuard {
    #[cfg(windows)]
    _job: Option<KillOnCloseJob>,
    #[cfg(unix)]
    pgid: Option<u32>,
    #[cfg(unix)]
    disarmed: bool,
}

impl ChildTreeGuard {
    #[cfg(windows)]
    fn attach(child: &Child) -> Self {
        let job = KillOnCloseJob::new().ok();

        if let (Some(job_ref), Some(raw_handle)) = (job.as_ref(), child.raw_handle()) {
            let handle: RawHandle = raw_handle;

            // SAFETY: `child` owns a live Win32 process handle during `attach`.
            let _ = unsafe { job_ref.assign_handle(handle.cast()) };
        }

        Self { _job: job }
    }

    #[cfg(unix)]
    fn attach(child: &Child) -> Self {
        Self {
            pgid: child.id(),
            disarmed: false,
        }
    }

    #[cfg(not(any(windows, unix)))]
    fn attach(_child: &Child) -> Self {
        Self {}
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.disarmed = true;
        }
    }
}

#[cfg(unix)]
impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if !self.disarmed
            && let Some(pgid) = self.pgid
        {
            send_process_group_signal(pgid, libc::SIGTERM);
        }
    }
}

/// Runs a headless CLI probe with Windows shim resolution, no-window creation flags, process-tree
/// cleanup on timeout/cancel, and bounded stdout/stderr pipes.
pub async fn run_bounded_command(
    spec: BoundedCommandSpec<'_>,
) -> Result<BoundedCommandOutput, BoundedCommandError> {
    let label = spec.label;
    let max_stdout_bytes = spec.max_stdout_bytes;
    let max_stderr_bytes = spec.max_stderr_bytes;
    let timeout_duration = spec.timeout;
    let (program, final_args) =
        LoginShellEnv::prepare_command_with_windows_shim(spec.executable, spec.args, spec.env);
    let mut command = Command::new(&program);

    command
        .args(&final_args)
        .current_dir(spec.cwd)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .env_clear()
        .envs(spec.env);

    configure_no_window(command.as_std_mut());
    #[cfg(unix)]
    command.process_group(0);

    let SpawnedProcessStdio {
        mut child,
        stdout: stdout_pipe,
        stderr: stderr_pipe,
        ..
    } = match spawn_with_async_stdio(command, false, true, true) {
        Ok(spawned) => spawned,
        Err(err) if err.kind() == IoErrorKind::NotFound => {
            return Err(BoundedCommandError::NotFound);
        }
        Err(err) => {
            return Err(BoundedCommandError::SpawnFailed(ChatError::internal(
                format!("Failed to spawn {label} command: {err}"),
            )));
        }
    };

    let mut tree_guard = ChildTreeGuard::attach(&child);

    let run_fut = async {
        let stdout_task = async {
            let mut buf = Vec::new();

            if let Some(mut reader) = stdout_pipe {
                let mut limited = (&mut reader).take((max_stdout_bytes + 1) as u64);
                limited.read_to_end(&mut buf).await?;

                if buf.len() > max_stdout_bytes {
                    return Err(IoError::other(format!(
                        "{label} output exceeded maximum buffer size"
                    )));
                }
            }

            Ok::<String, IoError>(String::from_utf8_lossy(&buf).into_owned())
        };

        let stderr_task = async {
            let mut buf = Vec::new();
            if let Some(mut reader) = stderr_pipe {
                let mut limited = (&mut reader).take(max_stderr_bytes as u64);
                let _ = limited.read_to_end(&mut buf).await;
            }
            String::from_utf8_lossy(&buf).into_owned()
        };
        let (stdout_res, stderr_str, status_res) =
            tokio::join!(stdout_task, stderr_task, child.wait());
        let stdout_str = stdout_res
            .map_err(|err| ChatError::internal(format!("{label} stdout error: {err}")))?;

        let status =
            status_res.map_err(|err| ChatError::internal(format!("{label} wait error: {err}")))?;

        Ok::<BoundedCommandOutput, ChatError>(BoundedCommandOutput {
            stdout: stdout_str,
            stderr: stderr_str,
            exit_code: status.code(),
        })
    };

    match timeout(timeout_duration, run_fut).await {
        Ok(Ok(output)) => {
            tree_guard.disarm();
            Ok(output)
        }
        Ok(Err(err)) => Err(BoundedCommandError::Failed(err)),
        Err(_) => {
            let _ = child.kill().await;
            Err(BoundedCommandError::TimedOut(ChatError::internal(format!(
                "{label} command timed out after {}ms",
                timeout_duration.as_millis()
            ))))
        }
    }
}

/// Returns the first non-empty trimmed string slice found for any key in `keys`.
pub fn extract_str_ref_any<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(val) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(val);
        }
    }

    None
}

/// Returns the first non-empty trimmed string value found for any key in `keys`.
pub fn extract_str_any(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    extract_str_ref_any(obj, keys).map(str::to_string)
}

/// Extracts a JSON object from CLI stdout, tolerating leading/trailing banners, warnings,
/// NDJSON lines, or multi-line pretty-printed payloads.
pub fn parse_embedded_json_object(stdout: &str) -> Option<Map<String, Value>> {
    let trimmed = stdout.trim();

    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
        return Some(obj);
    }

    for line in trimmed.lines().rev() {
        let candidate = line.trim();

        if candidate.starts_with('{')
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(candidate)
        {
            return Some(obj);
        }
    }

    let first_brace = trimmed.find('{')?;
    let last_brace = trimmed.rfind('}')?;

    if last_brace > first_brace
        && let Ok(Value::Object(obj)) =
            serde_json::from_str::<Value>(&trimmed[first_brace..=last_brace])
    {
        return Some(obj);
    }

    None
}

/// Parses an `http://` or `https://` URL that specifies a non-empty host.
pub fn parse_http_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();

    let Some((scheme, after_scheme)) = trimmed.split_once("://") else {
        return Err(format!("URL must use http:// or https://: '{trimmed}'"));
    };

    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(format!("URL must use http:// or https://: '{trimmed}'"));
    }

    if after_scheme.is_empty() || after_scheme.starts_with(['/', '?', '#']) {
        return Err(format!("URL is missing host: '{trimmed}'"));
    }

    let parsed = Url::parse(trimmed).map_err(|err| format!("Invalid URL '{trimmed}': {err}"))?;

    if parsed.host_str().is_none_or(|host| host.trim().is_empty()) {
        return Err(format!("URL is missing host: '{trimmed}'"));
    }

    Ok(parsed)
}

/// Returns whether `url` points to a loopback host (`localhost`, `127.0.0.0/8`, or `::1`).
pub fn is_loopback_host(url: &Url) -> bool {
    url.host_str().is_some_and(is_loopback_host_str)
}

/// Extracts `host:port` (with default port 80/443 when omitted) from an `http://` or `https://` URL.
pub fn extract_http_host_port(url: &str) -> Option<String> {
    let parsed = parse_http_url(url).ok()?;
    let host = parsed.host_str()?;
    let port = parsed.port_or_known_default()?;

    Some(format!("{host}:{port}"))
}

/// Extracts a semver-like version string from CLI `--version` stdout or stderr output.
pub fn parse_cli_version(stdout: &str, stderr: &str) -> Option<String> {
    let combined = if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    };

    for line in combined.lines().take(6) {
        for raw_token in line.split_whitespace() {
            let cleaned = raw_token
                .trim_matches(|ch: char| {
                    matches!(ch, '(' | ')' | ',' | ';' | '[' | ']' | '"' | '\'')
                })
                .trim_start_matches(['v', 'V']);

            if looks_like_semver(cleaned) {
                return Some(cleaned.to_string());
            }
        }
    }

    None
}

fn looks_like_semver(token: &str) -> bool {
    let core = token.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.');

    let Some(major) = parts.next() else {
        return false;
    };
    let Some(minor) = parts.next() else {
        return false;
    };
    if major.is_empty()
        || minor.is_empty()
        || !major.bytes().all(|b| b.is_ascii_digit())
        || !minor.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    if let Some(patch) = parts.next()
        && (patch.is_empty() || !patch.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }

    parts.next().is_none()
}
