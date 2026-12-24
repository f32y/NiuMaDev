//! Claude Code subscription quota probing (`get_usage`) and live `rate_limit_event` normalization.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, QuotaWindow, QuotaWindowType,
    clamp_quota_percent, sort_quota_windows,
};
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;

use crate::agent_client::ClaudeUsageProbeData;
use crate::error::ChatError;
use crate::external_sessions::paths::parse_timestamp_ms;
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use crate::provider_ops::set_env_key;
use crate::stdio_transport::{StdioIncoming, StdioLineTransport, StdioTransportConfig};
use crate::utils::extract_str_any;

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
    let mut token = String::with_capacity(display_name.len());
    let mut prev_sep = true;

    for ch in display_name.chars() {
        if ch.is_ascii_alphanumeric() {
            token.push(ch.to_ascii_lowercase());

            prev_sep = false;
        } else if !prev_sep {
            token.push('_');

            prev_sep = true;
        }
    }

    let trimmed = token.trim_matches('_');

    if trimmed.is_empty() {
        format!("{SCOPED_WINDOW_PREFIX}scoped")
    } else {
        format!("{SCOPED_WINDOW_PREFIX}{trimmed}")
    }
}

fn has_claude_account_identity(account: Option<&Map<String, Value>>) -> bool {
    let Some(obj) = account else {
        return false;
    };

    // Note: Claude CLI reports `tokenSource: "none"` when logged out; ignore `"none"`.
    let has_token_source = extract_str_any(obj, &["tokenSource", "token_source"])
        .is_some_and(|val| !val.eq_ignore_ascii_case("none"));

    has_token_source
        || extract_str_any(obj, &["email"]).is_some()
        || extract_str_any(obj, &["organization"]).is_some()
        || extract_str_any(obj, &["subscriptionType", "subscription_type"]).is_some()
        || extract_str_any(obj, &["apiKeySource", "api_key_source"]).is_some()
        || extract_str_any(obj, &["apiProvider", "api_provider"])
            .is_some_and(|val| !val.eq_ignore_ascii_case("firstParty"))
}

fn is_claude_api_key_or_third_party(account: Option<&Map<String, Value>>) -> bool {
    let Some(obj) = account else {
        return false;
    };

    if extract_str_any(obj, &["apiKeySource", "api_key_source"]).is_some() {
        return true;
    }

    extract_str_any(obj, &["apiProvider", "api_provider"])
        .is_some_and(|provider| provider != "firstParty")
}

fn percent_from_ratio(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    let used = used?;
    let limit = limit?;

    if !used.is_finite() || !limit.is_finite() || used < 0.0 || limit <= 0.0 {
        return None;
    }

    Some(clamp_quota_percent((used / limit) * 100.0))
}

fn parse_spend_money(value: &Value) -> Option<(f64, String, u32)> {
    let obj = value.as_object()?;
    let amount_minor = obj.get("amount_minor")?.as_f64()?;

    if !amount_minor.is_finite() || amount_minor < 0.0 {
        return None;
    }

    let currency = extract_str_any(obj, &["currency"])?;
    let exponent = obj.get("exponent")?.as_u64()?;
    let exponent = u32::try_from(exponent).ok()?;

    Some((amount_minor, currency.to_ascii_uppercase(), exponent))
}

fn extract_claude_extra_usage(rate_limits: &Map<String, Value>) -> Option<QuotaExtraUsage> {
    if let Some(spend) = rate_limits.get("spend").and_then(Value::as_object)
        && let (Some(enabled), Some(used), Some(limit)) = (
            spend.get("enabled").and_then(Value::as_bool),
            spend.get("used").and_then(parse_spend_money),
            spend.get("limit").and_then(parse_spend_money),
        )
    {
        let used_scale = 10_f64.powi(used.2 as i32);
        let limit_scale = 10_f64.powi(limit.2 as i32);
        let spent = ((used.0 / used_scale) * 100.0).round() / 100.0;
        let limit_val = ((limit.0 / limit_scale) * 100.0).round() / 100.0;

        let spent_percent = if used.1 == limit.1 && used.2 == limit.2 {
            percent_from_ratio(Some(used.0), Some(limit.0))
        } else {
            percent_from_ratio(Some(spent), Some(limit_val))
        };

        return Some(QuotaExtraUsage::Currency {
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
        });
    }

    let extra = rate_limits.get("extra_usage").and_then(Value::as_object)?;

    let currency_code = extract_str_any(extra, &["currency"])
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| "USD".to_string());

    let used_credits = extra
        .get("used_credits")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());

    let monthly_limit = extra
        .get("monthly_limit")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());

    // Claude OAuth usage endpoint reports extra_usage amounts in minor units (cents).
    let spent = used_credits.map(|v| (v.round() / 100.0).max(0.0));
    let limit = monthly_limit.map(|v| (v.round() / 100.0).max(0.0));
    let ratio_percent = percent_from_ratio(used_credits, monthly_limit);

    let fallback_utilization = extra
        .get("utilization")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(clamp_quota_percent);

    Some(QuotaExtraUsage::Currency {
        enabled: extra.get("is_enabled").and_then(Value::as_bool) == Some(true),
        currency_code,
        spent,
        limit,
        spent_percent: ratio_percent.or(fallback_utilization),
        balance: None,
        disabled_reason: None,
    })
}

pub fn normalize_claude_usage_response(
    provider_id: ProviderId,
    response: Option<&Value>,
    account: Option<&Value>,
    checked_at_ms: u64,
    source: ProviderQuotaSource,
) -> (ProviderQuotaSnapshot, ClaudeScopedLimitNames) {
    let response_obj = response.and_then(Value::as_object);
    let account_obj = account.and_then(Value::as_object);

    let plan_type = response_obj
        .and_then(|obj| extract_str_any(obj, &["subscription_type", "subscriptionType"]))
        .or_else(|| {
            account_obj
                .and_then(|obj| extract_str_any(obj, &["subscriptionType", "subscription_type"]))
        });

    let email = account_obj.and_then(|obj| extract_str_any(obj, &["email"]));

    let Some(resp) = response_obj else {
        let reason = if !has_claude_account_identity(account_obj) {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else if is_claude_api_key_or_third_party(account_obj) {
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

    let rate_limits_available = resp
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let rate_limits = resp.get("rate_limits").and_then(Value::as_object);

    if !rate_limits_available || rate_limits.is_none() {
        let reason = if !has_claude_account_identity(account_obj) && plan_type.is_none() {
            ProviderQuotaUnavailableReason::NotSignedIn
        } else if is_claude_api_key_or_third_party(account_obj) || plan_type.is_none() {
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
    }

    let rate_limits = rate_limits.expect("checked is_some above");

    let mut windows = Vec::new();

    for spec in STANDARD_WINDOWS {
        let Some(raw) = rate_limits.get(spec.key).and_then(Value::as_object) else {
            continue;
        };

        let Some(utilization) = raw
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        else {
            continue;
        };

        let resets_at_ms = raw
            .get("resets_at")
            .and_then(parse_timestamp_ms)
            .filter(|&ms| ms > 0);

        windows.push(QuotaWindow {
            id: spec.key.to_string(),
            window_type: spec.ty,
            label: spec.label.to_string(),
            group: None,
            group_description: None,
            used_percent: clamp_quota_percent(utilization),
            resets_at_ms,
            window_duration_mins: Some(spec.window_duration_mins),
        });
    }

    let mut overage_included: Option<String> = None;

    if let Some(entries) = rate_limits.get("model_scoped").and_then(Value::as_array) {
        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };

            let Some(display_name) = extract_str_any(obj, &["display_name", "displayName"]) else {
                continue;
            };

            let Some(utilization) = obj
                .get("utilization")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
            else {
                continue;
            };

            let id = scoped_window_id(&display_name);

            if windows.iter().any(|existing| existing.id == id) {
                if overage_included.is_none() {
                    overage_included = Some(display_name);
                }

                continue;
            }

            let resets_at_ms = obj
                .get("resets_at")
                .and_then(parse_timestamp_ms)
                .filter(|&ms| ms > 0);

            windows.push(QuotaWindow {
                id,
                window_type: QuotaWindowType::Weekly,
                label: format!("Weekly · {display_name}"),
                group: None,
                group_description: None,
                used_percent: clamp_quota_percent(utilization),
                resets_at_ms,
                window_duration_mins: Some(WEEK_WINDOW_MINS),
            });

            if overage_included.is_none() {
                overage_included = Some(display_name);
            }
        }
    }

    let extra_usage = extract_claude_extra_usage(rate_limits);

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
    let Some(obj) = info.as_object() else {
        return Vec::new();
    };

    let Some(limit_type) = extract_str_any(obj, &["rateLimitType", "rate_limit_type"]) else {
        return Vec::new();
    };

    let Some(utilization) = obj
        .get("utilization")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
    else {
        return Vec::new();
    };

    let used_percent = clamp_quota_percent(utilization * 100.0);

    let resets_at_ms = obj
        .get("resetsAt")
        .or_else(|| obj.get("resets_at"))
        .and_then(parse_timestamp_ms)
        .filter(|&ms| ms > 0);

    if let Some(spec) = standard_window_spec(&limit_type) {
        return vec![QuotaWindow {
            id: limit_type,
            window_type: spec.ty,
            label: spec.label.to_string(),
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
    let ProviderOptions::Claude(opts) = &provider.options else {
        return Ok(None);
    };

    let command_name = if opts.binary_path.trim().is_empty() {
        "claude"
    } else {
        opts.binary_path.trim()
    };

    let Some(resolved) = LoginShellEnv::resolve_executable(command_name, &env) else {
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

    for extra in &opts.extra_args {
        if !extra.trim().is_empty() {
            cli_args.push(extra.clone());
        }
    }

    let (program, final_args) =
        LoginShellEnv::prepare_command_with_windows_shim(resolved, cli_args, &env);

    let (process, stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
        program,
        args: final_args,
        cwd: Some(cwd),
        env,
        unset_env,
        debug_log_path: None,
    })?;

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
        let account_obj = account.as_ref().and_then(Value::as_object);

        if !has_claude_account_identity(account_obj) {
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

async fn send_ephemeral_control_request(
    transport: &StdioLineTransport,
    incoming_rx: &mut Receiver<StdioIncoming>,
    request_id: &str,
    request_body: Value,
) -> Result<Value, ChatError> {
    let payload = json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request_body,
    });

    let encoded = serde_json::to_string(&payload)?;

    transport.write_line(&encoded).await?;

    while let Some(frame) = incoming_rx.recv().await {
        match frame {
            StdioIncoming::Line(line) => {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };

                if value.get("type").and_then(Value::as_str) != Some("control_response") {
                    continue;
                }

                let Some(resp) = value.get("response").and_then(Value::as_object) else {
                    continue;
                };

                if resp.get("request_id").and_then(Value::as_str) != Some(request_id) {
                    continue;
                }

                if resp.get("subtype").and_then(Value::as_str) == Some("error") {
                    let msg = resp
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("Claude control request failed");

                    return Err(ChatError::internal(msg));
                }

                return Ok(resp.get("response").cloned().unwrap_or(Value::Null));
            }
            StdioIncoming::OversizedFrame { .. } => continue,
            StdioIncoming::Closed { error } => {
                let reason = error.unwrap_or_else(|| "EOF".to_string());

                return Err(ChatError::not_ready(format!(
                    "Claude usage probe exited before responding: {reason}"
                )));
            }
        }
    }

    Err(ChatError::not_ready(
        "Claude usage probe stream closed before responding",
    ))
}

pub fn extract_claude_account_meta(account: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(obj) = account.and_then(Value::as_object) else {
        return (None, None);
    };

    (
        extract_str_any(obj, &["subscriptionType", "subscription_type"]),
        extract_str_any(obj, &["email"]),
    )
}
