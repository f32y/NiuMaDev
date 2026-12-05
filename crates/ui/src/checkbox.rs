use std::f32::consts::PI;

use gpui::{
    AnimationExt, AnimationPhase, App, Bounds, ElementId, InteractiveElement, IntoElement, LineCap,
    LineJoin, ParentElement, Path, PathBuilder, PathStyle, Pixels, Point, RenderOnce, SharedString,
    SpringAnimation, SpringConfig, StatefulInteractiveElement, StrokeOptions, Styled, Window,
    canvas, div, point, px,
};

use crate::overlay_transition::TransformSurface;
use crate::styled_ext::Disableable;
use crate::theme::{ActiveTheme, blend_hsla};

const CHECKBOX_SPRING: SpringConfig = SpringConfig::new(680.0, 42.0, 1.0);
const CHECKBOX_SIZE_PX: f32 = 16.0;
const CHECK_STROKE_WIDTH_PX: f32 = 1.85;
const CHECK_FIRST_LEG_FRACTION: f32 = 0.33;

type ToggleHandler = Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// Rounded checkbox with spring fill, stroke draw-in checkmark, and subtle rebound motion.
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
        let off_bg = theme.bg_panel;
        let on_bg = theme.accent;
        let off_border = theme.border_strong;
        let on_border = theme.accent;
        let check_color = theme.accent_fg;
        let checked = self.checked;
        let spring_id = (self.id.clone(), "spring");

        let animated_box = div()
            .size(px(CHECKBOX_SIZE_PX))
            .flex_shrink_0()
            .with_spring(
                spring_id,
                SpringAnimation::new(CHECKBOX_SPRING)
                    .to(self.checked)
                    .with_epsilon(0.004),
                move |slot, phase: AnimationPhase| {
                    let progress = phase.0.clamp(0.0, 1.0);
                    let bg = blend_hsla(off_bg, on_bg, progress);
                    let border = blend_hsla(off_border, on_border, progress);
                    let pulse = (progress * PI).sin();
                    let overshoot = (phase.0 - 1.0).max(0.0);

                    let scale = if checked {
                        1.0 + 0.055 * pulse + overshoot * 0.45
                    } else {
                        1.0 - 0.04 * pulse
                    };

                    let draw_progress = ((progress - 0.12) / 0.88).clamp(0.0, 1.0);
                    let stroke_alpha = (progress * 2.2).clamp(0.0, 1.0);
                    let stroke_color = check_color.opacity(stroke_alpha);

                    let mut box_el = div()
                        .debug_selector(|| "checkbox-box".to_string())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(CHECKBOX_SIZE_PX))
                        .rounded(px(5.0))
                        .border_1()
                        .bg(bg)
                        .border_color(border);

                    if draw_progress > 0.01 {
                        box_el = box_el.child(
                            div()
                                .debug_selector(|| "checkbox-mark".to_string())
                                .size_full()
                                .child(
                                    canvas(
                                        |_bounds, _window, _cx| {},
                                        move |bounds, _state, window, _cx| {
                                            if let Some(path) =
                                                build_checkmark_path(bounds, draw_progress)
                                            {
                                                window.paint_path(path, stroke_color);
                                            }
                                        },
                                    )
                                    .size_full(),
                                ),
                        );
                    }

                    slot.child(
                        TransformSurface::new(box_el)
                            .pivot(point(0.5, 0.5))
                            .scale(scale),
                    )
                },
            );

        let mut container = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(animated_box);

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

fn build_checkmark_path(bounds: Bounds<Pixels>, progress: f32) -> Option<Path> {
    let clamped = progress.clamp(0.0, 1.0);

    if clamped <= 0.01 {
        return None;
    }

    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);

    let p0 = point(px(ox + w * 0.22), px(oy + h * 0.52));
    let p1 = point(px(ox + w * 0.42), px(oy + h * 0.72));
    let p2 = point(px(ox + w * 0.78), px(oy + h * 0.30));

    let mut builder = PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
        line_width: CHECK_STROKE_WIDTH_PX,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }));

    builder.move_to(p0);

    if clamped <= CHECK_FIRST_LEG_FRACTION {
        let leg = (clamped / CHECK_FIRST_LEG_FRACTION).clamp(0.0, 1.0);

        builder.line_to(lerp_point(p0, p1, leg));
    } else {
        let leg = ((clamped - CHECK_FIRST_LEG_FRACTION) / (1.0 - CHECK_FIRST_LEG_FRACTION))
            .clamp(0.0, 1.0);

        builder.line_to(p1);
        builder.line_to(lerp_point(p1, p2, leg));
    }

    builder.build().ok()
}

fn lerp_point(a: Point<Pixels>, b: Point<Pixels>, t: f32) -> Point<Pixels> {
    let ax = f32::from(a.x);
    let ay = f32::from(a.y);
    let bx = f32::from(b.x);
    let by = f32::from(b.y);

    point(px(ax + (bx - ax) * t), px(ay + (by - ay) * t))
}
