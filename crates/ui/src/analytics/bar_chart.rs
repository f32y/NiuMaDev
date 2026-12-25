use gpui::{
    AnyElement, App, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels, RenderOnce,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use super::tooltip::StructuredTooltipData;
use super::{analytics_card_header, compute_stacked_bar_heights};
use crate::card::Card;
use crate::theme::ActiveTheme;

/// Single vertical bar column inside a `StackedBarChartCard`.
#[derive(Clone, Debug)]
pub struct StackedBarColumn {
    pub top_label: Option<SharedString>,
    pub x_label: SharedString,
    pub segments: Vec<(Hsla, u64)>,
    pub tooltip: StructuredTooltipData,
}

/// Multi-series vertical stacked bar chart card with structured hover tooltips and pluggable
/// header controls and legend.
#[derive(IntoElement)]
pub struct StackedBarChartCard {
    id: SharedString,
    title: SharedString,
    subtitle: SharedString,
    columns: Vec<StackedBarColumn>,
    max_value: u64,
    plot_height: f32,
    compact_bars: bool,
    max_bar_width: Pixels,
    header_trailing: Option<AnyElement>,
    legend: Option<AnyElement>,
}

impl StackedBarChartCard {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
        columns: Vec<StackedBarColumn>,
        max_value: u64,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            columns,
            max_value,
            plot_height: 136.0,
            compact_bars: false,
            max_bar_width: px(40.0),
            header_trailing: None,
            legend: None,
        }
    }

    pub fn plot_height(mut self, height: f32) -> Self {
        self.plot_height = height;
        self
    }

    pub fn compact_bars(mut self, compact: bool) -> Self {
        self.compact_bars = compact;
        self
    }

    pub fn max_bar_width(mut self, width: Pixels) -> Self {
        self.max_bar_width = width;
        self
    }

    pub fn header_trailing(mut self, trailing: impl IntoElement) -> Self {
        self.header_trailing = Some(trailing.into_any_element());
        self
    }

    pub fn legend(mut self, legend: impl IntoElement) -> Self {
        self.legend = Some(legend.into_any_element());
        self
    }
}

impl RenderOnce for StackedBarChartCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let compact = self.compact_bars;
        let bar_gap = if compact { px(3.0) } else { px(8.0) };
        let mut columns_el = div().flex().items_end().gap(bar_gap).w_full();

        for (idx, column) in self.columns.into_iter().enumerate() {
            let segment_heights =
                compute_stacked_bar_heights(&column.segments, self.max_value, self.plot_height);

            let mut bar_fill = div()
                .flex()
                .flex_col()
                .w_full()
                .rounded_t(px(if compact { 2.0 } else { 3.0 }))
                .overflow_hidden();

            // Push reversed inside a bottom-aligned flex column so series stack bottom-to-top.
            for (color, height_px) in segment_heights.into_iter().rev() {
                bar_fill =
                    bar_fill.child(div().w_full().h(px(height_px)).flex_shrink_0().bg(color));
            }

            let tooltip_data = column.tooltip;

            let stack = div()
                .id((self.id.clone(), idx))
                .flex()
                .flex_col()
                .justify_end()
                .w_full()
                .h(px(self.plot_height))
                .rounded_t(px(if compact { 2.5 } else { 4.0 }))
                .overflow_hidden()
                .bg(theme.bg_control.opacity(0.60))
                .tooltip(move |_window, cx| tooltip_data.clone().into_tooltip_view(cx))
                .child(bar_fill);

            let mut col = div()
                .flex()
                .flex_col()
                .items_center()
                .flex_1()
                .min_w_0()
                .gap(px(if compact { 5.0 } else { 6.0 }));

            if let Some(top_label) = column.top_label {
                col = col.child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(10.0))
                        .text_color(theme.fg_muted)
                        .truncate()
                        .child(top_label),
                );
            }

            let bar_host = if compact {
                div().w_full().child(stack)
            } else {
                div().w_full().max_w(self.max_bar_width).child(stack)
            };

            let mut x_axis = div()
                .font_family(theme.mono_font_family.clone())
                .text_size(px(if compact { 9.5 } else { 10.0 }))
                .text_color(theme.fg_muted)
                .child(column.x_label);

            if compact {
                x_axis = x_axis.h(px(13.0)).whitespace_nowrap();
            } else {
                x_axis = x_axis.truncate();
            }

            columns_el = columns_el.child(col.child(bar_host).child(x_axis));
        }

        let mut body = div()
            .flex()
            .flex_col()
            .child(analytics_card_header(
                self.title,
                self.subtitle,
                self.header_trailing,
                px(12.0),
                theme,
            ))
            .child(columns_el);

        if let Some(legend) = self.legend {
            body = body.child(legend);
        }

        Card::new().hairline().padding(14.0).child(body)
    }
}
