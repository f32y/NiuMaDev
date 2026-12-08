use gpui::{
    App, BorderStyle, Bounds, Corners, DispatchPhase, Edges, Hsla, IntoElement, ListState,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, RenderOnce, ScrollHandle,
    Styled, Window, canvas, point, px, quad, size,
};

use crate::theme::ActiveTheme;

const TRACK_HIT_WIDTH: f32 = 12.0;
const THUMB_WIDTH: f32 = 6.0;
const THUMB_RIGHT_INSET: f32 = 3.0;
const TRACK_VERTICAL_INSET: f32 = 4.0;
const MIN_THUMB_HEIGHT: f32 = 28.0;

struct ScrollbarState {
    hovered: bool,
    drag_grab_offset_y: Option<Pixels>,
}

#[derive(Clone)]
enum ScrollTarget {
    Handle(ScrollHandle),
    List(ListState),
}

impl ScrollTarget {
    fn max_scroll_y(&self) -> f32 {
        match self {
            Self::Handle(handle) => f32::from(handle.max_offset().y),
            Self::List(list) => f32::from(list.max_offset_for_scrollbar().y),
        }
    }

    fn current_scroll_y(&self, max_scroll_y: f32) -> f32 {
        match self {
            Self::Handle(handle) => (-f32::from(handle.offset().y)).clamp(0.0, max_scroll_y),
            Self::List(list) => {
                if list.is_following_tail() || list.is_scrolled_to_end().unwrap_or(false) {
                    return max_scroll_y;
                }

                (-f32::from(list.scroll_px_offset_for_scrollbar().y)).clamp(0.0, max_scroll_y)
            }
        }
    }

    fn viewport_height(&self, fallback: f32) -> f32 {
        let measured = match self {
            Self::Handle(handle) => f32::from(handle.bounds().size.height),
            Self::List(list) => f32::from(list.viewport_bounds().size.height),
        };

        measured.max(fallback)
    }

    fn set_scroll_y(&self, scroll_y: f32) {
        match self {
            Self::Handle(handle) => {
                let current_x = handle.offset().x;

                handle.set_offset(point(current_x, px(-scroll_y)));
            }
            Self::List(list) => {
                list.set_offset_from_scrollbar(point(px(0.0), px(-scroll_y)));
            }
        }
    }

    fn drag_started(&self) {
        if let Self::List(list) = self {
            list.scrollbar_drag_started();
        }
    }

    fn drag_ended(&self) {
        if let Self::List(list) = self {
            list.scrollbar_drag_ended();
        }
    }
}

/// Sleek overlay vertical scrollbar bound to a GPUI `ScrollHandle` or `ListState`.
/// Automatically hides when content fits within the viewport and supports track click and thumb drag.
#[derive(IntoElement)]
pub struct Scrollbar {
    target: ScrollTarget,
    list_vertical_padding: f32,
}

impl Scrollbar {
    pub fn vertical(handle: ScrollHandle) -> Self {
        Self {
            target: ScrollTarget::Handle(handle),
            list_vertical_padding: 0.0,
        }
    }

    pub fn for_list(list_state: ListState) -> Self {
        Self {
            target: ScrollTarget::List(list_state),
            list_vertical_padding: 0.0,
        }
    }

    /// Adds vertical list padding (`pt + pb`) to the scrollable range because
    /// `ListState::max_offset_for_scrollbar` omits container padding while
    /// `set_offset_from_scrollbar` includes it.
    pub fn list_vertical_padding(mut self, padding: Pixels) -> Self {
        self.list_vertical_padding = f32::from(padding).max(0.0);

        self
    }
}

impl RenderOnce for Scrollbar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let color_idle = theme.scrollbar_thumb;
        let color_hover = theme.scrollbar_thumb_hover;
        let color_active = theme.scrollbar_thumb_active;

        let state = window.use_state(cx, |_, _| ScrollbarState {
            hovered: false,
            drag_grab_offset_y: None,
        });

        let target = self.target;
        let list_vertical_padding = self.list_vertical_padding;

        canvas(
            |_bounds, _window, _cx| {},
            move |bounds, _prepaint, window, cx| {
                let base_max_scroll_y = target.max_scroll_y();

                if base_max_scroll_y <= 0.5 {
                    return;
                }

                let max_scroll_y = match target {
                    ScrollTarget::Handle(_) => base_max_scroll_y,
                    ScrollTarget::List(_) => base_max_scroll_y + list_vertical_padding,
                };

                let track_top = bounds.top() + px(TRACK_VERTICAL_INSET);

                let track_height =
                    (bounds.size.height - px(TRACK_VERTICAL_INSET * 2.0)).max(px(1.0));

                let track_height_f32 = f32::from(track_height);
                let viewport_height = target.viewport_height(track_height_f32);
                let content_height = viewport_height + max_scroll_y;

                let thumb_height_f32 = ((viewport_height / content_height) * track_height_f32)
                    .clamp(MIN_THUMB_HEIGHT, track_height_f32);

                let scrollable_track = (track_height_f32 - thumb_height_f32).max(1.0);
                let current_scroll_y = target.current_scroll_y(max_scroll_y);
                let scroll_ratio = (current_scroll_y / max_scroll_y).clamp(0.0, 1.0);
                let thumb_y = track_top + px(scrollable_track * scroll_ratio);

                let thumb_bounds = Bounds::new(
                    point(
                        bounds.right() - px(THUMB_RIGHT_INSET + THUMB_WIDTH),
                        thumb_y,
                    ),
                    size(px(THUMB_WIDTH), px(thumb_height_f32)),
                );

                let (is_dragging, is_hovered) = {
                    let s = state.read(cx);

                    (s.drag_grab_offset_y.is_some(), s.hovered)
                };

                let thumb_color = if is_dragging {
                    color_active
                } else if is_hovered {
                    color_hover
                } else {
                    color_idle
                };

                window.paint_quad(quad(
                    thumb_bounds,
                    Corners::all(px(THUMB_WIDTH * 0.5)),
                    thumb_color,
                    Edges::default(),
                    Hsla::transparent_black(),
                    BorderStyle::default(),
                ));

                let scroll_to_thumb_top = {
                    let target = target.clone();

                    move |desired_thumb_top: f32, window: &mut Window| {
                        let rel =
                            (desired_thumb_top - f32::from(track_top)).clamp(0.0, scrollable_track);

                        let ratio = rel / scrollable_track;

                        target.set_scroll_y(ratio * max_scroll_y);

                        window.refresh();
                    }
                };

                let state_down = state.clone();
                let target_down = target.clone();
                let scroll_down = scroll_to_thumb_top.clone();

                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble
                        || event.button != MouseButton::Left
                        || !bounds.contains(&event.position)
                    {
                        return;
                    }

                    cx.stop_propagation();

                    target_down.drag_started();

                    if event.position.y >= thumb_bounds.top()
                        && event.position.y <= thumb_bounds.bottom()
                    {
                        let grab = event.position.y - thumb_bounds.top();

                        state_down.update(cx, |s, _| s.drag_grab_offset_y = Some(grab));
                    } else {
                        let centered_top = f32::from(event.position.y) - thumb_height_f32 * 0.5;

                        scroll_down(centered_top, window);

                        state_down.update(cx, |s, _| {
                            s.drag_grab_offset_y = Some(px(thumb_height_f32 * 0.5));
                        });
                    }
                });

                let state_move = state.clone();
                let scroll_move = scroll_to_thumb_top;

                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }

                    let grab = state_move.read(cx).drag_grab_offset_y;

                    if let Some(grab_offset) = grab {
                        let desired_top = f32::from(event.position.y - grab_offset);

                        scroll_move(desired_top, window);

                        return;
                    }

                    let over = bounds.contains(&event.position);

                    if state_move.read(cx).hovered != over {
                        state_move.update(cx, |s, _| s.hovered = over);

                        window.refresh();
                    }
                });

                let state_up = state.clone();
                let target_up = target.clone();

                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && state_up.read(cx).drag_grab_offset_y.is_some()
                    {
                        target_up.drag_ended();

                        state_up.update(cx, |s, _| s.drag_grab_offset_y = None);

                        window.refresh();
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(px(TRACK_HIT_WIDTH))
    }
}
