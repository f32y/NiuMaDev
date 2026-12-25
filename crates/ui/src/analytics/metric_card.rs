use gpui::{
    App, FontWeight, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::card::Card;
use crate::icon::Icon;
use crate::theme::ActiveTheme;

/// Compact KPI summary card displaying a leading icon badge, monospace value, optional delta pill,
/// label, and optional monospace hint chip.
#[derive(IntoElement)]
pub struct MetricCard {
    icon: IconName,
    value: SharedString,
    label: SharedString,
    hint: Option<SharedString>,
    delta: Option<(SharedString, i32)>,
    compact: bool,
    card_debug_selector: Option<SharedString>,
    label_debug_selector: Option<SharedString>,
    hint_debug_selector: Option<SharedString>,
}

impl MetricCard {
    pub fn new(
        icon: IconName,
        value: impl Into<SharedString>,
        label: impl Into<SharedString>,
    ) -> Self {
        Self {
            icon,
            value: value.into(),
            label: label.into(),
            hint: None,
            delta: None,
            compact: false,
            card_debug_selector: None,
            label_debug_selector: None,
            hint_debug_selector: None,
        }
    }

    pub fn hint(mut self, hint: Option<SharedString>) -> Self {
        self.hint = hint;
        self
    }

    pub fn delta(mut self, delta: Option<(SharedString, i32)>) -> Self {
        self.delta = delta;
        self
    }

    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    pub fn card_debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.card_debug_selector = Some(selector.into());
        self
    }

    pub fn label_debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.label_debug_selector = Some(selector.into());
        self
    }

    pub fn hint_debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.hint_debug_selector = Some(selector.into());
        self
    }
}

impl RenderOnce for MetricCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let (card_padding, icon_box_size, icon_size, gap, hint_text_size) = if self.compact {
            (11.0, 32.0, 14.5, 9.0, 9.5)
        } else {
            (12.0, 34.0, 15.0, 10.0, 10.0)
        };

        let mut value_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .min_w_0()
            .child(
                div()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .truncate()
                    .child(self.value),
            );

        if let Some((delta_text, direction)) = self.delta {
            let (bg, fg) = if direction > 0 {
                (theme.ok.opacity(0.14), theme.ok)
            } else if direction < 0 {
                (theme.warn.opacity(0.14), theme.warn)
            } else {
                (theme.bg_control, theme.fg_muted)
            };

            value_row = value_row.child(
                div()
                    .flex_shrink_0()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .bg(bg)
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg)
                    .child(delta_text),
            );
        }

        let mut label_el = div().whitespace_nowrap().child(self.label);

        if let Some(sel) = self.label_debug_selector {
            label_el = label_el.debug_selector(move || sel.to_string());
        }

        let mut label_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(6.0))
            .gap_y(px(if self.compact { 2.0 } else { 3.0 }))
            .mt(px(2.0))
            .text_size(px(11.0))
            .text_color(theme.fg_muted)
            .child(label_el);

        if let Some(hint_text) = self.hint {
            let mut hint_el = div()
                .flex_shrink_0()
                .max_w_full()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(theme.bg_control)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(hint_text_size))
                .text_color(theme.fg_primary)
                .whitespace_nowrap()
                .child(hint_text);

            if let Some(sel) = self.hint_debug_selector {
                hint_el = hint_el.debug_selector(move || sel.to_string());
            }

            label_row = label_row.child(hint_el);
        }

        let mut card = Card::new().hairline().fill_height().padding(card_padding);

        if let Some(sel) = self.card_debug_selector {
            card = card.debug_selector(move || sel.to_string());
        }

        card.child(
            div()
                .flex()
                .flex_1()
                .items_center()
                .gap(px(gap))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(icon_box_size))
                        .flex_shrink_0()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_panel)
                        .child(
                            Icon::new(self.icon)
                                .size(px(icon_size))
                                .color(theme.fg_muted),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(value_row)
                        .child(label_row),
                ),
        )
    }
}
