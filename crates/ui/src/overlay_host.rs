//! Root overlay layering, transient overlay mutual exclusion, and anchored popover placement.

use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, App, Bounds, Context, Div, ElementId, Entity, EntityId, Global,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point, RenderOnce,
    SharedString, Styled, Window, anchored, deferred, div, point, px,
};

use crate::overlay_transition::{AnimatedPresence, OverlayMotion, overlay_surface_transition};
use crate::styled_ext::StyledExt;
use crate::theme::Theme;

pub const OVERLAY_PRIORITY_SHEET: usize = 10;
pub const OVERLAY_PRIORITY_SELECT: usize = 20;
pub const OVERLAY_PRIORITY_POPOVER: usize = 30;
pub const OVERLAY_PRIORITY_CONTEXT_MENU: usize = 40;
pub const OVERLAY_PRIORITY_DIALOG: usize = 50;
pub const OVERLAY_PRIORITY_DIALOG_SELECT: usize = 55;
pub const OVERLAY_PRIORITY_SUBMODAL: usize = 60;
pub const OVERLAY_PRIORITY_SUBMODAL_SELECT: usize = 65;
pub const OVERLAY_PRIORITY_LIGHTBOX: usize = 70;
pub const OVERLAY_PRIORITY_CONFIRM: usize = 80;
pub const OVERLAY_PRIORITY_FLOATING_BANNER: usize = 85;
pub const OVERLAY_PRIORITY_TOAST: usize = 90;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OverlayLayer {
    Sheet,
    Select,
    Popover,
    ContextMenu,
    Dialog,
    DialogSelect,
    Submodal,
    SubmodalSelect,
    Lightbox,
    Confirm,
    FloatingBanner,
    Toast,
}

impl OverlayLayer {
    pub const fn priority(self) -> usize {
        match self {
            Self::Sheet => OVERLAY_PRIORITY_SHEET,
            Self::Select => OVERLAY_PRIORITY_SELECT,
            Self::Popover => OVERLAY_PRIORITY_POPOVER,
            Self::ContextMenu => OVERLAY_PRIORITY_CONTEXT_MENU,
            Self::Dialog => OVERLAY_PRIORITY_DIALOG,
            Self::DialogSelect => OVERLAY_PRIORITY_DIALOG_SELECT,
            Self::Submodal => OVERLAY_PRIORITY_SUBMODAL,
            Self::SubmodalSelect => OVERLAY_PRIORITY_SUBMODAL_SELECT,
            Self::Lightbox => OVERLAY_PRIORITY_LIGHTBOX,
            Self::Confirm => OVERLAY_PRIORITY_CONFIRM,
            Self::FloatingBanner => OVERLAY_PRIORITY_FLOATING_BANNER,
            Self::Toast => OVERLAY_PRIORITY_TOAST,
        }
    }
}

/// Root-level overlay container enforcing consistent stacking priorities across popovers,
/// context menus, modal dialogs, lightboxes, confirmations, and toasts.
#[derive(Default, IntoElement)]
pub struct OverlayHost {
    slots: Vec<(OverlayLayer, AnyElement, bool)>,
}

impl OverlayHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn mount(mut self, layer: OverlayLayer, element: impl IntoElement) -> Self {
        self.slots.push((layer, element.into_any_element(), false));
        self
    }

    pub fn mount_deferred(mut self, layer: OverlayLayer, element: impl IntoElement) -> Self {
        self.slots.push((layer, element.into_any_element(), true));
        self
    }
}

impl RenderOnce for OverlayHost {
    fn render(mut self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        if self.slots.is_empty() {
            return div().absolute().size_0().into_any_element();
        }

        self.slots.sort_by_key(|(layer, _, _)| *layer);

        // Full-window non-occluding container so deferred children lay out against the full window.
        let mut host = div().absolute().inset_0();

        for (layer, element, wrap) in self.slots {
            let child = if wrap {
                deferred(element)
                    .with_priority(layer.priority())
                    .into_any_element()
            } else {
                element
            };

            host = host.child(child);
        }

        host.into_any_element()
    }
}

pub type OverlayAction = Rc<dyn Fn(&mut Window, &mut App)>;

pub(crate) type EscapeAction = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransientOverlayKind {
    AutoSelect,
    FontSelect,
    PopoverMenu,
    HoverPopover,
    Dropdown,
    Completion,
    SelectionMenu,
}

struct ActiveOverlayEntry {
    kind: TransientOverlayKind,
    id: SharedString,
    entity_id: EntityId,
    is_open: Rc<dyn Fn(&App) -> bool>,
    dismiss: Rc<dyn Fn(&mut App) -> bool>,
}

/// Global coordinator ensuring at most one transient dropdown or popover stays open at once.
#[derive(Default)]
pub struct ActiveTransientOverlay {
    active: Option<ActiveOverlayEntry>,
}

impl Global for ActiveTransientOverlay {}

pub fn register_entity_overlay<T: 'static>(
    kind: TransientOverlayKind,
    id: SharedString,
    entity: &Entity<T>,
    is_open: impl Fn(&T) -> bool + 'static,
    close: impl Fn(&mut T, &mut Context<T>) + 'static,
    cx: &mut App,
) {
    let entity_id = entity.entity_id();
    let (w_open, w_close) = (entity.downgrade(), entity.downgrade());
    let is_open = Rc::new(is_open);
    let is_open_for_dismiss = Rc::clone(&is_open);

    let entry = ActiveOverlayEntry {
        kind,
        id,
        entity_id,
        is_open: Rc::new(move |cx| w_open.upgrade().is_some_and(|e| is_open(e.read(cx)))),
        dismiss: Rc::new(move |cx| {
            w_close.upgrade().is_some_and(|e| {
                e.update(cx, |this, cx| {
                    let was = is_open_for_dismiss(this);
                    close(this, cx);
                    was
                })
            })
        }),
    };

    let prev = cx
        .default_global::<ActiveTransientOverlay>()
        .active
        .replace(entry);

    if let Some(prev) = prev
        && prev.entity_id != entity_id
    {
        let _ = (prev.dismiss)(cx);
    }
}

pub fn unregister_transient_overlay(entity_id: EntityId, cx: &mut App) {
    if !cx.has_global::<ActiveTransientOverlay>() {
        return;
    }

    let slot = cx.default_global::<ActiveTransientOverlay>();

    if slot
        .active
        .as_ref()
        .is_some_and(|e| e.entity_id == entity_id)
    {
        slot.active = None;
    }
}

pub fn active_transient_overlay_kind(cx: &App) -> Option<TransientOverlayKind> {
    cx.try_global::<ActiveTransientOverlay>()
        .and_then(|slot| slot.active.as_ref())
        .filter(|entry| (entry.is_open)(cx))
        .map(|entry| entry.kind)
}

pub fn dismiss_other_transient_overlays(exclude_entity_id: EntityId, cx: &mut App) -> bool {
    let should_dismiss = cx
        .try_global::<ActiveTransientOverlay>()
        .and_then(|slot| slot.active.as_ref())
        .is_some_and(|entry| entry.entity_id != exclude_entity_id);

    should_dismiss
        && cx
            .default_global::<ActiveTransientOverlay>()
            .active
            .take()
            .is_some_and(|entry| (entry.dismiss)(cx))
}

pub fn dismiss_active_transient_overlay(cx: &mut App) -> bool {
    if !cx.has_global::<ActiveTransientOverlay>() {
        return false;
    }

    cx.default_global::<ActiveTransientOverlay>()
        .active
        .take()
        .is_some_and(|entry| (entry.dismiss)(cx))
}

pub(crate) fn open_presence_overlay<T: 'static>(
    kind: TransientOverlayKind,
    id: SharedString,
    state: &Entity<AnimatedPresence<T>>,
    value: T,
    cx: &mut App,
) {
    register_entity_overlay(
        kind,
        id,
        state,
        AnimatedPresence::is_open,
        AnimatedPresence::close_popover_self,
        cx,
    );

    state.update(cx, |p, cx| p.open(value, cx));
}

pub(crate) fn close_presence_overlay<T: 'static>(
    state: &Entity<AnimatedPresence<T>>,
    cx: &mut App,
) {
    unregister_transient_overlay(state.entity_id(), cx);
    state.update(cx, |p, cx| p.close_popover_self(cx));
}

pub(crate) fn active_overlay_matches(
    kind: TransientOverlayKind,
    id: Option<&str>,
    cx: &App,
) -> bool {
    cx.try_global::<ActiveTransientOverlay>()
        .and_then(|s| s.active.as_ref())
        .is_some_and(|e| {
            e.kind == kind && id.is_none_or(|id| e.id.as_ref() == id) && (e.is_open)(cx)
        })
}

pub(crate) fn dismiss_active_overlay(kind: TransientOverlayKind, cx: &mut App) -> bool {
    let matches = cx
        .try_global::<ActiveTransientOverlay>()
        .and_then(|s| s.active.as_ref())
        .is_some_and(|e| e.kind == kind);

    matches
        && cx
            .default_global::<ActiveTransientOverlay>()
            .active
            .take()
            .is_some_and(|e| (e.dismiss)(cx))
}

#[derive(Clone, Copy)]
pub enum OverlayPlacement {
    Point(Point<Pixels>),
    Attached {
        target: Bounds<Pixels>,
        corner: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
    },
    Relative {
        anchor: Anchor,
        offset: Point<Pixels>,
    },
}

pub fn popover_surface(theme: &Theme) -> Div {
    div()
        .surface(12.0, theme.border_strong, theme.bg_popover)
        .shadow(theme.shadow_popover.clone())
}

pub fn transient_popover_surface(
    theme: &Theme,
    open: bool,
    stop_right_click: bool,
    on_dismiss: Option<OverlayAction>,
) -> Div {
    popover_surface(theme).when(open, |s| {
        s.occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(stop_right_click, |s| {
                s.on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            })
            .when_some(on_dismiss, |s, dismiss| {
                s.on_mouse_down_out(move |_, window, cx| dismiss(window, cx))
            })
    })
}

pub fn anchored_overlay(
    transition_id: impl Into<ElementId>,
    placement: OverlayPlacement,
    open: bool,
    priority: usize,
    viewport_margin: Pixels,
    surface: impl IntoElement,
) -> AnyElement {
    let (anchor, positioned) = match placement {
        OverlayPlacement::Point(pos) => (
            Anchor::TopLeft,
            anchored().position(pos).anchor(Anchor::TopLeft),
        ),
        OverlayPlacement::Attached {
            target,
            corner,
            anchor,
            offset,
        } => (
            anchor,
            anchored()
                .attach(target, corner)
                .anchor(anchor)
                .offset(offset),
        ),
        OverlayPlacement::Relative { anchor, offset } => {
            (anchor, anchored().anchor(anchor).offset(offset))
        }
    };

    let (px_x, px_y) = match anchor {
        Anchor::TopLeft => (0.0, 0.0),
        Anchor::TopCenter => (0.5, 0.0),
        Anchor::TopRight => (1.0, 0.0),
        Anchor::LeftCenter => (0.0, 0.5),
        Anchor::RightCenter => (1.0, 0.5),
        Anchor::BottomLeft => (0.0, 1.0),
        Anchor::BottomCenter => (0.5, 1.0),
        Anchor::BottomRight => (1.0, 1.0),
    };

    let offset_y = if px_y > 0.5 { 4.0 } else { -4.0 };

    let animated = overlay_surface_transition(
        transition_id,
        open,
        OverlayMotion::popover(point(px_x, px_y), px(offset_y)),
        surface,
    );

    let layer = deferred(
        positioned
            .snap_to_window_with_margin(viewport_margin)
            .child(animated),
    )
    .with_priority(priority);

    if matches!(placement, OverlayPlacement::Relative { .. }) {
        div().relative().size_0().child(layer).into_any_element()
    } else {
        layer.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_layers_have_strictly_increasing_non_colliding_priorities() {
        let layers = [
            OverlayLayer::Sheet,
            OverlayLayer::Select,
            OverlayLayer::Popover,
            OverlayLayer::ContextMenu,
            OverlayLayer::Dialog,
            OverlayLayer::DialogSelect,
            OverlayLayer::Submodal,
            OverlayLayer::SubmodalSelect,
            OverlayLayer::Lightbox,
            OverlayLayer::Confirm,
            OverlayLayer::FloatingBanner,
            OverlayLayer::Toast,
        ];

        for pair in layers.windows(2) {
            assert!(pair[0] < pair[1], "{:?} < {:?}", pair[0], pair[1]);
            assert!(
                pair[0].priority() < pair[1].priority(),
                "{:?} ({}) < {:?} ({})",
                pair[0],
                pair[0].priority(),
                pair[1],
                pair[1].priority()
            );
        }
    }
}
