//! Turn performance metrics and Git branch display-model formatters for the chat status bar.

pub use nmd_base::format::format_integer_grouped;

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
