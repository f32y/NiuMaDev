use std::rc::Rc;

use gpui::{
    App, BorderStyle, Bounds, Corners, DispatchPhase, Edges, FontWeight, HitboxBehavior, Hsla,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, RenderOnce, SharedString, Styled, Window, canvas, div, point, px, quad,
    size,
};

use crate::styled_ext::Disableable;
use crate::theme::ActiveTheme;

type ChangeHandler = Rc<dyn Fn(&f32, &mut Window, &mut App)>;

struct SliderDragState {
    dragging: bool,
    last_value: Option<f32>,
}

/// Horizontal capsule slider matching Antigravity's thin track and solid accent thumb.
#[derive(IntoElement)]
pub struct Slider {
    id: SharedString,
    value: f32,
    min: f32,
    max: f32,
    step: Option<f32>,
    width: Pixels,
    value_label: Option<SharedString>,
    disabled: bool,
    on_change: Option<ChangeHandler>,
}

impl Slider {
    pub fn new(id: impl Into<SharedString>, value: f32, min: f32, max: f32) -> Self {
        let safe_max = if max > min { max } else { min + 1.0 };

        Self {
            id: id.into(),
            value: value.clamp(min, safe_max),
            min,
            max: safe_max,
            step: None,
            width: px(160.0),
            value_label: None,
            disabled: false,
            on_change: None,
        }
    }

    pub fn step(mut self, step: f32) -> Self {
        if step > 0.0 {
            self.step = Some(step);
        }

        self
    }

    pub fn width(mut self, width: Pixels) -> Self {
        self.width = width.max(px(48.0));

        self
    }

    pub fn value_label(mut self, label: impl Into<SharedString>) -> Self {
        self.value_label = Some(label.into());

        self
    }

    pub fn on_change(mut self, handler: impl Fn(&f32, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Rc::new(handler));

        self
    }
}

impl Disableable for Slider {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl RenderOnce for Slider {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let track_color = theme.bg_control;
        let fill_color = theme.accent;
        let thumb_color = theme.accent;
        let fg_primary = theme.fg_primary;

        let drag_state =
            window.use_keyed_state((self.id.clone(), 1usize), cx, |_, _| SliderDragState {
                dragging: false,
                last_value: None,
            });

        let ratio = ((self.value - self.min) / (self.max - self.min)).clamp(0.0, 1.0);
        let min = self.min;
        let max = self.max;
        let step = self.step;
        let disabled = self.disabled;
        let on_change = self.on_change.clone();

        let track = canvas(
            |bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |bounds, hitbox, window, _cx| {
                let thumb_diameter = px(14.0);
                let thumb_radius = thumb_diameter * 0.5;
                let track_height = px(4.0);
                let usable_width = (bounds.size.width - thumb_diameter).max(px(1.0));
                let center_y = bounds.center().y;
                let track_top = center_y - track_height * 0.5;
                let thumb_center_x = bounds.left() + thumb_radius + usable_width * ratio;

                let full_track = Bounds::new(
                    point(bounds.left() + thumb_radius, track_top),
                    size(usable_width, track_height),
                );

                window.paint_quad(quad(
                    full_track,
                    Corners::all(track_height * 0.5),
                    track_color,
                    Edges::default(),
                    Hsla::transparent_black(),
                    BorderStyle::default(),
                ));

                let active_width = (thumb_center_x - (bounds.left() + thumb_radius)).max(px(0.0));

                if active_width > px(0.5) {
                    let active_track = Bounds::new(
                        point(bounds.left() + thumb_radius, track_top),
                        size(active_width, track_height),
                    );

                    window.paint_quad(quad(
                        active_track,
                        Corners::all(track_height * 0.5),
                        fill_color,
                        Edges::default(),
                        Hsla::transparent_black(),
                        BorderStyle::default(),
                    ));
                }

                let thumb_bounds = Bounds::new(
                    point(thumb_center_x - thumb_radius, center_y - thumb_radius),
                    size(thumb_diameter, thumb_diameter),
                );

                window.paint_quad(quad(
                    thumb_bounds,
                    Corners::all(thumb_radius),
                    thumb_color,
                    Edges::default(),
                    Hsla::transparent_black(),
                    BorderStyle::default(),
                ));

                if disabled {
                    return;
                }

                let compute_value = move |mouse_x: Pixels| -> f32 {
                    let left = f32::from(bounds.left() + thumb_radius);
                    let span = f32::from(usable_width).max(1.0);
                    let fraction = ((f32::from(mouse_x) - left) / span).clamp(0.0, 1.0);
                    let raw = min + (max - min) * fraction;

                    if let Some(step_size) = step {
                        let steps = ((raw - min) / step_size).round();

                        (min + steps * step_size).clamp(min, max)
                    } else {
                        raw
                    }
                };

                let drag_down = drag_state.clone();
                let change_down = on_change.clone();
                let hitbox_down = hitbox;

                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble
                        || event.button != MouseButton::Left
                        || !hitbox_down.is_hovered(window)
                    {
                        return;
                    }

                    cx.stop_propagation();

                    let next = compute_value(event.position.x);

                    drag_down.update(cx, |state, _| {
                        state.dragging = true;
                        state.last_value = Some(next);
                    });

                    if let Some(handler) = &change_down {
                        handler(&next, window, cx);
                    }
                });

                let drag_move = drag_state.clone();
                let change_move = on_change.clone();

                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }

                    let (dragging, last_value) = {
                        let state = drag_move.read(cx);

                        (state.dragging, state.last_value)
                    };

                    if !dragging {
                        return;
                    }

                    let next = compute_value(event.position.x);

                    if last_value.is_some_and(|prev| (prev - next).abs() < 1e-4) {
                        return;
                    }

                    drag_move.update(cx, |state, _| state.last_value = Some(next));

                    if let Some(handler) = &change_move {
                        handler(&next, window, cx);
                    }
                });

                let drag_up = drag_state.clone();

                window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && drag_up.read(cx).dragging
                    {
                        drag_up.update(cx, |state, _| {
                            state.dragging = false;
                            state.last_value = None;
                        });
                    }
                });
            },
        )
        .w(self.width)
        .h(px(24.0))
        .flex_shrink_0();

        let mut row = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(10.0))
            .flex_shrink_0();

        if self.disabled {
            row = row.opacity(0.45);
        } else {
            row = row.cursor_pointer();
        }

        row = row.child(track);

        if let Some(label) = self.value_label {
            row = row.child(
                div()
                    .min_w(px(36.0))
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg_primary)
                    .child(label),
            );
        }

        row
    }
}
