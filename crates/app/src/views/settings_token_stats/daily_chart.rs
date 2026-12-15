//! 10-day stacked daily token bar chart with interactive series legend toggles.

use gpui::{
    AnyElement, AnyView, App, AppContext, Context, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window,
    div, px,
};
use nmd_i18n::tr;
use nmd_protocol::token_usage::format_compact_token_count;
use nmd_ui::{ActiveTheme, Card, Theme, hex_hsla};

use crate::views::token_stats_helpers::{
    TokenDailyChartPoint, format_integer_tokens, format_usd_cost,
};

const CHART_BAR_PLOT_HEIGHT_PX: f32 = 136.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DailySeriesKey {
    Input,
    Output,
    Cache,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DailySeriesSet(u8);

impl DailySeriesSet {
    pub(super) const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(super) const fn contains(self, key: DailySeriesKey) -> bool {
        (self.0 & key.bit()) != 0
    }

    pub(super) fn toggle(&mut self, key: DailySeriesKey) {
        self.0 ^= key.bit();
    }
}

impl DailySeriesKey {
    const fn bit(self) -> u8 {
        match self {
            Self::Input => 1 << 0,
            Self::Output => 1 << 1,
            Self::Cache => 1 << 2,
            Self::Other => 1 << 3,
        }
    }

    const fn read(self, point: &TokenDailyChartPoint) -> u64 {
        match self {
            Self::Input => point.input_tokens,
            Self::Output => point.output_tokens,
            Self::Cache => point.cache_tokens,
            Self::Other => point.other_tokens,
        }
    }

    fn color(self, theme: &Theme) -> Hsla {
        match self {
            Self::Input => theme.accent,
            Self::Output => theme.ok,
            Self::Cache => theme.fg_muted.opacity(0.45),
            Self::Other => theme.warn.opacity(0.75),
        }
    }

    fn label(self, cx: &App) -> SharedString {
        match self {
            Self::Input => tr!(cx, "token_usage.input_label"),
            Self::Output => tr!(cx, "token_usage.output_label"),
            Self::Cache => tr!(cx, "token_usage.cache_label"),
            Self::Other => tr!(cx, "token_usage.other_label"),
        }
    }
}

struct DailyBarTooltipRow {
    color: Hsla,
    label: SharedString,
    value: String,
}

struct DailyBarTooltipView {
    date: String,
    compact_total: String,
    rows: Vec<DailyBarTooltipRow>,
    total_label: SharedString,
    exact_total: String,
    cost_label: SharedString,
    cost_value: Option<String>,
}

impl Render for DailyBarTooltipView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let (bg, fg, muted, divider) = if theme.is_dark() {
            (
                hex_hsla(0x26262c),
                hex_hsla(0xffffff),
                hex_hsla(0xa1a1aa),
                hex_hsla(0xffffff).opacity(0.10),
            )
        } else {
            (
                hex_hsla(0x18181b),
                hex_hsla(0xffffff),
                hex_hsla(0xa1a1aa),
                hex_hsla(0xffffff).opacity(0.12),
            )
        };

        let mut rows_box = div().flex().flex_col().gap(px(4.0)).py(px(6.0));

        for row in &self.rows {
            rows_box = rows_box.child(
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

        let mut footer = div()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .pt(px(6.0))
            .border_t_1()
            .border_color(divider)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .text_size(px(11.0))
                    .child(div().text_color(muted).child(self.total_label.clone()))
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(self.exact_total.clone()),
                    ),
            );

        if let Some(cost) = &self.cost_value {
            footer = footer.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .text_size(px(11.0))
                    .child(div().text_color(muted).child(self.cost_label.clone()))
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(cost.clone()),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .min_w(px(176.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .bg(bg)
            .shadow(theme.shadow_popover.clone())
            .font(theme.ui_font())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(16.0))
                    .pb(px(6.0))
                    .border_b_1()
                    .border_color(divider)
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child(self.date.clone()),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted)
                            .child(self.compact_total.clone()),
                    ),
            )
            .child(rows_box)
            .child(footer)
    }
}

pub(super) fn render_daily_chart(
    days: &[TokenDailyChartPoint],
    hidden_keys: DailySeriesSet,
    cx: &App,
    on_toggle_series: impl Fn(DailySeriesKey, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let theme = cx.theme();
    let has_other = days.iter().any(|day| day.other_tokens > 0);

    let mut all_series = vec![
        DailySeriesKey::Input,
        DailySeriesKey::Output,
        DailySeriesKey::Cache,
    ];

    if has_other {
        all_series.push(DailySeriesKey::Other);
    }

    let visible_series: Vec<DailySeriesKey> = all_series
        .iter()
        .copied()
        .filter(|&key| !hidden_keys.contains(key))
        .collect();

    let stack_total = |entry: &TokenDailyChartPoint| -> u64 {
        visible_series
            .iter()
            .map(|key| key.read(entry))
            .fold(0u64, u64::saturating_add)
    };

    let displayed_total = |entry: &TokenDailyChartPoint| -> u64 {
        if hidden_keys.is_empty() {
            entry.total_tokens
        } else {
            stack_total(entry)
        }
    };

    let max_stack_height = days.iter().map(&stack_total).max().unwrap_or(1).max(1);

    let total_tokens_label = tr!(cx, "token_usage.kpi_total_tokens");
    let est_cost_label = tr!(cx, "token_usage.est_cost_label");

    let mut columns = div().flex().items_end().gap(px(8.0)).w_full();

    for (day_idx, entry) in days.iter().enumerate() {
        let total = displayed_total(entry);

        let total_label = if total > 0 {
            format_compact_token_count(total)
        } else {
            "0".to_string()
        };

        let mut segment_specs: Vec<(DailySeriesKey, f32)> = visible_series
            .iter()
            .filter_map(|&series| {
                let value = series.read(entry);

                if value == 0 {
                    return None;
                }

                let height_px = ((value as f32 / max_stack_height as f32)
                    * CHART_BAR_PLOT_HEIGHT_PX)
                    .clamp(2.5, CHART_BAR_PLOT_HEIGHT_PX);

                Some((series, height_px))
            })
            .collect();

        // Scale down proportionally if minimum-height clamping makes a multi-segment stack taller
        // than the plot area.
        let raw_sum: f32 = segment_specs.iter().map(|(_, h)| *h).sum();

        if raw_sum > CHART_BAR_PLOT_HEIGHT_PX {
            let scale = CHART_BAR_PLOT_HEIGHT_PX / raw_sum;

            for (_, h) in &mut segment_specs {
                *h *= scale;
            }
        }

        let mut bar_fill = div()
            .flex()
            .flex_col()
            .w_full()
            .rounded_t(px(3.0))
            .overflow_hidden();

        // Push in reverse order inside a bottom-aligned flex column so bars grow bottom-to-top
        // (Input at base -> Output -> Cache -> Other at top).
        for (series, height_px) in segment_specs.into_iter().rev() {
            bar_fill = bar_fill.child(
                div()
                    .w_full()
                    .h(px(height_px))
                    .flex_shrink_0()
                    .bg(series.color(theme)),
            );
        }

        let tooltip_date = entry.date.clone();
        let tooltip_compact_total = total_label.clone();
        let tooltip_exact_total = format_integer_tokens(total);
        let tooltip_total_label = total_tokens_label.clone();
        let tooltip_cost_label = est_cost_label.clone();

        let tooltip_cost_value =
            (entry.total_cost > 0.0).then(|| format_usd_cost(entry.total_cost));

        let tooltip_rows: Vec<(Hsla, SharedString, String)> = visible_series
            .iter()
            .map(|&series| {
                (
                    series.color(theme),
                    series.label(cx),
                    format_integer_tokens(series.read(entry)),
                )
            })
            .collect();

        let stack = div()
            .id(("token-chart-bar", day_idx))
            .flex()
            .flex_col()
            .justify_end()
            .w_full()
            .h(px(CHART_BAR_PLOT_HEIGHT_PX))
            .rounded_t(px(4.0))
            .overflow_hidden()
            .bg(theme.bg_control.opacity(0.65))
            .tooltip(move |_window, cx| -> AnyView {
                let rows = tooltip_rows
                    .iter()
                    .map(|(color, label, value)| DailyBarTooltipRow {
                        color: *color,
                        label: label.clone(),
                        value: value.clone(),
                    })
                    .collect();

                cx.new(|_| DailyBarTooltipView {
                    date: tooltip_date.clone(),
                    compact_total: tooltip_compact_total.clone(),
                    rows,
                    total_label: tooltip_total_label.clone(),
                    exact_total: tooltip_exact_total.clone(),
                    cost_label: tooltip_cost_label.clone(),
                    cost_value: tooltip_cost_value.clone(),
                })
                .into()
            })
            .child(bar_fill);

        let short_date = entry.date.get(5..).unwrap_or(&entry.date).to_string();

        columns = columns.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .flex_1()
                .min_w_0()
                .gap(px(6.0))
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.0))
                        .text_color(theme.fg_muted)
                        .truncate()
                        .child(total_label),
                )
                .child(div().w_full().max_w(px(40.0)).child(stack))
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.0))
                        .text_color(theme.fg_muted)
                        .truncate()
                        .child(short_date),
                ),
        );
    }

    let mut legend = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .mt(px(12.0));

    for (idx, series) in all_series.into_iter().enumerate() {
        let is_hidden = hidden_keys.contains(series);
        let is_last_visible = !is_hidden && visible_series.len() == 1;

        let dot_color = if is_hidden {
            series.color(theme).opacity(0.30)
        } else {
            series.color(theme)
        };

        let border_hover = theme.border_strong;
        let toggle = on_toggle_series.clone();

        let mut chip = div()
            .id(("token-chart-legend", idx))
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(8.0))
            .py(px(3.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme.border_subtle)
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .child(div().size(px(7.0)).rounded_full().bg(dot_color))
            .child(series.label(cx));

        if is_hidden {
            chip = chip.text_color(theme.fg_muted).opacity(0.60);
        } else {
            chip = chip.bg(theme.bg_panel).text_color(theme.fg_primary);
        }

        if is_last_visible {
            chip = chip.cursor_default();
        } else {
            chip = chip
                .cursor_pointer()
                .hover(move |style| style.border_color(border_hover))
                .on_click(move |_event, window, cx| {
                    toggle(series, window, cx);
                });
        }

        legend = legend.child(chip);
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
                        .mb(px(12.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_primary)
                                .child(tr!(cx, "token_usage.daily_chart_title")),
                        )
                        .child(
                            div()
                                .mt(px(2.0))
                                .text_size(px(11.0))
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "token_usage.daily_chart_desc")),
                        ),
                )
                .child(columns)
                .child(legend),
        )
        .into_any_element()
}
