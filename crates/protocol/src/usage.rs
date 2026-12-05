use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::id::{ChatId, ProviderId};
use crate::provider::ProviderKind;

pub const TOKEN_USAGE_DEFAULT_RANGE_DAYS: u32 = 42;
pub const TOKEN_USAGE_MIN_RANGE_DAYS: u32 = 1;
pub const TOKEN_USAGE_MAX_RANGE_DAYS: u32 = 90;
pub const TOKEN_USAGE_MAX_RECENT_CHATS: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaWindowKind {
    Session,
    Weekly,
    Monthly,
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub id: String,
    pub kind: QuotaWindowKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_description: Option<String>,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "unit", rename_all = "lowercase")]
pub enum QuotaExtraUsage {
    #[serde(rename_all = "camelCase")]
    Currency {
        enabled: bool,
        currency_code: String,
        spent: Option<f64>,
        limit: Option<f64>,
        spent_percent: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        balance: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disabled_reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Credits {
        enabled: bool,
        balance: Option<f64>,
        unlimited: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderQuotaStatus {
    Idle,
    Fetching,
    Ok,
    Unavailable,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderQuotaUnavailableReason {
    Unsupported,
    NotSignedIn,
    ApiKey,
    NotInstalled,
    Disabled,
    ProbeFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderQuotaSource {
    Sdk,
    Rpc,
    Cli,
    Live,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderQuota {
    pub provider_id: ProviderId,
    #[serde(rename = "driver")]
    pub provider_kind: ProviderKind,
    pub status: ProviderQuotaStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ProviderQuotaSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_usage: Option<QuotaExtraUsage>,
    pub checked_at_ms: u64,
    pub updated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<ProviderQuotaUnavailableReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuotaPaceStatus {
    Under,
    On,
    Ahead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuotaPaceInfo {
    pub elapsed_percent: u8,
    pub remaining_time_percent: u8,
    pub status: QuotaPaceStatus,
}

pub fn clamp_quota_percent(value: f64) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }

    ((value * 10.0).round() / 10.0).clamp(0.0, 100.0)
}

pub fn remaining_quota_percent(used_percent: f64) -> u8 {
    let clamped = clamp_quota_percent(used_percent);

    (100.0 - clamped).round().clamp(0.0, 100.0) as u8
}

pub fn sort_quota_windows(windows: &[QuotaWindow]) -> Vec<QuotaWindow> {
    let mut group_order = HashMap::new();

    for window in windows {
        let key = window.group.as_deref().unwrap_or("");
        let next_index = group_order.len();

        group_order.entry(key).or_insert(next_index);
    }

    let mut sorted = windows.to_vec();

    sorted.sort_by(|left, right| {
        let left_group = group_order
            .get(left.group.as_deref().unwrap_or(""))
            .copied()
            .unwrap_or(0);

        let right_group = group_order
            .get(right.group.as_deref().unwrap_or(""))
            .copied()
            .unwrap_or(0);

        left_group
            .cmp(&right_group)
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.id.cmp(&right.id))
    });

    sorted
}

pub fn compute_quota_pace(window: &QuotaWindow, now_ms: u64) -> Option<QuotaPaceInfo> {
    let resets_at_ms = window.resets_at_ms?;
    let duration_mins = window.window_duration_mins?;

    if duration_mins == 0 {
        return None;
    }

    let window_ms = u64::from(duration_mins) * 60_000;
    let remaining_ms = resets_at_ms.checked_sub(now_ms)?;

    if remaining_ms == 0 || remaining_ms > window_ms + 60_000 {
        return None;
    }

    let clamped_remaining = remaining_ms.min(window_ms);

    let remaining_time_percent = ((clamped_remaining as f64 / window_ms as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8;

    let elapsed_percent = 100 - remaining_time_percent;
    let used = clamp_quota_percent(window.used_percent);
    let delta = used - f64::from(elapsed_percent);

    let status = if delta > 8.0 {
        QuotaPaceStatus::Ahead
    } else if delta < -8.0 {
        QuotaPaceStatus::Under
    } else {
        QuotaPaceStatus::On
    };

    Some(QuotaPaceInfo {
        elapsed_percent,
        remaining_time_percent,
        status,
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageModelBreakdown {
    pub model_name: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub cost: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageAgentBreakdown {
    pub agent: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub total_cost: f64,
    pub models_used: Vec<String>,
    pub model_breakdowns: Vec<TokenUsageModelBreakdown>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageDayEntry {
    pub date: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub total_cost: f64,
    pub agents: Vec<TokenUsageAgentBreakdown>,
    pub models_used: Vec<String>,
    pub model_breakdowns: Vec<TokenUsageModelBreakdown>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub total_cost: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageChatEntry {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub agent: String,
    pub last_activity_at: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub total_cost: f64,
    pub models_used: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenUsageStatus {
    Idle,
    Fetching,
    Ok,
    Unavailable,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenUsageUnavailableReason {
    NpxNotFound,
    CommandFailed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageSnapshot {
    pub status: TokenUsageStatus,
    pub range_days: u32,
    pub timezone: String,
    pub since_date: String,
    pub daily: Vec<TokenUsageDayEntry>,
    pub totals: TokenUsageTotals,
    #[serde(rename = "sessions")]
    pub chats: Vec<TokenUsageChatEntry>,
    #[serde(rename = "sessionsLoaded")]
    pub chats_loaded: bool,
    pub checked_at_ms: u64,
    pub updated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<TokenUsageUnavailableReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
}

pub fn clamp_token_usage_range_days(days: Option<u32>) -> u32 {
    days.unwrap_or(TOKEN_USAGE_DEFAULT_RANGE_DAYS)
        .clamp(TOKEN_USAGE_MIN_RANGE_DAYS, TOKEN_USAGE_MAX_RANGE_DAYS)
}

pub fn format_compact_token_count(tokens: f64) -> String {
    if !tokens.is_finite() || tokens <= 0.0 {
        return "0".to_string();
    }

    if tokens < 1_000.0 {
        return format!("{}", tokens.round() as u64);
    }

    if tokens < 100_000.0 {
        let thousands = ((tokens / 1_000.0).round() as u64).clamp(1, 99);

        return format!("{thousands}K");
    }

    if tokens < 1_000_000_000.0 {
        let millions = ((tokens / 1_000_000.0) * 10.0).round() / 10.0;
        let clamped = millions.min(999.9);

        return format!("{clamped:.1}M");
    }

    let billions = tokens / 1_000_000_000.0;

    format!("{billions:.1}B")
}
