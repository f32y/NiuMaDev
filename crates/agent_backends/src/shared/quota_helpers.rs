//! Generic quota percentage clamping, command resolution, and snapshot finalizers.

use nmd_base::id::ProviderId;
use nmd_protocol::provider::HarnessType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaSource, ProviderQuotaStatus,
    ProviderQuotaUnavailableReason, QuotaExtraUsage, QuotaWindow,
};
use nmd_storage::provider::HarnessOptions;

/// Returns the trimmed command override from `options`, falling back to `default_command`.
pub(crate) fn resolve_quota_command<'a>(
    options: &'a HarnessOptions,
    default_command: &'a str,
) -> &'a str {
    let trimmed = options.command.trim();

    if trimmed.is_empty() {
        default_command
    } else {
        trimmed
    }
}

/// Clamps a raw utilization percentage into `0.0..=100.0`, mapping non-finite values to `0.0`.
pub(crate) fn clamp_used_percent(raw: f64) -> f64 {
    if !raw.is_finite() {
        return 0.0;
    }

    raw.clamp(0.0, 100.0)
}

/// Converts a remaining fraction (`0.0..=1.0`) into a clamped used percentage (`0.0..=100.0`).
pub(crate) fn remaining_fraction_to_used_percent(remaining_fraction: f64) -> f64 {
    if !remaining_fraction.is_finite() {
        return 0.0;
    }

    clamp_used_percent((1.0 - remaining_fraction.clamp(0.0, 1.0)) * 100.0)
}

/// Builds a standardized `NotInstalled` unavailable quota snapshot.
pub(crate) fn not_installed_quota_snapshot(
    provider_id: ProviderId,
    harness_type: HarnessType,
    checked_at_ms: u64,
) -> ProviderQuotaSnapshot {
    ProviderQuotaSnapshot::unavailable(
        provider_id,
        harness_type,
        None,
        None,
        None,
        checked_at_ms,
        ProviderQuotaUnavailableReason::NotInstalled,
    )
}

/// Inputs used by [`finalize_quota_snapshot`] to build an `Ok` or `Unavailable` quota snapshot.
pub(crate) struct QuotaSnapshotParts {
    pub(crate) provider_id: ProviderId,
    pub(crate) harness_type: HarnessType,
    pub(crate) source: ProviderQuotaSource,
    pub(crate) plan_type: Option<String>,
    pub(crate) email: Option<String>,
    pub(crate) windows: Vec<QuotaWindow>,
    pub(crate) extra_usage: Option<QuotaExtraUsage>,
    pub(crate) checked_at_ms: u64,
    pub(crate) empty_reason: ProviderQuotaUnavailableReason,
}

/// Finalizes a quota snapshot, marking it `Ok` when display data exists or `Unavailable`
/// (`parts.empty_reason`) otherwise.
pub(crate) fn finalize_quota_snapshot(parts: QuotaSnapshotParts) -> ProviderQuotaSnapshot {
    let mut snapshot = ProviderQuotaSnapshot {
        provider_id: parts.provider_id,
        provider_type: parts.harness_type,
        status: ProviderQuotaStatus::Ok,
        source: Some(parts.source),
        plan_type: parts.plan_type,
        email: parts.email,
        windows: parts.windows,
        extra_usage: parts.extra_usage,
        checked_at_ms: parts.checked_at_ms,
        updated_at_ms: Some(parts.checked_at_ms),
        unavailable_reason: None,
        error: None,
        retry_at_ms: None,
    };

    if !snapshot.has_display_data() {
        snapshot.status = ProviderQuotaStatus::Unavailable;
        snapshot.updated_at_ms = None;
        snapshot.unavailable_reason = Some(parts.empty_reason);
    }

    snapshot
}
