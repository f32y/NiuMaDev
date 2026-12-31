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
    registration_id: u64,
    kind: TransientOverlayKind,
    id: SharedString,
    entity_id: EntityId,
    is_alive: Rc<dyn Fn() -> bool>,
    dismiss: Rc<dyn Fn(&mut App) -> bool>,
}

/// Global coordinator ensuring at most one transient dropdown or popover stays open at once.
#[derive(Default)]
pub struct ActiveTransientOverlay {
    next_registration_id: u64,
    active: Option<ActiveOverlayEntry>,
}

impl Global for ActiveTransientOverlay {}

fn defer_dismiss_entry(entry: ActiveOverlayEntry, cx: &mut App) {
    let entity_id = entry.entity_id;
    let kind = entry.kind;
    let registration_id = entry.registration_id;
    let dismiss = entry.dismiss;

    cx.defer(move |cx| {
        let still_superseded = cx
            .try_global::<ActiveTransientOverlay>()
            .and_then(|slot| slot.active.as_ref())
            .is_none_or(|cur| {
                cur.registration_id != registration_id
                    && (cur.entity_id != entity_id || cur.kind != kind)
            });

        if still_superseded {
            let _ = dismiss(cx);
        }
    });
}

fn take_and_defer_dismiss(
    cx: &mut App,
    predicate: impl FnOnce(&ActiveOverlayEntry) -> bool,
) -> bool {
    let matches = cx
        .try_global::<ActiveTransientOverlay>()
        .and_then(|slot| slot.active.as_ref())
        .is_some_and(predicate);

    if !matches {
        return false;
    }

    let Some(entry) = cx.default_global::<ActiveTransientOverlay>().active.take() else {
        return false;
    };

    if !(entry.is_alive)() {
        return false;
    }

    defer_dismiss_entry(entry, cx);

    true
}

/// Registers an active transient overlay for global mutual exclusion.
///
/// Read queries (`active_transient_overlay_kind`, `active_overlay_matches`) treat registration as
/// active while `entity` stays alive, without calling `Entity::read(cx)` (so an entity querying
/// the coordinator during its own update can never re-enter GPUI's lease table). Callers must call
/// [`unregister_transient_overlay`] on close. Any superseded overlay's `dismiss` runs via
/// `cx.defer` after the active update unwinds so parent/child overlay transitions can never
/// re-enter a leased entity.
pub fn register_entity_overlay<T: 'static>(
    kind: TransientOverlayKind,
    id: SharedString,
    entity: &Entity<T>,
    dismiss: impl Fn(&mut T, &mut Context<T>) -> bool + 'static,
    cx: &mut App,
) {
    let entity_id = entity.entity_id();
    let (w_alive, w_close) = (entity.downgrade(), entity.downgrade());

    let slot = cx.default_global::<ActiveTransientOverlay>();
    slot.next_registration_id = slot.next_registration_id.wrapping_add(1);
    let registration_id = slot.next_registration_id;

    let entry = ActiveOverlayEntry {
        registration_id,
        kind,
        id,
        entity_id,
        is_alive: Rc::new(move || w_alive.upgrade().is_some()),
        dismiss: Rc::new(move |cx| {
            w_close
                .upgrade()
                .is_some_and(|e| e.update(cx, |this, cx| dismiss(this, cx)))
        }),
    };

    let prev = slot.active.replace(entry);

    if let Some(prev) = prev
        && (prev.entity_id != entity_id || prev.kind != kind)
    {
        defer_dismiss_entry(prev, cx);
    }
}

pub fn unregister_transient_overlay(entity_id: EntityId, kind: TransientOverlayKind, cx: &mut App) {
    if !cx.has_global::<ActiveTransientOverlay>() {
        return;
    }

    let slot = cx.default_global::<ActiveTransientOverlay>();

    if slot
        .active
        .as_ref()
        .is_some_and(|e| e.entity_id == entity_id && e.kind == kind)
    {
        slot.active = None;
    }
}

pub fn active_transient_overlay_kind(cx: &App) -> Option<TransientOverlayKind> {
    cx.try_global::<ActiveTransientOverlay>()
        .and_then(|slot| slot.active.as_ref())
        .filter(|entry| (entry.is_alive)())
        .map(|entry| entry.kind)
}

pub fn dismiss_other_transient_overlays(exclude_entity_id: EntityId, cx: &mut App) -> bool {
    take_and_defer_dismiss(cx, |entry| entry.entity_id != exclude_entity_id)
}

pub fn dismiss_active_transient_overlay(cx: &mut App) -> bool {
    take_and_defer_dismiss(cx, |_| true)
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
        |presence, cx| {
            let was = presence.is_open();
            presence.close_popover_self(cx);
            was
        },
        cx,
    );

    state.update(cx, |p, cx| p.open(value, cx));
}

pub(crate) fn close_presence_overlay<T: 'static>(
    kind: TransientOverlayKind,
    state: &Entity<AnimatedPresence<T>>,
    cx: &mut App,
) {
    unregister_transient_overlay(state.entity_id(), kind, cx);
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
            e.kind == kind && id.is_none_or(|id| e.id.as_ref() == id) && (e.is_alive)()
        })
}

pub(crate) fn dismiss_active_overlay(kind: TransientOverlayKind, cx: &mut App) -> bool {
    take_and_defer_dismiss(cx, |e| e.kind == kind)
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
    use gpui::{AppContext, Entity, SharedString, TestAppContext};

    use super::{
        TransientOverlayKind, active_transient_overlay_kind, dismiss_active_transient_overlay,
        register_entity_overlay, unregister_transient_overlay,
    };

    struct OverlayOwner {
        open: bool,
        child: Option<Entity<OverlayOwner>>,
    }

    impl OverlayOwner {
        fn open_overlay(&mut self, id: &'static str, cx: &mut gpui::Context<Self>) {
            self.open = true;

            register_entity_overlay(
                TransientOverlayKind::Dropdown,
                SharedString::new_static(id),
                &cx.entity(),
                |this: &mut Self, cx| {
                    let was = this.open;
                    this.open = false;

                    unregister_transient_overlay(
                        cx.entity().entity_id(),
                        TransientOverlayKind::Dropdown,
                        cx,
                    );

                    was
                },
                cx,
            );
        }
    }

    #[gpui::test]
    async fn parent_opening_child_overlay_while_leased_defers_parent_dismiss(
        cx: &mut TestAppContext,
    ) {
        let child = cx.new(|_| OverlayOwner {
            open: false,
            child: None,
        });
        let parent = cx.new(|_| OverlayOwner {
            open: false,
            child: Some(child.clone()),
        });

        // Register parent's overlay, then from inside a leased `parent.update` open the child's
        // overlay. Deferring `prev.dismiss` prevents re-entering `parent`.
        parent.update(cx, |p, cx| {
            p.open_overlay("parent-dropdown", cx);
            assert!(p.open);
        });

        parent.update(cx, |p, cx| {
            let child = p.child.clone().expect("child");
            child.update(cx, |c, cx| c.open_overlay("child-dropdown", cx));
        });

        assert!(!parent.read_with(cx, |p, _| p.open));
        assert!(child.read_with(cx, |c, _| c.open));

        cx.read(|cx| {
            assert_eq!(
                active_transient_overlay_kind(cx),
                Some(TransientOverlayKind::Dropdown)
            );
        });

        // Dismissing while the active overlay owner is leased must also defer safely.
        child.update(cx, |_, cx| {
            assert!(dismiss_active_transient_overlay(cx));
        });

        assert!(!child.read_with(cx, |c, _| c.open));
        cx.read(|cx| {
            assert_eq!(active_transient_overlay_kind(cx), None);
        });
    }

    #[gpui::test]
    async fn reopening_overlay_before_defer_runs_ignores_stale_dismiss(cx: &mut TestAppContext) {
        let first = cx.new(|_| OverlayOwner {
            open: false,
            child: None,
        });
        let second = cx.new(|_| OverlayOwner {
            open: false,
            child: None,
        });

        cx.update(|cx| {
            first.update(cx, |f, cx| f.open_overlay("first", cx));
            second.update(cx, |s, cx| s.open_overlay("second", cx));
            first.update(cx, |f, cx| f.open_overlay("first", cx));
        });

        assert!(first.read_with(cx, |f, _| f.open));
        assert!(!second.read_with(cx, |s, _| s.open));
    }
}
