//! Codex subscription quota probing (`account/rateLimits/read`) and live telemetry normalization.

use std::sync::Arc;

use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    HarnessConfigOps, HarnessQuota, NormalizedQuotaUpdate, QuotaProbeContext, QuotaProbeOutcome,
};
use nmd_agent_core::json_serde::{
    default_on_error, lenient_bool, lenient_opt_f64, lenient_opt_u32, lenient_timestamp_ms,
    non_empty_trimmed, parse_value_ref,
};
use nmd_base::FieldPatch;
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::HarnessType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, QuotaWindow, QuotaWindowType,
};
use serde::Deserialize;
use serde::de::Deserializer;
use serde_json::Value;

use super::config::CodexConfigOps;
use super::pool::{CodexPoolKey, CodexProcessPool};
use crate::shared::quota_helpers::{
    clamp_used_percent, finalize_quota_windows, not_installed_quota_snapshot,
};

const SESSION_WINDOW_MINS: u32 = 5 * 60;
const WEEK_WINDOW_MINS: u32 = 7 * 24 * 60;
const MONTH_WINDOW_MINS: u32 = 30 * 24 * 60;

pub(crate) struct CodexQuota {
    pool: Arc<CodexProcessPool>,
}

impl CodexQuota {
    pub(crate) fn new(pool: Arc<CodexProcessPool>) -> Self {
        Self { pool }
    }
}

impl HarnessQuota for CodexQuota {
    fn probe<'a>(
        &'a self,
        ctx: QuotaProbeContext<'a>,
    ) -> BoxFuture<'a, Result<QuotaProbeOutcome, ChatError>> {
        Box::pin(async move {
            let opts = &ctx.provider.options;
            let launch = CodexConfigOps.build_launch_spec(opts);

            if LoginShellEnv::resolve_executable(&launch.command, &ctx.env.env).is_none() {
                return Ok(QuotaProbeOutcome {
                    snapshot: not_installed_quota_snapshot(
                        ctx.provider.id.clone(),
                        HarnessType::Codex,
                        ctx.checked_at_ms,
                    ),
                });
            }

            let key = CodexPoolKey {
                provider_id: ctx.provider.id.clone(),
                binary_path: opts.command.clone(),
                home_path: opts.config_dir.clone(),
                allow_bypass_permissions: true,
                extra_args: opts.args.clone(),
                env_overrides: ctx.env.env_overrides.clone(),
                unset_env: ctx.env.unset_env.clone(),
                debug_log: opts.debug_log,
            };

            let (rate_limits, account) = self
                .pool
                .read_rate_limits(key, ctx.env.debug_log_path.clone(), ctx.timeout)
                .await?;

            let snapshot = normalize_codex_rate_limits(
                ctx.provider.id.clone(),
                rate_limits.as_ref(),
                account.as_ref(),
                ctx.checked_at_ms,
                ProviderQuotaSource::Rpc,
            );

            Ok(QuotaProbeOutcome { snapshot })
        })
    }
}

fn kind_for_duration(mins: u32) -> QuotaWindowType {
    if mins >= MONTH_WINDOW_MINS {
        QuotaWindowType::Monthly
    } else if mins >= WEEK_WINDOW_MINS {
        QuotaWindowType::Weekly
    } else {
        QuotaWindowType::Session
    }
}

fn label_and_i18n_for_kind(ty: QuotaWindowType) -> (&'static str, Option<&'static str>) {
    match ty {
        QuotaWindowType::Session => ("Session", Some("quota.window_session")),
        QuotaWindowType::Weekly => ("Weekly", Some("quota.window_weekly")),
        QuotaWindowType::Monthly => ("Monthly", Some("quota.window_monthly")),
        QuotaWindowType::Other => ("Usage", None),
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
            .filter(|&val| val > 0)
            .unwrap_or(fallback_mins);
        let ty = kind_for_duration(window_duration_mins);
        let (label, label_i18n_key) = label_and_i18n_for_kind(ty);

        Some(QuotaWindow {
            id: id.to_string(),
            window_type: ty,
            label: label.to_string(),
            label_i18n_key: label_i18n_key.map(str::to_string),
            group: None,
            group_description: None,
            used_percent: clamp_used_percent(used_percent),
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
            label_i18n_key: Some("quota.window_monthly_credits".to_string()),
            group: None,
            group_description: None,
            used_percent: clamp_used_percent(100.0 - remaining_pct),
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

        finalize_quota_windows(&mut windows);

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

pub(crate) fn normalize_codex_rate_limits(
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
            HarnessType::Codex,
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
            HarnessType::Codex,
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
            HarnessType::Codex,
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
        provider_type: HarnessType::Codex,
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

/// Normalizes a live `account/rateLimits/updated` notification payload into a unified quota update.
/// Returns `None` for non-codex model-scoped limits or malformed payloads.
pub(crate) fn normalize_codex_live_quota_update(
    raw: &Value,
    account: Option<&Value>,
) -> Option<NormalizedQuotaUpdate> {
    let mut snap = parse_value_ref::<RawCodexRateLimitSnapshot>(raw)?;

    if snap.is_non_codex_limit() {
        return None;
    }

    let (account_plan, email) = account
        .and_then(parse_value_ref::<RawCodexAccountResponse>)
        .and_then(|resp| resp.account)
        .map(|acc| (acc.plan_type, acc.email))
        .unwrap_or((None, None));

    let plan_type = snap.plan_type.clone().or(account_plan);

    let extra_usage = match snap.credits.take() {
        None => FieldPatch::Unchanged,
        Some(credits) => match credits.and_then(RawCodexCredits::into_extra_usage) {
            Some(usage) => FieldPatch::Set(usage),
            None => FieldPatch::Clear,
        },
    };

    let windows = snap.into_windows(plan_type.as_deref());

    Some(NormalizedQuotaUpdate {
        harness_type: HarnessType::Codex,
        windows,
        extra_usage,
        plan_type,
        email,
        require_display_data: true,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn codex_normalization_filters_model_limits_and_classifies_accounts() {
        let account = json!({
            "account": {
                "type": "chatgpt",
                "email": "bob@example.com",
                "planType": "pro"
            },
            "requiresOpenaiAuth": false
        });

        let response = json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "planType": "pro",
                    "primary": { "usedPercent": 35.0, "windowDurationMins": 300, "resetsAt": 1_750_005_000 },
                    "secondary": { "usedPercent": 80.0, "windowDurationMins": 10080, "resetsAt": 1_750_500_000 },
                    "credits": { "hasCredits": true, "unlimited": false, "balance": "1,250.5" }
                }
            }
        });

        let snap = normalize_codex_rate_limits(
            ProviderId::from("codex"),
            Some(&response),
            Some(&account),
            1_750_000_000_000,
            ProviderQuotaSource::Rpc,
        );

        assert_eq!(snap.status, ProviderQuotaStatus::Ok);
        assert_eq!(snap.plan_type.as_deref(), Some("pro"));
        assert_eq!(snap.email.as_deref(), Some("bob@example.com"));
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].window_type, QuotaWindowType::Session);
        assert_eq!(snap.windows[1].window_type, QuotaWindowType::Weekly);
        assert_eq!(
            snap.extra_usage,
            Some(QuotaExtraUsage::Credits {
                enabled: true,
                balance: Some(1250.5),
                unlimited: false,
            })
        );

        assert!(
            normalize_codex_live_quota_update(
                &json!({
                    "limitId": "o3-mini",
                    "primary": { "usedPercent": 99.0 }
                }),
                None,
            )
            .is_none()
        );

        let api_key = normalize_codex_rate_limits(
            ProviderId::from("codex"),
            None,
            Some(&json!({ "account": { "type": "apiKey" } })),
            1_000,
            ProviderQuotaSource::Rpc,
        );

        assert_eq!(
            api_key.unavailable_reason,
            Some(ProviderQuotaUnavailableReason::ApiKey)
        );
    }
}
