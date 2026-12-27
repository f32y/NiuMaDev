//! Antigravity CLI subscription quota probing (`agy -p /usage --output-format json`).

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::auth_errors::is_common_auth_error;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    HarnessConfigOps, HarnessQuota, QuotaProbeContext, QuotaProbeOutcome,
};
use nmd_agent_core::json_serde::{
    default_on_error, lenient_opt_f64, lenient_timestamp_ms, lossy_vec, non_empty_trimmed,
    parse_map_ref, parse_value_ref,
};
use nmd_agent_core::provider_env::{remove_env_key, set_env_key};
use nmd_agent_core::utils::{
    BoundedCommandError, BoundedCommandSpec, parse_embedded_json_object, run_bounded_command,
};
use nmd_base::format::slugify_ascii;
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::HarnessType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaWindow, QuotaWindowType,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::config::AntigravityConfigOps;
use crate::shared::quota_helpers::{
    finalize_quota_windows, not_installed_quota_snapshot, remaining_fraction_to_used_percent,
};

const ANTIGRAVITY_PRINT_TIMEOUT_SECONDS: u64 = 20;
const ANTIGRAVITY_QUOTA_PROBE_TIMEOUT: Duration = Duration::from_secs(25);
const ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";

const SESSION_WINDOW_MINS: u32 = 5 * 60;
const WEEK_WINDOW_MINS: u32 = 7 * 24 * 60;
const MONTH_WINDOW_MINS: u32 = 30 * 24 * 60;
const MAX_STDOUT_BYTES: usize = 1024 * 1024;
const MAX_STDERR_BYTES: usize = 32 * 1024;

pub(crate) struct AntigravityQuota;

impl HarnessQuota for AntigravityQuota {
    fn min_probe_timeout(&self) -> Duration {
        ANTIGRAVITY_QUOTA_PROBE_TIMEOUT
    }

    fn probe<'a>(
        &'a self,
        ctx: QuotaProbeContext<'a>,
    ) -> BoxFuture<'a, Result<QuotaProbeOutcome, ChatError>> {
        Box::pin(async move {
            let snapshot = probe_antigravity_quota(ctx).await?;
            Ok(QuotaProbeOutcome { snapshot })
        })
    }
}

struct WindowSpec {
    ty: QuotaWindowType,
    duration_mins: Option<u32>,
    label: String,
    label_i18n_key: Option<&'static str>,
}

fn slug_token(value: &str) -> String {
    slugify_ascii(value, '-')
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
            label_i18n_key: Some("quota.window_session"),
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
            label_i18n_key: (hours == 5).then_some("quota.window_session"),
        };
    }
    if matches!(normalized.as_str(), "weekly" | "week" | "7d" | "seven_day") {
        return WindowSpec {
            ty: QuotaWindowType::Weekly,
            duration_mins: Some(WEEK_WINDOW_MINS),
            label: "Weekly".to_string(),
            label_i18n_key: Some("quota.window_weekly"),
        };
    }
    if matches!(normalized.as_str(), "monthly" | "month" | "30d") {
        return WindowSpec {
            ty: QuotaWindowType::Monthly,
            duration_mins: Some(MONTH_WINDOW_MINS),
            label: "Monthly".to_string(),
            label_i18n_key: Some("quota.window_monthly"),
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

        let (label, label_i18n_key) = match ty {
            QuotaWindowType::Monthly => ("Monthly".to_string(), Some("quota.window_monthly")),
            QuotaWindowType::Weekly => ("Weekly".to_string(), Some("quota.window_weekly")),
            _ => (format!("{days}d"), None),
        };

        return WindowSpec {
            ty,
            duration_mins: days.checked_mul(24 * 60),
            label,
            label_i18n_key,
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
            label_i18n_key: Some("quota.window_session"),
        };
    }
    if id_lower.contains("weekly") || id_lower.contains("7d") || id_lower.contains("seven_day") {
        return WindowSpec {
            ty: QuotaWindowType::Weekly,
            duration_mins: Some(WEEK_WINDOW_MINS),
            label: "Weekly".to_string(),
            label_i18n_key: Some("quota.window_weekly"),
        };
    }
    if id_lower.contains("monthly") || id_lower.contains("30d") {
        return WindowSpec {
            ty: QuotaWindowType::Monthly,
            duration_mins: Some(MONTH_WINDOW_MINS),
            label: "Monthly".to_string(),
            label_i18n_key: Some("quota.window_monthly"),
        };
    }

    WindowSpec {
        ty: QuotaWindowType::Other,
        duration_mins: None,
        label: raw_name.or(raw_id).unwrap_or("Usage").to_string(),
        label_i18n_key: None,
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
        let Some(remaining_fraction) = bucket.remaining_fraction else {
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
            label_i18n_key: spec.label_i18n_key.map(str::to_string),
            group: group_name.map(str::to_string),
            group_description: group_description.map(str::to_string),
            used_percent: remaining_fraction_to_used_percent(remaining_fraction),
            resets_at_ms,
            window_duration_mins: spec.duration_mins,
        });
    }

    windows
}

pub(crate) fn normalize_antigravity_usage_response(
    provider_id: ProviderId,
    payload: Option<&Map<String, Value>>,
    stderr: &str,
    checked_at_ms: u64,
    source: ProviderQuotaSource,
) -> Result<ProviderQuotaSnapshot, ChatError> {
    let Some(payload) = payload else {
        let reason = if is_common_auth_error(stderr) {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else {
            ProviderQuotaUnavailableReason::ProbeFailed
        };

        return Ok(ProviderQuotaSnapshot::unavailable(
            provider_id,
            HarnessType::Antigravity,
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

        if is_common_auth_error(&detail) {
            return Ok(ProviderQuotaSnapshot::unavailable(
                provider_id,
                HarnessType::Antigravity,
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

    finalize_quota_windows(&mut windows);

    if windows.is_empty() {
        let reason = if is_common_auth_error(&detail) {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else {
            ProviderQuotaUnavailableReason::ProbeFailed
        };

        return Ok(ProviderQuotaSnapshot::unavailable(
            provider_id,
            HarnessType::Antigravity,
            Some(source),
            None,
            None,
            checked_at_ms,
            reason,
        ));
    }

    Ok(ProviderQuotaSnapshot {
        provider_id,
        provider_type: HarnessType::Antigravity,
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

fn build_antigravity_usage_args(timeout_duration: Duration) -> Vec<String> {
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

fn apply_antigravity_usage_env(env: &mut BTreeMap<String, String>) {
    set_env_key(env, ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY, "true");
}

async fn probe_antigravity_quota(
    ctx: QuotaProbeContext<'_>,
) -> Result<ProviderQuotaSnapshot, ChatError> {
    if !ctx.provider.enabled {
        return Ok(ProviderQuotaSnapshot::unavailable(
            ctx.provider.id.clone(),
            HarnessType::Antigravity,
            None,
            None,
            None,
            ctx.checked_at_ms,
            ProviderQuotaUnavailableReason::Disabled,
        ));
    }
    if ctx.provider.ty() != HarnessType::Antigravity {
        return Ok(ProviderQuotaSnapshot::unavailable(
            ctx.provider.id.clone(),
            HarnessType::Antigravity,
            None,
            None,
            None,
            ctx.checked_at_ms,
            ProviderQuotaUnavailableReason::Unsupported,
        ));
    }

    let launch_spec = AntigravityConfigOps.build_launch_spec(&ctx.provider.options);
    let mut env = ctx.env.env.clone();

    let Some(resolved) = LoginShellEnv::resolve_executable(&launch_spec.command, &env) else {
        return Ok(not_installed_quota_snapshot(
            ctx.provider.id.clone(),
            HarnessType::Antigravity,
            ctx.checked_at_ms,
        ));
    };

    for key in &ctx.env.unset_env {
        remove_env_key(&mut env, key);
    }

    apply_antigravity_usage_env(&mut env);
    let args = build_antigravity_usage_args(ctx.timeout);

    let output = match run_bounded_command(BoundedCommandSpec {
        label: "Antigravity usage",
        executable: resolved,
        args,
        cwd: &ctx.env.cwd,
        env: &env,
        timeout: ctx.timeout,
        max_stdout_bytes: MAX_STDOUT_BYTES,
        max_stderr_bytes: MAX_STDERR_BYTES,
    })
    .await
    {
        Ok(output) => output,
        Err(BoundedCommandError::NotFound) => {
            return Ok(not_installed_quota_snapshot(
                ctx.provider.id.clone(),
                HarnessType::Antigravity,
                ctx.checked_at_ms,
            ));
        }
        Err(other) => return Err(other.into_chat_error()),
    };

    let stdout_str = output.stdout;
    let stderr_str = output.stderr;
    let exit_code = output.exit_code;

    let payload = parse_embedded_json_object(&stdout_str);

    if payload.is_none() && exit_code != Some(0) {
        let combined = if !stderr_str.trim().is_empty() {
            stderr_str.trim()
        } else {
            stdout_str.trim()
        };

        if is_common_auth_error(combined) {
            return Ok(ProviderQuotaSnapshot::unavailable(
                ctx.provider.id.clone(),
                HarnessType::Antigravity,
                Some(ProviderQuotaSource::Cli),
                None,
                None,
                ctx.checked_at_ms,
                ProviderQuotaUnavailableReason::NotSignedIn,
            ));
        }

        return Err(ChatError::internal(if combined.is_empty() {
            format!(
                "Antigravity usage command exited with code {}",
                exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            )
        } else {
            combined.to_string()
        }));
    }

    normalize_antigravity_usage_response(
        ctx.provider.id.clone(),
        payload.as_ref(),
        &stderr_str,
        ctx.checked_at_ms,
        ProviderQuotaSource::Cli,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_normalization_parses_prefixed_json_groups_and_disables_updater() {
        let stdout = "Initializing CLI...\n{\"status\":\"SUCCESS\",\"command\":{\"data\":{\"groups\":[{\"name\":\"Gemini Pro\",\"description\":\"Pro models\",\"buckets\":[{\"id\":\"gem-5h\",\"window\":\"5h\",\"remaining_fraction\":0.75,\"reset_time\":\"2026-06-01T15:00:00Z\"},{\"id\":\"gem-7d\",\"window\":\"weekly\",\"remaining_fraction\":0.4,\"reset_time\":\"1970-01-01T00:00:00Z\"}]}]}}}";
        let payload = parse_embedded_json_object(stdout).expect("json payload");

        let snap = normalize_antigravity_usage_response(
            ProviderId::from("antigravity"),
            Some(&payload),
            "",
            1_750_000_000_000,
            ProviderQuotaSource::Cli,
        )
        .expect("snapshot");

        assert_eq!(snap.status, ProviderQuotaStatus::Ok);
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].group.as_deref(), Some("Gemini Pro"));
        assert_eq!(snap.windows[0].used_percent, 25.0);
        assert!(snap.windows[0].resets_at_ms.is_some());
        assert_eq!(snap.windows[1].used_percent, 60.0);
        // Epoch-0 reset timestamp must be omitted.
        assert_eq!(snap.windows[1].resets_at_ms, None);

        let mut env = BTreeMap::new();
        env.insert(
            "agy_cli_disable_auto_update".to_string(),
            "false".to_string(),
        );
        apply_antigravity_usage_env(&mut env);

        assert_eq!(
            env.get(ANTIGRAVITY_DISABLE_AUTO_UPDATE_ENV_KEY)
                .map(String::as_str),
            Some("true")
        );
    }
}
