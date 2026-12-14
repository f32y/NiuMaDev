//! Antigravity CLI subscription quota probing (`agy -p /usage --output-format json`).

use std::collections::{BTreeMap, HashSet};
use std::io::{Error as IoError, ErrorKind as IoErrorKind};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::ProviderKind;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaWindow, QuotaWindowKind, clamp_quota_percent,
    sort_quota_windows,
};
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::error::ChatError;
use crate::external_sessions::paths::parse_timestamp_ms;
use crate::provider_ops::{remove_env_key, set_env_key};
use crate::utils::extract_str_any;

pub const ANTIGRAVITY_PRINT_TIMEOUT_SECONDS: u64 = 20;
pub const ANTIGRAVITY_QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(25);
pub const ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";

const SESSION_WINDOW_MINS: u32 = 5 * 60;
const WEEK_WINDOW_MINS: u32 = 7 * 24 * 60;
const MONTH_WINDOW_MINS: u32 = 30 * 24 * 60;
const MAX_STDOUT_BYTES: usize = 1024 * 1024;
const MAX_STDERR_BYTES: usize = 32 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct WindowSpec {
    kind: QuotaWindowKind,
    duration_mins: Option<u32>,
    label: String,
}

fn slug_token(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut prev_sep = true;

    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());

            prev_sep = false;
        } else if !prev_sep {
            out.push('-');

            prev_sep = true;
        }
    }

    out.trim_matches('-').to_string()
}

fn is_antigravity_auth_error(text: &str) -> bool {
    if text.trim().is_empty() {
        return false;
    }

    let lower = text.to_ascii_lowercase();

    [
        "not signed in",
        "not logged in",
        "unauthenticated",
        "authentication required",
        "login required",
        "please sign in",
        "please log in",
        "no active credentials",
        "unauthorized",
        "auth failed",
        "authentication failed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn parse_numeric_suffix_unit(normalized: &str, suffixes: &[&str]) -> Option<u32> {
    for suffix in suffixes {
        if let Some(prefix) = normalized.strip_suffix(suffix) {
            let digits = prefix.trim();

            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return digits.parse::<u32>().ok().filter(|&v| v > 0);
            }
        }
    }

    None
}

fn resolve_window_spec(
    raw_window: Option<&str>,
    raw_id: Option<&str>,
    raw_name: Option<&str>,
) -> WindowSpec {
    let normalized = raw_window.unwrap_or("").trim().to_ascii_lowercase();

    if matches!(normalized.as_str(), "5h" | "five_hour" | "session") {
        return WindowSpec {
            kind: QuotaWindowKind::Session,
            duration_mins: Some(SESSION_WINDOW_MINS),
            label: "Session".to_string(),
        };
    }

    if let Some(hours) = parse_numeric_suffix_unit(&normalized, &["hours", "hour", "h"]) {
        return WindowSpec {
            kind: QuotaWindowKind::Session,
            duration_mins: hours.checked_mul(60),
            label: if hours == 5 {
                "Session".to_string()
            } else {
                format!("{hours}h Session")
            },
        };
    }

    if matches!(normalized.as_str(), "weekly" | "week" | "7d" | "seven_day") {
        return WindowSpec {
            kind: QuotaWindowKind::Weekly,
            duration_mins: Some(WEEK_WINDOW_MINS),
            label: "Weekly".to_string(),
        };
    }

    if matches!(normalized.as_str(), "monthly" | "month" | "30d") {
        return WindowSpec {
            kind: QuotaWindowKind::Monthly,
            duration_mins: Some(MONTH_WINDOW_MINS),
            label: "Monthly".to_string(),
        };
    }

    if let Some(days) = parse_numeric_suffix_unit(&normalized, &["days", "day", "d"]) {
        let kind = if days >= 28 {
            QuotaWindowKind::Monthly
        } else if days >= 7 {
            QuotaWindowKind::Weekly
        } else {
            QuotaWindowKind::Session
        };

        let label = match kind {
            QuotaWindowKind::Monthly => "Monthly".to_string(),
            QuotaWindowKind::Weekly => "Weekly".to_string(),
            _ => format!("{days}d"),
        };

        return WindowSpec {
            kind,
            duration_mins: days.checked_mul(24 * 60),
            label,
        };
    }

    let id_lower = raw_id.unwrap_or("").to_ascii_lowercase();

    if id_lower.contains("five_hour")
        || id_lower == "5h"
        || id_lower.ends_with("-5h")
        || id_lower.ends_with("_5h")
        || id_lower.starts_with("5h-")
        || id_lower.starts_with("5h_")
        || id_lower.contains("-5h-")
        || id_lower.contains("_5h_")
    {
        return WindowSpec {
            kind: QuotaWindowKind::Session,
            duration_mins: Some(SESSION_WINDOW_MINS),
            label: "Session".to_string(),
        };
    }

    if id_lower.contains("weekly") || id_lower.contains("7d") || id_lower.contains("seven_day") {
        return WindowSpec {
            kind: QuotaWindowKind::Weekly,
            duration_mins: Some(WEEK_WINDOW_MINS),
            label: "Weekly".to_string(),
        };
    }

    if id_lower.contains("monthly") || id_lower.contains("30d") {
        return WindowSpec {
            kind: QuotaWindowKind::Monthly,
            duration_mins: Some(MONTH_WINDOW_MINS),
            label: "Monthly".to_string(),
        };
    }

    WindowSpec {
        kind: QuotaWindowKind::Other,
        duration_mins: None,
        label: raw_name.or(raw_id).unwrap_or("Usage").to_string(),
    }
}

pub fn parse_antigravity_usage_json(stdout: &str) -> Option<Map<String, Value>> {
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

fn read_remaining_fraction(bucket: &Map<String, Value>) -> Option<f64> {
    let raw = bucket
        .get("remaining_fraction")
        .or_else(|| bucket.get("remainingFraction"))
        .and_then(Value::as_f64)?;

    raw.is_finite().then(|| raw.clamp(0.0, 1.0))
}

fn normalize_buckets(
    buckets: &[Value],
    group_name: Option<&str>,
    group_description: Option<&str>,
    seen_ids: &mut HashSet<String>,
) -> Vec<QuotaWindow> {
    let mut windows = Vec::new();

    let group_prefix = group_name
        .map(slug_token)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "antigravity".to_string());

    for (index, item) in buckets.iter().enumerate() {
        let Some(bucket) = item.as_object() else {
            continue;
        };

        let Some(remaining_fraction) = read_remaining_fraction(bucket) else {
            continue;
        };

        let raw_id = extract_str_any(bucket, &["id"]);
        let raw_name = extract_str_any(bucket, &["name"]);
        let raw_window = extract_str_any(bucket, &["window"]);

        let spec = resolve_window_spec(
            raw_window.as_deref(),
            raw_id.as_deref(),
            raw_name.as_deref(),
        );

        let resets_at_ms = bucket
            .get("reset_time")
            .or_else(|| bucket.get("resetTime"))
            .and_then(parse_timestamp_ms)
            .filter(|&ms| ms > 0);

        let base_id = raw_id.unwrap_or_else(|| {
            let suffix = raw_window
                .as_deref()
                .map(slug_token)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| index.to_string());

            format!("{group_prefix}-{suffix}")
        });

        let mut id = base_id.clone();
        let mut suffix = 2usize;

        while !seen_ids.insert(id.clone()) {
            id = format!("{base_id}-{suffix}");
            suffix += 1;
        }

        windows.push(QuotaWindow {
            id,
            kind: spec.kind,
            label: spec.label,
            group: group_name.map(str::to_string),
            group_description: group_description.map(str::to_string),
            used_percent: clamp_quota_percent((1.0 - remaining_fraction) * 100.0),
            resets_at_ms,
            window_duration_mins: spec.duration_mins,
        });
    }

    windows
}

fn extract_failure_detail(payload: &Map<String, Value>, stderr: &str) -> String {
    if let Some(err) = extract_str_any(payload, &["error", "message", "response"]) {
        return err;
    }

    if let Some(err_obj) = payload.get("error").and_then(Value::as_object)
        && let Some(msg) = extract_str_any(err_obj, &["message"])
    {
        return msg;
    }

    stderr.trim().to_string()
}

pub fn normalize_antigravity_usage_response(
    provider_id: ProviderId,
    payload: Option<&Map<String, Value>>,
    stderr: &str,
    checked_at_ms: u64,
    source: ProviderQuotaSource,
) -> Result<ProviderQuotaSnapshot, ChatError> {
    let Some(payload) = payload else {
        let reason = if is_antigravity_auth_error(stderr) {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else {
            ProviderQuotaUnavailableReason::ProbeFailed
        };

        return Ok(ProviderQuotaSnapshot::unavailable(
            provider_id,
            ProviderKind::Antigravity,
            Some(source),
            None,
            None,
            checked_at_ms,
            reason,
        ));
    };

    if let Some(raw_status) = extract_str_any(payload, &["status"])
        && !raw_status.eq_ignore_ascii_case("SUCCESS")
    {
        let detail = extract_failure_detail(payload, stderr);

        if is_antigravity_auth_error(&detail) {
            return Ok(ProviderQuotaSnapshot::unavailable(
                provider_id,
                ProviderKind::Antigravity,
                Some(source),
                None,
                None,
                checked_at_ms,
                ProviderQuotaUnavailableReason::NotSignedIn,
            ));
        }

        return Err(ChatError::internal(if detail.is_empty() {
            format!("Antigravity usage command returned status \"{raw_status}\"")
        } else {
            detail
        }));
    }

    let data = payload
        .get("command")
        .and_then(Value::as_object)
        .and_then(|cmd| cmd.get("data"))
        .and_then(Value::as_object)
        .or_else(|| payload.get("data").and_then(Value::as_object));

    let mut seen_ids = HashSet::new();
    let mut windows = Vec::new();

    if let Some(groups) = data.and_then(|d| d.get("groups")).and_then(Value::as_array) {
        for raw_group in groups {
            let Some(group) = raw_group.as_object() else {
                continue;
            };

            let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
                continue;
            };

            let group_name = extract_str_any(group, &["name"]);
            let group_description = extract_str_any(group, &["description"]);

            windows.extend(normalize_buckets(
                buckets,
                group_name.as_deref(),
                group_description.as_deref(),
                &mut seen_ids,
            ));
        }
    } else if let Some(buckets) = data
        .and_then(|d| d.get("buckets"))
        .and_then(Value::as_array)
    {
        windows.extend(normalize_buckets(buckets, None, None, &mut seen_ids));
    }

    sort_quota_windows(&mut windows);

    if windows.is_empty() {
        let detail = extract_failure_detail(payload, stderr);

        let reason = if is_antigravity_auth_error(&detail) {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else {
            ProviderQuotaUnavailableReason::ProbeFailed
        };

        return Ok(ProviderQuotaSnapshot::unavailable(
            provider_id,
            ProviderKind::Antigravity,
            Some(source),
            None,
            None,
            checked_at_ms,
            reason,
        ));
    }

    Ok(ProviderQuotaSnapshot {
        provider_id,
        kind: ProviderKind::Antigravity,
        status: ProviderQuotaStatus::Ok,
        source: Some(source),
        plan_type: None,
        email: None,
        windows,
        extra_usage: None,
        checked_at_ms,
        updated_at_ms: Some(checked_at_ms),
        unavailable_reason: None,
        error: None,
        retry_at_ms: None,
    })
}

pub fn build_antigravity_usage_args(timeout_duration: Duration) -> Vec<String> {
    let print_timeout_sec = timeout_duration
        .as_secs()
        .clamp(1, ANTIGRAVITY_PRINT_TIMEOUT_SECONDS);

    vec![
        "-p".to_string(),
        "/usage".to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--print-timeout".to_string(),
        format!("{print_timeout_sec}s"),
    ]
}

/// Injects `AGY_CLI_DISABLE_AUTO_UPDATE=true` (deduplicated case-insensitively on Windows via
/// `set_env_key`) so headless `agy` probes never spawn `--bg-updater` and flash a console window.
pub fn apply_antigravity_usage_env(env: &mut BTreeMap<String, String>) {
    set_env_key(env, ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY, "true");
}

pub async fn probe_antigravity_quota(
    provider: &ProviderConfig,
    mut env: BTreeMap<String, String>,
    unset_env: Vec<String>,
    cwd: PathBuf,
    checked_at_ms: u64,
    timeout_duration: Duration,
) -> Result<ProviderQuotaSnapshot, ChatError> {
    if !provider.enabled {
        return Ok(ProviderQuotaSnapshot::unavailable(
            provider.id.clone(),
            ProviderKind::Antigravity,
            None,
            None,
            None,
            checked_at_ms,
            ProviderQuotaUnavailableReason::Disabled,
        ));
    }

    let ProviderOptions::Antigravity(opts) = &provider.options else {
        return Ok(ProviderQuotaSnapshot::unavailable(
            provider.id.clone(),
            ProviderKind::Antigravity,
            None,
            None,
            None,
            checked_at_ms,
            ProviderQuotaUnavailableReason::Unsupported,
        ));
    };

    let command_name = if opts.binary_path.trim().is_empty() {
        "agy"
    } else {
        opts.binary_path.trim()
    };

    let Some(resolved) = LoginShellEnv::resolve_executable(command_name, &env) else {
        return Ok(ProviderQuotaSnapshot::unavailable(
            provider.id.clone(),
            ProviderKind::Antigravity,
            None,
            None,
            None,
            checked_at_ms,
            ProviderQuotaUnavailableReason::NotInstalled,
        ));
    };

    for key in &unset_env {
        remove_env_key(&mut env, key);
    }

    apply_antigravity_usage_env(&mut env);

    let args = build_antigravity_usage_args(timeout_duration);

    let (program, final_args) =
        LoginShellEnv::prepare_command_with_windows_shim(resolved, args, &env);

    let mut command = Command::new(&program);

    command
        .args(&final_args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .envs(&env);

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == IoErrorKind::NotFound => {
            return Ok(ProviderQuotaSnapshot::unavailable(
                provider.id.clone(),
                ProviderKind::Antigravity,
                None,
                None,
                None,
                checked_at_ms,
                ProviderQuotaUnavailableReason::NotInstalled,
            ));
        }
        Err(err) => {
            return Err(ChatError::internal(format!(
                "Failed to spawn Antigravity usage probe: {err}"
            )));
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let run_fut = async {
        let stdout_task = async {
            let mut buf = Vec::new();

            if let Some(mut reader) = stdout_pipe {
                let mut limited = (&mut reader).take((MAX_STDOUT_BYTES + 1) as u64);

                limited.read_to_end(&mut buf).await?;

                if buf.len() > MAX_STDOUT_BYTES {
                    return Err(IoError::other(
                        "Antigravity usage output exceeded maximum buffer size",
                    ));
                }
            }

            Ok::<String, IoError>(String::from_utf8_lossy(&buf).into_owned())
        };

        let stderr_task = async {
            let mut buf = Vec::new();

            if let Some(mut reader) = stderr_pipe {
                let mut limited = (&mut reader).take(MAX_STDERR_BYTES as u64);

                let _ = limited.read_to_end(&mut buf).await;
            }

            String::from_utf8_lossy(&buf).into_owned()
        };

        let (stdout_res, stderr_str, status_res) =
            tokio::join!(stdout_task, stderr_task, child.wait());

        let stdout_str = stdout_res
            .map_err(|err| ChatError::internal(format!("Antigravity usage stdout error: {err}")))?;

        let status = status_res
            .map_err(|err| ChatError::internal(format!("Antigravity usage wait error: {err}")))?;

        Ok::<(String, String, Option<i32>), ChatError>((stdout_str, stderr_str, status.code()))
    };

    let (stdout_str, stderr_str, exit_code) = match timeout(timeout_duration, run_fut).await {
        Ok(res) => res?,
        Err(_) => {
            let _ = child.kill().await;

            return Err(ChatError::internal(format!(
                "Antigravity usage command timed out after {}ms",
                timeout_duration.as_millis()
            )));
        }
    };

    let payload = parse_antigravity_usage_json(&stdout_str);

    if payload.is_none() && exit_code != Some(0) {
        let combined = if !stderr_str.trim().is_empty() {
            stderr_str.trim()
        } else {
            stdout_str.trim()
        };

        if is_antigravity_auth_error(combined) {
            return Ok(ProviderQuotaSnapshot::unavailable(
                provider.id.clone(),
                ProviderKind::Antigravity,
                Some(ProviderQuotaSource::Cli),
                None,
                None,
                checked_at_ms,
                ProviderQuotaUnavailableReason::NotSignedIn,
            ));
        }

        return Err(ChatError::internal(if combined.is_empty() {
            format!(
                "Antigravity usage command exited with code {}",
                exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            )
        } else {
            combined.to_string()
        }));
    }

    normalize_antigravity_usage_response(
        provider.id.clone(),
        payload.as_ref(),
        &stderr_str,
        checked_at_ms,
        ProviderQuotaSource::Cli,
    )
}
