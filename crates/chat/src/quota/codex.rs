//! Codex subscription quota normalization (`account/rateLimits/read` and `account/rateLimits/updated`).

use nmd_base::id::ProviderId;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, QuotaWindow, QuotaWindowType,
    clamp_quota_percent, sort_quota_windows,
};
use serde_json::{Map, Value};

use crate::external_sessions::paths::parse_timestamp_ms;
use crate::utils::extract_str_any;

const SESSION_WINDOW_MINS: u32 = 5 * 60;
const WEEK_WINDOW_MINS: u32 = 7 * 24 * 60;
const MONTH_WINDOW_MINS: u32 = 30 * 24 * 60;

fn kind_for_duration(mins: u32) -> QuotaWindowType {
    if mins >= MONTH_WINDOW_MINS {
        QuotaWindowType::Monthly
    } else if mins >= WEEK_WINDOW_MINS {
        QuotaWindowType::Weekly
    } else {
        QuotaWindowType::Session
    }
}

fn label_for_kind(ty: QuotaWindowType) -> &'static str {
    match ty {
        QuotaWindowType::Session => "Session",
        QuotaWindowType::Weekly => "Weekly",
        QuotaWindowType::Monthly => "Monthly",
        QuotaWindowType::Other => "Usage",
    }
}

fn parse_credit_balance(value: Option<&Value>) -> Option<f64> {
    let val = value?;

    if let Some(num) = val.as_f64() {
        return num.is_finite().then_some(num);
    }

    if let Some(raw) = val.as_str() {
        let cleaned = raw.trim().replace(',', "");

        if cleaned.is_empty() {
            return None;
        }

        return cleaned.parse::<f64>().ok().filter(|v| v.is_finite());
    }

    None
}

fn normalize_codex_credits(credits: Option<&Map<String, Value>>) -> Option<QuotaExtraUsage> {
    let obj = credits?;
    let balance = parse_credit_balance(obj.get("balance"));
    let has_credits = obj.get("hasCredits").and_then(Value::as_bool) == Some(true);
    let unlimited = obj.get("unlimited").and_then(Value::as_bool) == Some(true);
    let enabled = has_credits || unlimited;

    if !enabled && balance.is_none() {
        return None;
    }

    Some(QuotaExtraUsage::Credits {
        enabled,
        balance,
        unlimited,
    })
}

/// Converts a Codex rate-limit snapshot JSON object into normalized quota windows.
///
/// Model-specific snapshots (where `limitId` is set to something other than `"codex"`) are
/// ignored so they do not overwrite the main subscription quotas.
pub fn codex_rate_limit_snapshot_to_windows(
    snapshot: &Map<String, Value>,
    fallback_plan_type: Option<&str>,
) -> Vec<QuotaWindow> {
    if let Some(limit_id) = extract_str_any(snapshot, &["limitId", "limit_id"])
        && limit_id != "codex"
    {
        return Vec::new();
    }

    let effective_plan = extract_str_any(snapshot, &["planType", "plan_type"])
        .or_else(|| fallback_plan_type.map(str::to_string))
        .unwrap_or_default()
        .to_ascii_lowercase();

    let is_monthly_plan = effective_plan == "free" || effective_plan == "go";

    let positions = [
        (
            "primary",
            snapshot.get("primary").and_then(Value::as_object),
            if is_monthly_plan {
                MONTH_WINDOW_MINS
            } else {
                SESSION_WINDOW_MINS
            },
        ),
        (
            "secondary",
            snapshot.get("secondary").and_then(Value::as_object),
            WEEK_WINDOW_MINS,
        ),
    ];

    let mut windows = Vec::new();

    for (id, raw_window, fallback_mins) in positions {
        let Some(raw) = raw_window else {
            continue;
        };

        let Some(used_percent) = raw
            .get("usedPercent")
            .or_else(|| raw.get("used_percent"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        else {
            continue;
        };

        let window_duration_mins = raw
            .get("windowDurationMins")
            .or_else(|| raw.get("window_duration_mins"))
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or(fallback_mins);

        let ty = kind_for_duration(window_duration_mins);

        let resets_at_ms = raw
            .get("resetsAt")
            .or_else(|| raw.get("resets_at"))
            .and_then(parse_timestamp_ms)
            .filter(|&ms| ms > 0);

        windows.push(QuotaWindow {
            id: id.to_string(),
            window_type: ty,
            label: label_for_kind(ty).to_string(),
            group: None,
            group_description: None,
            used_percent: clamp_quota_percent(used_percent),
            resets_at_ms,
            window_duration_mins: Some(window_duration_mins),
        });
    }

    if let Some(individual) = snapshot
        .get("individualLimit")
        .or_else(|| snapshot.get("individual_limit"))
        .and_then(Value::as_object)
        && let Some(remaining_pct) = individual
            .get("remainingPercent")
            .or_else(|| individual.get("remaining_percent"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
    {
        let resets_at_ms = individual
            .get("resetsAt")
            .or_else(|| individual.get("resets_at"))
            .and_then(parse_timestamp_ms)
            .filter(|&ms| ms > 0);

        windows.push(QuotaWindow {
            id: "individual".to_string(),
            window_type: QuotaWindowType::Monthly,
            label: "Monthly credit limit".to_string(),
            group: None,
            group_description: None,
            used_percent: clamp_quota_percent(100.0 - remaining_pct),
            resets_at_ms,
            window_duration_mins: None,
        });
    }

    sort_quota_windows(&mut windows);

    windows
}

pub fn normalize_codex_rate_limits(
    provider_id: ProviderId,
    response: Option<&Value>,
    account: Option<&Value>,
    checked_at_ms: u64,
    source: ProviderQuotaSource,
) -> ProviderQuotaSnapshot {
    let account_resp = account.and_then(Value::as_object);

    let account_obj = account_resp
        .and_then(|resp| resp.get("account"))
        .and_then(Value::as_object);

    let email = account_obj.and_then(|obj| extract_str_any(obj, &["email"]));

    let account_plan_type =
        account_obj.and_then(|obj| extract_str_any(obj, &["planType", "plan_type"]));

    if account_obj
        .and_then(|obj| extract_str_any(obj, &["type"]))
        .as_deref()
        == Some("apiKey")
    {
        return ProviderQuotaSnapshot::unavailable(
            provider_id,
            ProviderType::Codex,
            Some(source),
            account_plan_type,
            email,
            checked_at_ms,
            ProviderQuotaUnavailableReason::ApiKey,
        );
    }

    let requires_auth = account_resp
        .and_then(|resp| resp.get("requiresOpenaiAuth"))
        .and_then(Value::as_bool)
        == Some(true);

    if account_obj.is_none() && requires_auth {
        return ProviderQuotaSnapshot::unavailable(
            provider_id,
            ProviderType::Codex,
            Some(source),
            None,
            None,
            checked_at_ms,
            ProviderQuotaUnavailableReason::NotSignedIn,
        );
    }

    let resp_obj = response.and_then(Value::as_object);

    let main_snapshot = resp_obj
        .and_then(|obj| {
            obj.get("rateLimitsByLimitId")
                .and_then(Value::as_object)
                .and_then(|by_id| by_id.get("codex"))
                .or_else(|| obj.get("rateLimits"))
        })
        .and_then(Value::as_object);

    let plan_type = main_snapshot
        .and_then(|snap| extract_str_any(snap, &["planType", "plan_type"]))
        .or(account_plan_type);

    let Some(main) = main_snapshot else {
        let reason = if account_obj.is_none() {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else {
            ProviderQuotaUnavailableReason::ProbeFailed
        };

        return ProviderQuotaSnapshot::unavailable(
            provider_id,
            ProviderType::Codex,
            Some(source),
            plan_type,
            email,
            checked_at_ms,
            reason,
        );
    };

    let windows = codex_rate_limit_snapshot_to_windows(main, plan_type.as_deref());
    let extra_usage = normalize_codex_credits(main.get("credits").and_then(Value::as_object));

    let has_data = !windows.is_empty()
        || extra_usage
            .as_ref()
            .is_some_and(QuotaExtraUsage::is_enabled);

    ProviderQuotaSnapshot {
        provider_id,
        provider_type: ProviderType::Codex,
        status: if has_data {
            ProviderQuotaStatus::Ok
        } else {
            ProviderQuotaStatus::Unavailable
        },
        source: Some(source),
        plan_type,
        email,
        windows,
        extra_usage,
        checked_at_ms,
        updated_at_ms: has_data.then_some(checked_at_ms),
        unavailable_reason: (!has_data).then_some(ProviderQuotaUnavailableReason::ProbeFailed),
        error: None,
        retry_at_ms: None,
    }
}

pub struct NormalizedCodexLiveUpdate {
    pub windows: Vec<QuotaWindow>,
    pub extra_usage: Option<Option<QuotaExtraUsage>>,
    pub plan_type: Option<String>,
    pub ignored: bool,
}

pub fn normalize_codex_rate_limit_update(raw: &Value) -> NormalizedCodexLiveUpdate {
    let Some(obj) = raw.as_object() else {
        return NormalizedCodexLiveUpdate {
            windows: Vec::new(),
            extra_usage: None,
            plan_type: None,
            ignored: true,
        };
    };

    if let Some(limit_id) = extract_str_any(obj, &["limitId", "limit_id"])
        && limit_id != "codex"
    {
        return NormalizedCodexLiveUpdate {
            windows: Vec::new(),
            extra_usage: None,
            plan_type: None,
            ignored: true,
        };
    }

    let extra_usage = obj
        .get("credits")
        .map(|credits| normalize_codex_credits(credits.as_object()));

    NormalizedCodexLiveUpdate {
        windows: codex_rate_limit_snapshot_to_windows(obj, None),
        extra_usage,
        plan_type: extract_str_any(obj, &["planType", "plan_type"]),
        ignored: false,
    }
}

pub fn extract_codex_account_meta(account: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(acc) = account
        .and_then(Value::as_object)
        .and_then(|resp| resp.get("account"))
        .and_then(Value::as_object)
    else {
        return (None, None);
    };

    (
        extract_str_any(acc, &["planType", "plan_type"]),
        extract_str_any(acc, &["email"]),
    )
}
