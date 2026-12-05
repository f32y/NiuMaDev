use gpui::{
    App, ElementId, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::Disableable;
use crate::theme::ActiveTheme;

type ToggleHandler = Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// Rounded checkbox with crisp vector checkmark and optional trailing label.
#[derive(IntoElement)]
pub struct Checkbox {
    id: ElementId,
    checked: bool,
    label: Option<SharedString>,
    disabled: bool,
    on_toggle: Option<ToggleHandler>,
}

impl Checkbox {
    pub fn new(id: impl Into<ElementId>, checked: bool) -> Self {
        Self {
            id: id.into(),
            checked,
            label: None,
            disabled: false,
            on_toggle: None,
        }
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());

        self
    }

    pub fn on_toggle(mut self, handler: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Box::new(handler));

        self
    }
}

impl Disableable for Checkbox {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl RenderOnce for Checkbox {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut box_el = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .rounded(px(5.0))
            .border_1()
            .flex_shrink_0();

        if self.checked {
            box_el = box_el.bg(theme.accent).border_color(theme.accent).child(
                Icon::new(IconName::Check)
                    .size(px(11.0))
                    .color(theme.accent_fg),
            );
        } else {
            box_el = box_el.bg(theme.bg_panel).border_color(theme.border_strong);
        }

        let mut container = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(box_el);

        if let Some(label) = self.label {
            container = container.child(
                div()
                    .text_size(px(13.0))
                    .text_color(theme.fg_primary)
                    .child(label),
            );
        }

        if self.disabled {
            container = container.opacity(0.45);
        } else {
            let next_checked = !self.checked;

            container = container.cursor_pointer();

            if let Some(handler) = self.on_toggle {
                container = container.on_click(move |_event, window, cx| {
                    handler(&next_checked, window, cx);
                });
            }
        }

        container
    }
}
