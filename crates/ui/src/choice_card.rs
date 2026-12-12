use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::{Disableable, Selectable};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Selectable single-choice or multi-choice card with radio/checkbox indicator,
/// title, optional description, trailing slot, and optional nested footer.
#[derive(IntoElement)]
pub struct ChoiceCard {
    id: ElementId,
    title: SharedString,
    description: Option<SharedString>,
    selected: bool,
    multi: bool,
    disabled: bool,
    trailing: Option<AnyElement>,
    footer: Option<AnyElement>,
    debug_selector: Option<DebugSelectorFn>,
    on_click: Option<ClickHandler>,
}

impl ChoiceCard {
    pub fn new(id: impl Into<ElementId>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            description: None,
            selected: false,
            multi: false,
            disabled: false,
            trailing: None,
            footer: None,
            debug_selector: None,
            on_click: None,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());

        self
    }

    pub fn multi(mut self, multi: bool) -> Self {
        self.multi = multi;

        self
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());

        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());

        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));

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

impl Selectable for ChoiceCard {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;

        self
    }
}

impl Disableable for ChoiceCard {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl RenderOnce for ChoiceCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let border = if self.selected {
            theme.accent_border
        } else {
            theme.border_subtle
        };

        let bg = if self.selected {
            theme.accent_soft
        } else {
            theme.bg_control
        };

        let indicator = if self.multi {
            let mut box_el = div()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .mt(px(1.5))
                .size(px(15.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(if self.selected {
                    theme.accent
                } else {
                    theme.border_strong
                })
                .bg(if self.selected {
                    theme.accent
                } else {
                    theme.bg_panel
                });

            if self.selected {
                box_el = box_el.child(
                    Icon::new(IconName::Check)
                        .size(px(10.5))
                        .color(theme.accent_fg),
                );
            }

            box_el
        } else {
            let mut ring = div()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .mt(px(1.5))
                .size(px(15.0))
                .rounded_full()
                .border_1()
                .border_color(if self.selected {
                    theme.accent
                } else {
                    theme.border_strong
                });

            if self.selected {
                ring = ring.child(div().size(px(7.0)).rounded_full().bg(theme.accent));
            }

            ring
        };

        let mut text_col = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .flex_1()
            .min_w_0()
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(self.title),
            );

        if let Some(description) = self.description {
            text_col = text_col.child(
                div()
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.fg_muted)
                    .child(description),
            );
        }

        let mut header = div()
            .flex()
            .items_start()
            .gap(px(10.0))
            .w_full()
            .child(indicator)
            .child(text_col);

        if let Some(trailing) = self.trailing {
            header = header.child(div().flex_shrink_0().child(trailing));
        }

        let mut card = div()
            .id(self.id)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(border)
            .bg(bg)
            .child(header);

        if let Some(selector) = self.debug_selector {
            card = card.debug_selector(move || selector());
        }

        if let Some(footer) = self.footer {
            card = card.child(footer);
        }

        if self.disabled {
            card = card.opacity(0.5);
        } else {
            let selected = self.selected;

            card = card
                .cursor_pointer()
                .hover(move |s| if selected { s } else { s.bg(hover_bg) });

            if let Some(handler) = self.on_click {
                card = card.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        card
    }
}
