//! Activity bar charts (24h / 7d / monthly), calendar intensity heatmap, and text mix bar.

use gpui::{
    AnyElement, AnyView, App, AppContext, Context, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window,
    div, px, relative,
};
use nmd_base::format::{format_compact_tokens, format_integer_grouped};
use nmd_i18n::{ResolvedLocale, tr};
use nmd_protocol::chat_recap::{RecapBucketPoint, RecapCoreSummary, RecapGranularity};
use nmd_ui::{ActiveTheme, Card, SegmentOption, SegmentedControl, tooltip_surface, tooltip_text};

use super::helpers::format_peak_bucket_label;
use crate::views::token_stats_helpers::{
    TokenHeatmapIntensity, compute_heatmap_intensity, heatmap_intensity_colors,
};

const CHART_BAR_PLOT_HEIGHT_PX: f32 = 132.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RecapChartMode {
    #[default]
    Activity,
    Characters,
}

impl RecapChartMode {
    pub(super) const ALL: [Self; 2] = [Self::Activity, Self::Characters];
}

struct RecapTooltipRow {
    color: Hsla,
    label: SharedString,
    value: String,
}

struct RecapBarTooltipView {
    title: String,
    rows: Vec<RecapTooltipRow>,
    footer_label: SharedString,
    footer_value: String,
}

impl Render for RecapBarTooltipView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.fg_primary;
        let muted = theme.fg_muted;
        let divider = theme.border_subtle;

        let mut body = div().flex().flex_col().gap(px(4.0)).py(px(6.0));

        for row in &self.rows {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .text_size(px(11.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .text_color(muted)
                            .child(
                                div()
                                    .size(px(7.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(row.color),
                            )
                            .child(row.label.clone()),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(row.value.clone()),
                    ),
            );
        }

        tooltip_surface(theme)
            .flex()
            .flex_col()
            .min_w(px(172.0))
            .px(px(10.0))
            .py(px(8.0))
            .child(
                div()
                    .pb(px(6.0))
                    .border_b_1()
                    .border_color(divider)
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child(self.title.clone()),
            )
            .child(body)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .pt(px(6.0))
                    .border_t_1()
                    .border_color(divider)
                    .text_size(px(11.0))
                    .child(div().text_color(muted).child(self.footer_label.clone()))
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(self.footer_value.clone()),
                    ),
            )
    }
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

    let bar_gap = if compact_bars { px(3.0) } else { px(10.0) };

    let prompts_label = tr!(cx, "chat_recap.series_prompts");
    let tools_label = tr!(cx, "chat_recap.series_tools");
    let input_label = tr!(cx, "chat_recap.series_input");
    let output_label = tr!(cx, "chat_recap.series_output");
    let thought_label = tr!(cx, "chat_recap.series_thought");
    let sessions_label = tr!(cx, "chat_recap.series_sessions");
    let total_chars_label = tr!(cx, "chat_recap.series_total_chars");

    let mut columns = div().flex().items_end().gap(bar_gap).w_full();

    for (idx, bucket) in buckets.iter().enumerate() {
        let raw_segments: Vec<(Hsla, u64)> = match mode {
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

        let mut segment_specs: Vec<(Hsla, f32)> = raw_segments
            .into_iter()
            .filter_map(|(color, val)| {
                if val == 0 {
                    return None;
                }

                let h = ((val as f32 / max_val as f32) * CHART_BAR_PLOT_HEIGHT_PX)
                    .clamp(2.5, CHART_BAR_PLOT_HEIGHT_PX);

                Some((color, h))
            })
            .collect();

        let sum_h: f32 = segment_specs.iter().map(|(_, h)| *h).sum();

        if sum_h > CHART_BAR_PLOT_HEIGHT_PX {
            let scale = CHART_BAR_PLOT_HEIGHT_PX / sum_h;

            for (_, h) in &mut segment_specs {
                *h *= scale;
            }
        }

        let mut bar_fill = div()
            .flex()
            .flex_col()
            .w_full()
            .rounded_t(px(if compact_bars { 2.0 } else { 3.0 }))
            .overflow_hidden();

        for (color, h) in segment_specs.into_iter().rev() {
            bar_fill = bar_fill.child(div().w_full().h(px(h)).flex_shrink_0().bg(color));
        }

        let tooltip_title = format_peak_bucket_label(granularity, bucket, locale);

        let (tooltip_rows, footer_label, footer_value) = match mode {
            RecapChartMode::Activity => (
                vec![
                    (
                        theme.accent,
                        prompts_label.clone(),
                        format_integer_grouped(bucket.prompt_count),
                    ),
                    (
                        theme.ok,
                        tools_label.clone(),
                        format_integer_grouped(bucket.tool_call_count),
                    ),
                ],
                sessions_label.clone(),
                format_integer_grouped(bucket.active_session_count),
            ),
            RecapChartMode::Characters => (
                vec![
                    (
                        theme.accent,
                        input_label.clone(),
                        format_integer_grouped(bucket.input_chars),
                    ),
                    (
                        theme.ok,
                        output_label.clone(),
                        format_integer_grouped(bucket.output_chars),
                    ),
                    (
                        theme.fg_muted.opacity(0.55),
                        thought_label.clone(),
                        format_integer_grouped(bucket.thought_chars),
                    ),
                ],
                total_chars_label.clone(),
                format_integer_grouped(bucket.total_chars()),
            ),
        };

        let stack = div()
            .id(("recap-chart-bar", idx))
            .flex()
            .flex_col()
            .justify_end()
            .w_full()
            .h(px(CHART_BAR_PLOT_HEIGHT_PX))
            .rounded_t(px(if compact_bars { 2.5 } else { 4.0 }))
            .overflow_hidden()
            .bg(theme.bg_control.opacity(0.55))
            .tooltip(move |_window, cx| -> AnyView {
                let rows = tooltip_rows
                    .iter()
                    .map(|(color, label, value)| RecapTooltipRow {
                        color: *color,
                        label: label.clone(),
                        value: value.clone(),
                    })
                    .collect();

                cx.new(|_| RecapBarTooltipView {
                    title: tooltip_title.clone(),
                    rows,
                    footer_label: footer_label.clone(),
                    footer_value: footer_value.clone(),
                })
                .into()
            })
            .child(bar_fill);

        let show_x = should_show_x_label(granularity, idx, buckets.len());

        let x_text = if show_x {
            bucket.label.clone()
        } else {
            String::new()
        };

        let mut col = div()
            .flex()
            .flex_col()
            .items_center()
            .flex_1()
            .min_w_0()
            .gap(px(5.0));

        if !compact_bars {
            let top_total = bucket_total(bucket);

            col = col.child(
                div()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.0))
                    .text_color(theme.fg_muted)
                    .truncate()
                    .child(if top_total > 0 {
                        format_compact_tokens(top_total)
                    } else {
                        "0".to_string()
                    }),
            );
        }

        let bar_host = if compact_bars {
            div().w_full().child(stack)
        } else {
            div().w_full().max_w(px(44.0)).child(stack)
        };

        col = col.child(bar_host).child(
            div()
                .h(px(13.0))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(9.5))
                .text_color(theme.fg_muted)
                .whitespace_nowrap()
                .child(x_text),
        );

        columns = columns.child(col);
    }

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

    Card::new()
        .hairline()
        .padding(14.0)
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(10.0))
                        .mb(px(12.0))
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
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .mt(px(2.0))
                                        .text_size(px(11.0))
                                        .text_color(theme.fg_muted)
                                        .child(subtitle),
                                ),
                        )
                        .child(mode_control),
                )
                .child(columns)
                .child(legend),
        )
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
    let theme = cx.theme();

    let max_activity = buckets
        .iter()
        .map(RecapBucketPoint::total_interactions)
        .max()
        .unwrap_or(0);

    let cols_per_row: usize = if buckets.len() <= 7 { 7 } else { 11 };

    let cell_height = if cols_per_row <= 7 { 22.0 } else { 16.0 };

    let mut grid = div().flex().flex_col().gap(px(4.0));

    for (row_idx, chunk) in buckets.chunks(cols_per_row).enumerate() {
        let mut row = div().flex().items_center().gap(px(4.0)).w_full();

        for (col_idx, bucket) in chunk.iter().enumerate() {
            let intensity = compute_heatmap_intensity(bucket.total_interactions(), max_activity);
            let (fill, border) = heatmap_intensity_colors(intensity, theme);
            let day_label = format_peak_bucket_label(granularity, bucket, locale);

            let tip = tr!(
                cx,
                "chat_recap.heatmap_day_tooltip",
                day = day_label.as_str(),
                prompts = format_integer_grouped(bucket.prompt_count),
                tools = format_integer_grouped(bucket.tool_call_count)
            );

            row = row.child(
                div()
                    .id(("recap-heatmap-cell", row_idx * 100 + col_idx))
                    .flex_1()
                    .h(px(cell_height))
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(border)
                    .bg(fill)
                    .tooltip(tooltip_text(tip)),
            );
        }

        for _ in chunk.len()..cols_per_row {
            row = row.child(div().flex_1().h(px(cell_height)));
        }

        grid = grid.child(row);
    }

    let levels = [
        TokenHeatmapIntensity::Zero,
        TokenHeatmapIntensity::One,
        TokenHeatmapIntensity::Two,
        TokenHeatmapIntensity::Three,
        TokenHeatmapIntensity::Four,
    ];

    let mut swatches = div().flex().items_center().gap(px(3.0));

    for level in levels {
        let (fill, border) = heatmap_intensity_colors(level, theme);

        swatches = swatches.child(
            div()
                .size(px(10.0))
                .rounded(px(2.0))
                .border_1()
                .border_color(border)
                .bg(fill),
        );
    }

    let mut header = div()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(8.0))
        .mb(px(10.0))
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
                        .child(tr!(cx, "chat_recap.rhythm_title")),
                )
                .child(
                    div()
                        .mt(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(
                            cx,
                            "chat_recap.rhythm_summary",
                            active = active_days,
                            total = buckets.len(),
                            streak = longest_streak
                        )),
                ),
        );

    if let Some(peak) = peak_bucket {
        header = header.child(
            div()
                .flex_shrink_0()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(tr!(
                    cx,
                    "chat_recap.peak_badge",
                    label = format_peak_bucket_label(granularity, peak, locale)
                )),
        );
    }

    let first_day = buckets
        .first()
        .map(|b| format_peak_bucket_label(granularity, b, locale))
        .unwrap_or_default();

    let last_day = buckets
        .last()
        .map(|b| format_peak_bucket_label(granularity, b, locale))
        .unwrap_or_default();

    let footer = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .mt(px(10.0))
        .text_size(px(10.0))
        .text_color(theme.fg_muted)
        .child(first_day)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(tr!(cx, "token_usage.heatmap_less"))
                .child(swatches)
                .child(tr!(cx, "token_usage.heatmap_more")),
        )
        .child(last_day);

    Card::new()
        .hairline()
        .fill_height()
        .padding(14.0)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .justify_between()
                .w_full()
                .child(header)
                .child(grid)
                .child(footer),
        )
        .into_any_element()
}

pub(super) fn render_text_mix_card(summary: &RecapCoreSummary, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let segments = [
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

    let total = summary.total_text_chars();

    let bar: AnyElement = if total > 0 {
        let mut el = div()
            .flex()
            .h(px(11.0))
            .w_full()
            .rounded_full()
            .overflow_hidden()
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control);

        for (idx, (label, value, color)) in segments.iter().enumerate() {
            if *value == 0 {
                continue;
            }

            let pct = ((*value as f64 / total as f64) * 100.0).round() as u32;
            let tip = format!("{label}: {} ({pct}%)", format_integer_grouped(*value));

            el = el.child(
                div()
                    .id(("recap-text-mix-seg", idx))
                    .h_full()
                    .w(relative(*value as f32 / total as f32))
                    .bg(*color)
                    .tooltip(tooltip_text(tip)),
            );
        }

        el.into_any_element()
    } else {
        div()
            .h(px(11.0))
            .w_full()
            .rounded_full()
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control.opacity(0.40))
            .into_any_element()
    };

    let mut rows = div().flex().flex_col().gap(px(6.0)).mt(px(10.0));

    for (label, value, color) in &segments {
        let pct = if total > 0 {
            ((*value as f64 / total as f64) * 100.0).round() as u32
        } else {
            0
        };

        rows = rows.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .text_size(px(11.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .text_color(theme.fg_muted)
                        .child(
                            div()
                                .size(px(7.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(*color),
                        )
                        .child(div().truncate().child(label.clone())),
                )
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .gap(px(4.0))
                        .flex_shrink_0()
                        .font_family(theme.mono_font_family.clone())
                        .child(
                            div()
                                .text_color(theme.fg_primary)
                                .child(format_compact_tokens(*value)),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(theme.fg_muted)
                                .child(format!("({pct}%)")),
                        ),
                ),
        );
    }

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

    let mut content_col = div().flex().flex_col().child(bar).child(rows);

    if !footer_pills.is_empty() {
        let mut footer = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .mt(px(10.0));

        for pill in footer_pills {
            footer = footer.child(
                div()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(5.0))
                    .bg(theme.bg_control)
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.0))
                    .text_color(theme.fg_muted)
                    .child(pill),
            );
        }

        content_col = content_col.child(footer);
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

    Card::new()
        .hairline()
        .fill_height()
        .padding(14.0)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .justify_between()
                .w_full()
                .child(
                    div()
                        .mb(px(10.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "chat_recap.text_mix_title")),
                        )
                        .child(
                            div()
                                .mt(px(2.0))
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(ratio_subtitle),
                        ),
                )
                .child(content_col),
        )
        .into_any_element()
}
