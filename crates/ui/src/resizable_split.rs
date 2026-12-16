use std::rc::Rc;

use gpui::{
    App, DispatchPhase, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, RenderOnce, SharedString, Styled,
    Window, canvas, div, px,
};

use crate::styled_ext::Disableable;
use crate::theme::ActiveTheme;

type ResizeHandler = Rc<dyn Fn(f32, &mut Window, &mut App)>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SplitAxis {
    #[default]
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SplitDirection {
    /// Positive mouse delta increases the controlled pane size (e.g. left sidebar).
    #[default]
    Forward,
    /// Negative mouse delta increases the controlled pane size (e.g. right sidechat or bottom drawer).
    Reverse,
}

struct SplitDragState {
    dragging: bool,
    start_coord: f32,
    start_size: f32,
    last_size: f32,
}

/// Interactive drag handle between adjacent panes with hover hairline and double-click reset.
#[derive(IntoElement)]
pub struct ResizableSplit {
    id: SharedString,
    axis: SplitAxis,
    direction: SplitDirection,
    current_size: f32,
    min_size: f32,
    max_size: f32,
    default_size: f32,
    thickness: Pixels,
    disabled: bool,
    on_resize: Option<ResizeHandler>,
    on_resize_end: Option<ResizeHandler>,
}

impl ResizableSplit {
    /// Default hit-target thickness for split drag handles.
    pub const DEFAULT_THICKNESS: Pixels = px(6.0);

    pub fn horizontal(
        id: impl Into<SharedString>,
        current_size: f32,
        min_size: f32,
        max_size: f32,
        default_size: f32,
    ) -> Self {
        let safe_max = max_size.max(min_size);

        Self {
            id: id.into(),
            axis: SplitAxis::Horizontal,
            direction: SplitDirection::Forward,
            current_size: current_size.clamp(min_size, safe_max),
            min_size,
            max_size: safe_max,
            default_size: default_size.clamp(min_size, safe_max),
            thickness: Self::DEFAULT_THICKNESS,
            disabled: false,
            on_resize: None,
            on_resize_end: None,
        }
    }

    pub fn vertical(
        id: impl Into<SharedString>,
        current_size: f32,
        min_size: f32,
        max_size: f32,
        default_size: f32,
    ) -> Self {
        let mut split = Self::horizontal(id, current_size, min_size, max_size, default_size);

        split.axis = SplitAxis::Vertical;

        split
    }

    pub fn axis(mut self, axis: SplitAxis) -> Self {
        self.axis = axis;

        self
    }

    pub fn direction(mut self, direction: SplitDirection) -> Self {
        self.direction = direction;

        self
    }

    pub fn thickness(&self) -> Pixels {
        self.thickness
    }

    pub fn with_thickness(mut self, thickness: Pixels) -> Self {
        self.thickness = px(f32::from(thickness).max(0.0));

        self
    }

    pub fn on_resize(mut self, handler: impl Fn(f32, &mut Window, &mut App) + 'static) -> Self {
        self.on_resize = Some(Rc::new(handler));

        self
    }

    pub fn on_resize_end(mut self, handler: impl Fn(f32, &mut Window, &mut App) + 'static) -> Self {
        self.on_resize_end = Some(Rc::new(handler));

        self
    }
}

impl Disableable for ResizableSplit {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl RenderOnce for ResizableSplit {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_color = theme.border_strong;
        let drag_color = theme.accent;

        let drag_state =
            window.use_keyed_state((self.id.clone(), 1usize), cx, |_, _| SplitDragState {
                dragging: false,
                start_coord: 0.0,
                start_size: self.current_size,
                last_size: self.current_size,
            });

        let axis = self.axis;

        if self.disabled {
            if drag_state.read(cx).dragging {
                drag_state.update(cx, |state, _| {
                    state.dragging = false;
                });
            }

            return match axis {
                SplitAxis::Horizontal => {
                    div().id(self.id).w(self.thickness).h_full().flex_shrink_0()
                }
                SplitAxis::Vertical => div().id(self.id).h(self.thickness).w_full().flex_shrink_0(),
            };
        }

        let direction = self.direction;
        let current_size = self.current_size;
        let min_size = self.min_size;
        let max_size = self.max_size;
        let default_size = self.default_size;
        let on_resize = self.on_resize.clone();
        let on_resize_end = self.on_resize_end.clone();
        let is_dragging = drag_state.read(cx).dragging;

        let handle = canvas(
            |bounds, window, _cx| window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal),
            move |_bounds, hitbox, window, _cx| {
                let coord_of = move |pos: Point<Pixels>| -> f32 {
                    match axis {
                        SplitAxis::Horizontal => f32::from(pos.x),
                        SplitAxis::Vertical => f32::from(pos.y),
                    }
                };

                let drag_down = drag_state.clone();
                let resize_down = on_resize.clone();
                let resize_end_down = on_resize_end.clone();

                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble
                        || event.button != MouseButton::Left
                        || !hitbox.is_hovered(window)
                    {
                        return;
                    }

                    cx.stop_propagation();

                    if event.click_count >= 2 {
                        drag_down.update(cx, |state, cx| {
                            state.dragging = false;
                            state.last_size = default_size;

                            cx.notify();
                        });

                        if let Some(handler) = &resize_down {
                            handler(default_size, window, cx);
                        }

                        if let Some(handler) = &resize_end_down {
                            handler(default_size, window, cx);
                        }

                        return;
                    }

                    let start_coord = coord_of(event.position);

                    drag_down.update(cx, |state, cx| {
                        state.dragging = true;
                        state.start_coord = start_coord;
                        state.start_size = current_size;
                        state.last_size = current_size;

                        cx.notify();
                    });
                });

                let drag_move = drag_state.clone();
                let resize_move = on_resize.clone();

                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }

                    let (start_coord, start_size, last_size) = {
                        let state = drag_move.read(cx);

                        if !state.dragging {
                            return;
                        }

                        (state.start_coord, state.start_size, state.last_size)
                    };

                    let raw_delta = coord_of(event.position) - start_coord;

                    let signed_delta = match direction {
                        SplitDirection::Forward => raw_delta,
                        SplitDirection::Reverse => -raw_delta,
                    };

                    let next = (start_size + signed_delta)
                        .round()
                        .clamp(min_size, max_size);

                    if (next - last_size).abs() >= 1.0 {
                        drag_move.update(cx, |state, _| {
                            state.last_size = next;
                        });

                        if let Some(handler) = &resize_move {
                            handler(next, window, cx);
                        }
                    }
                });

                let drag_up = drag_state.clone();
                let resize_end_up = on_resize_end.clone();

                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                        return;
                    }

                    let (was_dragging, final_size) = {
                        let state = drag_up.read(cx);

                        (state.dragging, state.last_size)
                    };

                    if !was_dragging {
                        return;
                    }

                    drag_up.update(cx, |state, cx| {
                        state.dragging = false;

                        cx.notify();
                    });

                    if let Some(handler) = &resize_end_up {
                        handler(final_size, window, cx);
                    }
                });
            },
        );

        let group_name = self.id.clone();

        let mut hairline = div().rounded(px(1.0));

        hairline = match axis {
            SplitAxis::Horizontal => hairline.w(px(1.5)).h_full(),
            SplitAxis::Vertical => hairline.h(px(1.5)).w_full(),
        };

        if is_dragging {
            hairline = hairline.bg(drag_color);
        } else {
            hairline = hairline.group_hover(group_name.clone(), move |s| s.bg(hover_color));
        }

        match axis {
            SplitAxis::Horizontal => div()
                .id(self.id)
                .group(group_name)
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .py(px(10.0))
                .w(self.thickness)
                .h_full()
                .flex_shrink_0()
                .cursor_col_resize()
                .child(hairline)
                .child(handle.absolute().inset_0()),
            SplitAxis::Vertical => div()
                .id(self.id)
                .group(group_name)
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .px(px(10.0))
                .h(self.thickness)
                .w_full()
                .flex_shrink_0()
                .cursor_row_resize()
                .child(hairline)
                .child(handle.absolute().inset_0()),
        }
    }
}
