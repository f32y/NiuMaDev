use gpui::{
    AnyView, App, AppContext, Context, FontWeight, Hsla, IntoElement, ParentElement, Pixels,
    Render, SharedString, Styled, Window, div, px,
};

use crate::theme::ActiveTheme;
use crate::tooltip::tooltip_surface;

/// A single color-coded metric row inside a `StructuredTooltipView`.
#[derive(Clone, Debug)]
pub struct StructuredTooltipRow {
    pub color: Hsla,
    pub label: SharedString,
    pub value: SharedString,
}

/// A summary row displayed below the bottom divider of a `StructuredTooltipView`.
#[derive(Clone, Debug)]
pub struct StructuredTooltipFooterRow {
    pub label: SharedString,
    pub value: SharedString,
    pub emphasize: bool,
}

/// Data payload for a structured key/value chart tooltip with header, series rows, and footer.
#[derive(Clone, Debug)]
pub struct StructuredTooltipData {
    pub title: SharedString,
    pub subtitle: Option<SharedString>,
    pub min_width: Pixels,
    pub rows: Vec<StructuredTooltipRow>,
    pub footer: Vec<StructuredTooltipFooterRow>,
}

impl StructuredTooltipData {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            subtitle: None,
            min_width: px(174.0),
            rows: Vec::new(),
            footer: Vec::new(),
        }
    }

    pub fn subtitle(mut self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle = Some(subtitle.into());
        self
    }

    pub fn min_width(mut self, min_width: Pixels) -> Self {
        self.min_width = min_width;
        self
    }

    pub fn rows(mut self, rows: Vec<StructuredTooltipRow>) -> Self {
        self.rows = rows;
        self
    }

    pub fn footer(mut self, footer: Vec<StructuredTooltipFooterRow>) -> Self {
        self.footer = footer;
        self
    }

    pub fn into_tooltip_view(self, cx: &mut App) -> AnyView {
        cx.new(|_| StructuredTooltipView { data: self }).into()
    }
}

/// Multi-row chart tooltip view featuring a header bar, colored series rows, and summary footers.
pub struct StructuredTooltipView {
    data: StructuredTooltipData,
}

impl Render for StructuredTooltipView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.fg_primary;
        let muted = theme.fg_muted;
        let divider = theme.border_subtle;

        let mut header = div()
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
                    .child(self.data.title.clone()),
            );

        if let Some(subtitle) = &self.data.subtitle {
            header = header.child(
                div()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(subtitle.clone()),
            );
        }

        let mut rows_box = div().flex().flex_col().gap(px(4.0)).py(px(6.0));

        for row in &self.data.rows {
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

        let mut surface = tooltip_surface(theme)
            .flex()
            .flex_col()
            .min_w(self.data.min_width)
            .px(px(10.0))
            .py(px(8.0))
            .child(header)
            .child(rows_box);

        if !self.data.footer.is_empty() {
            let mut footer = div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .pt(px(6.0))
                .border_t_1()
                .border_color(divider);

            for item in &self.data.footer {
                let weight = if item.emphasize {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                };

                footer = footer.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(16.0))
                        .text_size(px(11.0))
                        .child(div().text_color(muted).child(item.label.clone()))
                        .child(
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .font_weight(weight)
                                .text_color(fg)
                                .child(item.value.clone()),
                        ),
                );
            }

            surface = surface.child(footer);
        }

        surface
    }
}
