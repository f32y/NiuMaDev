//! Unified Scale + Fade enter/exit transitions and mount lifecycle for dialogs and popovers.

use std::panic::Location;
use std::time::Duration;

use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, Bounds, Context, Element, ElementId,
    GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, Pixels, Point,
    SpringAnimation, SpringConfig, Styled, Window, point, px,
};

const fn pt(x: f32, y: f32) -> Point<Pixels> {
    Point { x: px(x), y: px(y) }
}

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
}

impl OverlayMotion {
    pub const DIALOG_EXIT_DURATION: Duration = Duration::from_millis(125);

    pub const POPOVER_EXIT_DURATION: Duration = Duration::from_millis(105);

    pub const TOAST_EXIT_DURATION: Duration = Duration::from_millis(105);

    const fn build(
        e: (f32, f32),
        x: (f32, f32),
        s: (f32, f32),
        oy: (f32, f32),
        pivot: Point<f32>,
    ) -> Self {
        Self {
            enter_spring: SpringConfig::new(e.0, e.1, 1.0),
            exit_spring: SpringConfig::new(x.0, x.1, 1.0),
            scale_enter: s.0,
            scale_exit: s.1,
            offset_enter: pt(0.0, oy.0),
            offset_exit: pt(0.0, oy.1),
            pivot,
        }
    }

    /// Centered modal dialog Scale + Fade motion (`0.955 -> 1.0` enter, `1.0 -> 0.97` exit).
    pub const fn dialog() -> Self {
        Self::build(
            (820., 56.),
            (1150., 68.),
            (0.955, 0.97),
            (8., 5.),
            Point { x: 0.5, y: 0.5 },
        )
    }

    /// Anchored menu/dropdown Scale + Fade motion expanding from `pivot`.
    pub fn popover(pivot: Point<f32>, offset_y: Pixels) -> Self {
        let y = offset_y.as_f32();

        Self::build(
            (980., 62.),
            (1250., 71.),
            (0.965, 0.975),
            (y, y * 0.6),
            pivot,
        )
    }

    /// Corner toast notification Scale + Fade motion anchored at top-right.
    pub const fn toast() -> Self {
        Self::build(
            (900., 58.),
            (1200., 70.),
            (0.96, 0.97),
            (-10., -6.),
            Point { x: 1.0, y: 0.0 },
        )
    }

    fn spring_animation(self, open: bool, epsilon: f32) -> SpringAnimation<AnimationPhase> {
        let spring = if open {
            self.enter_spring
        } else {
            self.exit_spring
        };

        SpringAnimation::new(spring)
            .to(AnimationPhase(if open { 1.0 } else { 0.0 }))
            .from(AnimationPhase(0.0))
            .with_epsilon(epsilon)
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

    pub const fn opened(value: T) -> Self {
        Self {
            value: Some(value),
            open: true,
            generation: 1,
            open_epoch: 1,
        }
    }

    pub const fn open_epoch(&self) -> u64 {
        self.open_epoch
    }

    pub const fn is_open(&self) -> bool {
        self.open
    }

    pub const fn is_mounted(&self) -> bool {
        self.value.is_some()
    }

    pub fn current(&self) -> Option<(&T, bool)> {
        self.value.as_ref().map(|v| (v, self.open))
    }

    pub fn open<E: 'static>(&mut self, value: T, cx: &mut Context<E>) {
        self.value = Some(value);
        self.open = true;
        self.generation = self.generation.wrapping_add(1);
        self.open_epoch = self.open_epoch.wrapping_add(1);
        cx.notify();
    }

    pub fn close<E: 'static>(
        &mut self,
        duration: Duration,
        accessor: impl FnOnce(&mut E) -> &mut Self + 'static,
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

        let expected = self.generation;
        cx.notify();

        cx.spawn(async move |entity, cx| {
            cx.background_executor().timer(duration).await;

            let _ = entity.update(cx, |this, cx| {
                let slot = accessor(this);

                if slot.generation == expected && !slot.open {
                    slot.value = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn close_popover_self(&mut self, cx: &mut Context<Self>) {
        self.close(OverlayMotion::POPOVER_EXIT_DURATION, |this| this, cx);
    }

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

    define_setters!(@val
        scale(f32) => scale;
        pivot(Point<f32>) => pivot;
        offset(Point<Pixels>) => offset;
        opacity(f32) => opacity;
    );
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
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let child = self.child.as_mut().expect("TransformSurface child missing");
        (child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(child) = self.child.as_mut() {
            child.prepaint(window, cx);
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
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

        window.with_paint_transform(self.scale, pivot, self.offset, Some(opacity), |w| {
            child.paint(w, cx);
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
    let (start_scale, start_offset) = if open {
        (motion.scale_enter, motion.offset_enter)
    } else {
        (motion.scale_exit, motion.offset_exit)
    };

    TransformSurface::new(child)
        .pivot(motion.pivot)
        .with_spring(
            id,
            motion.spring_animation(open, 0.004),
            move |surface, phase: AnimationPhase| {
                let p = phase.0.clamp(0.0, 1.0);
                let scale = start_scale + (1.0 - start_scale) * p;
                let offset = point(start_offset.x * (1.0 - p), start_offset.y * (1.0 - p));

                let opacity = if open {
                    let t = (p / 0.55).clamp(0.0, 1.0);
                    1.0 - (1.0 - t) * (1.0 - t)
                } else {
                    p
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
    backdrop.with_spring(
        id,
        OverlayMotion::dialog().spring_animation(open, 0.005),
        move |el, phase: AnimationPhase| el.bg(backdrop_color.opacity(phase.0.clamp(0.0, 1.0))),
    )
}
