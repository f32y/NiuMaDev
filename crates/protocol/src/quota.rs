//! Shared Agent subscription quota snapshot types and normalization/pace helpers.

use std::collections::HashMap;

use nmd_base::id::ProviderId;
use nmd_base::impl_str_enum;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::ProviderType;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QuotaDisplayMode {
    #[default]
    Remaining,
    Used,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QuotaWindowType {
    Session,
    Weekly,
    Monthly,
    Other,
}

impl_str_enum!(QuotaWindowType {
    Session => "session",
    Weekly => "weekly",
    Monthly => "monthly",
    Other => "other",
});

impl QuotaWindowType {
    const fn sort_rank(self) -> u8 {
        match self {
            Self::Session => 0,
            Self::Weekly => 1,
            Self::Monthly => 2,
            Self::Other => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub id: String,
    pub window_type: QuotaWindowType,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_i18n_key: Option<String>,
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "unit", rename_all = "snake_case")]
pub enum QuotaExtraUsage {
    #[serde(rename_all = "camelCase")]
    Currency {
        enabled: bool,
        currency_code: String,
        #[serde(default)]
        spent: Option<f64>,
        #[serde(default)]
        limit: Option<f64>,
        #[serde(default)]
        spent_percent: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        balance: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disabled_reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Credits {
        enabled: bool,
        #[serde(default)]
        balance: Option<f64>,
        unlimited: bool,
    },
}

impl QuotaExtraUsage {
    pub const fn is_enabled(&self) -> bool {
        match self {
            Self::Currency { enabled, .. } | Self::Credits { enabled, .. } => *enabled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProviderQuotaStatus {
    Idle,
    Fetching,
    Ok,
    Unavailable,
    Error,
}

impl_str_enum!(ProviderQuotaStatus {
    Idle => "idle",
    Fetching => "fetching",
    Ok => "ok",
    Unavailable => "unavailable",
    Error => "error",
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProviderQuotaUnavailableReason {
    Unsupported,
    NotSignedIn,
    ApiKey,
    NotInstalled,
    Disabled,
    ProbeFailed,
}

impl_str_enum!(ProviderQuotaUnavailableReason {
    Unsupported => "unsupported",
    NotSignedIn => "not_signed_in",
    ApiKey => "api_key",
    NotInstalled => "not_installed",
    Disabled => "disabled",
    ProbeFailed => "probe_failed",
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProviderQuotaSource {
    Sdk,
    Rpc,
    Cli,
    Live,
}

impl_str_enum!(ProviderQuotaSource {
    Sdk => "sdk",
    Rpc => "rpc",
    Cli => "cli",
    Live => "live",
});

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProviderQuotaSnapshot {
    pub provider_id: ProviderId,
    pub provider_type: ProviderType,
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
    #[serde(default)]
    pub updated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<ProviderQuotaUnavailableReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<u64>,
}

impl ProviderQuotaSnapshot {
    pub fn has_display_data(&self) -> bool {
        !self.windows.is_empty()
            || self
                .extra_usage
                .as_ref()
                .is_some_and(QuotaExtraUsage::is_enabled)
    }

    pub fn idle(provider_id: ProviderId, ty: ProviderType) -> Self {
        Self {
            provider_id,
            provider_type: ty,
            status: ProviderQuotaStatus::Idle,
            source: None,
            plan_type: None,
            email: None,
            windows: Vec::new(),
            extra_usage: None,
            checked_at_ms: 0,
            updated_at_ms: None,
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
        }
    }

    pub fn unavailable(
        provider_id: ProviderId,
        ty: ProviderType,
        source: Option<ProviderQuotaSource>,
        plan_type: Option<String>,
        email: Option<String>,
        checked_at_ms: u64,
        reason: ProviderQuotaUnavailableReason,
    ) -> Self {
        Self {
            provider_id,
            provider_type: ty,
            status: ProviderQuotaStatus::Unavailable,
            source,
            plan_type,
            email,
            windows: Vec::new(),
            extra_usage: None,
            checked_at_ms,
            updated_at_ms: None,
            unavailable_reason: Some(reason),
            error: None,
            retry_at_ms: None,
        }
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuotaHealthTone {
    Ok,
    Warn,
    Danger,
}

pub const fn is_quota_supported_kind(ty: ProviderType) -> bool {
    matches!(
        ty,
        ProviderType::Antigravity | ProviderType::Claude | ProviderType::Codex
    )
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

pub fn used_quota_display_percent(used_percent: f64) -> u8 {
    clamp_quota_percent(used_percent).round().clamp(0.0, 100.0) as u8
}

pub fn quota_health_tone(used_percent: f64) -> QuotaHealthTone {
    let clamped = clamp_quota_percent(used_percent);

    if clamped >= 90.0 {
        QuotaHealthTone::Danger
    } else if clamped >= 75.0 {
        QuotaHealthTone::Warn
    } else {
        QuotaHealthTone::Ok
    }
}

pub fn sort_quota_windows(windows: &mut [QuotaWindow]) {
    let mut group_order: HashMap<String, usize> = HashMap::new();

    for window in windows.iter() {
        let key = window.group.as_deref().unwrap_or("");
        if !group_order.contains_key(key) {
            let next_idx = group_order.len();
            group_order.insert(key.to_string(), next_idx);
        }
    }

    windows.sort_by(|a, b| {
        let a_group = group_order
            .get(a.group.as_deref().unwrap_or(""))
            .copied()
            .unwrap_or(0);
        let b_group = group_order
            .get(b.group.as_deref().unwrap_or(""))
            .copied()
            .unwrap_or(0);

        a_group
            .cmp(&b_group)
            .then_with(|| a.window_type.sort_rank().cmp(&b.window_type.sort_rank()))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Merges sparse streaming window updates into an existing window list by `id`.
///
/// Preserves existing `group` / `group_description` / `resets_at_ms` / `window_duration_mins`
/// when a partial update omits them, and returns whether anything changed so callers can skip
/// redundant allocations and UI redraws.
pub fn merge_quota_windows(
    previous: &[QuotaWindow],
    updates: &[QuotaWindow],
) -> (Vec<QuotaWindow>, bool) {
    if updates.is_empty() {
        return (previous.to_vec(), false);
    }

    let mut merged: Vec<QuotaWindow> = previous.to_vec();

    let mut index_by_id: HashMap<String, usize> = merged
        .iter()
        .enumerate()
        .map(|(idx, win)| (win.id.clone(), idx))
        .collect();

    let mut changed = false;

    for incoming in updates {
        let existing = index_by_id.get(&incoming.id).copied();

        let next = if let Some(idx) = existing {
            let prev = &merged[idx];

            QuotaWindow {
                id: incoming.id.clone(),
                window_type: incoming.window_type,
                label: incoming.label.clone(),
                label_i18n_key: incoming
                    .label_i18n_key
                    .clone()
                    .or_else(|| prev.label_i18n_key.clone()),
                group: incoming.group.clone().or_else(|| prev.group.clone()),
                group_description: incoming
                    .group_description
                    .clone()
                    .or_else(|| prev.group_description.clone()),
                used_percent: clamp_quota_percent(incoming.used_percent),
                resets_at_ms: incoming.resets_at_ms.or(prev.resets_at_ms),
                window_duration_mins: incoming.window_duration_mins.or(prev.window_duration_mins),
            }
        } else {
            QuotaWindow {
                id: incoming.id.clone(),
                window_type: incoming.window_type,
                label: incoming.label.clone(),
                label_i18n_key: incoming.label_i18n_key.clone(),
                group: incoming.group.clone(),
                group_description: incoming.group_description.clone(),
                used_percent: clamp_quota_percent(incoming.used_percent),
                resets_at_ms: incoming.resets_at_ms,
                window_duration_mins: incoming.window_duration_mins,
            }
        };

        if let Some(idx) = existing {
            if merged[idx] != next {
                merged[idx] = next;
                changed = true;
            }
        } else {
            let next_idx = merged.len();
            index_by_id.insert(next.id.clone(), next_idx);
            merged.push(next);
            changed = true;
        }
    }

    sort_quota_windows(&mut merged);

    (merged, changed)
}

/// Computes even-pace comparison for a quota window with a known duration and future reset time.
///
/// Returns `None` when duration or reset timestamp is unknown or the window has already reset.
pub fn compute_quota_pace(window: &QuotaWindow, now_ms: u64) -> Option<QuotaPaceInfo> {
    let resets_at_ms = window.resets_at_ms?;
    let duration_mins = window.window_duration_mins?;

    if duration_mins == 0 || resets_at_ms <= now_ms {
        return None;
    }

    let window_ms = u64::from(duration_mins).checked_mul(60_000)?;
    let remaining_ms = resets_at_ms - now_ms;

    if remaining_ms > window_ms.saturating_add(60_000) {
        return None;
    }

    let clamped_remaining_ms = remaining_ms.min(window_ms);
    let remaining_time_percent =
        ((clamped_remaining_ms as f64 / window_ms as f64) * 100.0).round() as u8;
    let remaining_time_percent = remaining_time_percent.min(100);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_window(
        id: &str,
        ty: QuotaWindowType,
        used_percent: f64,
        resets_at_ms: Option<u64>,
        duration_mins: Option<u32>,
    ) -> QuotaWindow {
        QuotaWindow {
            id: id.to_string(),
            window_type: ty,
            label: id.to_string(),
            label_i18n_key: None,
            group: None,
            group_description: None,
            used_percent,
            resets_at_ms,
            window_duration_mins: duration_mins,
        }
    }

    #[test]
    fn clamp_and_display_percents_handle_edge_values() {
        assert_eq!(clamp_quota_percent(f64::NAN), 0.0);
        assert_eq!(clamp_quota_percent(-5.0), 0.0);
        assert_eq!(clamp_quota_percent(120.4), 100.0);
        assert_eq!(clamp_quota_percent(24.56), 24.6);
        assert_eq!(remaining_quota_percent(24.6), 75);
        assert_eq!(used_quota_display_percent(24.6), 25);
        assert_eq!(quota_health_tone(74.9), QuotaHealthTone::Ok);
        assert_eq!(quota_health_tone(75.0), QuotaHealthTone::Warn);
        assert_eq!(quota_health_tone(90.0), QuotaHealthTone::Danger);
    }

    #[test]
    fn merge_windows_preserves_missing_metadata_and_detects_noop() {
        let initial = vec![sample_window(
            "five_hour",
            QuotaWindowType::Session,
            20.0,
            Some(1_750_005_000_000),
            Some(300),
        )];

        let (merged_same, changed_same) = merge_quota_windows(
            &initial,
            &[sample_window(
                "five_hour",
                QuotaWindowType::Session,
                20.0,
                None,
                None,
            )],
        );

        assert!(!changed_same);
        assert_eq!(merged_same[0].resets_at_ms, Some(1_750_005_000_000));
        assert_eq!(merged_same[0].window_duration_mins, Some(300));

        let (merged_next, changed_next) = merge_quota_windows(
            &initial,
            &[sample_window(
                "five_hour",
                QuotaWindowType::Session,
                42.5,
                None,
                None,
            )],
        );

        assert!(changed_next);
        assert_eq!(merged_next[0].used_percent, 42.5);
        assert_eq!(merged_next[0].resets_at_ms, Some(1_750_005_000_000));
    }

    #[test]
    fn compute_quota_pace_classifies_under_on_ahead() {
        let now_ms = 1_750_000_000_000;
        let half_window = 150 * 60_000;

        let ahead = compute_quota_pace(
            &sample_window(
                "five_hour",
                QuotaWindowType::Session,
                70.0,
                Some(now_ms + half_window),
                Some(300),
            ),
            now_ms,
        )
        .expect("pace");

        assert_eq!(ahead.elapsed_percent, 50);
        assert_eq!(ahead.remaining_time_percent, 50);
        assert_eq!(ahead.status, QuotaPaceStatus::Ahead);

        let on = compute_quota_pace(
            &sample_window(
                "five_hour",
                QuotaWindowType::Session,
                55.0,
                Some(now_ms + half_window),
                Some(300),
            ),
            now_ms,
        )
        .expect("pace");
        assert_eq!(on.status, QuotaPaceStatus::On);

        let under = compute_quota_pace(
            &sample_window(
                "five_hour",
                QuotaWindowType::Session,
                30.0,
                Some(now_ms + half_window),
                Some(300),
            ),
            now_ms,
        )
        .expect("pace");
        assert_eq!(under.status, QuotaPaceStatus::Under);

        assert!(
            compute_quota_pace(
                &sample_window(
                    "five_hour",
                    QuotaWindowType::Session,
                    30.0,
                    Some(now_ms),
                    Some(300),
                ),
                now_ms,
            )
            .is_none()
        );
    }

    #[test]
    fn sort_windows_preserves_group_insertion_order_and_sorts_kinds_within_group() {
        let mut windows = vec![
            QuotaWindow {
                group: Some("Model B".to_string()),
                ..sample_window("b-week", QuotaWindowType::Weekly, 10.0, None, None)
            },
            QuotaWindow {
                group: Some("Model A".to_string()),
                ..sample_window("a-week", QuotaWindowType::Weekly, 10.0, None, None)
            },
            QuotaWindow {
                group: Some("Model B".to_string()),
                ..sample_window("b-5h", QuotaWindowType::Session, 10.0, None, None)
            },
        ];
        sort_quota_windows(&mut windows);

        let ids: Vec<&str> = windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, vec!["b-5h", "b-week", "a-week"]);
    }
}
