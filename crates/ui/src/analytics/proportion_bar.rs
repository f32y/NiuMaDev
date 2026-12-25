use gpui::{
    AnyElement, App, Hsla, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px, relative,
};

use super::analytics_card_header;
use crate::card::Card;
use crate::theme::{ActiveTheme, Theme};
use crate::tooltip::tooltip_text;

/// A single weighted slice inside a `ProportionBarCard`.
#[derive(Clone, Debug)]
pub struct ProportionSegment {
    pub label: SharedString,
    pub value: u64,
    pub value_display: SharedString,
    pub tooltip: SharedString,
    pub color: Hsla,
}

/// Legend arrangement below a `ProportionBarCard` bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProportionLegendLayout {
    #[default]
    SingleColumn,
    TwoColumn,
}

/// Horizontal stacked proportion bar card with legend rows and optional summary pills.
#[derive(IntoElement)]
pub struct ProportionBarCard {
    id: SharedString,
    title: SharedString,
    subtitle: SharedString,
    segments: Vec<ProportionSegment>,
    legend_layout: ProportionLegendLayout,
    footer_pills: Vec<SharedString>,
    debug_selector: Option<SharedString>,
}

impl ProportionBarCard {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
        segments: Vec<ProportionSegment>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            segments,
            legend_layout: ProportionLegendLayout::SingleColumn,
            footer_pills: Vec::new(),
            debug_selector: None,
        }
    }

    pub fn legend_layout(mut self, layout: ProportionLegendLayout) -> Self {
        self.legend_layout = layout;
        self
    }

    pub fn footer_pills(mut self, pills: Vec<SharedString>) -> Self {
        self.footer_pills = pills;
        self
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }
}

fn render_legend_item(seg: &ProportionSegment, total: u64, theme: &Theme) -> impl IntoElement {
    let pct = if total > 0 {
        ((seg.value as f64 / total as f64) * 100.0).round() as u32
    } else {
        0
    };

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
                        .bg(seg.color),
                )
                .child(div().truncate().child(seg.label.clone())),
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
                        .child(seg.value_display.clone()),
                )
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(theme.fg_muted)
                        .child(format!("({pct}%)")),
                ),
        )
}

impl RenderOnce for ProportionBarCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let total: u64 = self
            .segments
            .iter()
            .map(|seg| seg.value)
            .fold(0, u64::saturating_add);

        let bar: AnyElement = if total > 0 {
            let mut bar_el = div()
                .flex()
                .h(px(11.0))
                .w_full()
                .rounded_full()
                .overflow_hidden()
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control);

            for (idx, seg) in self.segments.iter().enumerate() {
                if seg.value == 0 {
                    continue;
                }

                bar_el = bar_el.child(
                    div()
                        .id((self.id.clone(), idx))
                        .h_full()
                        .w(relative(seg.value as f32 / total as f32))
                        .bg(seg.color)
                        .tooltip(tooltip_text(seg.tooltip.clone())),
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

        match self.legend_layout {
            ProportionLegendLayout::SingleColumn => {
                for seg in &self.segments {
                    legend_rows = legend_rows.child(render_legend_item(seg, total, theme));
                }
            }
            ProportionLegendLayout::TwoColumn => {
                for chunk in self.segments.chunks(2) {
                    let mut row = div().flex().items_center().gap(px(12.0)).w_full();

                    for seg in chunk {
                        row = row.child(render_legend_item(seg, total, theme));
                    }

                    if chunk.len() == 1 {
                        row = row.child(div().flex_1());
                    }

                    legend_rows = legend_rows.child(row);
                }
            }
        }

        let mut content = div().flex().flex_col().child(bar).child(legend_rows);

        if !self.footer_pills.is_empty() {
            let mut footer = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .mt(px(10.0));

            for pill in self.footer_pills {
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

            content = content.child(footer);
        }

        let mut card = Card::new().hairline().fill_height().padding(14.0);

        if let Some(sel) = self.debug_selector {
            card = card.debug_selector(move || sel.to_string());
        }

        card.child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .justify_between()
                .w_full()
                .child(analytics_card_header(
                    self.title,
                    self.subtitle,
                    None,
                    px(12.0),
                    theme,
                ))
                .child(content),
        )
    }
}
