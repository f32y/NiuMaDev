use gpui::{
    App, ElementId, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::styled_ext::Disableable;
use crate::theme::{ActiveTheme, blend_hsla, hex_hsla};

type ToggleHandler = Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// Capsule toggle switch (36x20px track + 16px elevated white thumb).
#[derive(IntoElement)]
pub struct ToggleSwitch {
    id: ElementId,
    checked: bool,
    disabled: bool,
    on_toggle: Option<ToggleHandler>,
}

impl ToggleSwitch {
    pub fn new(id: impl Into<ElementId>, checked: bool) -> Self {
        Self {
            id: id.into(),
            checked,
            disabled: false,
            on_toggle: None,
        }
    }

    pub fn on_toggle(mut self, handler: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Box::new(handler));

        self
    }
}

impl Disableable for ToggleSwitch {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl RenderOnce for ToggleSwitch {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let track_bg = if self.checked {
            theme.accent
        } else {
            blend_hsla(
                theme.bg_control,
                theme.fg_muted,
                if theme.is_dark() { 0.25 } else { 0.22 },
            )
        };

        let mut track = div()
            .id(self.id)
            .flex()
            .items_center()
            .w(px(36.0))
            .h(px(20.0))
            .p(px(2.0))
            .rounded_full()
            .bg(track_bg)
            .flex_shrink_0();

        if self.checked {
            track = track.justify_end();
        } else {
            track = track.justify_start();
        }

        if self.disabled {
            track = track.opacity(0.45);
        } else {
            let next_checked = !self.checked;

            track = track.cursor_pointer();

            if let Some(handler) = self.on_toggle {
                track =
                    track.on_click(move |_event, window, cx| handler(&next_checked, window, cx));
            }
        }

        track.child(
            div()
                .size(px(16.0))
                .rounded_full()
                .bg(hex_hsla(0xffffff))
                .shadow(theme.shadow_pill.clone()),
        )
    }
}
