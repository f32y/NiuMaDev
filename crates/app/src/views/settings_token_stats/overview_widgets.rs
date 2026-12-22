//! KPI cards, daily intensity heatmap, token mix bar, and per-agent usage cards.

use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px, relative,
};
use nmd_chat_ui::{ProviderIcon, ProviderLogo};
use nmd_i18n::{ResolvedLocale, tr};
use nmd_protocol::token_usage::format_compact_token_count;
use nmd_ui::{ActiveTheme, Card, Icon, IconName, Theme, tooltip_text};

use crate::views::token_stats_helpers::{
    TokenAgentSummaryRow, TokenHeatmapDay, TokenHeatmapIntensity, TokenStatsTotals,
    format_integer_tokens, format_short_date_label, format_usd_cost,
};

pub(super) fn render_stat_card(
    debug_key: &'static str,
    label: SharedString,
    value: String,
    hint: Option<SharedString>,
    icon: IconName,
    theme: &Theme,
) -> AnyElement {
    let mut label_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(6.0))
        .gap_y(px(3.0))
        .mt(px(2.0))
        .text_size(px(11.0))
        .text_color(theme.fg_muted)
        .child(
            div()
                .debug_selector(move || format!("token-stats-kpi-label:{debug_key}"))
                .whitespace_nowrap()
                .child(label),
        );

    if let Some(hint_text) = hint {
        label_row = label_row.child(
            div()
                .debug_selector(move || format!("token-stats-kpi-hint:{debug_key}"))
                .flex_shrink_0()
                .max_w_full()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(theme.bg_control)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.0))
                .text_color(theme.fg_primary)
                .whitespace_nowrap()
                .child(hint_text),
        );
    }

    Card::new()
        .hairline()
        .fill_height()
        .padding(12.0)
        .debug_selector(move || format!("token-stats-kpi-card:{debug_key}"))
        .child(
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(34.0))
                        .flex_shrink_0()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_panel)
                        .child(Icon::new(icon).size(px(15.0)).color(theme.fg_muted)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(15.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .truncate()
                                .child(value),
                        )
                        .child(label_row),
                ),
        )
        .into_any_element()
}

fn intensity_colors(intensity: TokenHeatmapIntensity, theme: &Theme) -> (Hsla, Hsla) {
    match intensity {
        TokenHeatmapIntensity::Zero => (theme.bg_control.opacity(0.55), theme.border_subtle),
        TokenHeatmapIntensity::One => (theme.accent.opacity(0.22), theme.accent.opacity(0.30)),
        TokenHeatmapIntensity::Two => (theme.accent.opacity(0.45), theme.accent.opacity(0.50)),
        TokenHeatmapIntensity::Three => (theme.accent.opacity(0.70), theme.accent.opacity(0.72)),
        TokenHeatmapIntensity::Four => (theme.accent, theme.accent),
    }
}

pub(super) fn render_daily_intensity_grid(
    days: &[TokenHeatmapDay],
    best_day: Option<&TokenHeatmapDay>,
    range_days: u32,
    locale: ResolvedLocale,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let first_day = days
        .first()
        .map(|d| format_short_date_label(&d.date, locale))
        .unwrap_or_default();

    let last_day = days
        .last()
        .map(|d| format_short_date_label(&d.date, locale))
        .unwrap_or_default();

    let mut header = div()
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
                        .child(tr!(cx, "token_usage.heatmap_title")),
                )
                .child(
                    div()
                        .mt(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "token_usage.heatmap_desc", days = range_days)),
                ),
        );

    if let Some(best) = best_day.filter(|d| d.total_tokens > 0) {
        header = header.child(
            div()
                .flex_shrink_0()
                .px(px(8.0))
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
                    "token_usage.heatmap_best",
                    day = format_short_date_label(&best.date, locale)
                )),
        );
    }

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

    let cell_height = if cols_per_row <= 7 { 22.0 } else { 16.0 };

    let mut grid = div().flex().flex_col().gap(px(4.0));

    for (row_idx, chunk) in days.chunks(cols_per_row).enumerate() {
        let mut row = div().flex().items_center().gap(px(4.0)).w_full();

        for (col_idx, day) in chunk.iter().enumerate() {
            let (fill, border) = intensity_colors(day.intensity, theme);

            let base_tip = tr!(
                cx,
                "token_usage.heatmap_day_tooltip",
                day = day.date.as_str(),
                tokens = format_integer_tokens(day.total_tokens)
            );

            let tooltip_str = if day.total_cost > 0.0 {
                format!("{base_tip} ({})", format_usd_cost(day.total_cost))
            } else {
                base_tip.to_string()
            };

            row = row.child(
                div()
                    .id(("token-heatmap-cell", row_idx * 100 + col_idx))
                    .flex_1()
                    .h(px(cell_height))
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(border)
                    .bg(fill)
                    .tooltip(tooltip_text(tooltip_str)),
            );
        }

        // Pad short trailing row so cell widths stay uniform.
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
        let (fill, border) = intensity_colors(level, theme);

        swatches = swatches.child(
            div()
                .size(px(10.0))
                .rounded(px(2.0))
                .border_1()
                .border_color(border)
                .bg(fill),
        );
    }

    let footer = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .mt(px(12.0))
        .text_size(px(10.0))
        .text_color(theme.fg_muted)
        .child(first_day)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(tr!(cx, "token_usage.heatmap_less"))
                .child(swatches)
                .child(tr!(cx, "token_usage.heatmap_more")),
        )
        .child(last_day);

    Card::new()
        .hairline()
        .fill_height()
        .padding(14.0)
        .debug_selector(|| "token-stats-heatmap-surface".to_string())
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

pub(super) fn render_token_mix_bar(totals: &TokenStatsTotals, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let mut segments: Vec<(&'static str, SharedString, u64, Hsla)> = vec![
        (
            "input",
            tr!(cx, "token_usage.input_label"),
            totals.input_tokens,
            theme.accent,
        ),
        (
            "output",
            tr!(cx, "token_usage.output_label"),
            totals.output_tokens,
            theme.ok,
        ),
        (
            "cache",
            tr!(cx, "token_usage.cache_label"),
            totals.cache_tokens,
            theme.fg_muted.opacity(0.45),
        ),
    ];

    if totals.other_tokens > 0 {
        segments.push((
            "other",
            tr!(cx, "token_usage.other_label"),
            totals.other_tokens,
            theme.warn.opacity(0.75),
        ));
    }

    let mix_total: u64 = segments.iter().map(|(_, _, value, _)| *value).sum();

    let bar = if mix_total > 0 {
        let mut bar_el = div()
            .flex()
            .h(px(11.0))
            .w_full()
            .rounded_full()
            .overflow_hidden()
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control);

        for (idx, (_, label, value, color)) in segments.iter().enumerate() {
            if *value == 0 {
                continue;
            }

            let pct = ((*value as f64 / mix_total as f64) * 100.0).round() as u32;
            let tip = format!("{label}: {} ({pct}%)", format_integer_tokens(*value));

            bar_el = bar_el.child(
                div()
                    .id(("token-mix-seg", idx))
                    .h_full()
                    .w(relative(*value as f32 / mix_total as f32))
                    .bg(*color)
                    .tooltip(tooltip_text(tip)),
            );
        }

        bar_el.into_any_element()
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

    let mut legend_rows = div().flex().flex_col().gap(px(6.0)).mt(px(12.0));

    for chunk in segments.chunks(2) {
        let mut row = div().flex().items_center().gap(px(12.0)).w_full();

        for (_, label, value, color) in chunk {
            let pct = if mix_total > 0 {
                ((*value as f64 / mix_total as f64) * 100.0).round() as u32
            } else {
                0
            };

            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_1()
                    .min_w_0()
                    .gap(px(6.0))
                    .text_size(px(11.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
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
                            .gap(px(3.0))
                            .flex_shrink_0()
                            .font_family(theme.mono_font_family.clone())
                            .child(
                                div()
                                    .text_color(theme.fg_primary)
                                    .child(format_compact_token_count(*value)),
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

        if chunk.len() == 1 {
            row = row.child(div().flex_1());
        }

        legend_rows = legend_rows.child(row);
    }

    Card::new()
        .hairline()
        .fill_height()
        .padding(14.0)
        .debug_selector(|| "token-stats-token-mix-surface".to_string())
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .justify_between()
                .w_full()
                .child(
                    div()
                        .mb(px(12.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "token_usage.token_mix_title")),
                        )
                        .child(
                            div()
                                .mt(px(2.0))
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "token_usage.token_mix_desc")),
                        ),
                )
                .child(div().flex().flex_col().child(bar).child(legend_rows)),
        )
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
        .child(
            div()
                .mt(px(8.0))
                .h(px(6.0))
                .w_full()
                .rounded_full()
                .overflow_hidden()
                .bg(theme.bg_control)
                .child(
                    div()
                        .h_full()
                        .w(relative(bar_ratio))
                        .rounded_full()
                        .bg(theme.accent),
                ),
        )
        .into_any_element()
}
