use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window,
    div, px,
};

use crate::analytics::tooltip::StructuredTooltipData;
use crate::analytics::{analytics_card_header, compute_stacked_bar_heights};
use crate::card::Card;
use crate::styled_ext::{StyledExt, h_stack, h_wrap, text_el, v_flex};
use crate::theme::ActiveTheme;

type LegendClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Single legend item for [`StackedBarChartCard`], either static or an interactive toggle chip.
pub struct ChartLegendItem {
    color: Hsla,
    label: SharedString,
    hidden: bool,
    disabled: bool,
    click: Option<(ElementId, LegendClickHandler)>,
}

impl ChartLegendItem {
    pub fn new(color: Hsla, label: impl Into<SharedString>) -> Self {
        Self {
            color,
            label: label.into(),
            hidden: false,
            disabled: false,
            click: None,
        }
    }

    pub fn hidden(mut self, hidden: bool) -> Self {
        self.hidden = hidden;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn on_click(
        mut self,
        id: impl Into<ElementId>,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.click = Some((id.into(), Box::new(handler)));
        self
    }
}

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
    legend_items: Vec<ChartLegendItem>,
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
            legend_items: Vec::new(),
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

    pub fn legend_items(mut self, items: impl IntoIterator<Item = ChartLegendItem>) -> Self {
        self.legend_items = items.into_iter().collect();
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

            let mut bar_fill = v_flex()
                .w_full()
                .rounded_t(px(if compact { 2.0 } else { 3.0 }))
                .overflow_hidden();

            // Push reversed inside a bottom-aligned flex column so series stack bottom-to-top.
            for (color, height_px) in segment_heights.into_iter().rev() {
                bar_fill =
                    bar_fill.child(div().w_full().h(px(height_px)).flex_shrink_0().bg(color));
            }

            let tooltip_data = column.tooltip;

            let stack = v_flex()
                .id((self.id.clone(), idx))
                .justify_end()
                .w_full()
                .h(px(self.plot_height))
                .rounded_t(px(if compact { 2.5 } else { 4.0 }))
                .overflow_hidden()
                .bg(theme.bg_control.opacity(0.60))
                .tooltip(move |_window, cx| tooltip_data.clone().into_tooltip_view(cx))
                .child(bar_fill);

            let mut col =
                v_flex()
                    .items_center()
                    .flex_min_w_0()
                    .gap(px(if compact { 5.0 } else { 6.0 }));

            if let Some(top_label) = column.top_label {
                col = col.child(
                    text_el(10.0, theme.fg_muted, top_label)
                        .font_family(theme.mono_font_family.clone())
                        .truncate(),
                );
            }

            let bar_host = if compact {
                div().w_full().child(stack)
            } else {
                div().w_full().max_w(self.max_bar_width).child(stack)
            };

            let mut x_axis = text_el(
                if compact { 9.5 } else { 10.0 },
                theme.fg_muted,
                column.x_label,
            )
            .font_family(theme.mono_font_family.clone());

            if compact {
                x_axis = x_axis.h(px(13.0)).whitespace_nowrap();
            } else {
                x_axis = x_axis.truncate();
            }

            columns_el = columns_el.child(col.child(bar_host).child(x_axis));
        }

        let mut body = v_flex()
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
        } else if !self.legend_items.is_empty() {
            let interactive = self.legend_items.iter().any(|item| item.click.is_some());
            let mut legend = h_wrap(if interactive { 6.0 } else { 12.0 }).mt(px(10.0));
            let border_hover = theme.border_strong;

            for item in self.legend_items {
                if interactive {
                    let dot_color = if item.hidden {
                        theme.fg_muted.opacity(0.45)
                    } else {
                        item.color
                    };

                    let mut chip = h_stack(6.0)
                        .pad_xy(8.0, 3.0)
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .child(div().size(px(7.0)).rounded_full().bg(dot_color))
                        .child(item.label);

                    chip = if item.hidden {
                        chip.text_color(theme.fg_muted).opacity(0.60)
                    } else {
                        chip.bg(theme.bg_panel).text_color(theme.fg_primary)
                    };

                    if let Some((id, handler)) = item.click {
                        let debug_id = id.clone();
                        let mut btn = chip.id(id).debug_selector(move || debug_id.to_string());

                        btn = if item.disabled {
                            btn.cursor_default()
                        } else {
                            btn.cursor_pointer()
                                .hover(move |style| style.border_color(border_hover))
                                .on_click(move |ev, window, cx| handler(ev, window, cx))
                        };

                        legend = legend.child(btn);
                    } else {
                        legend = legend.child(chip);
                    }
                } else {
                    legend = legend.child(
                        h_stack(5.0)
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(div().size(px(7.0)).rounded_full().bg(item.color))
                            .child(item.label),
                    );
                }
            }

            body = body.child(legend);
        }

        Card::new().hairline().padding(14.0).child(body)
    }
}
