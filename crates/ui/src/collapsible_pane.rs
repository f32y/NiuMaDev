//! Animated collapsible layout pane with drawer-style edge sliding, fixed-size inner
//! layout (zero internal reflow), lazy unmount below settling threshold, and seamless
//! optional [`ResizableSplit`] integration.

#[cfg(test)]
#[path = "collapsible_pane/tests.rs"]
mod tests;

use gpui::{
    AnimationExt, AnyElement, App, ElementId, Entity, InteractiveElement, IntoElement,
    ParentElement, Pixels, Render, RenderOnce, SharedString, SpringAnimation, SpringConfig,
    SpringPlayback, Styled, Window, div, px,
};

use crate::pane_slot::PaneSlot;
use crate::resizable_split::{ResizableSplit, SplitAxis, SplitDirection};
use crate::styled_ext::Disableable;

type ContentBuilder = Box<dyn FnOnce(Pixels) -> AnyElement + 'static>;

/// Critically damped physical spring presets shared by collapsible layout panes.
pub struct CollapsiblePaneMotion;

impl CollapsiblePaneMotion {
    /// Default critically damped spring for expanding/collapsing layout panes
    /// (`stiffness = 900`, `damping = 60`, `mass = 1`, ~170ms settle, zero overshoot).
    pub const DEFAULT_SPRING: SpringConfig = SpringConfig::new(900.0, 60.0, 1.0);

    /// Slightly brisker critically damped spring for collapsing panes when asymmetric
    /// open/close feel is desired (`stiffness = 1200`, `damping = 69.3`, `mass = 1`).
    pub const CLOSE_SPRING: SpringConfig = SpringConfig::new(1200.0, 69.3, 1.0);

    /// Default pixel settling tolerance (`0.5px`) below which content unmounts.
    pub const DEFAULT_EPSILON_PX: f32 = 0.5;
}

/// Edge of the host container to which a [`CollapsiblePane`] is anchored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PaneEdge {
    /// Anchored to the left edge; content slides left out of view when collapsing,
    /// with any attached resize handle on its right (inner) edge.
    #[default]
    Left,
    /// Anchored to the right edge; content slides right out of view when collapsing,
    /// with any attached resize handle on its left (inner) edge.
    Right,
    /// Anchored to the top edge; content slides upward out of view when collapsing,
    /// with any attached resize handle on its bottom (inner) edge.
    Top,
    /// Anchored to the bottom edge; content slides downward out of view when collapsing,
    /// with any attached resize handle on its top (inner) edge.
    Bottom,
}

impl PaneEdge {
    /// Returns whether this edge animates horizontally (`Left` or `Right`).
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    /// Returns whether this edge sits before the main canvas (`Left` or `Top`),
    /// meaning its content precedes any split handle and slides toward negative coordinates.
    pub const fn is_leading(self) -> bool {
        matches!(self, Self::Left | Self::Top)
    }

    /// Returns the matching [`SplitAxis`] for a [`ResizableSplit`] on this edge.
    pub const fn split_axis(self) -> SplitAxis {
        if self.is_horizontal() {
            SplitAxis::Horizontal
        } else {
            SplitAxis::Vertical
        }
    }

    /// Returns the matching [`SplitDirection`] for a [`ResizableSplit`] on this edge.
    pub const fn split_direction(self) -> SplitDirection {
        if self.is_leading() {
            SplitDirection::Forward
        } else {
            SplitDirection::Reverse
        }
    }
}

/// Edge-anchored collapsible layout pane with spring width/height transitions.
///
/// Key guarantees:
/// - **Zero internal reflow**: the outer clipping wrapper animates `0 <-> open_size (+ split)`
///   while the inner content stays locked at `open_size`, sliding cleanly as a drawer.
/// - **Zero split-handle jump**: when `.resizable(...)` is attached, the split thickness is
///   included in the animated span and disabled while collapsing so there is no first-frame jump.
/// - **Lazy unmount**: once animated size falls to `<= epsilon`, inner content and split handle
///   are not constructed or mounted.
/// - **Multi-pane safe**: all internal spring and element IDs are derived from the caller's
///   `ElementId`, so multiple instances (e.g. per-pane right sidebars) stay fully isolated.
#[derive(IntoElement)]
pub struct CollapsiblePane {
    id: ElementId,
    edge: PaneEdge,
    open: bool,
    size: Pixels,
    animate: bool,
    open_spring: SpringConfig,
    close_spring: SpringConfig,
    epsilon_px: f32,
    fade: bool,
    debug_selector: Option<SharedString>,
    resizable: Option<ResizableSplit>,
    content: Option<ContentBuilder>,
}

impl CollapsiblePane {
    /// Creates a new collapsible pane anchored to `edge` with a caller-scoped `ElementId`.
    pub fn new(id: impl Into<ElementId>, edge: PaneEdge) -> Self {
        Self {
            id: id.into(),
            edge,
            open: true,
            size: px(0.0),
            animate: true,
            open_spring: CollapsiblePaneMotion::DEFAULT_SPRING,
            close_spring: CollapsiblePaneMotion::DEFAULT_SPRING,
            epsilon_px: CollapsiblePaneMotion::DEFAULT_EPSILON_PX,
            fade: false,
            debug_selector: None,
            resizable: None,
            content: None,
        }
    }

    /// Sets whether the pane is logically open (`true`) or collapsed (`false`).
    pub fn open(mut self, open: bool) -> Self {
        self.open = open;

        self
    }

    /// Sets the target open width (for `Left`/`Right`) or height (for `Top`/`Bottom`)
    /// of the pane content itself, excluding any attached [`ResizableSplit`] thickness.
    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;

        self
    }

    /// Controls whether size transitions animate (`true`) or snap immediately (`false`).
    ///
    /// Pass `false` during live drag resizing, initial hydration if desired, or when
    /// switching between chats with different per-chat pane states.
    pub fn animate(mut self, animate: bool) -> Self {
        self.animate = animate;

        self
    }

    /// Sets the spring curve used for both expanding and collapsing transitions.
    pub fn spring(mut self, spring: SpringConfig) -> Self {
        self.open_spring = spring;
        self.close_spring = spring;

        self
    }

    /// Sets the spring curve used when expanding (`open == true`).
    pub fn open_spring(mut self, spring: SpringConfig) -> Self {
        self.open_spring = spring;

        self
    }

    /// Sets the spring curve used when collapsing (`open == false`).
    pub fn close_spring(mut self, spring: SpringConfig) -> Self {
        self.close_spring = spring;

        self
    }

    /// Sets the settling and unmount threshold in pixels (clamped to `>= 0.01`).
    pub fn epsilon(mut self, epsilon_px: f32) -> Self {
        self.epsilon_px = epsilon_px;

        self
    }

    /// Enables or disables opacity fading synchronized with slide progress (`0.0..=1.0`).
    /// When fully open at rest, no opacity layer is applied.
    pub fn fade(mut self, fade: bool) -> Self {
        self.fade = fade;

        self
    }

    /// Attaches a debug selector to the outer animated wrapper for layout bounds inspection.
    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());

        self
    }

    /// Attaches a [`ResizableSplit`] handle on the pane's inner edge facing the main canvas.
    ///
    /// Its axis and drag direction are automatically aligned with `PaneEdge`, its thickness is
    /// included in the animated span to prevent first-frame jumps, and drag interaction is
    /// automatically disabled while collapsing.
    pub fn resizable(mut self, split: ResizableSplit) -> Self {
        self.resizable = Some(split);

        self
    }

    /// Mounts a top-level leaf view inside a fixed-dimension [`PaneSlot`] (`width` or `height`
    /// matching `PaneEdge`) whenever the pane is visible (`animated_size > epsilon`).
    ///
    /// Do not use this if `view` itself lives inside another [`PaneSlot`] or hosts nested
    /// [`PaneSlot`] descendants; use [`Self::child`] in that case.
    pub fn pane<T: Render>(mut self, view: Entity<T>) -> Self {
        let edge = self.edge;

        self.content = Some(Box::new(move |open_size| {
            if edge.is_horizontal() {
                PaneSlot::width(view, open_size).into_any_element()
            } else {
                PaneSlot::height(view, open_size).into_any_element()
            }
        }));

        self
    }

    /// Mounts an arbitrary lazy element subtree wrapped in a fixed-dimension container
    /// (`open_size`) whenever the pane is visible (`animated_size > epsilon`).
    ///
    /// Use this for composite panes that already manage their own [`PaneSlot`] boundaries
    /// internally or do not require a [`PaneSlot`].
    pub fn child(mut self, builder: impl FnOnce(Pixels) -> AnyElement + 'static) -> Self {
        let edge = self.edge;

        self.content = Some(Box::new(move |open_size| {
            let mut slot = div().flex_shrink_0().overflow_hidden();

            slot = if edge.is_horizontal() {
                slot.w(open_size).h_full()
            } else {
                slot.w_full().h(open_size)
            };

            slot.child(builder(open_size)).into_any_element()
        }));

        self
    }
}

impl RenderOnce for CollapsiblePane {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let edge = self.edge;
        let open = self.open;
        let open_size_px = f32::from(self.size).max(0.0);
        let open_size = px(open_size_px);

        let split = self.resizable.map(|split| {
            split
                .axis(edge.split_axis())
                .direction(edge.split_direction())
                .disabled(!open)
        });

        let split_px = split
            .as_ref()
            .map_or(0.0, |handle| f32::from(handle.thickness()));

        let total_open_px = open_size_px + split_px;

        let target_size = if open { px(total_open_px) } else { px(0.0) };

        let spring_config = if open {
            self.open_spring
        } else {
            self.close_spring
        };

        let playback = if self.animate {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        };

        let epsilon = self.epsilon_px.max(0.01);
        let fade = self.fade;
        let content = self.content;
        let spring_id = (self.id.clone(), "spring");

        let mut base = div().id(self.id).flex().flex_shrink_0().overflow_hidden();

        base = if edge.is_horizontal() {
            base.flex_row().h_full()
        } else {
            base.flex_col().w_full()
        };

        if let Some(selector) = self.debug_selector {
            base = base.debug_selector(move || selector.to_string());
        }

        base.with_spring(
            spring_id,
            SpringAnimation::new(spring_config)
                .to(target_size)
                .with_epsilon(epsilon)
                .playback(playback),
            move |container, current_size: Pixels| {
                let clamped = f32::from(current_size).max(0.0);

                let mut wrapper = if edge.is_horizontal() {
                    container.w(px(clamped))
                } else {
                    container.h(px(clamped))
                };

                // Keep content mounted while logically open (even on frame 0 at 0px) so PaneSlot
                // warms its cache and focusable descendants are immediately in the dispatch tree,
                // while unmounting completely once collapsed and settled at <= epsilon.
                if total_open_px <= epsilon || (!open && clamped <= epsilon) {
                    return wrapper;
                }

                let mut strip = div().flex().flex_shrink_0();

                strip = if edge.is_horizontal() {
                    strip.flex_row().w(px(total_open_px)).h_full()
                } else {
                    strip.flex_col().w_full().h(px(total_open_px))
                };

                if edge.is_leading() {
                    let slide_offset = px(clamped - total_open_px);

                    strip = if edge.is_horizontal() {
                        strip.ml(slide_offset)
                    } else {
                        strip.mt(slide_offset)
                    };
                }

                if fade && total_open_px > 0.0 {
                    let progress = (clamped / total_open_px).clamp(0.0, 1.0);

                    if progress < 0.999 {
                        strip = strip.opacity(progress);
                    }
                }

                let pane_element = content.map(|builder| builder(open_size));

                if edge.is_leading() {
                    if let Some(el) = pane_element {
                        strip = strip.child(el);
                    }

                    if let Some(handle) = split {
                        strip = strip.child(handle);
                    }
                } else {
                    if let Some(handle) = split {
                        strip = strip.child(handle);
                    }

                    if let Some(el) = pane_element {
                        strip = strip.child(el);
                    }
                }

                wrapper = wrapper.child(strip);

                wrapper
            },
        )
    }
}
