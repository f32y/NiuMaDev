use gpui::{
    AnimationExt, AnimationPhase, App, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SpringAnimation, SpringConfig, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::styled_ext::Disableable;
use crate::theme::{ActiveTheme, blend_hsla, hex_hsla};

const TOGGLE_SPRING: SpringConfig = SpringConfig::new(500.0, 40.0, 1.0);
const THUMB_TRAVEL_PX: f32 = 16.0;

type ToggleHandler = Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// Capsule toggle switch (36x20px track + 16px elevated white thumb) with spring transitions.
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
        let on_bg = theme.accent;

        let off_bg = blend_hsla(
            theme.bg_panel,
            theme.fg_primary,
            if theme.is_dark() { 0.22 } else { 0.16 },
        );

        let thumb_shadow = theme.shadow_pill.clone();
        let spring_id = (self.id.clone(), "spring");

        let mut track = div()
            .id(self.id)
            .flex()
            .items_center()
            .w(px(36.0))
            .h(px(20.0))
            .p(px(2.0))
            .rounded_full()
            .flex_shrink_0();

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

        track.with_spring(
            spring_id,
            SpringAnimation::new(TOGGLE_SPRING).to(self.checked),
            move |track, phase: AnimationPhase| {
                let progress = phase.0.clamp(0.0, 1.0);
                let track_bg = blend_hsla(off_bg, on_bg, progress);
                let thumb_offset = px(progress * THUMB_TRAVEL_PX);

                track.bg(track_bg).child(
                    div()
                        .debug_selector(|| "toggle-switch-thumb".to_string())
                        .ml(thumb_offset)
                        .size(px(16.0))
                        .rounded_full()
                        .bg(hex_hsla(0xffffff))
                        .shadow(thumb_shadow),
                )
            },
        )
    }
}
