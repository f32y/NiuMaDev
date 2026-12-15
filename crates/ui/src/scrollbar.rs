use std::panic::Location;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, BorderStyle, Bounds, Context, Corners, CursorStyle, DispatchPhase, Edges, ElementId,
    EntityId, HitboxBehavior, Hsla, IntoElement, ListState, MouseButton, MouseDownEvent,
    MouseExitEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Render, RenderOnce,
    ScrollEvent, ScrollHandle, Styled, Task, Window, canvas, div, point, px, quad, size,
};

use crate::theme::ActiveTheme;

const TRACK_HIT_WIDTH: f32 = 12.0;

/// Width of the scrollbar hit track, matching `PaneSlot::overlay_right` sizing.
pub const SCROLLBAR_TRACK_WIDTH: Pixels = px(TRACK_HIT_WIDTH);

const THUMB_WIDTH: f32 = 6.0;
const THUMB_RIGHT_INSET: f32 = 3.0;
const TRACK_VERTICAL_INSET: f32 = 4.0;
const MIN_THUMB_HEIGHT: f32 = 28.0;
const FADE_IN_SECS: f32 = 0.14;
const FADE_OUT_SECS: f32 = 0.28;
const MAX_FRAME_DT_SECS: f32 = 0.1;
const AUTO_HIDE_FADE_FRAME_INTERVAL: Duration = Duration::from_millis(33);

type CustomScrollHandler = Rc<dyn Fn(f32, &mut App)>;

#[derive(Clone, Copy)]
struct ScrollSample {
    scroll_y: f32,
    max_scroll_y: f32,
    following_tail: bool,
}

struct ScrollbarState {
    hovered: bool,
    drag_grab_offset_y: Option<Pixels>,
    revealed_until_timeout: bool,
    fade_progress: f32,
    last_frame_at: Option<Instant>,
    last_sample: Option<ScrollSample>,
    hide_deadline: Option<Instant>,
    hide_task: Option<Task<()>>,
    fade_task: Option<Task<()>>,
}

impl ScrollbarState {
    fn new(auto_hide: bool) -> Self {
        Self {
            hovered: false,
            drag_grab_offset_y: None,
            revealed_until_timeout: false,
            fade_progress: if auto_hide { 0.0 } else { 1.0 },
            last_frame_at: None,
            last_sample: None,
            hide_deadline: None,
            hide_task: None,
            fade_task: None,
        }
    }

    fn schedule_fade_tick(&mut self, view_id: EntityId, cx: &mut Context<Self>) {
        if self.fade_task.is_some() {
            return;
        }

        self.fade_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(AUTO_HIDE_FADE_FRAME_INTERVAL)
                .await;

            let _ = this.update(cx, |state, cx| {
                state.fade_task = None;

                App::notify(cx, view_id);
            });
        }));
    }

    fn cancel_auto_hide(&mut self) {
        self.hide_deadline = None;
        self.hide_task = None;
        self.revealed_until_timeout = false;
    }

    fn schedule_auto_hide(&mut self, delay: Duration, view_id: EntityId, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();

        self.revealed_until_timeout = true;
        self.hide_deadline = Some(now + delay);

        if self.hide_task.is_some() {
            return;
        }

        // Reuse one looping timer across rapid wheel bursts instead of spawning per frame.
        self.hide_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let wait_duration = this
                    .update(cx, |state, cx| {
                        let now = cx.background_executor().now();

                        match state.hide_deadline {
                            Some(deadline) if deadline > now => Some(deadline - now),
                            _ => {
                                state.hide_deadline = None;
                                state.hide_task = None;

                                if !state.hovered && state.drag_grab_offset_y.is_none() {
                                    state.revealed_until_timeout = false;

                                    App::notify(cx, view_id);
                                }

                                None
                            }
                        }
                    })
                    .ok()
                    .flatten();

                match wait_duration {
                    Some(duration) => cx.background_executor().timer(duration).await,
                    None => break,
                }
            }
        }));
    }

    fn needs_reset_when_unscrollable(&self, auto_hide: bool) -> bool {
        let rest_fade = if auto_hide { 0.0 } else { 1.0 };

        self.hovered
            || self.drag_grab_offset_y.is_some()
            || self.revealed_until_timeout
            || self.hide_task.is_some()
            || self.fade_task.is_some()
            || self.last_sample.is_some()
            || self.last_frame_at.is_some()
            || (self.fade_progress - rest_fade).abs() > 0.001
    }

    fn reset_when_unscrollable(&mut self, auto_hide: bool) {
        self.hovered = false;
        self.drag_grab_offset_y = None;

        self.cancel_auto_hide();

        self.fade_task = None;
        self.fade_progress = if auto_hide { 0.0 } else { 1.0 };
        self.last_frame_at = None;
        self.last_sample = None;
    }

    fn advance_fade(&mut self, target: f32, now: Instant, reduce_motion: bool) -> (f32, bool) {
        if reduce_motion {
            self.fade_progress = target;
            self.last_frame_at = None;

            return (target, false);
        }

        if (self.fade_progress - target).abs() <= 0.001 {
            self.fade_progress = target;
            self.last_frame_at = None;

            return (target, false);
        }

        let dt = match self.last_frame_at {
            Some(prev) => now
                .saturating_duration_since(prev)
                .as_secs_f32()
                .clamp(0.0, MAX_FRAME_DT_SECS),
            None => 0.0,
        };

        self.last_frame_at = Some(now);

        if target > self.fade_progress {
            self.fade_progress = (self.fade_progress + dt / FADE_IN_SECS).min(target);
        } else {
            self.fade_progress = (self.fade_progress - dt / FADE_OUT_SECS).max(target);
        }

        let animating = (self.fade_progress - target).abs() > 0.001;

        if !animating {
            self.fade_progress = target;
            self.last_frame_at = None;
        }

        let p = self.fade_progress.clamp(0.0, 1.0);
        let eased = p * p * (3.0 - 2.0 * p);

        (eased, animating)
    }
}

fn is_user_scroll_delta(prev: ScrollSample, next: ScrollSample) -> bool {
    let dy = next.scroll_y - prev.scroll_y;
    let dmax = next.max_scroll_y - prev.max_scroll_y;

    // Auto-following streaming tail growth shifts scroll_y by the exact content growth; do not
    // flash the scrollbar when the user is not actively scrolling.
    let is_tail_growth =
        prev.following_tail && next.following_tail && dmax.abs() > 0.5 && (dy - dmax).abs() <= 1.5;

    if is_tail_growth {
        return false;
    }

    dy.abs() > 0.5 || prev.following_tail != next.following_tail
}

#[derive(Clone)]
enum ScrollTarget {
    Handle(ScrollHandle),
    List(ListState),
    Custom {
        total: f32,
        visible: f32,
        offset: f32,
        following_tail: bool,
        on_scroll: CustomScrollHandler,
    },
}

impl ScrollTarget {
    fn max_scroll_y(&self) -> f32 {
        match self {
            Self::Handle(handle) => f32::from(handle.max_offset().y),
            Self::List(list) => f32::from(list.max_offset_for_scrollbar().y),
            Self::Custom { total, visible, .. } => (*total - *visible).max(0.0),
        }
    }

    fn is_following_tail(&self) -> bool {
        match self {
            Self::Handle(_) => false,
            Self::Custom { following_tail, .. } => *following_tail,
            Self::List(list) => list.is_following_tail(),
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
            Self::Custom { offset, .. } => offset.clamp(0.0, max_scroll_y),
        }
    }

    fn viewport_bounds(&self, fallback: Bounds<Pixels>) -> Bounds<Pixels> {
        let measured = match self {
            Self::Handle(handle) => handle.bounds(),
            Self::List(list) => list.viewport_bounds(),
            Self::Custom { .. } => return fallback,
        };

        if measured.size.width > px(0.0) && measured.size.height > px(0.0) {
            measured
        } else {
            fallback
        }
    }

    fn viewport_height(&self, fallback: f32) -> f32 {
        match self {
            Self::Handle(handle) => f32::from(handle.bounds().size.height).max(fallback),
            Self::List(list) => f32::from(list.viewport_bounds().size.height).max(fallback),
            Self::Custom { visible, .. } => visible.max(1.0),
        }
    }

    fn set_scroll_y(&self, scroll_y: f32, cx: &mut App) {
        match self {
            Self::Handle(handle) => {
                let current_x = handle.offset().x;

                handle.set_offset(point(current_x, px(-scroll_y)));
            }
            Self::List(list) => {
                list.set_offset_from_scrollbar(point(px(0.0), px(-scroll_y)));
            }
            Self::Custom { on_scroll, .. } => {
                on_scroll(scroll_y, cx);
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

/// Sleek overlay vertical scrollbar bound to a GPUI `ScrollHandle`, `ListState`, or custom virtual range.
/// Automatically hides when content fits within the viewport and supports track click, thumb drag,
/// custom thumb palette overrides, and optional auto-hide fade transitions.
#[derive(IntoElement)]
pub struct Scrollbar {
    id: Option<ElementId>,
    caller: &'static Location<'static>,
    target: ScrollTarget,
    list_vertical_padding: f32,
    auto_hide_delay: Option<Duration>,
    thumb_colors: Option<(Hsla, Hsla, Hsla)>,
    scroll_viewport_bounds: Option<Bounds<Pixels>>,
    scroll_notify_view: Option<EntityId>,
}

impl Scrollbar {
    /// Default inactivity timeout before an auto-hiding scrollbar fades back out.
    pub const DEFAULT_AUTO_HIDE_DELAY: Duration = Duration::from_secs(2);

    #[track_caller]
    pub fn vertical(handle: ScrollHandle) -> Self {
        Self {
            id: None,
            caller: Location::caller(),
            target: ScrollTarget::Handle(handle),
            list_vertical_padding: 0.0,
            auto_hide_delay: None,
            thumb_colors: None,
            scroll_viewport_bounds: None,
            scroll_notify_view: None,
        }
    }

    #[track_caller]
    pub fn for_list(list_state: ListState) -> Self {
        Self {
            id: None,
            caller: Location::caller(),
            target: ScrollTarget::List(list_state),
            list_vertical_padding: 0.0,
            auto_hide_delay: None,
            thumb_colors: None,
            scroll_viewport_bounds: None,
            scroll_notify_view: None,
        }
    }

    /// Binds to a custom virtual scroll range (`total`, `visible`, `offset` in identical units)
    /// and invokes `on_scroll(next_offset, cx)` on track click or thumb drag.
    #[track_caller]
    pub fn custom(
        total: f32,
        visible: f32,
        offset: f32,
        on_scroll: impl Fn(f32, &mut App) + 'static,
    ) -> Self {
        Self {
            id: None,
            caller: Location::caller(),
            target: ScrollTarget::Custom {
                total,
                visible,
                offset,
                following_tail: false,
                on_scroll: Rc::new(on_scroll),
            },
            list_vertical_padding: 0.0,
            auto_hide_delay: None,
            thumb_colors: None,
            scroll_viewport_bounds: None,
            scroll_notify_view: None,
        }
    }

    /// Marks whether a `ScrollTarget::Custom` scrollbar is currently pinned to the tail so
    /// streaming content growth does not falsely flash the auto-hiding thumb.
    pub fn following_tail(mut self, following_tail: bool) -> Self {
        if let ScrollTarget::Custom {
            following_tail: slot,
            ..
        } = &mut self.target
        {
            *slot = following_tail;
        }

        self
    }

    /// Overrides the idle, hover, and active thumb colors (for surfaces with an independent palette).
    pub fn thumb_colors(mut self, idle: Hsla, hover: Hsla, active: Hsla) -> Self {
        self.thumb_colors = Some((idle, hover, active));

        self
    }

    /// Overrides the viewport bounds watched for `ScrollEvent`s when `auto_hide` is enabled on a
    /// `ScrollTarget::Custom` scrollbar.
    pub fn scroll_viewport_bounds(mut self, bounds: Bounds<Pixels>) -> Self {
        self.scroll_viewport_bounds = Some(bounds);

        self
    }

    /// Assigns an explicit `ElementId` for scrollbars mounted inside dynamic loops.
    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = Some(id.into());

        self
    }

    /// Adds vertical list padding (`pt + pb`) to the scrollable range because
    /// `ListState::max_offset_for_scrollbar` omits container padding while
    /// `set_offset_from_scrollbar` includes it.
    pub fn list_vertical_padding(mut self, padding: Pixels) -> Self {
        self.list_vertical_padding = f32::from(padding).max(0.0);

        self
    }

    /// Keeps the scrollbar hidden while idle, fading in on scroll or track hover and fading back
    /// out after `delay` of inactivity.
    pub fn auto_hide(mut self, delay: Duration) -> Self {
        self.auto_hide_delay = Some(delay);

        self
    }

    /// Notifies `view_id` whenever track clicks or thumb drags mutate the target scroll offset,
    /// allowing the scrollbar itself to live in an isolated sibling `PaneSlot` view.
    pub fn notify_scroll_target(mut self, view_id: EntityId) -> Self {
        self.scroll_notify_view = Some(view_id);

        self
    }
}

/// Standalone sibling view rendering an isolated `ListState` scrollbar inside a `PaneSlot`,
/// so scrollbar hover and 30 FPS auto-hide fades never invalidate the scrolled content pane.
#[derive(Default)]
pub struct ListScrollbarView {
    binding: Option<ListScrollbarBinding>,
}

struct ListScrollbarBinding {
    list_state: ListState,
    target_view: EntityId,
    vertical_padding: Pixels,
    auto_hide_delay: Option<Duration>,
}

impl ListScrollbarView {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self::default()
    }

    pub fn set_target(
        &mut self,
        list_state: ListState,
        target_view: EntityId,
        vertical_padding: Pixels,
        auto_hide_delay: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        let same = self.binding.as_ref().is_some_and(|existing| {
            existing.target_view == target_view
                && existing.vertical_padding == vertical_padding
                && existing.auto_hide_delay == auto_hide_delay
        });

        if same {
            return;
        }

        self.binding = Some(ListScrollbarBinding {
            list_state,
            target_view,
            vertical_padding,
            auto_hide_delay,
        });

        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.binding.take().is_some() {
            cx.notify();
        }
    }
}

impl Render for ListScrollbarView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let Some(binding) = self.binding.as_ref() else {
            return div().size_full();
        };

        let mut scrollbar = Scrollbar::for_list(binding.list_state.clone())
            .id(("list-scrollbar-overlay", binding.target_view))
            .list_vertical_padding(binding.vertical_padding)
            .notify_scroll_target(binding.target_view);

        if let Some(delay) = binding.auto_hide_delay {
            scrollbar = scrollbar.auto_hide(delay);
        }

        div().relative().size_full().child(scrollbar)
    }
}

impl RenderOnce for Scrollbar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let (color_idle, color_hover, color_active) = self.thumb_colors.unwrap_or((
            theme.scrollbar_thumb,
            theme.scrollbar_thumb_hover,
            theme.scrollbar_thumb_active,
        ));

        let auto_hide_delay = self.auto_hide_delay;
        let scroll_viewport_override = self.scroll_viewport_bounds;
        let scroll_notify_view = self.scroll_notify_view;

        let state_id = self.id.unwrap_or(ElementId::CodeLocation(*self.caller));

        let state = window.use_keyed_state(state_id, cx, |_, _| {
            ScrollbarState::new(auto_hide_delay.is_some())
        });

        let target = self.target;
        let list_vertical_padding = self.list_vertical_padding;

        canvas(
            |bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |bounds, hitbox, window, cx| {
                let current_view = window.current_view();
                let base_max_scroll_y = target.max_scroll_y();

                if base_max_scroll_y <= 0.5 {
                    if state
                        .read(cx)
                        .needs_reset_when_unscrollable(auto_hide_delay.is_some())
                    {
                        state.update(cx, |s, _| {
                            s.reset_when_unscrollable(auto_hide_delay.is_some());
                        });
                    }

                    return;
                }

                window.set_cursor_style(CursorStyle::Arrow, &hitbox);

                let max_scroll_y = match target {
                    ScrollTarget::Handle(_) | ScrollTarget::Custom { .. } => base_max_scroll_y,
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

                let (is_dragging, is_hovered, opacity) = if let Some(delay) = auto_hide_delay {
                    let now = cx.background_executor().now();
                    let reduce_motion = cx.reduce_motion();

                    let sample = ScrollSample {
                        scroll_y: current_scroll_y,
                        max_scroll_y,
                        following_tail: target.is_following_tail(),
                    };

                    state.update(cx, |s, cx| {
                        if let Some(prev) = s.last_sample
                            && is_user_scroll_delta(prev, sample)
                            && !s.hovered
                            && s.drag_grab_offset_y.is_none()
                        {
                            s.schedule_auto_hide(delay, current_view, cx);
                        }

                        s.last_sample = Some(sample);

                        let is_dragging = s.drag_grab_offset_y.is_some();
                        let is_hovered = s.hovered;

                        let target_opacity =
                            if is_dragging || is_hovered || s.revealed_until_timeout {
                                1.0
                            } else {
                                0.0
                            };

                        let (eased, animating) = s.advance_fade(target_opacity, now, reduce_motion);

                        if animating {
                            s.schedule_fade_tick(current_view, cx);
                        } else {
                            s.fade_task = None;
                        }

                        (is_dragging, is_hovered, eased)
                    })
                } else {
                    let s = state.read(cx);

                    (
                        s.drag_grab_offset_y.is_some(),
                        s.hovered || hitbox.is_hovered(window),
                        1.0,
                    )
                };

                if opacity > 0.001 {
                    let mut thumb_color = if is_dragging {
                        color_active
                    } else if is_hovered {
                        color_hover
                    } else {
                        color_idle
                    };

                    thumb_color.a *= opacity;

                    window.paint_quad(quad(
                        thumb_bounds,
                        Corners::all(px(THUMB_WIDTH * 0.5)),
                        thumb_color,
                        Edges::default(),
                        Hsla::transparent_black(),
                        BorderStyle::default(),
                    ));
                }

                let scroll_to_thumb_top = {
                    let target = target.clone();

                    move |desired_thumb_top: f32, offset_y: f32, cx: &mut App| {
                        let rel = (desired_thumb_top - (f32::from(track_top) + offset_y))
                            .clamp(0.0, scrollable_track);

                        let ratio = rel / scrollable_track;

                        target.set_scroll_y(ratio * max_scroll_y, cx);

                        cx.notify(current_view);

                        if let Some(target_view) = scroll_notify_view
                            && target_view != current_view
                        {
                            cx.notify(target_view);
                        }
                    }
                };

                if let Some(delay) = auto_hide_delay {
                    let state_scroll = state.clone();

                    let viewport_bounds =
                        scroll_viewport_override.unwrap_or_else(|| target.viewport_bounds(bounds));

                    window.on_mouse_event_with_offset(
                        move |event: &ScrollEvent, offset, phase, _window, cx| {
                            let translated =
                                Bounds::new(viewport_bounds.origin + offset, viewport_bounds.size);

                            if phase != DispatchPhase::Capture
                                || !translated.contains(&event.position)
                            {
                                return;
                            }

                            let should_notify = state_scroll.update(cx, |s, cx| {
                                if s.hovered || s.drag_grab_offset_y.is_some() {
                                    return false;
                                }

                                let needs_fade =
                                    s.fade_progress < 0.999 || !s.revealed_until_timeout;

                                s.schedule_auto_hide(delay, current_view, cx);

                                needs_fade
                            });

                            if should_notify {
                                cx.notify(current_view);
                            }
                        },
                    );
                }

                let state_down = state.clone();
                let target_down = target.clone();
                let scroll_down = scroll_to_thumb_top.clone();
                let hitbox_down = hitbox.clone();

                window.on_mouse_event_with_offset(
                    move |event: &MouseDownEvent, offset, phase, window, cx| {
                        if phase != DispatchPhase::Bubble
                            || event.button != MouseButton::Left
                            || !hitbox_down.is_hovered(window)
                        {
                            return;
                        }

                        window.prevent_default();
                        cx.stop_propagation();

                        target_down.drag_started();

                        let translated_top = thumb_bounds.top() + offset.y;
                        let translated_bottom = thumb_bounds.bottom() + offset.y;

                        if event.position.y >= translated_top
                            && event.position.y <= translated_bottom
                        {
                            let grab = event.position.y - translated_top;

                            state_down.update(cx, |s, _| {
                                s.hovered = true;

                                s.cancel_auto_hide();

                                s.drag_grab_offset_y = Some(grab);
                            });

                            cx.notify(current_view);
                        } else {
                            let centered_top = f32::from(event.position.y) - thumb_height_f32 * 0.5;

                            state_down.update(cx, |s, _| {
                                s.hovered = true;

                                s.cancel_auto_hide();

                                s.drag_grab_offset_y = Some(px(thumb_height_f32 * 0.5));
                            });

                            scroll_down(centered_top, f32::from(offset.y), cx);
                        }
                    },
                );

                let state_move = state.clone();
                let scroll_move = scroll_to_thumb_top;
                let hitbox_move = hitbox.clone();

                window.on_mouse_event_with_offset(
                    move |event: &MouseMoveEvent, offset, phase, window, cx| {
                        if phase != DispatchPhase::Bubble {
                            return;
                        }

                        let grab = state_move.read(cx).drag_grab_offset_y;

                        if let Some(grab_offset) = grab {
                            let desired_top = f32::from(event.position.y - grab_offset);

                            scroll_move(desired_top, f32::from(offset.y), cx);

                            return;
                        }

                        let over = hitbox_move.is_hovered(window);

                        if state_move.read(cx).hovered != over {
                            state_move.update(cx, |s, cx| {
                                s.hovered = over;

                                if let Some(delay) = auto_hide_delay {
                                    if over {
                                        s.cancel_auto_hide();
                                    } else {
                                        s.schedule_auto_hide(delay, current_view, cx);
                                    }
                                }
                            });

                            cx.notify(current_view);
                        }
                    },
                );

                let state_exit = state.clone();

                window.on_mouse_event_with_offset(
                    move |_: &MouseExitEvent, _offset, phase, _window, cx| {
                        if phase != DispatchPhase::Bubble {
                            return;
                        }

                        let changed = state_exit.update(cx, |s, cx| {
                            if !s.hovered {
                                return false;
                            }

                            s.hovered = false;

                            if let Some(delay) = auto_hide_delay
                                && s.drag_grab_offset_y.is_none()
                            {
                                s.schedule_auto_hide(delay, current_view, cx);
                            }

                            true
                        });

                        if changed {
                            cx.notify(current_view);
                        }
                    },
                );

                let state_up = state.clone();
                let target_up = target.clone();
                let hitbox_up = hitbox;

                window.on_mouse_event_with_offset(
                    move |event: &MouseUpEvent, _offset, phase, window, cx| {
                        if phase == DispatchPhase::Bubble
                            && event.button == MouseButton::Left
                            && state_up.read(cx).drag_grab_offset_y.is_some()
                        {
                            target_up.drag_ended();

                            let over = hitbox_up.is_hovered(window);

                            state_up.update(cx, |s, cx| {
                                s.drag_grab_offset_y = None;
                                s.hovered = over;

                                if let Some(delay) = auto_hide_delay {
                                    if over {
                                        s.cancel_auto_hide();
                                    } else {
                                        s.schedule_auto_hide(delay, current_view, cx);
                                    }
                                }
                            });

                            cx.notify(current_view);
                        }
                    },
                );
            },
        )
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(px(TRACK_HIT_WIDTH))
    }
}

#[cfg(test)]
mod tests {
    use super::{ScrollSample, is_user_scroll_delta};

    #[test]
    fn streaming_tail_growth_does_not_count_as_user_scroll() {
        let prev = ScrollSample {
            scroll_y: 400.0,
            max_scroll_y: 400.0,
            following_tail: true,
        };

        let next = ScrollSample {
            scroll_y: 448.0,
            max_scroll_y: 448.0,
            following_tail: true,
        };

        assert!(!is_user_scroll_delta(prev, next));
    }

    #[test]
    fn scrolling_away_from_tail_or_moving_offset_counts_as_user_scroll() {
        let at_tail = ScrollSample {
            scroll_y: 400.0,
            max_scroll_y: 400.0,
            following_tail: true,
        };

        let scrolled_up = ScrollSample {
            scroll_y: 320.0,
            max_scroll_y: 400.0,
            following_tail: false,
        };

        assert!(is_user_scroll_delta(at_tail, scrolled_up));

        let scrolled_more = ScrollSample {
            scroll_y: 260.0,
            max_scroll_y: 400.0,
            following_tail: false,
        };

        assert!(is_user_scroll_delta(scrolled_up, scrolled_more));
    }
}
