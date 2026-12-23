use std::panic::Location;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, BorderStyle, Bounds, Context, Corners, CursorStyle, DispatchPhase, Edges, ElementId,
    EntityId, HitboxBehavior, Hsla, IntoElement, ListState, MouseButton, MouseDownEvent,
    MouseExitEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, RenderOnce,
    ScrollEvent, ScrollHandle, Styled, Task, Window, canvas, div, point, px, quad, size,
};

use crate::theme::ActiveTheme;

const TRACK_HIT_WIDTH: f32 = 12.0;

/// Width (or height for horizontal scrollbars) of the scrollbar hit track, matching `PaneSlot::overlay_right` sizing.
pub const SCROLLBAR_TRACK_WIDTH: Pixels = px(TRACK_HIT_WIDTH);

const THUMB_WIDTH: f32 = 6.0;
const THUMB_EDGE_INSET: f32 = 3.0;
const THIN_TRACK_HIT_WIDTH: f32 = 7.0;
const THIN_THUMB_WIDTH: f32 = 2.5;
const THIN_THUMB_EDGE_INSET: f32 = 1.5;
const TRACK_EDGE_INSET: f32 = 4.0;
const MIN_THUMB_LENGTH: f32 = 28.0;
const FADE_IN_SECS: f32 = 0.14;
const FADE_OUT_SECS: f32 = 0.28;
const MAX_FRAME_DT_SECS: f32 = 0.1;
const AUTO_HIDE_FADE_FRAME_INTERVAL: Duration = Duration::from_millis(33);

type CustomScrollHandler = Rc<dyn Fn(f32, &mut App)>;

type OverflowChangeHandler = Box<dyn Fn(bool, EntityId, &mut App)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollbarAxis {
    Vertical,
    Horizontal,
}

impl ScrollbarAxis {
    fn point_coord(self, pt: Point<Pixels>) -> Pixels {
        match self {
            Self::Vertical => pt.y,
            Self::Horizontal => pt.x,
        }
    }

    fn bounds_start(self, bounds: Bounds<Pixels>) -> Pixels {
        match self {
            Self::Vertical => bounds.top(),
            Self::Horizontal => bounds.left(),
        }
    }

    fn bounds_end(self, bounds: Bounds<Pixels>) -> Pixels {
        match self {
            Self::Vertical => bounds.bottom(),
            Self::Horizontal => bounds.right(),
        }
    }

    fn bounds_extent(self, bounds: Bounds<Pixels>) -> Pixels {
        match self {
            Self::Vertical => bounds.size.height,
            Self::Horizontal => bounds.size.width,
        }
    }
}

#[derive(Clone, Copy)]
struct ScrollSample {
    scroll: f32,
    max_scroll: f32,
    following_tail: bool,
}

struct ScrollbarState {
    hovered: bool,
    drag_grab_offset: Option<Pixels>,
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
            drag_grab_offset: None,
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

                                if !state.hovered && state.drag_grab_offset.is_none() {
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

    fn is_visible(&self) -> bool {
        self.hovered
            || self.drag_grab_offset.is_some()
            || self.revealed_until_timeout
            || self.fade_progress > 0.001
    }

    fn needs_reset_when_unscrollable(&self, auto_hide: bool) -> bool {
        let rest_fade = if auto_hide { 0.0 } else { 1.0 };

        self.hovered
            || self.drag_grab_offset.is_some()
            || self.revealed_until_timeout
            || self.hide_task.is_some()
            || self.fade_task.is_some()
            || self.last_sample.is_some()
            || self.last_frame_at.is_some()
            || (self.fade_progress - rest_fade).abs() > 0.001
    }

    fn reset_when_unscrollable(&mut self, auto_hide: bool) {
        self.hovered = false;
        self.drag_grab_offset = None;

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

#[derive(Clone, Copy, Debug, PartialEq)]
struct ThumbMetrics {
    thumb_length: f32,
    scrollable_track: f32,
}

fn compute_thumb_metrics(
    bounds_extent: f32,
    viewport_extent: f32,
    max_scroll: f32,
) -> Option<ThumbMetrics> {
    let track_extent = bounds_extent - TRACK_EDGE_INSET * 2.0;

    if !track_extent.is_finite()
        || track_extent <= 1.0
        || !max_scroll.is_finite()
        || max_scroll <= 0.0
    {
        return None;
    }

    let safe_viewport = if viewport_extent.is_finite() && viewport_extent > 0.0 {
        viewport_extent
    } else {
        track_extent
    };

    let content_extent = safe_viewport + max_scroll;
    let min_thumb = MIN_THUMB_LENGTH.min(track_extent);
    let proportional = (safe_viewport / content_extent) * track_extent;

    let thumb_length = if proportional.is_finite() {
        proportional.clamp(min_thumb, track_extent)
    } else {
        min_thumb
    };

    let scrollable_track = (track_extent - thumb_length).max(0.0);

    Some(ThumbMetrics {
        thumb_length,
        scrollable_track,
    })
}

fn is_user_scroll_delta(prev: ScrollSample, next: ScrollSample) -> bool {
    let delta = next.scroll - prev.scroll;
    let dmax = next.max_scroll - prev.max_scroll;

    // Auto-following streaming tail growth shifts scroll by the exact content growth; do not
    // flash the scrollbar when the user is not actively scrolling.
    let is_tail_growth = prev.following_tail
        && next.following_tail
        && dmax.abs() > 0.5
        && (delta - dmax).abs() <= 1.5;

    if is_tail_growth {
        return false;
    }

    delta.abs() > 0.5 || prev.following_tail != next.following_tail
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
    fn max_scroll(&self, axis: ScrollbarAxis) -> f32 {
        match (self, axis) {
            (Self::Handle(handle), ScrollbarAxis::Vertical) => f32::from(handle.max_offset().y),
            (Self::Handle(handle), ScrollbarAxis::Horizontal) => f32::from(handle.max_offset().x),
            (Self::List(list), ScrollbarAxis::Vertical) => {
                f32::from(list.max_offset_for_scrollbar().y)
            }
            (Self::List(_), ScrollbarAxis::Horizontal) => 0.0,
            (Self::Custom { total, visible, .. }, _) => (*total - *visible).max(0.0),
        }
    }

    fn is_following_tail(&self) -> bool {
        match self {
            Self::Handle(_) => false,
            Self::Custom { following_tail, .. } => *following_tail,
            Self::List(list) => list.is_following_tail(),
        }
    }

    fn current_scroll(&self, axis: ScrollbarAxis, max_scroll: f32) -> f32 {
        match (self, axis) {
            (Self::Handle(handle), ScrollbarAxis::Vertical) => {
                (-f32::from(handle.offset().y)).clamp(0.0, max_scroll)
            }
            (Self::Handle(handle), ScrollbarAxis::Horizontal) => {
                (-f32::from(handle.offset().x)).clamp(0.0, max_scroll)
            }
            (Self::List(list), ScrollbarAxis::Vertical) => {
                if list.is_following_tail() || list.is_scrolled_to_end().unwrap_or(false) {
                    return max_scroll;
                }

                (-f32::from(list.scroll_px_offset_for_scrollbar().y)).clamp(0.0, max_scroll)
            }
            (Self::List(_), ScrollbarAxis::Horizontal) => 0.0,
            (Self::Custom { offset, .. }, _) => offset.clamp(0.0, max_scroll),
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

    fn viewport_extent(&self, axis: ScrollbarAxis, fallback: f32) -> f32 {
        match (self, axis) {
            (Self::Handle(handle), ScrollbarAxis::Vertical) => {
                f32::from(handle.bounds().size.height).max(fallback)
            }
            (Self::Handle(handle), ScrollbarAxis::Horizontal) => {
                f32::from(handle.bounds().size.width).max(fallback)
            }
            (Self::List(list), ScrollbarAxis::Vertical) => {
                f32::from(list.viewport_bounds().size.height).max(fallback)
            }
            (Self::List(list), ScrollbarAxis::Horizontal) => {
                f32::from(list.viewport_bounds().size.width).max(fallback)
            }
            (Self::Custom { visible, .. }, _) => visible.max(1.0),
        }
    }

    fn set_scroll(&self, axis: ScrollbarAxis, scroll: f32, cx: &mut App) {
        match (self, axis) {
            (Self::Handle(handle), ScrollbarAxis::Vertical) => {
                let current_x = handle.offset().x;

                handle.set_offset(point(current_x, px(-scroll)));
            }
            (Self::Handle(handle), ScrollbarAxis::Horizontal) => {
                let current_y = handle.offset().y;

                handle.set_offset(point(px(-scroll), current_y));
            }
            (Self::List(list), ScrollbarAxis::Vertical) => {
                list.set_offset_from_scrollbar(point(px(0.0), px(-scroll)));
            }
            (Self::List(_), ScrollbarAxis::Horizontal) => {}
            (Self::Custom { on_scroll, .. }, _) => {
                on_scroll(scroll, cx);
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

/// Sleek overlay scrollbar (vertical or horizontal) bound to a GPUI `ScrollHandle`, `ListState`,
/// or custom virtual range. Automatically hides when content fits within the viewport and
/// supports track click, thumb drag, custom thumb palette overrides, and optional auto-hide fades.
#[derive(IntoElement)]
pub struct Scrollbar {
    id: Option<ElementId>,
    caller: &'static Location<'static>,
    axis: ScrollbarAxis,
    target: ScrollTarget,
    list_vertical_padding: f32,
    track_hit_width: f32,
    thumb_width: f32,
    thumb_edge_inset: f32,
    auto_hide_delay: Option<Duration>,
    reveal_on_hover: bool,
    thumb_colors: Option<(Hsla, Hsla, Hsla)>,
    scroll_viewport_bounds: Option<Bounds<Pixels>>,
    scroll_notify_view: Option<EntityId>,
    on_overflow_change: Option<OverflowChangeHandler>,
}

impl Scrollbar {
    /// Default inactivity timeout before an auto-hiding scrollbar fades back out.
    pub const DEFAULT_AUTO_HIDE_DELAY: Duration = Duration::from_secs(2);

    fn new(axis: ScrollbarAxis, target: ScrollTarget, caller: &'static Location<'static>) -> Self {
        Self {
            id: None,
            caller,
            axis,
            target,
            list_vertical_padding: 0.0,
            track_hit_width: TRACK_HIT_WIDTH,
            thumb_width: THUMB_WIDTH,
            thumb_edge_inset: THUMB_EDGE_INSET,
            auto_hide_delay: None,
            reveal_on_hover: true,
            thumb_colors: None,
            scroll_viewport_bounds: None,
            scroll_notify_view: None,
            on_overflow_change: None,
        }
    }

    #[track_caller]
    pub fn vertical(handle: ScrollHandle) -> Self {
        Self::new(
            ScrollbarAxis::Vertical,
            ScrollTarget::Handle(handle),
            Location::caller(),
        )
    }

    #[track_caller]
    pub fn horizontal(handle: ScrollHandle) -> Self {
        Self::new(
            ScrollbarAxis::Horizontal,
            ScrollTarget::Handle(handle),
            Location::caller(),
        )
    }

    #[track_caller]
    pub fn for_list(list_state: ListState) -> Self {
        Self::new(
            ScrollbarAxis::Vertical,
            ScrollTarget::List(list_state),
            Location::caller(),
        )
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
        Self::new(
            ScrollbarAxis::Vertical,
            ScrollTarget::Custom {
                total,
                visible,
                offset,
                following_tail: false,
                on_scroll: Rc::new(on_scroll),
            },
            Location::caller(),
        )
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

    /// Uses an ultra-slim thumb and compact hit track suited for narrow strips such as tab bars.
    pub fn thin(mut self) -> Self {
        self.track_hit_width = THIN_TRACK_HIT_WIDTH;
        self.thumb_width = THIN_THUMB_WIDTH;
        self.thumb_edge_inset = THIN_THUMB_EDGE_INSET;

        self
    }

    /// Overrides the distance between the thumb and the outer track edge (clamped within the hit track).
    pub fn thumb_edge_inset(mut self, inset: Pixels) -> Self {
        let max_inset = (self.track_hit_width - self.thumb_width).max(0.0);

        self.thumb_edge_inset = f32::from(inset).clamp(0.0, max_inset);

        self
    }

    /// Keeps the scrollbar hidden while idle, fading in on scroll or track hover and fading back
    /// out after `delay` of inactivity.
    pub fn auto_hide(mut self, delay: Duration) -> Self {
        self.auto_hide_delay = Some(delay);

        self
    }

    /// Controls whether hovering the hidden track reveals an `auto_hide` scrollbar.
    ///
    /// When `false`, only scrolling reveals the thumb; hovering and dragging remain active while
    /// the thumb is already visible or fading out.
    pub fn reveal_on_hover(mut self, reveal: bool) -> Self {
        self.reveal_on_hover = reveal;

        self
    }

    /// Notifies `view_id` whenever track clicks or thumb drags mutate the target scroll offset,
    /// allowing the scrollbar itself to live in an isolated sibling `PaneSlot` view.
    pub fn notify_scroll_target(mut self, view_id: EntityId) -> Self {
        self.scroll_notify_view = Some(view_id);

        self
    }

    /// Invoked during paint with `(is_overflowing, current_view_id, cx)` so host containers
    /// can reserve track padding only when content overflows without polling.
    pub(crate) fn on_overflow_change(
        mut self,
        handler: impl Fn(bool, EntityId, &mut App) + 'static,
    ) -> Self {
        self.on_overflow_change = Some(Box::new(handler));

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
        let reveal_on_hover = self.reveal_on_hover;
        let track_hit_width = self.track_hit_width;
        let thumb_width = self.thumb_width;
        let thumb_edge_inset = self.thumb_edge_inset;
        let scroll_viewport_override = self.scroll_viewport_bounds;
        let scroll_notify_view = self.scroll_notify_view;
        let on_overflow_change = self.on_overflow_change;
        let axis = self.axis;

        let state_id = self.id.unwrap_or(ElementId::CodeLocation(*self.caller));

        let state = window.use_keyed_state(state_id, cx, |_, _| {
            ScrollbarState::new(auto_hide_delay.is_some())
        });

        let target = self.target;
        let list_vertical_padding = self.list_vertical_padding;

        let track = canvas(
            |bounds, window, _cx| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |bounds, hitbox, window, cx| {
                let current_view = window.current_view();
                let base_max_scroll = target.max_scroll(axis);
                let is_overflowing = base_max_scroll.is_finite() && base_max_scroll > 0.5;

                if let Some(handler) = &on_overflow_change {
                    handler(is_overflowing, current_view, cx);
                }

                if !is_overflowing {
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

                let max_scroll = match (&target, axis) {
                    (ScrollTarget::List(_), ScrollbarAxis::Vertical) => {
                        base_max_scroll + list_vertical_padding
                    }
                    _ => base_max_scroll,
                };

                let bounds_extent_f32 = f32::from(axis.bounds_extent(bounds));
                let track_extent_fallback = (bounds_extent_f32 - TRACK_EDGE_INSET * 2.0).max(1.0);
                let viewport_extent = target.viewport_extent(axis, track_extent_fallback);

                let Some(ThumbMetrics {
                    thumb_length: thumb_length_f32,
                    scrollable_track,
                }) = compute_thumb_metrics(bounds_extent_f32, viewport_extent, max_scroll)
                else {
                    return;
                };

                let track_start = axis.bounds_start(bounds) + px(TRACK_EDGE_INSET);
                let current_scroll = target.current_scroll(axis, max_scroll);
                let scroll_ratio = (current_scroll / max_scroll).clamp(0.0, 1.0);
                let thumb_pos = track_start + px(scrollable_track * scroll_ratio);

                let thumb_bounds = match axis {
                    ScrollbarAxis::Vertical => Bounds::new(
                        point(
                            bounds.right() - px(thumb_edge_inset + thumb_width),
                            thumb_pos,
                        ),
                        size(px(thumb_width), px(thumb_length_f32)),
                    ),
                    ScrollbarAxis::Horizontal => Bounds::new(
                        point(
                            thumb_pos,
                            bounds.bottom() - px(thumb_edge_inset + thumb_width),
                        ),
                        size(px(thumb_length_f32), px(thumb_width)),
                    ),
                };

                let (is_dragging, is_hovered, opacity) = if let Some(delay) = auto_hide_delay {
                    let now = cx.background_executor().now();
                    let reduce_motion = cx.reduce_motion();

                    let sample = ScrollSample {
                        scroll: current_scroll,
                        max_scroll,
                        following_tail: target.is_following_tail(),
                    };

                    state.update(cx, |s, cx| {
                        if let Some(prev) = s.last_sample
                            && is_user_scroll_delta(prev, sample)
                            && !s.hovered
                            && s.drag_grab_offset.is_none()
                        {
                            s.schedule_auto_hide(delay, current_view, cx);
                        }

                        s.last_sample = Some(sample);

                        let is_dragging = s.drag_grab_offset.is_some();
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
                        s.drag_grab_offset.is_some(),
                        s.hovered || hitbox.is_hovered(window),
                        1.0,
                    )
                };

                if reveal_on_hover || opacity > 0.001 || is_dragging || is_hovered {
                    window.set_cursor_style(CursorStyle::Arrow, &hitbox);
                }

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
                        Corners::all(px(thumb_width * 0.5)),
                        thumb_color,
                        Edges::default(),
                        Hsla::transparent_black(),
                        BorderStyle::default(),
                    ));
                }

                let scroll_to_thumb_start = {
                    let target = target.clone();

                    move |desired_thumb_start: f32, offset_axis: f32, cx: &mut App| -> bool {
                        if scrollable_track <= 0.0 {
                            return false;
                        }

                        let rel = (desired_thumb_start - (f32::from(track_start) + offset_axis))
                            .clamp(0.0, scrollable_track);

                        let ratio = rel / scrollable_track;
                        let next_scroll = ratio * max_scroll;
                        let prev_scroll = target.current_scroll(axis, max_scroll);

                        if (next_scroll - prev_scroll).abs() <= 0.01 {
                            return false;
                        }

                        target.set_scroll(axis, next_scroll, cx);

                        cx.notify(current_view);

                        if let Some(target_view) = scroll_notify_view
                            && target_view != current_view
                        {
                            cx.notify(target_view);
                        }

                        true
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
                                if s.hovered || s.drag_grab_offset.is_some() {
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
                let scroll_down = scroll_to_thumb_start.clone();
                let hitbox_down = hitbox.clone();

                window.on_mouse_event_with_offset(
                    move |event: &MouseDownEvent, offset, phase, window, cx| {
                        if phase != DispatchPhase::Bubble
                            || event.button != MouseButton::Left
                            || !hitbox_down.is_hovered(window)
                            || (!reveal_on_hover && !state_down.read(cx).is_visible())
                        {
                            return;
                        }

                        window.prevent_default();
                        cx.stop_propagation();

                        target_down.drag_started();

                        let offset_axis = axis.point_coord(offset);
                        let event_pos = axis.point_coord(event.position);
                        let translated_start = axis.bounds_start(thumb_bounds) + offset_axis;
                        let translated_end = axis.bounds_end(thumb_bounds) + offset_axis;

                        if event_pos >= translated_start && event_pos <= translated_end {
                            let grab = event_pos - translated_start;

                            state_down.update(cx, |s, _| {
                                s.hovered = true;

                                s.cancel_auto_hide();

                                s.drag_grab_offset = Some(grab);
                            });

                            cx.notify(current_view);
                        } else {
                            let centered_start = f32::from(event_pos) - thumb_length_f32 * 0.5;

                            state_down.update(cx, |s, _| {
                                s.hovered = true;

                                s.cancel_auto_hide();

                                s.drag_grab_offset = Some(px(thumb_length_f32 * 0.5));
                            });

                            if !scroll_down(centered_start, f32::from(offset_axis), cx) {
                                cx.notify(current_view);
                            }
                        }
                    },
                );

                let state_move = state.clone();
                let scroll_move = scroll_to_thumb_start;
                let hitbox_move = hitbox.clone();

                window.on_mouse_event_with_offset(
                    move |event: &MouseMoveEvent, offset, phase, window, cx| {
                        if phase != DispatchPhase::Bubble {
                            return;
                        }

                        let grab = state_move.read(cx).drag_grab_offset;

                        if let Some(grab_offset) = grab {
                            let event_pos = axis.point_coord(event.position);
                            let offset_axis = axis.point_coord(offset);
                            let desired_start = f32::from(event_pos - grab_offset);

                            scroll_move(desired_start, f32::from(offset_axis), cx);

                            return;
                        }

                        let over = hitbox_move.is_hovered(window);

                        let (was_hovered, is_visible) = {
                            let s = state_move.read(cx);

                            (s.hovered, s.is_visible())
                        };

                        let next_hovered = over && (reveal_on_hover || is_visible);

                        if was_hovered != next_hovered {
                            state_move.update(cx, |s, cx| {
                                s.hovered = next_hovered;

                                if let Some(delay) = auto_hide_delay {
                                    if next_hovered {
                                        s.cancel_auto_hide();
                                    } else if s.fade_progress > 0.001 || s.revealed_until_timeout {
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
                                && s.drag_grab_offset.is_none()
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
                            && state_up.read(cx).drag_grab_offset.is_some()
                        {
                            target_up.drag_ended();

                            let over = hitbox_up.is_hovered(window);

                            state_up.update(cx, |s, cx| {
                                s.drag_grab_offset = None;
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
        );

        match axis {
            ScrollbarAxis::Vertical => track
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .w(px(track_hit_width)),
            ScrollbarAxis::Horizontal => track
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(track_hit_width)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MIN_THUMB_LENGTH, ScrollSample, TRACK_EDGE_INSET, compute_thumb_metrics,
        is_user_scroll_delta,
    };

    #[test]
    fn compute_thumb_metrics_skips_degenerate_or_zero_track_bounds() {
        assert_eq!(compute_thumb_metrics(0.0, 100.0, 200.0), None);
        assert_eq!(
            compute_thumb_metrics(TRACK_EDGE_INSET * 2.0, 100.0, 200.0),
            None
        );
        assert_eq!(
            compute_thumb_metrics(TRACK_EDGE_INSET * 2.0 + 1.0, 100.0, 200.0),
            None
        );
        assert_eq!(compute_thumb_metrics(f32::NAN, 100.0, 200.0), None);
        assert_eq!(compute_thumb_metrics(300.0, 100.0, f32::INFINITY), None);
        assert_eq!(compute_thumb_metrics(300.0, 100.0, 0.0), None);
    }

    #[test]
    fn compute_thumb_metrics_clamps_narrow_track_below_min_thumb_without_panicking() {
        // Track extent = 20 - 8 = 12 < MIN_THUMB_LENGTH (28). Must clamp safely to track extent.
        let metrics = compute_thumb_metrics(20.0, 20.0, 500.0).expect("narrow track metrics");

        assert_eq!(metrics.thumb_length, 12.0);
        assert_eq!(metrics.scrollable_track, 0.0);
    }

    #[test]
    fn compute_thumb_metrics_respects_min_thumb_and_proportional_sizing() {
        let tiny_ratio = compute_thumb_metrics(408.0, 400.0, 100_000.0).expect("min thumb");

        assert_eq!(tiny_ratio.thumb_length, MIN_THUMB_LENGTH);
        assert_eq!(tiny_ratio.scrollable_track, 400.0 - MIN_THUMB_LENGTH);

        let half = compute_thumb_metrics(208.0, 200.0, 200.0).expect("half ratio");

        assert!((half.thumb_length - 100.0).abs() < 0.01);
        assert!((half.scrollable_track - 100.0).abs() < 0.01);
    }

    #[test]
    fn streaming_tail_growth_does_not_count_as_user_scroll() {
        let prev = ScrollSample {
            scroll: 400.0,
            max_scroll: 400.0,
            following_tail: true,
        };

        let next = ScrollSample {
            scroll: 448.0,
            max_scroll: 448.0,
            following_tail: true,
        };

        assert!(!is_user_scroll_delta(prev, next));
    }

    #[test]
    fn scrolling_away_from_tail_or_moving_offset_counts_as_user_scroll() {
        let at_tail = ScrollSample {
            scroll: 400.0,
            max_scroll: 400.0,
            following_tail: true,
        };

        let scrolled_up = ScrollSample {
            scroll: 320.0,
            max_scroll: 400.0,
            following_tail: false,
        };

        assert!(is_user_scroll_delta(at_tail, scrolled_up));

        let scrolled_more = ScrollSample {
            scroll: 260.0,
            max_scroll: 400.0,
            following_tail: false,
        };

        assert!(is_user_scroll_delta(scrolled_up, scrolled_more));
    }
}
