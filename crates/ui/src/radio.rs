use gpui::{
    App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::styled_ext::{Disableable, Selectable};
use crate::theme::{ActiveTheme, hex_hsla};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Circular single-choice radio control with optional description subtitle.
#[derive(IntoElement)]
pub struct Radio {
    id: ElementId,
    label: SharedString,
    description: Option<SharedString>,
    selected: bool,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

impl Radio {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, selected: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            selected,
            disabled: false,
            on_click: None,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());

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

impl Disableable for Radio {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl Selectable for Radio {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;

        self
    }
}

impl RenderOnce for Radio {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut circle = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .rounded_full()
            .border_1()
            .flex_shrink_0();

        if self.selected {
            circle = circle
                .bg(theme.accent)
                .border_color(theme.accent)
                .child(div().size(px(6.0)).rounded_full().bg(hex_hsla(0xffffff)));
        } else {
            circle = circle.bg(theme.bg_panel).border_color(theme.border_strong);
        }

        let mut text_col = div().flex().flex_col().gap(px(2.0)).child(
            div()
                .text_size(px(13.0))
                .font_weight(if self.selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(theme.fg_primary)
                .child(self.label),
        );

        if let Some(description) = self.description {
            text_col = text_col.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(description),
            );
        }

        let mut row = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(circle)
            .child(text_col);

        if self.disabled {
            row = row.opacity(0.45);
        } else {
            row = row.cursor_pointer();

            if let Some(handler) = self.on_click {
                row = row.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        row
    }
}
