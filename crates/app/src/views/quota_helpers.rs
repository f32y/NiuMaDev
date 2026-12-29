//! Shared UI presentation helpers for subscription quota windows, formatting, and progress bars.

use std::collections::{BTreeMap, HashMap};

use gpui::{App, SharedString};
use nmd_base::id::ProviderId;
use nmd_chat::harness::HarnessRegistry;
use nmd_chat::quota::is_subscription_quota_provider_in_registry;
use nmd_i18n::{ActiveLocale, ResolvedLocale, tr, translate_dynamic_for};
use nmd_protocol::quota::{
    ProviderQuotaSnapshot, QuotaDisplayMode, QuotaExtraUsage, QuotaHealthTone, QuotaPaceInfo,
    QuotaWindow, quota_health_tone, remaining_quota_percent, used_quota_display_percent,
};
use nmd_storage::provider::ProviderConfig;
use nmd_ui::{ProgressBar, UiTone};

pub(crate) struct QuotaWindowGroup<'a> {
    pub(crate) title: Option<&'a str>,
    pub(crate) description: Option<&'a str>,
    pub(crate) windows: Vec<&'a QuotaWindow>,
}

pub(crate) fn group_quota_windows(windows: &[QuotaWindow]) -> Vec<QuotaWindowGroup<'_>> {
    let mut groups: Vec<QuotaWindowGroup<'_>> = Vec::new();
    let mut index_by_key: HashMap<&str, usize> = HashMap::new();

    for window in windows {
        let title = window
            .group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let description = window
            .group_description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let key = title.unwrap_or("__ungrouped__");

        if let Some(&idx) = index_by_key.get(key) {
            groups[idx].windows.push(window);
            if groups[idx].description.is_none() && description.is_some() {
                groups[idx].description = description;
            }
        } else {
            let idx = groups.len();
            index_by_key.insert(key, idx);

            groups.push(QuotaWindowGroup {
                title,
                description,
                windows: vec![window],
            });
        }
    }

    groups
}

pub(crate) fn highest_used_percent_across<'a>(
    entries: impl Iterator<Item = &'a ProviderQuotaSnapshot>,
) -> Option<f64> {
    entries
        .flat_map(|snap| snap.windows.iter())
        .map(|w| w.used_percent)
        .filter(|v| v.is_finite())
        .reduce(f64::max)
}

pub(crate) const fn quota_tone_to_ui_tone(tone: QuotaHealthTone) -> UiTone {
    match tone {
        QuotaHealthTone::Ok => UiTone::Ok,
        QuotaHealthTone::Warn => UiTone::Warn,
        QuotaHealthTone::Danger => UiTone::Danger,
    }
}

pub(crate) fn build_quota_progress_bar(
    used_percent: f64,
    display_mode: QuotaDisplayMode,
    pace: Option<QuotaPaceInfo>,
    compact: bool,
) -> ProgressBar {
    let fill_pct = match display_mode {
        QuotaDisplayMode::Remaining => remaining_quota_percent(used_percent),
        QuotaDisplayMode::Used => used_quota_display_percent(used_percent),
    };

    let tone = quota_tone_to_ui_tone(quota_health_tone(used_percent));

    let marker = pace.map(|p| {
        let pos_pct = match display_mode {
            QuotaDisplayMode::Remaining => p.remaining_time_percent,
            QuotaDisplayMode::Used => p.elapsed_percent,
        };

        f32::from(pos_pct) / 100.0
    });

    ProgressBar::new(f32::from(fill_pct) / 100.0)
        .tone(tone)
        .height(if compact { 6.0 } else { 8.0 })
        .marker(marker)
}

pub(crate) fn format_quota_window_label(window: &QuotaWindow, cx: &App) -> SharedString {
    resolve_quota_window_label(window, cx.ui_locale())
}

fn resolve_quota_window_label(window: &QuotaWindow, locale: ResolvedLocale) -> SharedString {
    if let Some(key) = window
        .label_i18n_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        let translated = translate_dynamic_for(locale, key);

        if !translated.is_empty() && translated != key {
            return SharedString::from(translated);
        }
    }

    SharedString::from(window.label.clone())
}

pub(crate) fn format_quota_reset_duration(
    resets_at_ms: Option<u64>,
    now_ms: u64,
    cx: &App,
) -> Option<SharedString> {
    let resets_at = resets_at_ms.filter(|&ms| ms > 0)?;

    if resets_at <= now_ms {
        return Some(tr!(cx, "quota.resets_soon"));
    }

    let diff_ms = resets_at - now_ms;

    if diff_ms < 60_000 {
        let dur = tr!(cx, "quota.duration_less_than_minute");
        return Some(tr!(cx, "quota.resets_in", duration = dur.as_ref()));
    }

    let total_minutes = diff_ms.div_ceil(60_000);
    let days = total_minutes / (24 * 60);
    let hours = (total_minutes % (24 * 60)) / 60;
    let minutes = total_minutes % 60;

    let duration = if days > 0 {
        if hours > 0 {
            tr!(cx, "quota.duration_days_hours", days = days, hours = hours)
        } else {
            tr!(cx, "quota.duration_days", days = days)
        }
    } else if hours > 0 {
        if minutes > 0 {
            tr!(
                cx,
                "quota.duration_hours_minutes",
                hours = hours,
                minutes = minutes
            )
        } else {
            tr!(cx, "quota.duration_hours", hours = hours)
        }
    } else {
        tr!(cx, "quota.duration_minutes", minutes = minutes)
    };

    Some(tr!(cx, "quota.resets_in", duration = duration.as_ref()))
}

pub(crate) fn format_plan_label(plan_type: Option<&str>) -> Option<SharedString> {
    let trimmed = plan_type?.trim();

    if trimmed.is_empty() {
        return None;
    }

    let formatted: String = trimmed
        .split(|ch: char| ch.is_whitespace() || ch == '_' || ch == '-')
        .filter(|seg| !seg.is_empty())
        .map(|seg| {
            let mut chars = seg.chars();

            match chars.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().to_string();
                    word.push_str(&chars.as_str().to_ascii_lowercase());
                    word
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    (!formatted.is_empty()).then(|| SharedString::from(formatted))
}

pub(crate) fn format_currency_amount(amount: f64, currency_code: &str) -> String {
    let symbol = match currency_code.trim().to_ascii_uppercase().as_str() {
        "USD" => "$",
        "EUR" => "€",
        "GBP" => "£",
        "JPY" => "¥",
        "CNY" => "¥",
        _ => "",
    };

    let number = if (amount.fract()).abs() < 1e-6 {
        format!("{amount:.0}")
    } else {
        format!("{amount:.2}")
    };

    if symbol.is_empty() {
        format!("{} {number}", currency_code.trim().to_ascii_uppercase())
    } else {
        format!("{symbol}{number}")
    }
}

pub(crate) fn format_credits_balance(balance: f64) -> String {
    if (balance.fract()).abs() < 1e-6 {
        format!("{balance:.0}")
    } else {
        format!("{balance:.2}")
    }
}

pub(crate) fn format_extra_usage_compact(
    extra: &QuotaExtraUsage,
    cx: &App,
) -> Option<SharedString> {
    format_extra_usage_inner(extra, true, cx)
}

pub(crate) fn format_extra_usage_detail(extra: &QuotaExtraUsage, cx: &App) -> Option<SharedString> {
    format_extra_usage_inner(extra, false, cx)
}

fn format_extra_usage_inner(
    extra: &QuotaExtraUsage,
    compact: bool,
    cx: &App,
) -> Option<SharedString> {
    if !extra.is_enabled() {
        return None;
    }

    match extra {
        QuotaExtraUsage::Credits {
            balance, unlimited, ..
        } => {
            if *unlimited {
                Some(tr!(cx, "quota.extra_credits_unlimited"))
            } else {
                balance.map(|val| {
                    let amount = format_credits_balance(val);
                    tr!(cx, "quota.extra_credits_balance", amount = amount.as_str())
                })
            }
        }
        QuotaExtraUsage::Currency {
            currency_code,
            spent,
            limit,
            spent_percent,
            ..
        } => match (spent, limit) {
            (Some(s), Some(l)) => {
                let s_str = format_currency_amount(*s, currency_code);
                let l_str = format_currency_amount(*l, currency_code);

                if compact {
                    Some(SharedString::from(format!("{s_str} / {l_str}")))
                } else {
                    Some(tr!(
                        cx,
                        "quota.extra_usage_spend",
                        spent = s_str.as_str(),
                        limit = l_str.as_str()
                    ))
                }
            }
            (Some(s), None) => {
                let s_str = format_currency_amount(*s, currency_code);

                if compact {
                    Some(SharedString::from(s_str))
                } else {
                    Some(tr!(
                        cx,
                        "quota.extra_usage_spent_only",
                        spent = s_str.as_str()
                    ))
                }
            }
            (None, _) => spent_percent.map(|pct| {
                let rounded = pct.round().clamp(0.0, 100.0) as u8;
                tr!(cx, "quota.used_percent", pct = rounded)
            }),
        },
    }
}

pub(crate) fn signed_in_quota_entries<'a>(
    harnesses: &HarnessRegistry,
    providers: &'a [ProviderConfig],
    quotas: &'a BTreeMap<ProviderId, ProviderQuotaSnapshot>,
) -> Vec<(&'a ProviderConfig, &'a ProviderQuotaSnapshot)> {
    providers
        .iter()
        .filter(|p| p.enabled && is_subscription_quota_provider_in_registry(harnesses, p))
        .filter_map(|p| {
            let snap = quotas.get(&p.id)?;
            snap.has_display_data().then_some((p, snap))
        })
        .collect()
}
