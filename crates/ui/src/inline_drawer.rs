//! Bordered inline paste/import drawer card and standard Ghost-Cancel + Primary-Submit footer row.

use gpui::{
    AnyElement, App, ClickEvent, ElementId, IntoElement, ParentElement, RenderOnce, SharedString,
    Styled, Window, div, px,
};

use crate::button::Button;
use crate::styled_ext::{Disableable, StyledExt, UiSize, h_between_gap, h_stack, text_el, v_stack};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Footer row for inline drawers and forms: optional left-side error text or leading action
/// paired with right-aligned Ghost Cancel and Primary Submit buttons.
#[derive(IntoElement)]
pub struct InlineDrawerFooter {
    error: Option<SharedString>,
    leading_action: Option<AnyElement>,
    cancel: Option<(ElementId, SharedString, ClickHandler)>,
    submit: Option<(ElementId, SharedString, bool, ClickHandler)>,
}

impl InlineDrawerFooter {
    pub fn new() -> Self {
        Self {
            error: None,
            leading_action: None,
            cancel: None,
            submit: None,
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

impl Default for InlineDrawerFooter {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for InlineDrawerFooter {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let mut actions = h_stack(8.0).flex_shrink_0();

        if let Some((id, label, on_cancel)) = self.cancel {
            let debug_id = id.clone();

            actions = actions.child(
                Button::new(id, label)
                    .size(UiSize::Xs)
                    .ghost()
                    .debug_selector(move || debug_id.to_string())
                    .on_click(move |event, window, cx| on_cancel(event, window, cx)),
            );
        }

        if let Some((id, label, disabled, on_submit)) = self.submit {
            let debug_id = id.clone();

            actions = actions.child(
                Button::new(id, label)
                    .size(UiSize::Xs)
                    .primary()
                    .disabled(disabled)
                    .debug_selector(move || debug_id.to_string())
                    .on_click(move |event, window, cx| on_submit(event, window, cx)),
            );
        }

        if let Some(leading) = self.leading_action {
            return h_between_gap(8.0)
                .child(leading)
                .child(actions)
                .into_any_element();
        }

        if let Some(err) = self.error {
            return h_between_gap(8.0)
                .child(text_el(11.5, theme.danger, err).flex_min_w_0())
                .child(actions)
                .into_any_element();
        }

        h_between_gap(8.0)
            .child(div().flex_1())
            .child(actions)
            .into_any_element()
    }
}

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

        let has_leading = self.leading_action.is_some();

        if has_leading && let Some(error) = self.error.clone() {
            drawer = drawer.child(text_el(12.0, theme.danger, error));
        }

        let mut footer = InlineDrawerFooter::new();

        if !has_leading {
            footer = footer.error(self.error);
        }
        if let Some(leading) = self.leading_action {
            footer = footer.leading_action(leading);
        }
        if let Some((id, label, on_cancel)) = self.cancel {
            footer = footer.cancel_button(id, label, on_cancel);
        }
        if let Some((id, label, disabled, on_submit)) = self.submit {
            footer = footer.submit_button(id, label, disabled, on_submit);
        }

        drawer.child(footer)
    }
}
