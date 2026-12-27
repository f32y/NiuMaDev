//! Generic quota percentage clamping, sorting, and unavailable snapshot builders.

use nmd_base::id::ProviderId;
use nmd_protocol::provider::HarnessType;
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, ProviderQuotaUnavailableReason, QuotaWindow, sort_quota_windows,
};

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

/// Sorts quota windows into canonical group/kind order.
pub(crate) fn finalize_quota_windows(windows: &mut [QuotaWindow]) {
    sort_quota_windows(windows);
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
