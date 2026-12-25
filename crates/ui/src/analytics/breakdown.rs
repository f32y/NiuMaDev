//! Reusable ranked breakdown cards and clickable provider/agent share cards.

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window,
    div, px,
};

use super::{analytics_card_header, proportion_track};
use crate::assets::IconName;
use crate::card::Card;
use crate::icon::Icon;
use crate::provider_assets::{ProviderIcon, ProviderLogo};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Single ranked row inside a [`RankedBreakdownCard`], pairing a label/value header,
/// a horizontal proportion bar, optional footer metadata, and optional click interaction.
pub struct RankedBarRow {
    id: Option<ElementId>,
    leading_icon: Option<IconName>,
    label: SharedString,
    value_primary: SharedString,
    value_secondary: Option<SharedString>,
    ratio: f32,
    bar_height: Pixels,
    bar_color: Hsla,
    meta_left: Option<AnyElement>,
    meta_right: Option<AnyElement>,
    meta_mono: bool,
    selected: bool,
    on_click: Option<ClickHandler>,
}

impl RankedBarRow {
    pub fn new(
        label: impl Into<SharedString>,
        value_primary: impl Into<SharedString>,
        ratio: f32,
        bar_color: Hsla,
    ) -> Self {
        Self {
            id: None,
            leading_icon: None,
            label: label.into(),
            value_primary: value_primary.into(),
            value_secondary: None,
            ratio,
            bar_height: px(5.0),
            bar_color,
            meta_left: None,
            meta_right: None,
            meta_mono: true,
            selected: false,
            on_click: None,
        }
    }

    pub fn leading_icon(mut self, icon: IconName) -> Self {
        self.leading_icon = Some(icon);
        self
    }

    pub fn value_secondary(mut self, secondary: impl Into<SharedString>) -> Self {
        self.value_secondary = Some(secondary.into());
        self
    }

    pub fn bar_height(mut self, height: Pixels) -> Self {
        self.bar_height = height;
        self
    }

    pub fn meta(
        mut self,
        left: impl IntoElement,
        right: Option<impl IntoElement>,
        mono: bool,
    ) -> Self {
        self.meta_left = Some(left.into_any_element());
        self.meta_right = right.map(IntoElement::into_any_element);
        self.meta_mono = mono;
        self
    }

    pub fn interactive(
        mut self,
        id: impl Into<ElementId>,
        selected: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.id = Some(id.into());
        self.selected = selected;
        self.on_click = Some(Box::new(on_click));
        self
    }

    fn into_element(self, label_size: Pixels, cx: &App) -> AnyElement {
        let theme = cx.theme();

        let label_el: AnyElement = if let Some(icon) = self.leading_icon {
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .min_w_0()
                .child(Icon::new(icon).size(px(12.5)).color(theme.fg_muted))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .truncate()
                        .child(self.label),
                )
                .into_any_element()
        } else {
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(self.label)
                .into_any_element()
        };

        let mut value_box = div()
            .flex_shrink_0()
            .flex()
            .items_baseline()
            .gap(px(4.0))
            .font_family(theme.mono_font_family.clone())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_primary)
            .child(self.value_primary);

        if let Some(secondary) = self.value_secondary {
            value_box = value_box.child(
                div()
                    .text_size(px(10.0))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(theme.fg_muted)
                    .child(secondary),
            );
        }

        let header = div()
            .flex()
            .items_baseline()
            .justify_between()
            .gap(px(8.0))
            .text_size(label_size)
            .child(label_el)
            .child(value_box);

        let bar = proportion_track(self.ratio, self.bar_height, self.bar_color, theme);

        let meta_row = self.meta_left.map(|left| {
            let mut row = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .text_size(px(10.5))
                .text_color(theme.fg_muted);

            if self.meta_mono {
                row = row.font_family(theme.mono_font_family.clone());
            }

            row = row.child(left);

            if let Some(right) = self.meta_right {
                row = row.child(right);
            }

            row
        });

        if let Some(id) = self.id {
            let hover_bg = theme.bg_control_hover;

            let border = if self.selected {
                theme.accent
            } else {
                theme.border_subtle.opacity(0.6)
            };

            let bg = if self.selected {
                theme.accent.opacity(0.08)
            } else {
                theme.bg_panel.opacity(0.45)
            };

            let mut card = div()
                .id(id)
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(7.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(border)
                .bg(bg)
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .child(header)
                .child(bar);

            if let Some(meta) = meta_row {
                card = card.child(meta);
            }
            if let Some(on_click) = self.on_click {
                card = card.on_click(move |event, window, cx| on_click(event, window, cx));
            }

            card.into_any_element()
        } else {
            let mut row = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(header)
                .child(bar);

            if let Some(meta) = meta_row {
                row = row.child(meta);
            }

            row.into_any_element()
        }
    }
}

/// Hairline analytics card rendering a ranked list of [`RankedBarRow`] entries,
/// an empty-state placeholder, and an optional footer block.
#[derive(IntoElement)]
pub struct RankedBreakdownCard {
    title: SharedString,
    subtitle: SharedString,
    trailing: Option<AnyElement>,
    rows: Vec<RankedBarRow>,
    empty_label: SharedString,
    footer: Option<AnyElement>,
    row_gap: Pixels,
    label_size: Pixels,
    header_margin: Pixels,
    fill_height: bool,
}

impl RankedBreakdownCard {
    pub fn new(
        title: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
        rows: Vec<RankedBarRow>,
        empty_label: impl Into<SharedString>,
    ) -> Self {
        Self {
            title: title.into(),
            subtitle: subtitle.into(),
            trailing: None,
            rows,
            empty_label: empty_label.into(),
            footer: None,
            row_gap: px(10.0),
            label_size: px(11.5),
            header_margin: px(10.0),
            fill_height: false,
        }
    }

    pub fn trailing(mut self, trailing: Option<AnyElement>) -> Self {
        self.trailing = trailing;
        self
    }

    pub fn footer(mut self, footer: Option<AnyElement>) -> Self {
        self.footer = footer;
        self
    }

    pub fn row_gap(mut self, gap: Pixels) -> Self {
        self.row_gap = gap;
        self
    }

    pub fn label_size(mut self, size: Pixels) -> Self {
        self.label_size = size;
        self
    }

    pub fn header_margin(mut self, margin: Pixels) -> Self {
        self.header_margin = margin;
        self
    }

    pub fn fill_height(mut self, fill: bool) -> Self {
        self.fill_height = fill;
        self
    }
}

impl RenderOnce for RankedBreakdownCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let header = analytics_card_header(
            self.title,
            self.subtitle,
            self.trailing,
            self.header_margin,
            theme,
        );

        let body: AnyElement = if self.rows.is_empty() {
            div()
                .py(px(10.0))
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(self.empty_label)
                .into_any_element()
        } else {
            let mut list = div().flex().flex_col().gap(self.row_gap);

            for row in self.rows {
                list = list.child(row.into_element(self.label_size, cx));
            }

            if let Some(footer) = self.footer {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(list)
                    .child(footer)
                    .into_any_element()
            } else {
                list.into_any_element()
            }
        };

        let mut card = Card::new().hairline().padding(14.0);

        if self.fill_height {
            card = card.fill_height();
        }

        card.child(div().flex().flex_col().w_full().child(header).child(body))
    }
}

/// Clickable provider/harness breakdown card showing a logo badge, title, subtitle,
/// percentage badge, three-item metadata row, and bottom proportion bar.
#[derive(IntoElement)]
pub struct ProviderShareCard {
    id: ElementId,
    logo: Option<ProviderLogo>,
    title: SharedString,
    subtitle: SharedString,
    share_pct: u32,
    bar_ratio: f32,
    meta_items: Vec<AnyElement>,
    meta_mono: bool,
    selected: bool,
    flex_fill: bool,
    on_click: Option<ClickHandler>,
}

impl ProviderShareCard {
    pub fn new(
        id: impl Into<ElementId>,
        logo: Option<ProviderLogo>,
        title: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
        share_pct: u32,
        bar_ratio: f32,
    ) -> Self {
        Self {
            id: id.into(),
            logo,
            title: title.into(),
            subtitle: subtitle.into(),
            share_pct,
            bar_ratio,
            meta_items: Vec::new(),
            meta_mono: true,
            selected: false,
            flex_fill: false,
            on_click: None,
        }
    }

    pub fn meta_item(mut self, item: impl IntoElement) -> Self {
        self.meta_items.push(item.into_any_element());
        self
    }

    pub fn meta_mono(mut self, mono: bool) -> Self {
        self.meta_mono = mono;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn flex_fill(mut self, fill: bool) -> Self {
        self.flex_fill = fill;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for ProviderShareCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;
        let hover_border = theme.border_strong;

        let border_color = if self.selected {
            theme.accent
        } else {
            theme.border_subtle
        };

        let bg = if self.selected {
            theme.accent.opacity(0.08)
        } else {
            theme.bg_frame.opacity(0.55)
        };

        let mut meta_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .mt(px(9.0))
            .text_size(px(10.5))
            .text_color(theme.fg_muted);

        if self.meta_mono {
            meta_row = meta_row.font_family(theme.mono_font_family.clone());
        }

        for item in self.meta_items {
            meta_row = meta_row.child(item);
        }

        let mut card = div()
            .id(self.id)
            .flex()
            .flex_col()
            .p(px(12.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(border_color)
            .bg(bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg).border_color(hover_border))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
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
                                    .size(px(27.0))
                                    .flex_shrink_0()
                                    .rounded(px(7.0))
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .bg(theme.bg_panel)
                                    .child(
                                        ProviderIcon::new(self.logo)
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
                                            .child(self.title),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(theme.fg_muted)
                                            .truncate()
                                            .child(self.subtitle),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(theme.bg_control)
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(format!("{}%", self.share_pct)),
                    ),
            )
            .child(meta_row)
            .child(proportion_track(self.bar_ratio, px(5.5), theme.accent, theme).mt(px(7.0)));

        if self.flex_fill {
            card = card.flex_1().min_w_0();
        }
        if let Some(on_click) = self.on_click {
            card = card.on_click(move |event, window, cx| on_click(event, window, cx));
        }

        card
    }
}
