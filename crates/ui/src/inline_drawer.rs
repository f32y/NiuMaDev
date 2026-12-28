//! Bordered inline paste/import drawer card with body, optional error line, and Ghost/Primary footer.

use gpui::{
    AnyElement, App, ClickEvent, ElementId, IntoElement, ParentElement, RenderOnce, SharedString,
    Styled, Window, px,
};

use crate::button::Button;
use crate::styled_ext::{Disableable, StyledExt, UiSize, h_between_gap, h_stack, text_el, v_stack};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Bordered inline paste/import drawer card with body, optional error line, optional leading action,
/// and right-aligned Ghost Cancel + Primary submit buttons.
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

        let mut drawer = v_stack(8.0)
            .p(px(12.0))
            .surface(10.0, border_color, theme.bg_frame)
            .child(self.body);

        if let Some(error) = self.error {
            drawer = drawer.child(text_el(12.0, theme.danger, error));
        }

        let mut actions = h_stack(6.0);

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
            h_between_gap(8.0).child(leading).child(actions)
        } else {
            h_stack(8.0).justify_end().child(actions)
        };

        drawer.child(footer)
    }
}
