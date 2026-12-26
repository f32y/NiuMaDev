//! Antigravity CLI subscription quota probing (`agy -p /usage --output-format json`).

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use nmd_agent_core::error::ChatError;
use nmd_agent_core::json_serde::{
    default_on_error, lenient_opt_f64, lenient_timestamp_ms, lossy_vec, non_empty_trimmed,
    parse_map_ref, parse_value_ref,
};
use nmd_agent_core::normalize_common::contains_any_ascii_ci;
use nmd_agent_core::provider_env::{remove_env_key, set_env_key};
use nmd_agent_core::utils::{
    BoundedCommandError, BoundedCommandSpec, parse_embedded_json_object, run_bounded_command,
};
use nmd_base::format::slugify_ascii;
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaWindow, QuotaWindowType, clamp_quota_percent,
    sort_quota_windows,
};
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use serde::Deserialize;
use serde_json::{Map, Value};

pub const ANTIGRAVITY_PRINT_TIMEOUT_SECONDS: u64 = 20;
pub const ANTIGRAVITY_QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(25);
pub const ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";

const SESSION_WINDOW_MINS: u32 = 5 * 60;
const WEEK_WINDOW_MINS: u32 = 7 * 24 * 60;
const MONTH_WINDOW_MINS: u32 = 30 * 24 * 60;
const MAX_STDOUT_BYTES: usize = 1024 * 1024;
const MAX_STDERR_BYTES: usize = 32 * 1024;

struct WindowSpec {
    ty: QuotaWindowType,
    duration_mins: Option<u32>,
    label: String,
}

fn slug_token(value: &str) -> String {
    slugify_ascii(value, '-')
}

fn is_antigravity_auth_error(text: &str) -> bool {
    contains_any_ascii_ci(
        text,
        &[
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
        ],
    )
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
            ty: QuotaWindowType::Session,
            duration_mins: Some(SESSION_WINDOW_MINS),
            label: "Session".to_string(),
        };
    }
    if let Some(hours) = parse_numeric_suffix_unit(&normalized, &["hours", "hour", "h"]) {
        return WindowSpec {
            ty: QuotaWindowType::Session,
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
            ty: QuotaWindowType::Weekly,
            duration_mins: Some(WEEK_WINDOW_MINS),
            label: "Weekly".to_string(),
        };
    }
    if matches!(normalized.as_str(), "monthly" | "month" | "30d") {
        return WindowSpec {
            ty: QuotaWindowType::Monthly,
            duration_mins: Some(MONTH_WINDOW_MINS),
            label: "Monthly".to_string(),
        };
    }

    if let Some(days) = parse_numeric_suffix_unit(&normalized, &["days", "day", "d"]) {
        let ty = if days >= 28 {
            QuotaWindowType::Monthly
        } else if days >= 7 {
            QuotaWindowType::Weekly
        } else {
            QuotaWindowType::Session
        };

        let label = match ty {
            QuotaWindowType::Monthly => "Monthly".to_string(),
            QuotaWindowType::Weekly => "Weekly".to_string(),
            _ => format!("{days}d"),
        };

        return WindowSpec {
            ty,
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
            ty: QuotaWindowType::Session,
            duration_mins: Some(SESSION_WINDOW_MINS),
            label: "Session".to_string(),
        };
    }
    if id_lower.contains("weekly") || id_lower.contains("7d") || id_lower.contains("seven_day") {
        return WindowSpec {
            ty: QuotaWindowType::Weekly,
            duration_mins: Some(WEEK_WINDOW_MINS),
            label: "Weekly".to_string(),
        };
    }
    if id_lower.contains("monthly") || id_lower.contains("30d") {
        return WindowSpec {
            ty: QuotaWindowType::Monthly,
            duration_mins: Some(MONTH_WINDOW_MINS),
            label: "Monthly".to_string(),
        };
    }

    WindowSpec {
        ty: QuotaWindowType::Other,
        duration_mins: None,
        label: raw_name.or(raw_id).unwrap_or("Usage").to_string(),
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawErrorField {
    Text(String),
    Object {
        #[serde(default, deserialize_with = "non_empty_trimmed")]
        message: Option<String>,
    },
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawAntigravityBucket {
    #[serde(deserialize_with = "non_empty_trimmed")]
    id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    window: Option<String>,
    #[serde(alias = "remainingFraction", deserialize_with = "lenient_opt_f64")]
    remaining_fraction: Option<f64>,
    #[serde(alias = "resetTime", deserialize_with = "lenient_timestamp_ms")]
    reset_time: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawAntigravityGroup {
    #[serde(deserialize_with = "non_empty_trimmed")]
    name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    description: Option<String>,
    #[serde(deserialize_with = "lossy_vec")]
    buckets: Vec<RawAntigravityBucket>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawAntigravityData {
    #[serde(deserialize_with = "default_on_error")]
    groups: Option<Vec<Value>>,
    #[serde(deserialize_with = "lossy_vec")]
    buckets: Vec<RawAntigravityBucket>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawAntigravityCommand {
    #[serde(deserialize_with = "default_on_error")]
    data: Option<RawAntigravityData>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawAntigravityPayload {
    #[serde(deserialize_with = "non_empty_trimmed")]
    status: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    error: Option<RawErrorField>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    message: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    response: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    command: Option<RawAntigravityCommand>,
    #[serde(deserialize_with = "default_on_error")]
    data: Option<RawAntigravityData>,
}

impl RawAntigravityPayload {
    fn failure_detail(&self, stderr: &str) -> String {
        let error_text = match &self.error {
            Some(RawErrorField::Text(raw)) => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            _ => None,
        };

        let error_obj_msg = match &self.error {
            Some(RawErrorField::Object { message }) => message.as_deref(),
            _ => None,
        };

        error_text
            .or(self.message.as_deref())
            .or(self.response.as_deref())
            .or(error_obj_msg)
            .unwrap_or_else(|| stderr.trim())
            .to_string()
    }
}

pub fn parse_antigravity_usage_json(stdout: &str) -> Option<Map<String, Value>> {
    parse_embedded_json_object(stdout)
}

fn normalize_buckets(
    buckets: Vec<RawAntigravityBucket>,
    group_name: Option<&str>,
    group_description: Option<&str>,
    seen_ids: &mut HashSet<String>,
) -> Vec<QuotaWindow> {
    let mut windows = Vec::new();
    let group_prefix = group_name
        .map(slug_token)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "antigravity".to_string());

    for (index, bucket) in buckets.into_iter().enumerate() {
        let Some(remaining_fraction) = bucket.remaining_fraction.map(|v| v.clamp(0.0, 1.0)) else {
            continue;
        };

        let spec = resolve_window_spec(
            bucket.window.as_deref(),
            bucket.id.as_deref(),
            bucket.name.as_deref(),
        );

        let resets_at_ms = bucket.reset_time.filter(|&ms| ms > 0);

        let base_id = bucket.id.unwrap_or_else(|| {
            let suffix = bucket
                .window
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
            window_type: spec.ty,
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
            ProviderType::Antigravity,
            Some(source),
            None,
            None,
            checked_at_ms,
            reason,
        ));
    };

    let parsed = parse_map_ref::<RawAntigravityPayload>(payload).unwrap_or_default();

    if let Some(raw_status) = parsed.status.as_deref()
        && !raw_status.eq_ignore_ascii_case("SUCCESS")
    {
        let detail = parsed.failure_detail(stderr);

        if is_antigravity_auth_error(&detail) {
            return Ok(ProviderQuotaSnapshot::unavailable(
                provider_id,
                ProviderType::Antigravity,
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

    let detail = parsed.failure_detail(stderr);
    let data = parsed.command.and_then(|cmd| cmd.data).or(parsed.data);
    let mut seen_ids = HashSet::new();
    let mut windows = Vec::new();

    if let Some(data) = data {
        if let Some(raw_groups) = data.groups {
            for group in raw_groups
                .iter()
                .filter_map(parse_value_ref::<RawAntigravityGroup>)
            {
                windows.extend(normalize_buckets(
                    group.buckets,
                    group.name.as_deref(),
                    group.description.as_deref(),
                    &mut seen_ids,
                ));
            }
        } else {
            windows.extend(normalize_buckets(data.buckets, None, None, &mut seen_ids));
        }
    }

    sort_quota_windows(&mut windows);

    if windows.is_empty() {
        let reason = if is_antigravity_auth_error(&detail) {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else {
            ProviderQuotaUnavailableReason::ProbeFailed
        };

        return Ok(ProviderQuotaSnapshot::unavailable(
            provider_id,
            ProviderType::Antigravity,
            Some(source),
            None,
            None,
            checked_at_ms,
            reason,
        ));
    }

    Ok(ProviderQuotaSnapshot {
        provider_id,
        provider_type: ProviderType::Antigravity,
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
            ProviderType::Antigravity,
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
            ProviderType::Antigravity,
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
            ProviderType::Antigravity,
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

    let output = match run_bounded_command(BoundedCommandSpec {
        label: "Antigravity usage",
        executable: resolved,
        args,
        cwd: &cwd,
        env: &env,
        timeout: timeout_duration,
        max_stdout_bytes: MAX_STDOUT_BYTES,
        max_stderr_bytes: MAX_STDERR_BYTES,
    })
    .await
    {
        Ok(output) => output,
        Err(BoundedCommandError::NotFound) => {
            return Ok(ProviderQuotaSnapshot::unavailable(
                provider.id.clone(),
                ProviderType::Antigravity,
                None,
                None,
                None,
                checked_at_ms,
                ProviderQuotaUnavailableReason::NotInstalled,
            ));
        }
        Err(other) => return Err(other.into_chat_error()),
    };

    let stdout_str = output.stdout;
    let stderr_str = output.stderr;
    let exit_code = output.exit_code;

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
                ProviderType::Antigravity,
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
