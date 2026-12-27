//! Codex subscription quota normalization (`account/rateLimits/read` and `account/rateLimits/updated`).

use nmd_agent_core::json_serde::{
    default_on_error, lenient_bool, lenient_opt_f64, lenient_opt_u32, lenient_timestamp_ms,
    non_empty_trimmed, parse_map_ref, parse_value_ref,
};
use nmd_base::id::ProviderId;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, QuotaWindow, QuotaWindowType,
    clamp_quota_percent, sort_quota_windows,
};
use serde::Deserialize;
use serde::de::Deserializer;
use serde_json::{Map, Value};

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

fn present_credits<'de, D>(deserializer: D) -> Result<Option<Option<RawCodexCredits>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(default_on_error(deserializer)?))
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawCodexCredits {
    #[serde(deserialize_with = "lenient_opt_f64")]
    balance: Option<f64>,
    #[serde(deserialize_with = "lenient_bool")]
    has_credits: bool,
    #[serde(deserialize_with = "lenient_bool")]
    unlimited: bool,
}

impl RawCodexCredits {
    fn into_extra_usage(self) -> Option<QuotaExtraUsage> {
        let enabled = self.has_credits || self.unlimited;

        if !enabled && self.balance.is_none() {
            return None;
        }

        Some(QuotaExtraUsage::Credits {
            enabled,
            balance: self.balance,
            unlimited: self.unlimited,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawCodexWindow {
    #[serde(alias = "used_percent", deserialize_with = "lenient_opt_f64")]
    used_percent: Option<f64>,
    #[serde(alias = "window_duration_mins", deserialize_with = "lenient_opt_u32")]
    window_duration_mins: Option<u32>,
    #[serde(alias = "resets_at", deserialize_with = "lenient_timestamp_ms")]
    resets_at: Option<u64>,
}

impl RawCodexWindow {
    fn into_quota_window(self, id: &str, fallback_mins: u32) -> Option<QuotaWindow> {
        let used_percent = self.used_percent?;
        let window_duration_mins = self
            .window_duration_mins
            .filter(|&v| v > 0)
            .unwrap_or(fallback_mins);
        let ty = kind_for_duration(window_duration_mins);

        Some(QuotaWindow {
            id: id.to_string(),
            window_type: ty,
            label: label_for_kind(ty).to_string(),
            label_i18n_key: None,
            group: None,
            group_description: None,
            used_percent: clamp_quota_percent(used_percent),
            resets_at_ms: self.resets_at.filter(|&ms| ms > 0),
            window_duration_mins: Some(window_duration_mins),
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawCodexIndividualLimit {
    #[serde(alias = "remaining_percent", deserialize_with = "lenient_opt_f64")]
    remaining_percent: Option<f64>,
    #[serde(alias = "resets_at", deserialize_with = "lenient_timestamp_ms")]
    resets_at: Option<u64>,
}

impl RawCodexIndividualLimit {
    fn into_quota_window(self) -> Option<QuotaWindow> {
        let remaining_pct = self.remaining_percent?;

        Some(QuotaWindow {
            id: "individual".to_string(),
            window_type: QuotaWindowType::Monthly,
            label: "Monthly credit limit".to_string(),
            label_i18n_key: None,
            group: None,
            group_description: None,
            used_percent: clamp_quota_percent(100.0 - remaining_pct),
            resets_at_ms: self.resets_at.filter(|&ms| ms > 0),
            window_duration_mins: None,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawCodexRateLimitSnapshot {
    #[serde(alias = "limit_id", deserialize_with = "non_empty_trimmed")]
    limit_id: Option<String>,
    #[serde(alias = "plan_type", deserialize_with = "non_empty_trimmed")]
    plan_type: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    primary: Option<RawCodexWindow>,
    #[serde(deserialize_with = "default_on_error")]
    secondary: Option<RawCodexWindow>,
    #[serde(alias = "individual_limit", deserialize_with = "default_on_error")]
    individual_limit: Option<RawCodexIndividualLimit>,
    #[serde(deserialize_with = "present_credits")]
    credits: Option<Option<RawCodexCredits>>,
}

impl RawCodexRateLimitSnapshot {
    fn is_non_codex_limit(&self) -> bool {
        self.limit_id.as_deref().is_some_and(|id| id != "codex")
    }

    fn into_windows(self, fallback_plan_type: Option<&str>) -> Vec<QuotaWindow> {
        if self.is_non_codex_limit() {
            return Vec::new();
        }

        let effective_plan = self
            .plan_type
            .as_deref()
            .or(fallback_plan_type)
            .unwrap_or_default()
            .to_ascii_lowercase();

        let primary_fallback = if effective_plan == "free" || effective_plan == "go" {
            MONTH_WINDOW_MINS
        } else {
            SESSION_WINDOW_MINS
        };

        let mut windows = Vec::new();

        if let Some(window) = self
            .primary
            .and_then(|raw| raw.into_quota_window("primary", primary_fallback))
        {
            windows.push(window);
        }

        if let Some(window) = self
            .secondary
            .and_then(|raw| raw.into_quota_window("secondary", WEEK_WINDOW_MINS))
        {
            windows.push(window);
        }

        if let Some(window) = self
            .individual_limit
            .and_then(RawCodexIndividualLimit::into_quota_window)
        {
            windows.push(window);
        }

        sort_quota_windows(&mut windows);

        windows
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawCodexByLimitId {
    #[serde(deserialize_with = "default_on_error")]
    codex: Option<RawCodexRateLimitSnapshot>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawCodexRateLimitsResponse {
    #[serde(deserialize_with = "default_on_error")]
    rate_limits_by_limit_id: Option<RawCodexByLimitId>,
    #[serde(deserialize_with = "default_on_error")]
    rate_limits: Option<RawCodexRateLimitSnapshot>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawCodexAccount {
    #[serde(rename = "type", deserialize_with = "non_empty_trimmed")]
    account_type: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    email: Option<String>,
    #[serde(alias = "plan_type", deserialize_with = "non_empty_trimmed")]
    plan_type: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawCodexAccountResponse {
    #[serde(deserialize_with = "default_on_error")]
    account: Option<RawCodexAccount>,
    #[serde(deserialize_with = "lenient_bool")]
    requires_openai_auth: bool,
}

/// Converts a Codex rate-limit snapshot JSON object into normalized quota windows.
///
/// Model-specific snapshots (where `limitId` is set to something other than `"codex"`) are
/// ignored so they do not overwrite the main subscription quotas.
pub fn codex_rate_limit_snapshot_to_windows(
    snapshot: &Map<String, Value>,
    fallback_plan_type: Option<&str>,
) -> Vec<QuotaWindow> {
    parse_map_ref::<RawCodexRateLimitSnapshot>(snapshot)
        .map(|raw| raw.into_windows(fallback_plan_type))
        .unwrap_or_default()
}

pub fn normalize_codex_rate_limits(
    provider_id: ProviderId,
    response: Option<&Value>,
    account: Option<&Value>,
    checked_at_ms: u64,
    source: ProviderQuotaSource,
) -> ProviderQuotaSnapshot {
    let account_resp = account.and_then(parse_value_ref::<RawCodexAccountResponse>);
    let requires_auth = account_resp
        .as_ref()
        .is_some_and(|resp| resp.requires_openai_auth);
    let account_info = account_resp.and_then(|resp| resp.account);
    let has_account = account_info.is_some();
    let is_api_key = account_info
        .as_ref()
        .and_then(|acc| acc.account_type.as_deref())
        == Some("apiKey");
    let email = account_info.as_ref().and_then(|acc| acc.email.clone());
    let account_plan_type = account_info.and_then(|acc| acc.plan_type);

    if is_api_key {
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

    if !has_account && requires_auth {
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

    let main_snapshot = response
        .and_then(parse_value_ref::<RawCodexRateLimitsResponse>)
        .and_then(|resp| {
            resp.rate_limits_by_limit_id
                .and_then(|by_id| by_id.codex)
                .or(resp.rate_limits)
        });

    let Some(mut main) = main_snapshot else {
        let reason = if !has_account {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else {
            ProviderQuotaUnavailableReason::ProbeFailed
        };

        return ProviderQuotaSnapshot::unavailable(
            provider_id,
            ProviderType::Codex,
            Some(source),
            account_plan_type,
            email,
            checked_at_ms,
            reason,
        );
    };

    let plan_type = main.plan_type.clone().or(account_plan_type);

    let extra_usage = main
        .credits
        .take()
        .flatten()
        .and_then(RawCodexCredits::into_extra_usage);

    let windows = main.into_windows(plan_type.as_deref());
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

impl NormalizedCodexLiveUpdate {
    fn ignored() -> Self {
        Self {
            windows: Vec::new(),
            extra_usage: None,
            plan_type: None,
            ignored: true,
        }
    }
}

pub fn normalize_codex_rate_limit_update(raw: &Value) -> NormalizedCodexLiveUpdate {
    let Some(mut snap) = parse_value_ref::<RawCodexRateLimitSnapshot>(raw) else {
        return NormalizedCodexLiveUpdate::ignored();
    };

    if snap.is_non_codex_limit() {
        return NormalizedCodexLiveUpdate::ignored();
    }

    let plan_type = snap.plan_type.clone();
    let extra_usage = snap
        .credits
        .take()
        .map(|credits| credits.and_then(RawCodexCredits::into_extra_usage));

    NormalizedCodexLiveUpdate {
        windows: snap.into_windows(None),
        extra_usage,
        plan_type,
        ignored: false,
    }
}

pub fn extract_codex_account_meta(account: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(acc) = account
        .and_then(parse_value_ref::<RawCodexAccountResponse>)
        .and_then(|resp| resp.account)
    else {
        return (None, None);
    };

    (acc.plan_type, acc.email)
}
