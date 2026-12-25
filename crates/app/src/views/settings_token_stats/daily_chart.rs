//! 10-day stacked daily token bar chart with interactive series legend toggles.

use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::token_usage::format_compact_token_count;
use nmd_ui::{
    ActiveTheme, StackedBarChartCard, StackedBarColumn, StructuredTooltipData,
    StructuredTooltipFooterRow, StructuredTooltipRow, Theme,
};

use crate::views::token_stats_helpers::{
    TokenDailyChartPoint, format_integer_tokens, format_usd_cost,
};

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

    let columns: Vec<StackedBarColumn> = days
        .iter()
        .map(|entry| {
            let total = displayed_total(entry);

            let total_label: SharedString = if total > 0 {
                format_compact_token_count(total).into()
            } else {
                SharedString::new_static("0")
            };

            let segments: Vec<(Hsla, u64)> = visible_series
                .iter()
                .map(|&series| (series.color(theme), series.read(entry)))
                .collect();

            let rows: Vec<StructuredTooltipRow> = visible_series
                .iter()
                .map(|&series| StructuredTooltipRow {
                    color: series.color(theme),
                    label: series.label(cx),
                    value: format_integer_tokens(series.read(entry)).into(),
                })
                .collect();

            let mut footer = vec![StructuredTooltipFooterRow {
                label: total_tokens_label.clone(),
                value: format_integer_tokens(total).into(),
                emphasize: true,
            }];

            if entry.total_cost > 0.0 {
                footer.push(StructuredTooltipFooterRow {
                    label: est_cost_label.clone(),
                    value: format_usd_cost(entry.total_cost).into(),
                    emphasize: false,
                });
            }

            let tooltip = StructuredTooltipData::new(entry.date.clone())
                .subtitle(total_label.clone())
                .min_width(px(176.0))
                .rows(rows)
                .footer(footer);

            let short_date = entry.date.get(5..).unwrap_or(&entry.date).to_string();

            StackedBarColumn {
                top_label: Some(total_label),
                x_label: short_date.into(),
                segments,
                tooltip,
            }
        })
        .collect();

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

    let (chart_title, chart_desc) = if days.len() <= 1 {
        (
            tr!(cx, "token_usage.daily_chart_title_today"),
            tr!(cx, "token_usage.daily_chart_desc_today"),
        )
    } else {
        (
            tr!(cx, "token_usage.daily_chart_title", days = days.len()),
            tr!(cx, "token_usage.daily_chart_desc"),
        )
    };

    StackedBarChartCard::new(
        "token-chart-bar",
        chart_title,
        chart_desc,
        columns,
        max_stack_height,
    )
    .plot_height(136.0)
    .max_bar_width(px(40.0))
    .legend(legend)
    .into_any_element()
}
