//! Claude Code subscription quota probing (`get_usage`) and live `rate_limit_event` normalization.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use nmd_agent_backends::claude::send_ephemeral_control_request;
use nmd_agent_core::agent_client::ClaudeUsageProbeData;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::json_serde::{
    default_on_error, lenient_bool, lenient_opt_bool, lenient_opt_f64, lenient_opt_u32,
    lenient_timestamp_ms, lossy_vec, non_empty_trimmed, parse_value_ref,
};
use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use nmd_agent_core::provider_env::{resolve_provider_command, set_env_key};
use nmd_agent_core::stdio_transport::{StdioLineTransport, StdioTransportConfig};
use nmd_base::format::slugify_ascii;
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, QuotaWindow, QuotaWindowType,
    clamp_quota_percent, sort_quota_windows,
};
use nmd_storage::provider::ProviderConfig;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;

const SESSION_WINDOW_MINS: u32 = 5 * 60;
const WEEK_WINDOW_MINS: u32 = 7 * 24 * 60;
const OVERAGE_INCLUDED_EVENT_TYPE: &str = "seven_day_overage_included";
const SCOPED_WINDOW_PREFIX: &str = "seven_day_";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeScopedLimitNames {
    pub overage_included: Option<String>,
}

struct StandardWindowSpec {
    key: &'static str,
    ty: QuotaWindowType,
    label: &'static str,
    window_duration_mins: u32,
}

const STANDARD_WINDOWS: &[StandardWindowSpec] = &[
    StandardWindowSpec {
        key: "five_hour",
        ty: QuotaWindowType::Session,
        label: "Session",
        window_duration_mins: SESSION_WINDOW_MINS,
    },
    StandardWindowSpec {
        key: "seven_day",
        ty: QuotaWindowType::Weekly,
        label: "Weekly",
        window_duration_mins: WEEK_WINDOW_MINS,
    },
    StandardWindowSpec {
        key: "seven_day_opus",
        ty: QuotaWindowType::Weekly,
        label: "Weekly · Opus",
        window_duration_mins: WEEK_WINDOW_MINS,
    },
    StandardWindowSpec {
        key: "seven_day_sonnet",
        ty: QuotaWindowType::Weekly,
        label: "Weekly · Sonnet",
        window_duration_mins: WEEK_WINDOW_MINS,
    },
    StandardWindowSpec {
        key: "seven_day_oauth_apps",
        ty: QuotaWindowType::Weekly,
        label: "Weekly · OAuth",
        window_duration_mins: WEEK_WINDOW_MINS,
    },
];

fn standard_window_spec(key: &str) -> Option<&'static StandardWindowSpec> {
    STANDARD_WINDOWS.iter().find(|spec| spec.key == key)
}

fn scoped_window_id(display_name: &str) -> String {
    let trimmed = slugify_ascii(display_name, '_');

    if trimmed.is_empty() {
        format!("{SCOPED_WINDOW_PREFIX}scoped")
    } else {
        format!("{SCOPED_WINDOW_PREFIX}{trimmed}")
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawClaudeAccount {
    #[serde(deserialize_with = "non_empty_trimmed")]
    email: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    organization: Option<String>,
    #[serde(alias = "token_source", deserialize_with = "non_empty_trimmed")]
    token_source: Option<String>,
    #[serde(alias = "subscription_type", deserialize_with = "non_empty_trimmed")]
    subscription_type: Option<String>,
    #[serde(alias = "api_key_source", deserialize_with = "non_empty_trimmed")]
    api_key_source: Option<String>,
    #[serde(alias = "api_provider", deserialize_with = "non_empty_trimmed")]
    api_provider: Option<String>,
}

impl RawClaudeAccount {
    fn has_identity(&self) -> bool {
        // Claude CLI reports `tokenSource: "none"` when logged out; ignore `"none"`.
        let has_token_source = self
            .token_source
            .as_deref()
            .is_some_and(|val| !val.eq_ignore_ascii_case("none"));

        has_token_source
            || self.email.is_some()
            || self.organization.is_some()
            || self.subscription_type.is_some()
            || self.api_key_source.is_some()
            || self
                .api_provider
                .as_deref()
                .is_some_and(|val| !val.eq_ignore_ascii_case("firstParty"))
    }

    fn is_api_key_or_third_party(&self) -> bool {
        self.api_key_source.is_some()
            || self
                .api_provider
                .as_deref()
                .is_some_and(|provider| provider != "firstParty")
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawSpendMoney {
    #[serde(deserialize_with = "lenient_opt_f64")]
    amount_minor: Option<f64>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    currency: Option<String>,
    #[serde(deserialize_with = "lenient_opt_u32")]
    exponent: Option<u32>,
}

impl RawSpendMoney {
    fn parse(self) -> Option<(f64, String, u32)> {
        let amount_minor = self.amount_minor.filter(|&v| v >= 0.0)?;
        let currency = self.currency?;
        let exponent = self.exponent?;
        Some((amount_minor, currency.to_ascii_uppercase(), exponent))
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawSpend {
    #[serde(deserialize_with = "lenient_opt_bool")]
    enabled: Option<bool>,
    #[serde(deserialize_with = "default_on_error")]
    used: Option<RawSpendMoney>,
    #[serde(deserialize_with = "default_on_error")]
    limit: Option<RawSpendMoney>,
}

impl RawSpend {
    fn into_extra_usage(self) -> Option<QuotaExtraUsage> {
        let enabled = self.enabled?;
        let used = self.used.and_then(RawSpendMoney::parse)?;
        let limit = self.limit.and_then(RawSpendMoney::parse)?;
        let used_scale = 10_f64.powi(used.2 as i32);
        let limit_scale = 10_f64.powi(limit.2 as i32);
        let spent = ((used.0 / used_scale) * 100.0).round() / 100.0;
        let limit_val = ((limit.0 / limit_scale) * 100.0).round() / 100.0;

        let spent_percent = if used.1 == limit.1 && used.2 == limit.2 {
            percent_from_ratio(Some(used.0), Some(limit.0))
        } else {
            percent_from_ratio(Some(spent), Some(limit_val))
        };

        Some(QuotaExtraUsage::Currency {
            enabled,
            currency_code: if used.1.is_empty() {
                "USD".to_string()
            } else {
                used.1
            },
            spent: Some(spent),
            limit: Some(limit_val),
            spent_percent,
            balance: None,
            disabled_reason: None,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawExtraUsage {
    #[serde(deserialize_with = "lenient_bool")]
    is_enabled: bool,
    #[serde(deserialize_with = "non_empty_trimmed")]
    currency: Option<String>,
    #[serde(deserialize_with = "lenient_opt_f64")]
    used_credits: Option<f64>,
    #[serde(deserialize_with = "lenient_opt_f64")]
    monthly_limit: Option<f64>,
    #[serde(deserialize_with = "lenient_opt_f64")]
    utilization: Option<f64>,
}

impl RawExtraUsage {
    fn into_extra_usage(self) -> QuotaExtraUsage {
        let currency_code = self
            .currency
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_else(|| "USD".to_string());

        // Claude OAuth usage endpoint reports extra_usage amounts in minor units (cents).
        let spent = self.used_credits.map(|v| (v.round() / 100.0).max(0.0));
        let limit = self.monthly_limit.map(|v| (v.round() / 100.0).max(0.0));
        let ratio_percent = percent_from_ratio(self.used_credits, self.monthly_limit);
        let fallback_utilization = self
            .utilization
            .filter(|&v| v >= 0.0)
            .map(clamp_quota_percent);

        QuotaExtraUsage::Currency {
            enabled: self.is_enabled,
            currency_code,
            spent,
            limit,
            spent_percent: ratio_percent.or(fallback_utilization),
            balance: None,
            disabled_reason: None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawClaudeWindow {
    #[serde(alias = "displayName", deserialize_with = "non_empty_trimmed")]
    display_name: Option<String>,
    #[serde(deserialize_with = "lenient_opt_f64")]
    utilization: Option<f64>,
    #[serde(deserialize_with = "lenient_timestamp_ms")]
    resets_at: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawClaudeRateLimits {
    #[serde(deserialize_with = "default_on_error")]
    five_hour: Option<RawClaudeWindow>,
    #[serde(deserialize_with = "default_on_error")]
    seven_day: Option<RawClaudeWindow>,
    #[serde(deserialize_with = "default_on_error")]
    seven_day_opus: Option<RawClaudeWindow>,
    #[serde(deserialize_with = "default_on_error")]
    seven_day_sonnet: Option<RawClaudeWindow>,
    #[serde(deserialize_with = "default_on_error")]
    seven_day_oauth_apps: Option<RawClaudeWindow>,
    #[serde(deserialize_with = "lossy_vec")]
    model_scoped: Vec<RawClaudeWindow>,
    #[serde(deserialize_with = "default_on_error")]
    spend: Option<RawSpend>,
    #[serde(deserialize_with = "default_on_error")]
    extra_usage: Option<RawExtraUsage>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawClaudeUsageResponse {
    #[serde(alias = "subscriptionType", deserialize_with = "non_empty_trimmed")]
    subscription_type: Option<String>,
    #[serde(deserialize_with = "lenient_bool")]
    rate_limits_available: bool,
    #[serde(deserialize_with = "default_on_error")]
    rate_limits: Option<RawClaudeRateLimits>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawClaudeRateLimitEvent {
    #[serde(alias = "rate_limit_type", deserialize_with = "non_empty_trimmed")]
    rate_limit_type: Option<String>,
    #[serde(deserialize_with = "lenient_opt_f64")]
    utilization: Option<f64>,
    #[serde(alias = "resets_at", deserialize_with = "lenient_timestamp_ms")]
    resets_at: Option<u64>,
}

fn percent_from_ratio(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    let used = used?;
    let limit = limit?;
    if !used.is_finite() || !limit.is_finite() || used < 0.0 || limit <= 0.0 {
        return None;
    }
    Some(clamp_quota_percent((used / limit) * 100.0))
}

pub fn normalize_claude_usage_response(
    provider_id: ProviderId,
    response: Option<&Value>,
    account: Option<&Value>,
    checked_at_ms: u64,
    source: ProviderQuotaSource,
) -> (ProviderQuotaSnapshot, ClaudeScopedLimitNames) {
    let account_parsed = account.and_then(parse_value_ref::<RawClaudeAccount>);
    let response_parsed = response.and_then(parse_value_ref::<RawClaudeUsageResponse>);
    let has_identity = account_parsed
        .as_ref()
        .is_some_and(RawClaudeAccount::has_identity);
    let is_api_key = account_parsed
        .as_ref()
        .is_some_and(RawClaudeAccount::is_api_key_or_third_party);

    let plan_type = response_parsed
        .as_ref()
        .and_then(|resp| resp.subscription_type.clone())
        .or_else(|| {
            account_parsed
                .as_ref()
                .and_then(|acc| acc.subscription_type.clone())
        });

    let email = account_parsed.and_then(|acc| acc.email);

    let Some(resp) = response_parsed else {
        let reason = if !has_identity {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else if is_api_key {
            ProviderQuotaUnavailableReason::ApiKey
        } else {
            ProviderQuotaUnavailableReason::ProbeFailed
        };

        return (
            ProviderQuotaSnapshot::unavailable(
                provider_id,
                ProviderType::Claude,
                Some(source),
                plan_type,
                email,
                checked_at_ms,
                reason,
            ),
            ClaudeScopedLimitNames::default(),
        );
    };

    let rate_limits_available = resp.rate_limits_available;

    let Some(rate_limits) = resp.rate_limits.filter(|_| rate_limits_available) else {
        let reason = if !has_identity && plan_type.is_none() {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else if is_api_key || plan_type.is_none() {
            ProviderQuotaUnavailableReason::ApiKey
        } else if rate_limits_available {
            ProviderQuotaUnavailableReason::ProbeFailed
        } else {
            ProviderQuotaUnavailableReason::Unsupported
        };

        return (
            ProviderQuotaSnapshot::unavailable(
                provider_id,
                ProviderType::Claude,
                Some(source),
                plan_type,
                email,
                checked_at_ms,
                reason,
            ),
            ClaudeScopedLimitNames::default(),
        );
    };

    let mut windows = Vec::new();

    let standard_entries = [
        (&STANDARD_WINDOWS[0], rate_limits.five_hour),
        (&STANDARD_WINDOWS[1], rate_limits.seven_day),
        (&STANDARD_WINDOWS[2], rate_limits.seven_day_opus),
        (&STANDARD_WINDOWS[3], rate_limits.seven_day_sonnet),
        (&STANDARD_WINDOWS[4], rate_limits.seven_day_oauth_apps),
    ];

    for (spec, raw_window) in standard_entries {
        let Some(raw) = raw_window else {
            continue;
        };
        let Some(utilization) = raw.utilization else {
            continue;
        };

        windows.push(QuotaWindow {
            id: spec.key.to_string(),
            window_type: spec.ty,
            label: spec.label.to_string(),
            label_i18n_key: None,
            group: None,
            group_description: None,
            used_percent: clamp_quota_percent(utilization),
            resets_at_ms: raw.resets_at.filter(|&ms| ms > 0),
            window_duration_mins: Some(spec.window_duration_mins),
        });
    }

    let mut overage_included: Option<String> = None;

    for entry in rate_limits.model_scoped {
        let Some(display_name) = entry.display_name else {
            continue;
        };
        let Some(utilization) = entry.utilization else {
            continue;
        };

        let id = scoped_window_id(&display_name);

        if windows.iter().any(|existing| existing.id == id) {
            if overage_included.is_none() {
                overage_included = Some(display_name);
            }
            continue;
        }

        windows.push(QuotaWindow {
            id,
            window_type: QuotaWindowType::Weekly,
            label: format!("Weekly · {display_name}"),
            label_i18n_key: None,
            group: None,
            group_description: None,
            used_percent: clamp_quota_percent(utilization),
            resets_at_ms: entry.resets_at.filter(|&ms| ms > 0),
            window_duration_mins: Some(WEEK_WINDOW_MINS),
        });

        if overage_included.is_none() {
            overage_included = Some(display_name);
        }
    }

    let extra_usage = rate_limits
        .spend
        .and_then(RawSpend::into_extra_usage)
        .or_else(|| rate_limits.extra_usage.map(RawExtraUsage::into_extra_usage));
    sort_quota_windows(&mut windows);
    let has_data = !windows.is_empty()
        || extra_usage
            .as_ref()
            .is_some_and(QuotaExtraUsage::is_enabled);

    let snapshot = ProviderQuotaSnapshot {
        provider_id,
        provider_type: ProviderType::Claude,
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
    };

    (snapshot, ClaudeScopedLimitNames { overage_included })
}

/// Normalizes a live `rate_limit_event` emitted by Claude Code mid-turn.
///
/// Unlike `get_usage` (0–100 + ISO timestamp), live events report `utilization` on a 0–1 scale
/// and `resetsAt` in Unix epoch seconds.
pub fn normalize_claude_rate_limit_event(
    info: &Value,
    scoped_names: &ClaudeScopedLimitNames,
) -> Vec<QuotaWindow> {
    let Some(event) = parse_value_ref::<RawClaudeRateLimitEvent>(info) else {
        return Vec::new();
    };
    let (Some(limit_type), Some(utilization)) = (event.rate_limit_type, event.utilization) else {
        return Vec::new();
    };

    let used_percent = clamp_quota_percent(utilization * 100.0);
    let resets_at_ms = event.resets_at.filter(|&ms| ms > 0);

    if let Some(spec) = standard_window_spec(&limit_type) {
        return vec![QuotaWindow {
            id: limit_type,
            window_type: spec.ty,
            label: spec.label.to_string(),
            label_i18n_key: None,
            group: None,
            group_description: None,
            used_percent,
            resets_at_ms,
            window_duration_mins: Some(spec.window_duration_mins),
        }];
    }
    if limit_type == OVERAGE_INCLUDED_EVENT_TYPE
        && let Some(display_name) = scoped_names.overage_included.as_deref()
    {
        return vec![QuotaWindow {
            id: scoped_window_id(display_name),
            window_type: QuotaWindowType::Weekly,
            label: format!("Weekly · {display_name}"),
            label_i18n_key: None,
            group: None,
            group_description: None,
            used_percent,
            resets_at_ms,
            window_duration_mins: Some(WEEK_WINDOW_MINS),
        }];
    }

    Vec::new()
}

/// Probes Claude Code subscription usage using an ephemeral headless CLI process that disables
/// hooks, MCP servers, and IDE auto-connect, then sends `initialize` and `get_usage`.
pub async fn probe_claude_usage_standalone(
    provider: &ProviderConfig,
    mut env: BTreeMap<String, String>,
    unset_env: Vec<String>,
    cwd: PathBuf,
    timeout_duration: Duration,
) -> Result<Option<ClaudeUsageProbeData>, ChatError> {
    if provider.ty() != ProviderType::Claude {
        return Ok(None);
    }

    let (command_name, driver_args) = resolve_provider_command(&provider.options);

    let Some(resolved) = LoginShellEnv::resolve_executable(&command_name, &env) else {
        return Ok(None);
    };

    set_env_key(&mut env, "ENABLE_CLAUDEAI_MCP_SERVERS", "false");
    set_env_key(&mut env, "CLAUDE_CODE_AUTO_CONNECT_IDE", "0");
    set_env_key(&mut env, "CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL", "1");
    set_env_key(&mut env, "CLAUDE_CODE_STARTUP_FAILURE_RESULTS", "1");

    let mut cli_args = vec![
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--no-session-persistence".to_string(),
        "--settings".to_string(),
        r#"{"disableAllHooks":true}"#.to_string(),
        "--strict-mcp-config".to_string(),
    ];

    let extra_args = if driver_args
        .first()
        .is_some_and(|arg| arg == "--allow-dangerously-skip-permissions")
    {
        &driver_args[1..]
    } else {
        &driver_args
    };

    for extra in extra_args {
        if !extra.trim().is_empty() {
            cli_args.push(extra.clone());
        }
    }

    let spec = ProcessLaunchSpec::prepare_cli(
        &resolved.to_string_lossy(),
        cli_args,
        env,
        Some(cwd),
        unset_env,
        None,
    );

    let (process, stdin, stdout) = ManagedProcess::spawn(&spec)?;
    let (transport, mut incoming_rx) =
        StdioLineTransport::start(stdout, stdin, StdioTransportConfig::default());

    let probe_fut = async {
        let init_resp = send_ephemeral_control_request(
            &transport,
            &mut incoming_rx,
            "quota_init",
            json!({ "subtype": "initialize" }),
        )
        .await?;
        let account = init_resp.get("account").cloned();
        let has_identity = account
            .as_ref()
            .and_then(parse_value_ref::<RawClaudeAccount>)
            .is_some_and(|acc| acc.has_identity());

        if !has_identity {
            return Ok(ClaudeUsageProbeData {
                response: None,
                account,
            });
        }

        let usage_resp = send_ephemeral_control_request(
            &transport,
            &mut incoming_rx,
            "quota_usage",
            json!({
                "subtype": "get_usage",
                "skip_behaviors": true,
            }),
        )
        .await?;

        Ok::<ClaudeUsageProbeData, ChatError>(ClaudeUsageProbeData {
            response: Some(usage_resp),
            account,
        })
    };
    let result = timeout(timeout_duration, probe_fut).await;

    transport.close().await;
    process.terminate(DEFAULT_TERMINATE_GRACE).await;

    match result {
        Ok(Ok(data)) => Ok(Some(data)),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(ChatError::internal(
            "Timed out while probing Claude Code usage",
        )),
    }
}

pub fn extract_claude_account_meta(account: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(acc) = account.and_then(parse_value_ref::<RawClaudeAccount>) else {
        return (None, None);
    };

    (acc.subscription_type, acc.email)
}
