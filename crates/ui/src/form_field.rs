//! Reusable declarative form primitives: labeled fields, masked secret inputs, and inline drawers.

use gpui::{
    AnyElement, App, ClickEvent, ElementId, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::button::{Button, IconButton};
use crate::styled_ext::{Disableable, UiSize};
use crate::text_input::TextInputView;
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Vertical form field pairing a medium-weight label, optional description, control, and error line.
#[derive(IntoElement)]
pub struct FormField {
    label: SharedString,
    description: Option<SharedString>,
    control: AnyElement,
    error: Option<SharedString>,
    debug_selector: Option<&'static str>,
}

impl FormField {
    pub fn new(label: impl Into<SharedString>, control: impl IntoElement) -> Self {
        Self {
            label: label.into(),
            description: None,
            control: control.into_any_element(),
            error: None,
            debug_selector: None,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.debug_selector = Some(selector);
        self
    }
}

impl RenderOnce for FormField {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let mut field = div().flex().flex_col().gap(px(5.0)).w_full();

        if let Some(selector) = self.debug_selector {
            field = field.debug_selector(move || selector.to_string());
        }

        field = field.child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(self.label),
        );

        if let Some(description) = self.description {
            field = field.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.fg_muted)
                    .child(description),
            );
        }

        field = field.child(self.control);

        if let Some(error) = self.error {
            field = field.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme.danger)
                    .child(error),
            );
        }

        field
    }
}

/// Horizontal secret input row combining a masked `TextInputView` with optional reveal and clear actions.
#[derive(IntoElement)]
pub struct SecretInputField {
    input: Entity<TextInputView>,
    debug_selector: Option<&'static str>,
    reveal: Option<(ElementId, bool, ClickHandler)>,
    clear: Option<(ElementId, SharedString, ClickHandler)>,
}

impl SecretInputField {
    pub fn new(input: Entity<TextInputView>) -> Self {
        Self {
            input,
            debug_selector: None,
            reveal: None,
            clear: None,
        }
    }

    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.debug_selector = Some(selector);
        self
    }

    pub fn reveal_toggle(
        mut self,
        id: impl Into<ElementId>,
        revealed: bool,
        on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.reveal = Some((id.into(), revealed, Box::new(on_toggle)));
        self
    }

    pub fn clear_action(
        mut self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        on_clear: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.clear = Some((id.into(), label.into(), Box::new(on_clear)));
        self
    }
}

impl RenderOnce for SecretInputField {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut input_slot = div().flex_1().min_w_0().child(self.input);

        if let Some(selector) = self.debug_selector {
            input_slot = input_slot.debug_selector(move || selector.to_string());
        }

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .child(input_slot);

        if let Some((id, revealed, on_toggle)) = self.reveal {
            row = row.child(
                IconButton::new(
                    id,
                    if revealed {
                        IconName::EyeOff
                    } else {
                        IconName::Eye
                    },
                )
                .size(UiSize::Sm)
                .ghost()
                .on_click(move |event, window, cx| on_toggle(event, window, cx)),
            );
        }

        if let Some((id, label, on_clear)) = self.clear {
            row = row.child(
                Button::new(id, label)
                    .size(UiSize::Sm)
                    .secondary()
                    .on_click(move |event, window, cx| on_clear(event, window, cx)),
            );
        }

        row
    }
}

/// Bordered inline paste/import drawer card with body, optional error line, optional leading action,
/// and right-aligned Cancel + Primary submit buttons.
#[derive(IntoElement)]
pub struct InlineImportDrawer {
    body: AnyElement,
    error: Option<SharedString>,
    leading_action: Option<AnyElement>,
    cancel: Option<(ElementId, SharedString, ClickHandler)>,
    submit: Option<(ElementId, SharedString, bool, ClickHandler)>,
    strong_border: bool,
}

impl InlineImportDrawer {
    pub fn new(body: impl IntoElement) -> Self {
        Self {
            body: body.into_any_element(),
            error: None,
            leading_action: None,
            cancel: None,
            submit: None,
            strong_border: false,
        }
    }

    pub fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    pub fn leading_action(mut self, action: impl IntoElement) -> Self {
        self.leading_action = Some(action.into_any_element());
        self
    }

    pub fn strong_border(mut self, strong: bool) -> Self {
        self.strong_border = strong;
        self
    }

    pub fn cancel_button(
        mut self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.cancel = Some((id.into(), label.into(), Box::new(on_cancel)));
        self
    }

    pub fn submit_button(
        mut self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        disabled: bool,
        on_submit: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.submit = Some((id.into(), label.into(), disabled, Box::new(on_submit)));
        self
    }
}

impl RenderOnce for InlineImportDrawer {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let border_color = if self.strong_border {
            theme.border_strong
        } else {
            theme.border_subtle
        };

        let mut drawer = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(border_color)
            .bg(theme.bg_frame)
            .child(self.body);

        if let Some(error) = self.error {
            drawer = drawer.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(error),
            );
        }

        let mut actions = div().flex().items_center().gap(px(6.0));

        if let Some((id, label, on_cancel)) = self.cancel {
            actions = actions.child(
                Button::new(id, label)
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(move |event, window, cx| on_cancel(event, window, cx)),
            );
        }

        if let Some((id, label, disabled, on_submit)) = self.submit {
            actions = actions.child(
                Button::new(id, label)
                    .size(UiSize::Xs)
                    .primary()
                    .disabled(disabled)
                    .on_click(move |event, window, cx| on_submit(event, window, cx)),
            );
        }

        let footer = if let Some(leading) = self.leading_action {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(leading)
                .child(actions)
        } else {
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(actions)
        };

        drawer.child(footer)
    }
}
