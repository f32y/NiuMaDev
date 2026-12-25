//! Shared hover-triggered popover controller and surface chrome for isolated leaf triggers.
//!
//! Owns painted-bounds probing, optional open/close hover delays, and `AnimatedPresence`
//! mounting so hover popovers (quota, token usage, context usage) never duplicate timers or
//! anchored overlay transitions while keeping each leaf entity's redraw isolation intact.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Anchor, AnyElement, Bounds, Context, Div, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, Stateful, Styled, Task, anchored, canvas, deferred, div, point,
    px,
};

use crate::overlay_host::OVERLAY_PRIORITY_POPOVER;
use crate::overlay_transition::{AnimatedPresence, OverlayMotion, overlay_surface_transition};
use crate::popover_menu::{popover_motion_params, popover_surface_div};
use crate::theme::Theme;

/// Copyable mount snapshot produced by `HoverPopoverController::mount_state` so callers can
/// build popover content with `&mut self` before wrapping it in an anchored overlay.
#[derive(Clone, Copy, Debug)]
pub struct HoverPopoverMount {
    bounds: Bounds<Pixels>,
    is_open: bool,
    open_epoch: u64,
}

impl HoverPopoverMount {
    /// Renders an anchored, deferred popover overlay preserving enter/exit transitions.
    pub fn render_anchored(
        self,
        anim_id: &'static str,
        attach: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
        viewport_margin: Pixels,
        content: AnyElement,
    ) -> AnyElement {
        let (pivot, anim_offset_y) = popover_motion_params(anchor);

        let animated = overlay_surface_transition(
            (anim_id, self.open_epoch as usize),
            self.is_open,
            OverlayMotion::popover(pivot, anim_offset_y),
            content,
        );

        deferred(
            anchored()
                .attach(self.bounds, attach)
                .anchor(anchor)
                .offset(offset)
                .snap_to_window_with_margin(viewport_margin)
                .child(animated),
        )
        .with_priority(OVERLAY_PRIORITY_POPOVER)
        .into_any_element()
    }

    /// Convenience helper anchoring the popover above-right of a bottom toolbar/footer trigger.
    pub fn render_above_right(
        self,
        anim_id: &'static str,
        viewport_margin: Pixels,
        content: AnyElement,
    ) -> AnyElement {
        self.render_anchored(
            anim_id,
            Anchor::TopRight,
            Anchor::BottomRight,
            point(px(0.0), px(-8.0)),
            viewport_margin,
            content,
        )
    }
}

/// Reusable hover-triggered popover state machine embedded inside a leaf GPUI view.
pub struct HoverPopoverController {
    trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    presence: AnimatedPresence<Bounds<Pixels>>,
    open_delay: Duration,
    close_delay: Duration,
    open_task: Option<Task<()>>,
    close_task: Option<Task<()>>,
}

impl HoverPopoverController {
    pub fn new(open_delay: Duration, close_delay: Duration) -> Self {
        Self {
            trigger_bounds: Rc::new(Cell::new(None)),
            presence: AnimatedPresence::closed(),
            open_delay,
            close_delay,
            open_task: None,
            close_task: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.presence.is_open()
    }

    pub fn is_mounted(&self) -> bool {
        self.presence.is_mounted()
    }

    pub fn set_trigger_bounds(&self, bounds: Bounds<Pixels>) {
        self.trigger_bounds.set(Some(bounds));
    }

    /// Returns a zero-layout overlay probe capturing the trigger element's painted window bounds.
    pub fn bounds_probe(&self) -> AnyElement {
        let bounds_cell = Rc::clone(&self.trigger_bounds);

        canvas(
            move |bounds, _window, _cx| {
                bounds_cell.set(Some(bounds));
            },
            |_bounds, _state, _window, _cx| {},
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    pub fn cancel_open_timer(&mut self) {
        self.open_task = None;
    }

    pub fn cancel_close_timer(&mut self) {
        self.close_task = None;
    }

    pub fn cancel_timers(&mut self) {
        self.open_task = None;
        self.close_task = None;
    }

    /// Opens the popover immediately at the latest probed trigger bounds.
    /// Returns `true` when transitioning from closed to open.
    pub fn open_now<V: 'static>(&mut self, cx: &mut Context<V>) -> bool {
        self.cancel_timers();

        let Some(bounds) = self.trigger_bounds.get() else {
            return false;
        };

        if !self.presence.is_open() {
            self.presence.open(bounds, cx);
            cx.notify();
            return true;
        }

        false
    }

    /// Opens immediately when `open_delay` is zero, or schedules a delayed open otherwise.
    /// Returns `true` if the popover opened synchronously.
    pub fn schedule_open<V: 'static>(
        &mut self,
        project: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) -> bool {
        self.cancel_close_timer();

        if self.open_delay.is_zero() {
            return self.open_now(cx);
        }

        if self.presence.is_open() || self.open_task.is_some() {
            return false;
        }

        let delay = self.open_delay;

        self.open_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |view, cx| {
                let ctrl = project(view);
                ctrl.open_task = None;
                ctrl.open_now(cx);
            });
        }));

        false
    }

    /// Cancels any pending open and schedules a delayed animated close.
    pub fn schedule_close<V: 'static>(
        &mut self,
        project: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        self.cancel_timers();

        if !self.presence.is_open() {
            return;
        }

        let delay = self.close_delay;

        self.close_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |view, cx| {
                let ctrl = project(view);
                ctrl.close_task = None;
                ctrl.close(project, cx);
            });
        }));
    }

    /// Starts the animated exit transition if currently open.
    pub fn close<V: 'static>(&mut self, project: fn(&mut V) -> &mut Self, cx: &mut Context<V>) {
        self.cancel_timers();

        if self.presence.is_open() {
            self.presence.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                move |view| &mut project(view).presence,
                cx,
            );
        }
    }

    /// Unmounts the popover immediately without running an exit transition.
    pub fn close_immediately<V: 'static>(&mut self, cx: &mut Context<V>) {
        self.cancel_timers();
        self.presence.close_immediately(cx);
    }

    /// Handles trigger hover changes; returns `true` when entering caused an immediate open.
    pub fn on_trigger_hover<V: 'static>(
        &mut self,
        hovered: bool,
        project: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) -> bool {
        if hovered {
            self.schedule_open(project, cx)
        } else {
            self.schedule_close(project, cx);
            false
        }
    }

    /// Keeps the popover alive while hovered and schedules close once the pointer leaves.
    pub fn on_popover_hover<V: 'static>(
        &mut self,
        hovered: bool,
        project: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        if hovered {
            self.cancel_close_timer();
        } else {
            self.schedule_close(project, cx);
        }
    }

    /// Returns a `Copy` mount snapshot when the popover is mounted (open or exiting).
    pub fn mount_state(&self) -> Option<HoverPopoverMount> {
        let (&bounds, is_open) = self.presence.current()?;

        Some(HoverPopoverMount {
            bounds,
            is_open,
            open_epoch: self.presence.open_epoch(),
        })
    }

    /// Renders an anchored, deferred popover overlay when mounted, preserving exit transitions.
    pub fn render_anchored(
        &self,
        anim_id: &'static str,
        attach: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
        viewport_margin: Pixels,
        content: impl FnOnce() -> AnyElement,
    ) -> Option<AnyElement> {
        self.mount_state().map(|mount| {
            mount.render_anchored(anim_id, attach, anchor, offset, viewport_margin, content())
        })
    }

    /// Convenience helper anchoring the popover above-right of a bottom toolbar/footer trigger.
    pub fn render_above_right(
        &self,
        anim_id: &'static str,
        viewport_margin: Pixels,
        content: impl FnOnce() -> AnyElement,
    ) -> Option<AnyElement> {
        self.mount_state()
            .map(|mount| mount.render_above_right(anim_id, viewport_margin, content()))
    }
}

/// Standard rounded popover card surface with debug selector, occlusion, and click capture.
pub fn hover_popover_card(id: &'static str, theme: &Theme, width: Pixels) -> Stateful<Div> {
    popover_surface_div(theme)
        .id(id)
        .debug_selector(move || id.to_string())
        .flex()
        .flex_col()
        .w(width)
        .overflow_hidden()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        })
}

/// Flex trigger wrapper pairing `trigger` with an optional anchored hover popover overlay.
pub fn wrap_hover_popover(trigger: impl IntoElement, popover: Option<AnyElement>) -> Div {
    let mut container = div().flex().items_center().flex_shrink_0().child(trigger);

    if let Some(overlay) = popover {
        container = container.child(overlay);
    }

    container
}
