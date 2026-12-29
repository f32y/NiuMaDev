//! Localized prompt cache TTL duration formatters (re-exporting pure evaluation math from
//! `nmd_app_core`).

pub(crate) use nmd_app_core::cache_expiry::{
    CacheExpiryEvaluation, evaluate_cache_expiry, next_cache_timer_delay_ms,
};

use gpui::{App, SharedString};
use nmd_i18n::tr;

pub(crate) fn format_cache_minutes_label(minutes: u32, cx: &App) -> SharedString {
    let safe = minutes.max(1);

    if safe < 60 {
        return tr!(cx, "composer.cache_minutes_short", minutes = safe);
    }
    if safe >= 1440 && safe.is_multiple_of(1440) {
        return tr!(cx, "composer.cache_days_short", days = safe / 1440);
    }

    let hours = safe / 60;
    let rem_minutes = safe % 60;

    if rem_minutes == 0 {
        tr!(cx, "composer.cache_hours_short", hours = hours)
    } else {
        tr!(
            cx,
            "composer.cache_hours_minutes_short",
            hours = hours,
            minutes = rem_minutes
        )
    }
}

pub(crate) fn format_elapsed_cache_duration(elapsed_ms: u64, cx: &App) -> SharedString {
    let total_minutes = (elapsed_ms / 60_000).max(1);

    if total_minutes < 60 {
        return tr!(cx, "composer.cache_minutes_short", minutes = total_minutes);
    }
    if total_minutes >= 1440 {
        return tr!(cx, "composer.cache_days_short", days = total_minutes / 1440);
    }

    let hours = total_minutes / 60;
    let rem_minutes = total_minutes % 60;

    if rem_minutes == 0 {
        tr!(cx, "composer.cache_hours_short", hours = hours)
    } else {
        tr!(
            cx,
            "composer.cache_hours_minutes_short",
            hours = hours,
            minutes = rem_minutes
        )
    }
}
