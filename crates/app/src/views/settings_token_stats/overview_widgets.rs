//! KPI cards, daily intensity heatmap, token mix bar, and per-agent usage cards.

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{ResolvedLocale, tr};
use nmd_protocol::token_usage::format_compact_token_count;
use nmd_ui::{
    ActiveTheme, HeatmapCell, IconName, IntensityHeatmapCard, MetricCard, ProportionBarCard,
    ProportionLegendLayout, ProportionSegment, Theme, proportion_track,
};

use crate::views::token_stats_helpers::{
    TokenAgentSummaryRow, TokenHeatmapDay, TokenStatsTotals, format_integer_tokens,
    format_short_date_label, format_usd_cost,
};

pub(super) fn render_stat_card(
    debug_key: &'static str,
    label: SharedString,
    value: String,
    hint: Option<SharedString>,
    icon: IconName,
    _theme: &Theme,
) -> AnyElement {
    MetricCard::new(icon, value, label)
        .hint(hint)
        .card_debug_selector(format!("token-stats-kpi-card:{debug_key}"))
        .label_debug_selector(format!("token-stats-kpi-label:{debug_key}"))
        .hint_debug_selector(format!("token-stats-kpi-hint:{debug_key}"))
        .into_any_element()
}

pub(super) fn render_daily_intensity_grid(
    days: &[TokenHeatmapDay],
    best_day: Option<&TokenHeatmapDay>,
    range_days: u32,
    locale: ResolvedLocale,
    cx: &App,
) -> AnyElement {
    let first_day = days
        .first()
        .map(|d| format_short_date_label(&d.date, locale))
        .unwrap_or_default();
    let last_day = days
        .last()
        .map(|d| format_short_date_label(&d.date, locale))
        .unwrap_or_default();

    let badge = best_day.filter(|d| d.total_tokens > 0).map(|best| {
        tr!(
            cx,
            "token_usage.heatmap_best",
            day = format_short_date_label(&best.date, locale)
        )
    });

    // Group cells into balanced rows: 7D -> 1x7, 30D -> 2x15, 42D -> 2x21.
    let cols_per_row: usize = if days.len() <= 7 {
        7
    } else if days.len() <= 14 {
        days.len()
    } else if days.len() <= 30 {
        15
    } else {
        21
    };

    let cells: Vec<HeatmapCell> = days
        .iter()
        .map(|day| {
            let base_tip = tr!(
                cx,
                "token_usage.heatmap_day_tooltip",
                day = day.date.as_str(),
                tokens = format_integer_tokens(day.total_tokens)
            );

            let tooltip: SharedString = if day.total_cost > 0.0 {
                format!("{base_tip} ({})", format_usd_cost(day.total_cost)).into()
            } else {
                base_tip
            };

            HeatmapCell {
                intensity: day.intensity,
                tooltip,
            }
        })
        .collect();

    IntensityHeatmapCard::new(
        "token-heatmap-cell",
        tr!(cx, "token_usage.heatmap_title"),
        tr!(cx, "token_usage.heatmap_desc", days = range_days),
        cells,
        cols_per_row,
    )
    .badge(badge)
    .range_labels(first_day, last_day)
    .scale_labels(
        tr!(cx, "token_usage.heatmap_less"),
        tr!(cx, "token_usage.heatmap_more"),
    )
    .debug_selector("token-stats-heatmap-surface")
    .into_any_element()
}

pub(super) fn render_token_mix_bar(totals: &TokenStatsTotals, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let mut raw_segments = vec![
        (
            tr!(cx, "token_usage.input_label"),
            totals.input_tokens,
            theme.accent,
        ),
        (
            tr!(cx, "token_usage.output_label"),
            totals.output_tokens,
            theme.ok,
        ),
        (
            tr!(cx, "token_usage.cache_label"),
            totals.cache_tokens,
            theme.fg_muted.opacity(0.45),
        ),
    ];

    if totals.other_tokens > 0 {
        raw_segments.push((
            tr!(cx, "token_usage.other_label"),
            totals.other_tokens,
            theme.warn.opacity(0.75),
        ));
    }

    let mix_total: u64 = raw_segments.iter().map(|(_, value, _)| *value).sum();

    let segments: Vec<ProportionSegment> = raw_segments
        .into_iter()
        .map(|(label, value, color)| {
            let pct = if mix_total > 0 {
                ((value as f64 / mix_total as f64) * 100.0).round() as u32
            } else {
                0
            };

            let tooltip: SharedString =
                format!("{label}: {} ({pct}%)", format_integer_tokens(value)).into();

            ProportionSegment {
                label,
                value,
                value_display: format_compact_token_count(value).into(),
                tooltip,
                color,
            }
        })
        .collect();

    ProportionBarCard::new(
        "token-mix-seg",
        tr!(cx, "token_usage.token_mix_title"),
        tr!(cx, "token_usage.token_mix_desc"),
        segments,
    )
    .legend_layout(ProportionLegendLayout::TwoColumn)
    .debug_selector("token-stats-token-mix-surface")
    .into_any_element()
}

pub(super) fn render_agent_usage_card(
    index: usize,
    row: &TokenAgentSummaryRow,
    cx: &App,
    on_select: impl Fn(String, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let theme = cx.theme();
    let share_pct = (row.share * 100.0).round() as u32;

    let bar_ratio = if row.total_tokens > 0 {
        (row.share as f32).clamp(0.02, 1.0)
    } else {
        0.0
    };

    let logo = ProviderLogo::from_icon_key(&row.agent);
    let agent_id = row.agent.clone();

    let active_days_text = if row.active_days == 1 {
        tr!(cx, "token_usage.provider_active_days_one")
    } else {
        tr!(
            cx,
            "token_usage.provider_active_days_other",
            days = row.active_days
        )
    };

    let model_subtitle = row
        .top_model
        .clone()
        .map(SharedString::from)
        .unwrap_or_else(|| tr!(cx, "token_usage.provider_no_model"));

    let hover_bg = theme.bg_control_hover;
    let hover_border = theme.border_strong;

    div()
        .id(("token-stats-agent-card", index))
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .p(px(13.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_frame.opacity(0.55))
        .cursor_pointer()
        .hover(move |style| style.bg(hover_bg).border_color(hover_border))
        .on_click(move |_event, window, cx| {
            on_select(agent_id.clone(), window, cx);
        })
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(28.0))
                                .flex_shrink_0()
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(theme.border_subtle)
                                .bg(theme.bg_panel)
                                .child(
                                    ProviderIcon::new(logo)
                                        .size(px(14.0))
                                        .color(theme.fg_primary),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.fg_primary)
                                        .truncate()
                                        .child(row.label.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.fg_muted)
                                        .truncate()
                                        .child(model_subtitle),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(6.0))
                        .bg(theme.bg_control)
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(format!("{share_pct}%")),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .mt(px(10.0))
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(tr!(
                            cx,
                            "token_usage.provider_tokens_label",
                            tokens = format_compact_token_count(row.total_tokens)
                        )),
                )
                .child(active_days_text)
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .child(format_usd_cost(row.total_cost)),
                ),
        )
        .child(proportion_track(bar_ratio, px(6.0), theme.accent, theme).mt(px(8.0)))
        .into_any_element()
}
