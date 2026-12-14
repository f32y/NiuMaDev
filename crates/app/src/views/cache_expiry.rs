//! Prompt cache TTL expiration evaluation and localized duration formatting.

use gpui::{App, SharedString};
use nmd_i18n::tr;

pub(crate) const EXPIRED_REFRESH_INTERVAL_MS: u64 = 30_000;
pub(crate) const MAX_CACHE_TIMER_DELAY_MS: u64 = 2_147_483_647;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CacheExpiryEvaluation {
    pub expired: bool,
    pub elapsed_ms: u64,
    pub ttl_ms: u64,
    pub ttl_minutes: u32,
    pub remaining_ms: u64,
}

/// Evaluates whether the prompt cache has exceeded its configured TTL since the last model
/// activity timestamp.
pub(crate) fn evaluate_cache_expiry(
    last_model_activity_at_ms: Option<u64>,
    ttl_minutes: Option<u32>,
    now_ms: u64,
) -> Option<CacheExpiryEvaluation> {
    let last_activity = last_model_activity_at_ms?;
    let ttl_min = ttl_minutes.filter(|&minutes| minutes > 0)?;

    let ttl_ms = u64::from(ttl_min).saturating_mul(60_000);
    let elapsed_ms = now_ms.saturating_sub(last_activity);
    let remaining_ms = ttl_ms.saturating_sub(elapsed_ms);

    Some(CacheExpiryEvaluation {
        expired: elapsed_ms >= ttl_ms,
        elapsed_ms,
        ttl_ms,
        ttl_minutes: ttl_min,
        remaining_ms,
    })
}

/// Computes the next wakeup delay in milliseconds for the cache expiry timer.
///
/// - Before expiry: wakes once right after the TTL boundary (`remaining_ms + 50ms`), so idle
///   sessions incur zero periodic wakeups.
/// - After expiry: refreshes the displayed elapsed duration every 30 seconds.
pub(crate) fn next_cache_timer_delay_ms(eval: CacheExpiryEvaluation) -> u64 {
    if eval.expired {
        EXPIRED_REFRESH_INTERVAL_MS
    } else {
        eval.remaining_ms
            .saturating_add(50)
            .min(MAX_CACHE_TIMER_DELAY_MS)
    }
}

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

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use nmd_i18n::UiLocale;
    use nmd_protocol::state::ResolvedLocale;

    use super::*;

    #[test]
    fn evaluate_cache_expiry_handles_missing_and_boundary_inputs() {
        assert_eq!(evaluate_cache_expiry(None, Some(5), 1_000_000), None);
        assert_eq!(evaluate_cache_expiry(Some(100_000), None, 1_000_000), None);
        assert_eq!(
            evaluate_cache_expiry(Some(100_000), Some(0), 1_000_000),
            None
        );

        let before =
            evaluate_cache_expiry(Some(1_000), Some(5), 1_000 + 299_999).expect("valid evaluation");

        assert!(!before.expired);
        assert_eq!(before.elapsed_ms, 299_999);
        assert_eq!(before.remaining_ms, 1);
        assert_eq!(next_cache_timer_delay_ms(before), 51);

        let exact =
            evaluate_cache_expiry(Some(1_000), Some(5), 1_000 + 300_000).expect("valid evaluation");

        assert!(exact.expired);
        assert_eq!(exact.elapsed_ms, 300_000);
        assert_eq!(exact.remaining_ms, 0);
        assert_eq!(
            next_cache_timer_delay_ms(exact),
            EXPIRED_REFRESH_INTERVAL_MS
        );

        // Clock moving backwards must clamp elapsed to 0 instead of underflowing.
        let skewed = evaluate_cache_expiry(Some(500_000), Some(5), 400_000).expect("clamped");

        assert!(!skewed.expired);
        assert_eq!(skewed.elapsed_ms, 0);
        assert_eq!(skewed.remaining_ms, 300_000);
    }

    #[gpui::test]
    fn cache_duration_formatters_render_localized_units(cx: &mut TestAppContext) {
        cx.update(|cx| {
            UiLocale::init(cx, ResolvedLocale::En);

            assert_eq!(format_cache_minutes_label(5, cx).as_ref(), "5m");
            assert_eq!(format_cache_minutes_label(60, cx).as_ref(), "1h");
            assert_eq!(format_cache_minutes_label(90, cx).as_ref(), "1h 30m");
            assert_eq!(format_cache_minutes_label(1440, cx).as_ref(), "1d");
            assert_eq!(format_cache_minutes_label(1500, cx).as_ref(), "25h");

            assert_eq!(format_elapsed_cache_duration(10_000, cx).as_ref(), "1m");
            assert_eq!(format_elapsed_cache_duration(360_000, cx).as_ref(), "6m");
            assert_eq!(
                format_elapsed_cache_duration(90 * 60_000, cx).as_ref(),
                "1h 30m"
            );
            assert_eq!(
                format_elapsed_cache_duration(2 * 1440 * 60_000, cx).as_ref(),
                "2d"
            );

            UiLocale::set(cx, ResolvedLocale::ZhCn);

            assert_eq!(format_cache_minutes_label(5, cx).as_ref(), "5 分钟");
            assert_eq!(format_cache_minutes_label(60, cx).as_ref(), "1 小时");
            assert_eq!(
                format_cache_minutes_label(90, cx).as_ref(),
                "1 小时 30 分钟"
            );
            assert_eq!(format_cache_minutes_label(1440, cx).as_ref(), "1 天");
        });
    }
}
