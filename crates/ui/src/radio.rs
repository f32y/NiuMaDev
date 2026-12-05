use gpui::{
    AnimationExt, AnimationPhase, App, ClickEvent, ElementId, FontWeight, InteractiveElement,
    IntoElement, ParentElement, RenderOnce, SharedString, SpringAnimation, SpringConfig,
    StatefulInteractiveElement, Styled, Window, div, point, px,
};

use crate::overlay_transition::TransformSurface;
use crate::styled_ext::{Disableable, Selectable};
use crate::theme::{ActiveTheme, blend_hsla};

const RADIO_SPRING: SpringConfig = SpringConfig::new(660.0, 38.0, 1.0);
const RADIO_SIZE_PX: f32 = 16.0;
const RADIO_DOT_SIZE_PX: f32 = 6.0;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Circular single-choice radio control with spring dot pop transition and optional subtitle.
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
        let off_bg = theme.bg_panel;
        let on_bg = theme.accent;
        let off_border = theme.border_strong;
        let on_border = theme.accent;
        let dot_color = theme.accent_fg;
        let spring_id = (self.id.clone(), "spring");

        let circle = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(RADIO_SIZE_PX))
            .rounded_full()
            .border_1()
            .flex_shrink_0()
            .with_spring(
                spring_id,
                SpringAnimation::new(RADIO_SPRING)
                    .to(self.selected)
                    .with_epsilon(0.004),
                move |circle, phase: AnimationPhase| {
                    let progress = phase.0.clamp(0.0, 1.0);
                    let bg = blend_hsla(off_bg, on_bg, progress);
                    let border = blend_hsla(off_border, on_border, progress);
                    let dot_scale = phase.0.clamp(0.0, 1.15);
                    let dot_opacity = (progress * 1.8).clamp(0.0, 1.0);

                    let mut circle = circle.bg(bg).border_color(border);

                    if dot_scale > 0.02 {
                        let dot = div()
                            .debug_selector(|| "radio-dot".to_string())
                            .size(px(RADIO_DOT_SIZE_PX))
                            .rounded_full()
                            .bg(dot_color);

                        circle = circle.child(
                            TransformSurface::new(dot)
                                .pivot(point(0.5, 0.5))
                                .scale(dot_scale)
                                .opacity(dot_opacity),
                        );
                    }

                    circle
                },
            );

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
