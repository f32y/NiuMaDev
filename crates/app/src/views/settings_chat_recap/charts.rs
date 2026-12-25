//! Activity bar charts (24h / 7d / monthly), calendar intensity heatmap, and text mix bar.

use gpui::{
    AnyElement, App, Hsla, IntoElement, ParentElement, SharedString, Styled, Window, div, px,
};
use nmd_base::format::{format_compact_tokens, format_integer_grouped};
use nmd_i18n::{ResolvedLocale, tr};
use nmd_protocol::chat_recap::{RecapBucketPoint, RecapCoreSummary, RecapGranularity};
use nmd_ui::{
    ActiveTheme, HeatmapCell, IntensityHeatmapCard, ProportionBarCard, ProportionLegendLayout,
    ProportionSegment, SegmentOption, SegmentedControl, StackedBarChartCard, StackedBarColumn,
    StructuredTooltipData, StructuredTooltipFooterRow, StructuredTooltipRow,
    compute_heatmap_intensity,
};

use super::helpers::format_peak_bucket_label;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RecapChartMode {
    #[default]
    Activity,
    Characters,
}

impl RecapChartMode {
    pub(super) const ALL: [Self; 2] = [Self::Activity, Self::Characters];
}

fn should_show_x_label(granularity: RecapGranularity, idx: usize, total: usize) -> bool {
    match granularity {
        RecapGranularity::Week => true,
        RecapGranularity::Day => idx.is_multiple_of(3) || idx + 1 == total,
        RecapGranularity::Month => idx == 0 || (idx + 1).is_multiple_of(5) || idx + 1 == total,
    }
}

pub(super) fn render_activity_chart(
    granularity: RecapGranularity,
    buckets: &[RecapBucketPoint],
    peak_bucket: Option<&RecapBucketPoint>,
    mode: RecapChartMode,
    locale: ResolvedLocale,
    cx: &App,
    on_mode_change: impl Fn(RecapChartMode, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let theme = cx.theme();

    let bucket_total = |b: &RecapBucketPoint| -> u64 {
        match mode {
            RecapChartMode::Activity => b.total_interactions(),
            RecapChartMode::Characters => b.total_chars(),
        }
    };
    let max_val = buckets.iter().map(bucket_total).max().unwrap_or(1).max(1);
    let compact_bars = buckets.len() > 10;

    let prompts_label = tr!(cx, "chat_recap.series_prompts");
    let tools_label = tr!(cx, "chat_recap.series_tools");
    let input_label = tr!(cx, "chat_recap.series_input");
    let output_label = tr!(cx, "chat_recap.series_output");
    let thought_label = tr!(cx, "chat_recap.series_thought");
    let sessions_label = tr!(cx, "chat_recap.series_sessions");
    let total_chars_label = tr!(cx, "chat_recap.series_total_chars");

    let columns: Vec<StackedBarColumn> = buckets
        .iter()
        .enumerate()
        .map(|(idx, bucket)| {
            let segments: Vec<(Hsla, u64)> = match mode {
                RecapChartMode::Activity => vec![
                    (theme.accent, bucket.prompt_count),
                    (theme.ok, bucket.tool_call_count),
                ],
                RecapChartMode::Characters => vec![
                    (theme.accent, bucket.input_chars),
                    (theme.ok, bucket.output_chars),
                    (theme.fg_muted.opacity(0.45), bucket.thought_chars),
                ],
            };

            let (rows, footer_label, footer_value) = match mode {
                RecapChartMode::Activity => (
                    vec![
                        StructuredTooltipRow {
                            color: theme.accent,
                            label: prompts_label.clone(),
                            value: format_integer_grouped(bucket.prompt_count).into(),
                        },
                        StructuredTooltipRow {
                            color: theme.ok,
                            label: tools_label.clone(),
                            value: format_integer_grouped(bucket.tool_call_count).into(),
                        },
                    ],
                    sessions_label.clone(),
                    format_integer_grouped(bucket.active_session_count),
                ),
                RecapChartMode::Characters => (
                    vec![
                        StructuredTooltipRow {
                            color: theme.accent,
                            label: input_label.clone(),
                            value: format_integer_grouped(bucket.input_chars).into(),
                        },
                        StructuredTooltipRow {
                            color: theme.ok,
                            label: output_label.clone(),
                            value: format_integer_grouped(bucket.output_chars).into(),
                        },
                        StructuredTooltipRow {
                            color: theme.fg_muted.opacity(0.55),
                            label: thought_label.clone(),
                            value: format_integer_grouped(bucket.thought_chars).into(),
                        },
                    ],
                    total_chars_label.clone(),
                    format_integer_grouped(bucket.total_chars()),
                ),
            };

            let tooltip =
                StructuredTooltipData::new(format_peak_bucket_label(granularity, bucket, locale))
                    .min_width(px(172.0))
                    .rows(rows)
                    .footer(vec![StructuredTooltipFooterRow {
                        label: footer_label,
                        value: footer_value.into(),
                        emphasize: true,
                    }]);

            let top_label = (!compact_bars).then(|| {
                let top_total = bucket_total(bucket);

                if top_total > 0 {
                    format_compact_tokens(top_total).into()
                } else {
                    SharedString::new_static("0")
                }
            });

            let x_label: SharedString = if should_show_x_label(granularity, idx, buckets.len()) {
                bucket.label.clone().into()
            } else {
                SharedString::default()
            };

            StackedBarColumn {
                top_label,
                x_label,
                segments,
                tooltip,
            }
        })
        .collect();

    let selected_mode_idx = RecapChartMode::ALL
        .iter()
        .position(|&m| m == mode)
        .unwrap_or(0);

    let mode_control = SegmentedControl::new(
        "chat-recap-chart-mode",
        vec![
            SegmentOption::text(tr!(cx, "chat_recap.chart_mode_activity")),
            SegmentOption::text(tr!(cx, "chat_recap.chart_mode_chars")),
        ],
        selected_mode_idx,
    )
    .compact(true)
    .on_select(move |&idx: &usize, window, cx| {
        if let Some(&next) = RecapChartMode::ALL.get(idx) {
            on_mode_change(next, window, cx);
        }
    });

    let (title, subtitle) = match granularity {
        RecapGranularity::Day => (
            tr!(cx, "chat_recap.chart_day_title"),
            peak_bucket
                .map(|b| {
                    tr!(
                        cx,
                        "chat_recap.chart_peak_hour",
                        hour = format_peak_bucket_label(granularity, b, locale)
                    )
                })
                .unwrap_or_else(|| tr!(cx, "chat_recap.chart_day_desc")),
        ),
        RecapGranularity::Week => (
            tr!(cx, "chat_recap.chart_week_title"),
            peak_bucket
                .map(|b| {
                    tr!(
                        cx,
                        "chat_recap.chart_peak_day",
                        day = format_peak_bucket_label(granularity, b, locale)
                    )
                })
                .unwrap_or_else(|| tr!(cx, "chat_recap.chart_week_desc")),
        ),
        RecapGranularity::Month => (
            tr!(cx, "chat_recap.chart_month_title"),
            peak_bucket
                .map(|b| {
                    tr!(
                        cx,
                        "chat_recap.chart_peak_day",
                        day = format_peak_bucket_label(granularity, b, locale)
                    )
                })
                .unwrap_or_else(|| tr!(cx, "chat_recap.chart_month_desc")),
        ),
    };

    let legend_items: Vec<(Hsla, SharedString)> = match mode {
        RecapChartMode::Activity => vec![(theme.accent, prompts_label), (theme.ok, tools_label)],
        RecapChartMode::Characters => vec![
            (theme.accent, input_label),
            (theme.ok, output_label),
            (theme.fg_muted.opacity(0.45), thought_label),
        ],
    };

    let mut legend = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(12.0))
        .mt(px(10.0));

    for (color, label) in legend_items {
        legend = legend.child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(div().size(px(7.0)).rounded_full().bg(color))
                .child(label),
        );
    }

    StackedBarChartCard::new("recap-chart-bar", title, subtitle, columns, max_val)
        .plot_height(132.0)
        .compact_bars(compact_bars)
        .max_bar_width(px(44.0))
        .header_trailing(mode_control)
        .legend(legend)
        .into_any_element()
}

pub(super) fn render_rhythm_heatmap_card(
    granularity: RecapGranularity,
    buckets: &[RecapBucketPoint],
    active_days: u32,
    longest_streak: u32,
    peak_bucket: Option<&RecapBucketPoint>,
    locale: ResolvedLocale,
    cx: &App,
) -> AnyElement {
    let max_activity = buckets
        .iter()
        .map(RecapBucketPoint::total_interactions)
        .max()
        .unwrap_or(0);

    let cols_per_row: usize = if buckets.len() <= 7 { 7 } else { 11 };

    let cells: Vec<HeatmapCell> = buckets
        .iter()
        .map(|bucket| {
            let intensity = compute_heatmap_intensity(bucket.total_interactions(), max_activity);
            let day_label = format_peak_bucket_label(granularity, bucket, locale);

            let tooltip = tr!(
                cx,
                "chat_recap.heatmap_day_tooltip",
                day = day_label.as_str(),
                prompts = format_integer_grouped(bucket.prompt_count),
                tools = format_integer_grouped(bucket.tool_call_count)
            );

            HeatmapCell { intensity, tooltip }
        })
        .collect();

    let badge = peak_bucket.map(|peak| {
        tr!(
            cx,
            "chat_recap.peak_badge",
            label = format_peak_bucket_label(granularity, peak, locale)
        )
    });

    let first_day = buckets
        .first()
        .map(|b| format_peak_bucket_label(granularity, b, locale))
        .unwrap_or_default();
    let last_day = buckets
        .last()
        .map(|b| format_peak_bucket_label(granularity, b, locale))
        .unwrap_or_default();

    IntensityHeatmapCard::new(
        "recap-heatmap-cell",
        tr!(cx, "chat_recap.rhythm_title"),
        tr!(
            cx,
            "chat_recap.rhythm_summary",
            active = active_days,
            total = buckets.len(),
            streak = longest_streak
        ),
        cells,
        cols_per_row,
    )
    .badge(badge)
    .range_labels(first_day, last_day)
    .scale_labels(
        tr!(cx, "token_usage.heatmap_less"),
        tr!(cx, "token_usage.heatmap_more"),
    )
    .into_any_element()
}

pub(super) fn render_text_mix_card(summary: &RecapCoreSummary, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let total = summary.total_text_chars();

    let raw_segments = [
        (
            tr!(cx, "chat_recap.series_input"),
            summary.input_chars,
            theme.accent,
        ),
        (
            tr!(cx, "chat_recap.series_output"),
            summary.output_chars,
            theme.ok,
        ),
        (
            tr!(cx, "chat_recap.series_thought"),
            summary.thought_chars,
            theme.fg_muted.opacity(0.45),
        ),
    ];

    let segments: Vec<ProportionSegment> = raw_segments
        .into_iter()
        .map(|(label, value, color)| {
            let pct = if total > 0 {
                ((value as f64 / total as f64) * 100.0).round() as u32
            } else {
                0
            };

            let tooltip: SharedString =
                format!("{label}: {} ({pct}%)", format_integer_grouped(value)).into();

            ProportionSegment {
                label,
                value,
                value_display: format_compact_tokens(value).into(),
                tooltip,
                color,
            }
        })
        .collect();

    let mut footer_pills = Vec::new();

    if let Some(avg_in) = summary.avg_input_chars_per_prompt() {
        footer_pills.push(tr!(
            cx,
            "chat_recap.avg_prompt_chars",
            chars = format_compact_tokens(avg_in)
        ));
    }

    if summary.attachment_count > 0 || summary.file_ref_count > 0 {
        footer_pills.push(tr!(
            cx,
            "chat_recap.attachments_refs_hint",
            attachments = summary.attachment_count,
            refs = summary.file_ref_count
        ));
    }

    let ratio_subtitle = summary
        .output_input_ratio()
        .map(|ratio| {
            tr!(
                cx,
                "chat_recap.text_mix_ratio_desc",
                ratio = format!("{ratio:.1}")
            )
        })
        .unwrap_or_else(|| tr!(cx, "chat_recap.text_mix_desc"));

    ProportionBarCard::new(
        "recap-text-mix-seg",
        tr!(cx, "chat_recap.text_mix_title"),
        ratio_subtitle,
        segments,
    )
    .legend_layout(ProportionLegendLayout::SingleColumn)
    .footer_pills(footer_pills)
    .into_any_element()
}
