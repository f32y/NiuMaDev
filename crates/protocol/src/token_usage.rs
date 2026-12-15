//! Shared ccusage token usage snapshot types and formatting helpers.

use serde::{Deserialize, Serialize};

pub const TOKEN_USAGE_DEFAULT_RANGE_DAYS: u32 = 42;
pub const TOKEN_USAGE_MIN_RANGE_DAYS: u32 = 1;
pub const TOKEN_USAGE_MAX_RANGE_DAYS: u32 = 90;
pub const TOKEN_USAGE_MAX_RECENT_SESSIONS: usize = 50;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub total_cost: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageSessionEntry {
    pub session_id: String,
    pub agent: String,
    #[serde(default)]
    pub last_activity_at: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
    pub total_cost: f64,
    pub models_used: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenUsageStatus {
    #[default]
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
    pub sessions: Vec<TokenUsageSessionEntry>,
    pub sessions_loaded: bool,
    pub checked_at_ms: u64,
    pub updated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<TokenUsageUnavailableReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
}

impl TokenUsageSnapshot {
    pub fn idle(range_days: u32, timezone: String, since_date: String) -> Self {
        Self {
            status: TokenUsageStatus::Idle,
            range_days: clamp_token_usage_range_days(Some(range_days)),
            timezone,
            since_date,
            daily: Vec::new(),
            totals: TokenUsageTotals::default(),
            sessions: Vec::new(),
            sessions_loaded: false,
            checked_at_ms: 0,
            updated_at_ms: None,
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
        }
    }

    pub fn has_display_data(&self) -> bool {
        self.updated_at_ms.is_some() || !self.daily.is_empty()
    }
}

impl Default for TokenUsageSnapshot {
    fn default() -> Self {
        Self::idle(
            TOKEN_USAGE_DEFAULT_RANGE_DAYS,
            "UTC".to_string(),
            String::new(),
        )
    }
}

/// Clamps an optional range-days parameter to `[1, 90]`, defaulting to `42`.
pub fn clamp_token_usage_range_days(days: Option<u32>) -> u32 {
    match days {
        Some(value) => value.clamp(TOKEN_USAGE_MIN_RANGE_DAYS, TOKEN_USAGE_MAX_RANGE_DAYS),
        None => TOKEN_USAGE_DEFAULT_RANGE_DAYS,
    }
}

/// Formats a token count into a compact label matching the v2 readout:
/// - `< 1K`: raw integer (e.g. `0`, `512`)
/// - `1K .. < 100K`: whole thousands (`35K`, capped at `99K` below 100K)
/// - `100K .. < 1B`: 1-decimal millions (`0.1M`, `707.8M`, capped at `999.9M` below 1B)
/// - `>= 1B`: 1-decimal billions (`1.0B`, `1.3B`)
pub fn format_compact_token_count(tokens: u64) -> String {
    if tokens == 0 {
        return "0".to_string();
    }

    if tokens < 1_000 {
        return tokens.to_string();
    }

    if tokens < 100_000 {
        let thousands = ((tokens as f64 / 1_000.0).round() as u64).clamp(1, 99);

        return format!("{thousands}K");
    }

    if tokens < 1_000_000_000 {
        let millions = (((tokens as f64 / 1_000_000.0) * 10.0).round() / 10.0).min(999.9);

        return format!("{millions:.1}M");
    }

    let billions = tokens as f64 / 1_000_000_000.0;

    format!("{billions:.1}B")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_range_days_into_bounds() {
        assert_eq!(
            clamp_token_usage_range_days(None),
            TOKEN_USAGE_DEFAULT_RANGE_DAYS
        );
        assert_eq!(clamp_token_usage_range_days(Some(0)), 1);
        assert_eq!(clamp_token_usage_range_days(Some(7)), 7);
        assert_eq!(clamp_token_usage_range_days(Some(200)), 90);
    }

    #[test]
    fn formats_compact_token_counts_across_buckets() {
        assert_eq!(format_compact_token_count(0), "0");
        assert_eq!(format_compact_token_count(512), "512");
        assert_eq!(format_compact_token_count(999), "999");
        assert_eq!(format_compact_token_count(1_000), "1K");
        assert_eq!(format_compact_token_count(35_400), "35K");
        assert_eq!(format_compact_token_count(99_999), "99K");
        assert_eq!(format_compact_token_count(100_000), "0.1M");
        assert_eq!(format_compact_token_count(707_810_000), "707.8M");
        assert_eq!(format_compact_token_count(999_999_999), "999.9M");
        assert_eq!(format_compact_token_count(1_000_000_000), "1.0B");
        assert_eq!(format_compact_token_count(1_340_000_000), "1.3B");
    }

    #[test]
    fn snapshot_serializes_and_deserializes_round_trip() {
        let mut snap =
            TokenUsageSnapshot::idle(42, "Asia/Shanghai".to_string(), "2026-11-04".into());

        snap.status = TokenUsageStatus::Ok;
        snap.updated_at_ms = Some(1_700_000_000_000);
        snap.checked_at_ms = 1_700_000_000_000;

        snap.totals = TokenUsageTotals {
            input_tokens: 1_000,
            output_tokens: 500,
            cache_creation_tokens: 200,
            cache_read_tokens: 300,
            total_tokens: 2_000,
            total_cost: 0.15,
        };

        let encoded = serde_json::to_string(&snap).expect("serialize snapshot");
        let decoded: TokenUsageSnapshot = serde_json::from_str(&encoded).expect("deserialize");

        assert_eq!(decoded, snap);
        assert!(decoded.has_display_data());
    }
}
