use std::rc::Rc;

use gpui::{
    App, BorderStyle, Bounds, Corners, DispatchPhase, Edges, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point,
    RenderOnce, SharedString, Styled, Window, canvas, div, point, px, quad, size,
};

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
    hovered: bool,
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
    on_resize: Option<ResizeHandler>,
    on_resize_end: Option<ResizeHandler>,
}

impl ResizableSplit {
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
            thickness: px(6.0),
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

    pub fn direction(mut self, direction: SplitDirection) -> Self {
        self.direction = direction;

        self
    }

    pub fn thickness(mut self, thickness: Pixels) -> Self {
        self.thickness = thickness.max(px(4.0));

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

impl RenderOnce for ResizableSplit {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_color = theme.border_strong;
        let drag_color = theme.accent;

        let drag_state =
            window.use_keyed_state((self.id.clone(), 1usize), cx, |_, _| SplitDragState {
                dragging: false,
                hovered: false,
                start_coord: 0.0,
                start_size: self.current_size,
                last_size: self.current_size,
            });

        let axis = self.axis;
        let direction = self.direction;
        let current_size = self.current_size;
        let min_size = self.min_size;
        let max_size = self.max_size;
        let default_size = self.default_size;
        let on_resize = self.on_resize.clone();
        let on_resize_end = self.on_resize_end.clone();

        let (is_dragging, is_hovered) = {
            let state = drag_state.read(cx);

            (state.dragging, state.hovered)
        };

        let indicator_color = if is_dragging {
            drag_color
        } else if is_hovered {
            hover_color
        } else {
            Hsla::transparent_black()
        };

        let handle = canvas(
            |_bounds, _window, _cx| {},
            move |bounds, _state, window, _cx| {
                if indicator_color.a > 0.0 {
                    let line_bounds = match axis {
                        SplitAxis::Horizontal => {
                            let center_x = bounds.center().x;

                            Bounds::new(
                                point(center_x - px(0.5), bounds.top() + px(10.0)),
                                size(px(1.5), (bounds.size.height - px(20.0)).max(px(0.0))),
                            )
                        }
                        SplitAxis::Vertical => {
                            let center_y = bounds.center().y;

                            Bounds::new(
                                point(bounds.left() + px(10.0), center_y - px(0.5)),
                                size((bounds.size.width - px(20.0)).max(px(0.0)), px(1.5)),
                            )
                        }
                    };

                    window.paint_quad(quad(
                        line_bounds,
                        Corners::all(px(1.0)),
                        indicator_color,
                        Edges::default(),
                        Hsla::transparent_black(),
                        BorderStyle::default(),
                    ));
                }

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
                        || !bounds.contains(&event.position)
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

                    let inside = bounds.contains(&event.position);

                    let (dragging, hovered, start_coord, start_size, last_size) = {
                        let state = drag_move.read(cx);

                        (
                            state.dragging,
                            state.hovered,
                            state.start_coord,
                            state.start_size,
                            state.last_size,
                        )
                    };

                    if hovered != inside {
                        drag_move.update(cx, |state, cx| {
                            state.hovered = inside;

                            cx.notify();
                        });
                    }

                    if !dragging {
                        return;
                    }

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

        match axis {
            SplitAxis::Horizontal => div()
                .id(self.id)
                .w(self.thickness)
                .h_full()
                .flex_shrink_0()
                .cursor_col_resize()
                .child(handle.size_full()),
            SplitAxis::Vertical => div()
                .id(self.id)
                .h(self.thickness)
                .w_full()
                .flex_shrink_0()
                .cursor_row_resize()
                .child(handle.size_full()),
        }
    }
}
