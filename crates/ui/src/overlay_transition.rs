//! Unified Scale + Fade enter/exit transitions and mount lifecycle for dialogs and popovers.

use std::panic::Location;
use std::time::Duration;

use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, Bounds, Context, Element, ElementId,
    GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, Pixels, Point,
    SpringAnimation, SpringConfig, Styled, Window, point, px,
};

/// Physical motion curve and transform targets for overlay entrance and exit transitions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayMotion {
    pub enter_spring: SpringConfig,
    pub exit_spring: SpringConfig,
    pub scale_enter: f32,
    pub scale_exit: f32,
    pub offset_enter: Point<Pixels>,
    pub offset_exit: Point<Pixels>,
    pub pivot: Point<f32>,
    pub exit_duration: Duration,
}

impl OverlayMotion {
    pub const DIALOG_EXIT_DURATION: Duration = Duration::from_millis(125);

    pub const POPOVER_EXIT_DURATION: Duration = Duration::from_millis(105);

    pub const TOAST_EXIT_DURATION: Duration = Duration::from_millis(105);

    /// Centered modal dialog Scale + Fade motion (`0.955 -> 1.0` enter, `1.0 -> 0.97` exit).
    pub const fn dialog() -> Self {
        Self {
            enter_spring: SpringConfig::new(820.0, 56.0, 1.0),
            exit_spring: SpringConfig::new(1150.0, 68.0, 1.0),
            scale_enter: 0.955,
            scale_exit: 0.97,
            offset_enter: Point {
                x: px(0.0),
                y: px(8.0),
            },
            offset_exit: Point {
                x: px(0.0),
                y: px(5.0),
            },
            pivot: Point { x: 0.5, y: 0.5 },
            exit_duration: Self::DIALOG_EXIT_DURATION,
        }
    }

    /// Anchored menu/dropdown Scale + Fade motion expanding from `pivot`.
    pub fn popover(pivot: Point<f32>, offset_y: Pixels) -> Self {
        Self {
            enter_spring: SpringConfig::new(980.0, 62.0, 1.0),
            exit_spring: SpringConfig::new(1250.0, 71.0, 1.0),
            scale_enter: 0.965,
            scale_exit: 0.975,
            offset_enter: Point {
                x: px(0.0),
                y: offset_y,
            },
            offset_exit: Point {
                x: px(0.0),
                y: px(offset_y.as_f32() * 0.6),
            },
            pivot,
            exit_duration: Self::POPOVER_EXIT_DURATION,
        }
    }

    /// Corner toast notification Scale + Fade motion anchored at bottom-right.
    pub const fn toast() -> Self {
        Self {
            enter_spring: SpringConfig::new(900.0, 58.0, 1.0),
            exit_spring: SpringConfig::new(1200.0, 70.0, 1.0),
            scale_enter: 0.96,
            scale_exit: 0.97,
            offset_enter: Point {
                x: px(0.0),
                y: px(10.0),
            },
            offset_exit: Point {
                x: px(0.0),
                y: px(6.0),
            },
            pivot: Point { x: 1.0, y: 1.0 },
            exit_duration: Self::TOAST_EXIT_DURATION,
        }
    }
}

/// Keeps an overlay payload mounted while its exit transition plays, then unmounts automatically.
#[derive(Clone, Debug)]
pub struct AnimatedPresence<T> {
    value: Option<T>,
    open: bool,
    generation: u64,
    open_epoch: u64,
}

impl<T: 'static> Default for AnimatedPresence<T> {
    fn default() -> Self {
        Self::closed()
    }
}

impl<T: 'static> AnimatedPresence<T> {
    pub const fn closed() -> Self {
        Self {
            value: None,
            open: false,
            generation: 0,
            open_epoch: 0,
        }
    }

    /// Monotonic counter incremented only on `open`, preserving element identity during exit
    /// animations while letting target switches or re-opens play a fresh enter transition.
    pub const fn open_epoch(&self) -> u64 {
        self.open_epoch
    }

    /// Returns whether the overlay is logically open (becomes `false` immediately on close).
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Returns whether the overlay still needs to be rendered (open or playing exit transition).
    pub const fn is_mounted(&self) -> bool {
        self.value.is_some()
    }

    /// Returns the mounted payload alongside whether it is logically open (`false` while exiting).
    pub fn current(&self) -> Option<(&T, bool)> {
        self.value.as_ref().map(|value| (value, self.open))
    }

    /// Opens or updates the overlay, cancelling any pending exit timer.
    pub fn open<E: 'static>(&mut self, value: T, cx: &mut Context<E>) {
        self.value = Some(value);
        self.open = true;
        self.generation = self.generation.wrapping_add(1);
        self.open_epoch = self.open_epoch.wrapping_add(1);

        cx.notify();
    }

    /// Transitions the overlay to closed, unmounting immediately when `reduce_motion` is active
    /// or after `duration` once the exit animation finishes.
    pub fn close<E: 'static>(
        &mut self,
        duration: Duration,
        accessor: fn(&mut E) -> &mut Self,
        cx: &mut Context<E>,
    ) {
        if !self.open {
            return;
        }

        self.open = false;
        self.generation = self.generation.wrapping_add(1);

        if cx.reduce_motion() || duration.is_zero() {
            self.value = None;

            cx.notify();

            return;
        }

        let expected_generation = self.generation;

        cx.notify();

        cx.spawn(async move |entity, cx| {
            cx.background_executor().timer(duration).await;

            let _ = entity.update(cx, |this, cx| {
                let slot = accessor(this);

                if slot.generation == expected_generation && !slot.open {
                    slot.value = None;

                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Clears the overlay immediately without running an exit timer.
    pub fn close_immediately<E: 'static>(&mut self, cx: &mut Context<E>) {
        let changed = self.open || self.value.is_some();

        self.value = None;
        self.open = false;
        self.generation = self.generation.wrapping_add(1);

        if changed {
            cx.notify();
        }
    }
}

/// Paint-time transform wrapper applying uniform scale, offset, and opacity without layout reflow.
pub struct TransformSurface {
    child: Option<AnyElement>,
    scale: f32,
    pivot: Point<f32>,
    offset: Point<Pixels>,
    opacity: f32,
}

impl TransformSurface {
    pub fn new(child: impl IntoElement) -> Self {
        Self {
            child: Some(child.into_any_element()),
            scale: 1.0,
            pivot: point(0.5, 0.5),
            offset: point(px(0.0), px(0.0)),
            opacity: 1.0,
        }
    }

    pub fn scale(mut self, scale: f32) -> Self {
        self.scale = scale;

        self
    }

    pub fn pivot(mut self, pivot: Point<f32>) -> Self {
        self.pivot = pivot;

        self
    }

    pub fn offset(mut self, offset: Point<Pixels>) -> Self {
        self.offset = offset;

        self
    }

    pub fn opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;

        self
    }
}

impl Element for TransformSurface {
    type RequestLayoutState = ();

    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let layout_id = self
            .child
            .as_mut()
            .expect("TransformSurface child should exist during layout")
            .request_layout(window, cx);

        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if let Some(child) = self.child.as_mut() {
            child.prepaint(window, cx);
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(mut child) = self.child.take() else {
            return;
        };

        let opacity = self.opacity.clamp(0.0, 1.0);

        let is_identity = (self.scale - 1.0).abs() <= 1e-4
            && f32::from(self.offset.x).abs() <= 1e-3
            && f32::from(self.offset.y).abs() <= 1e-3
            && opacity >= 0.9999;

        if is_identity {
            child.paint(window, cx);

            return;
        }

        let pivot = point(
            bounds.origin.x + bounds.size.width * self.pivot.x,
            bounds.origin.y + bounds.size.height * self.pivot.y,
        );

        window.with_paint_transform(self.scale, pivot, self.offset, Some(opacity), |window| {
            child.paint(window, cx);
        });
    }
}

/// Wraps an overlay card or popover in a spring-driven Scale + Fade enter/exit transition.
pub fn overlay_surface_transition(
    id: impl Into<ElementId>,
    open: bool,
    motion: OverlayMotion,
    child: impl IntoElement,
) -> impl IntoElement {
    let spring = if open {
        motion.enter_spring
    } else {
        motion.exit_spring
    };

    let target = if open { 1.0_f32 } else { 0.0_f32 };

    TransformSurface::new(child)
        .pivot(motion.pivot)
        .with_spring(
            id,
            SpringAnimation::new(spring)
                .to(AnimationPhase(target))
                .from(AnimationPhase(0.0))
                .with_epsilon(0.004),
            move |surface, phase: AnimationPhase| {
                let progress = phase.0.clamp(0.0, 1.0);

                let start_scale = if open {
                    motion.scale_enter
                } else {
                    motion.scale_exit
                };

                let start_offset = if open {
                    motion.offset_enter
                } else {
                    motion.offset_exit
                };

                let scale = start_scale + (1.0 - start_scale) * progress;

                let offset = point(
                    start_offset.x * (1.0 - progress),
                    start_offset.y * (1.0 - progress),
                );

                // Reach full surface opacity ahead of the spring scale tail on enter so cards
                // become crisp immediately while the subtle scale settle finishes smoothly.
                let opacity = if open {
                    let t = (progress / 0.55).clamp(0.0, 1.0);

                    1.0 - (1.0 - t) * (1.0 - t)
                } else {
                    progress
                };

                surface.scale(scale).offset(offset).opacity(opacity)
            },
        )
}

/// Wraps a modal backdrop element so its dim background fades smoothly in and out.
pub fn overlay_backdrop_transition<E: Styled + IntoElement + 'static>(
    id: impl Into<ElementId>,
    open: bool,
    backdrop_color: Hsla,
    backdrop: E,
) -> impl IntoElement {
    let motion = OverlayMotion::dialog();

    let spring = if open {
        motion.enter_spring
    } else {
        motion.exit_spring
    };

    let target = if open { 1.0_f32 } else { 0.0_f32 };

    backdrop.with_spring(
        id,
        SpringAnimation::new(spring)
            .to(AnimationPhase(target))
            .from(AnimationPhase(0.0))
            .with_epsilon(0.005),
        move |element, phase: AnimationPhase| {
            let progress = phase.0.clamp(0.0, 1.0);

            element.bg(backdrop_color.opacity(progress))
        },
    )
}
