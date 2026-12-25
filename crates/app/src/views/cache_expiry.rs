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

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use nmd_i18n::{ResolvedLocale, UiLocale};

    use super::*;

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
                format_elapsed_cache_duration(25 * 3_600_000, cx).as_ref(),
                "1d"
            );

            UiLocale::set(cx, ResolvedLocale::ZhCn);
            assert_eq!(format_cache_minutes_label(5, cx).as_ref(), "5分钟");
            assert_eq!(format_cache_minutes_label(60, cx).as_ref(), "1小时");
            assert_eq!(format_cache_minutes_label(90, cx).as_ref(), "1小时30分钟");
            assert_eq!(format_cache_minutes_label(1440, cx).as_ref(), "1天");
            assert_eq!(format_elapsed_cache_duration(360_000, cx).as_ref(), "6分钟");
        });
    }
}
