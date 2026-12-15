//! Turn performance metrics and Git branch display-model formatters for the chat status bar.

use gpui::{App, SharedString};
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatPhase, ChatTurnMetrics};
use nmd_protocol::workspace::WorkspaceGitBranch;

pub const STATUS_BAR_PLACEHOLDER: &str = "--";

/// Resolved display model for a single status bar metric or Git branch entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusBarItemDisplayModel {
    pub label: SharedString,
    pub tooltip: SharedString,
    pub is_placeholder: bool,
    pub pulse: bool,
}

pub fn format_latency_ms(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }

    let seconds = ms as f64 / 1_000.0;

    if seconds < 10.0 {
        return format!("{seconds:.2}s");
    }

    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }

    let total_seconds = (ms + 500) / 1_000;
    let minutes = total_seconds / 60;
    let rem_seconds = total_seconds % 60;

    format!("{minutes}m {rem_seconds}s")
}

pub fn format_generation_seconds(ms: u64) -> String {
    let seconds = ms as f64 / 1_000.0;

    if seconds < 10.0 {
        format!("{seconds:.2}s")
    } else {
        format!("{seconds:.1}s")
    }
}

pub fn format_cache_percent(ratio: f64) -> String {
    let pct = (ratio * 100.0).clamp(0.0, 100.0);

    if (pct > 0.0 && pct < 1.0) || (pct > 99.0 && pct < 100.0) {
        format!("{pct:.1}%")
    } else {
        format!("{}%", pct.round() as u32)
    }
}

pub fn format_integer_grouped(value: u64) -> String {
    let digits = value.to_string();

    if digits.len() <= 3 {
        return digits;
    }

    let mut out = String::with_capacity(digits.len() + digits.len() / 3);

    let len = digits.len();

    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }

        out.push(ch);
    }

    out
}

pub fn format_git_branch_display(
    branch: Option<&WorkspaceGitBranch>,
    has_workspace: bool,
    cx: &App,
) -> StatusBarItemDisplayModel {
    let Some(info) = branch else {
        return StatusBarItemDisplayModel {
            label: SharedString::new_static(STATUS_BAR_PLACEHOLDER),
            tooltip: if has_workspace {
                tr!(cx, "status_bar.git_branch_loading")
            } else {
                tr!(cx, "status_bar.not_git_repo")
            },
            is_placeholder: true,
            pulse: false,
        };
    };

    if let Some(name) = info.branch.as_deref().map(str::trim)
        && !name.is_empty()
    {
        let tooltip = if info.detached {
            tr!(cx, "status_bar.detached_tag_title", tag = name)
        } else {
            tr!(cx, "status_bar.git_branch_title", branch = name)
        };

        return StatusBarItemDisplayModel {
            label: SharedString::from(name.to_string()),
            tooltip,
            is_placeholder: false,
            pulse: false,
        };
    }

    if info.detached
        && let Some(short) = info.commit_short.as_deref().map(str::trim)
        && !short.is_empty()
    {
        let commit_ref = info
            .commit_full
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .unwrap_or(short);

        return StatusBarItemDisplayModel {
            label: SharedString::from(format!("@{short}")),
            tooltip: tr!(cx, "status_bar.detached_head_title", commit = commit_ref),
            is_placeholder: false,
            pulse: false,
        };
    }

    StatusBarItemDisplayModel {
        label: SharedString::new_static(STATUS_BAR_PLACEHOLDER),
        tooltip: tr!(cx, "status_bar.not_git_repo"),
        is_placeholder: true,
        pulse: false,
    }
}

pub fn format_ttft_display(
    metrics: Option<&ChatTurnMetrics>,
    phase: ChatPhase,
    cx: &App,
) -> StatusBarItemDisplayModel {
    let label_prefix = tr!(cx, "status_bar.ttft_label");

    if let Some(m) = metrics
        && let Some(ttft_ms) = m.ttft_ms
    {
        let formatted = format_latency_ms(ttft_ms);

        let tooltip = match m.api_ttft_ms {
            Some(api_ms) => tr!(
                cx,
                "status_bar.ttft_with_api_title",
                value = formatted.as_str(),
                api = format_latency_ms(api_ms)
            ),
            None => tr!(cx, "status_bar.ttft_title", value = formatted.as_str()),
        };

        return StatusBarItemDisplayModel {
            label: SharedString::from(format!("{label_prefix} {formatted}")),
            tooltip,
            is_placeholder: false,
            pulse: false,
        };
    }

    let awaiting_first_token =
        phase == ChatPhase::Prompting || metrics.is_some_and(|m| m.streaming);

    StatusBarItemDisplayModel {
        label: SharedString::from(format!("{label_prefix} {STATUS_BAR_PLACEHOLDER}")),
        tooltip: if awaiting_first_token {
            tr!(cx, "status_bar.ttft_waiting")
        } else {
            tr!(cx, "status_bar.ttft_unavailable")
        },
        is_placeholder: true,
        pulse: awaiting_first_token,
    }
}

pub fn format_cache_hit_rate_display(
    metrics: Option<&ChatTurnMetrics>,
    cx: &App,
) -> StatusBarItemDisplayModel {
    let label_prefix = tr!(cx, "status_bar.cache_hit_label");

    if let Some(m) = metrics
        && let Some(rate) = m.cache_hit_rate
        && rate.is_finite()
    {
        let percent = format_cache_percent(rate);
        let cached = format_integer_grouped(m.cached_read_tokens.unwrap_or(0));
        let total = format_integer_grouped(m.total_input_tokens.unwrap_or(0));

        let tooltip = match m.cache_write_tokens {
            Some(written) if written > 0 => tr!(
                cx,
                "status_bar.cache_hit_with_write_title",
                percent = percent.as_str(),
                cached = cached.as_str(),
                total = total.as_str(),
                written = format_integer_grouped(written)
            ),
            _ => tr!(
                cx,
                "status_bar.cache_hit_title",
                percent = percent.as_str(),
                cached = cached.as_str(),
                total = total.as_str()
            ),
        };

        return StatusBarItemDisplayModel {
            label: SharedString::from(format!("{label_prefix} {percent}")),
            tooltip,
            is_placeholder: false,
            pulse: false,
        };
    }

    StatusBarItemDisplayModel {
        label: SharedString::from(format!("{label_prefix} {STATUS_BAR_PLACEHOLDER}")),
        tooltip: tr!(cx, "status_bar.cache_hit_unavailable"),
        is_placeholder: true,
        pulse: false,
    }
}

/// Formats decode throughput matching DSH's `formatTokensPerSecond`:
/// whole integer from 10 up, up to one decimal below 10 (omitting trailing `.0`).
pub fn format_tokens_per_second_value(tps: f64) -> String {
    let clamped = tps.max(0.0);

    if clamped >= 10.0 {
        format!("{}", clamped.round() as u64)
    } else {
        let tenths = (clamped * 10.0).round() as u64;

        if tenths.is_multiple_of(10) {
            format!("{}", tenths / 10)
        } else {
            format!("{}.{}", tenths / 10, tenths % 10)
        }
    }
}

pub fn format_tokens_per_sec_display(
    metrics: Option<&ChatTurnMetrics>,
    cx: &App,
) -> StatusBarItemDisplayModel {
    let unit = tr!(cx, "status_bar.tokens_per_sec_unit");

    if let Some(m) = metrics
        && !m.tokens_per_sec_estimated
        && let Some(tps) = m.tokens_per_sec
        && tps.is_finite()
        && tps > 0.0
    {
        let rate_num = format_tokens_per_second_value(tps);
        let label = format!("{rate_num} {unit}");
        let tokens = format_integer_grouped(m.output_tokens.unwrap_or(0));
        let duration = format_generation_seconds(m.generation_ms.unwrap_or(0));

        let tooltip = tr!(
            cx,
            "status_bar.tokens_per_sec_title",
            rate = label.as_str(),
            tokens = tokens.as_str(),
            duration = duration.as_str()
        );

        return StatusBarItemDisplayModel {
            label: SharedString::from(label),
            tooltip,
            is_placeholder: false,
            pulse: false,
        };
    }

    StatusBarItemDisplayModel {
        label: SharedString::from(format!("{STATUS_BAR_PLACEHOLDER} {unit}")),
        tooltip: tr!(cx, "status_bar.tokens_per_sec_unavailable"),
        is_placeholder: true,
        pulse: false,
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use nmd_i18n::{ResolvedLocale, UiLocale};

    use super::*;

    #[test]
    fn numeric_and_latency_formatters_cover_ranges() {
        assert_eq!(format_latency_ms(420), "420ms");
        assert_eq!(format_latency_ms(1_250), "1.25s");
        assert_eq!(format_latency_ms(12_400), "12.4s");
        assert_eq!(format_latency_ms(72_000), "1m 12s");

        assert_eq!(format_generation_seconds(850), "0.85s");
        assert_eq!(format_generation_seconds(25_740), "25.7s");

        assert_eq!(format_cache_percent(0.0), "0%");
        assert_eq!(format_cache_percent(0.004), "0.4%");
        assert_eq!(format_cache_percent(0.842), "84%");
        assert_eq!(format_cache_percent(0.996), "99.6%");
        assert_eq!(format_cache_percent(1.0), "100%");

        assert_eq!(format_tokens_per_second_value(0.44), "0.4");
        assert_eq!(format_tokens_per_second_value(5.0), "5");
        assert_eq!(format_tokens_per_second_value(8.54), "8.5");
        assert_eq!(format_tokens_per_second_value(9.96), "10");
        assert_eq!(format_tokens_per_second_value(10.4), "10");
        assert_eq!(format_tokens_per_second_value(48.2), "48");
        assert_eq!(format_tokens_per_second_value(112.4), "112");

        assert_eq!(format_integer_grouped(42), "42");
        assert_eq!(format_integer_grouped(1_240), "1,240");
        assert_eq!(format_integer_grouped(1_024_500), "1,024,500");
    }

    #[gpui::test]
    fn status_bar_display_models_render_placeholders_pulse_and_tooltips(cx: &mut TestAppContext) {
        cx.update(|cx| {
            UiLocale::init(cx, ResolvedLocale::En);

            let waiting = format_ttft_display(None, ChatPhase::Prompting, cx);

            assert_eq!(waiting.label.as_ref(), "TTFT --");
            assert!(waiting.is_placeholder);
            assert!(waiting.pulse);
            assert!(waiting.tooltip.contains("Waiting"));

            let idle_cache = format_cache_hit_rate_display(None, cx);

            assert_eq!(idle_cache.label.as_ref(), "Cache --");
            assert!(idle_cache.is_placeholder);

            let metrics = ChatTurnMetrics {
                turn: 1,
                ttft_ms: Some(1_250),
                api_ttft_ms: Some(980),
                cache_hit_rate: Some(0.995),
                cached_read_tokens: Some(12_000),
                cache_write_tokens: Some(250),
                total_input_tokens: Some(12_060),
                output_tokens: Some(1_240),
                generation_ms: Some(25_700),
                tokens_per_sec: Some(48.2),
                tokens_per_sec_estimated: false,
                streaming: true,
                updated_at_ms: 10_000,
            };

            let ttft = format_ttft_display(Some(&metrics), ChatPhase::Prompting, cx);

            assert_eq!(ttft.label.as_ref(), "TTFT 1.25s");
            assert!(!ttft.is_placeholder);
            assert!(!ttft.pulse);
            assert!(ttft.tooltip.contains("API: 980ms"));

            let cache = format_cache_hit_rate_display(Some(&metrics), cx);

            assert_eq!(cache.label.as_ref(), "Cache 99.5%");
            assert!(cache.tooltip.contains("12,000 / 12,060"));
            assert!(cache.tooltip.contains("250 written"));

            let tps = format_tokens_per_sec_display(Some(&metrics), cx);

            assert_eq!(tps.label.as_ref(), "48 tok/s");
            assert!(!tps.tooltip.contains("Estimated"));
            assert!(tps.tooltip.contains("1,240"));
            assert!(tps.tooltip.contains("25.7s"));

            let sub_ten_metrics = ChatTurnMetrics {
                tokens_per_sec: Some(8.46),
                streaming: false,
                ..metrics
            };

            let sub_ten_tps = format_tokens_per_sec_display(Some(&sub_ten_metrics), cx);

            assert_eq!(sub_ten_tps.label.as_ref(), "8.5 tok/s");

            let detached = WorkspaceGitBranch {
                cwd: "/repo".to_string(),
                branch: None,
                detached: true,
                commit_short: Some("abc1234".to_string()),
                commit_full: Some("abc1234567890".to_string()),
            };

            let git = format_git_branch_display(Some(&detached), true, cx);

            assert_eq!(git.label.as_ref(), "@abc1234");
            assert!(git.tooltip.contains("abc1234567890"));
        });
    }
}
