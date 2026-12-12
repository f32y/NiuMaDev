//! Reusable menu trigger and self-contained popover menu primitives.
//!
//! `MenuTrigger` captures the trigger's exact painted `Bounds` on left mouse-down and
//! suppresses re-opening while the menu is already open, preventing GPUI's Capture
//! `on_mouse_down_out` dismissal from racing with the trigger's Bubble mouse-down handler.
//! `PopoverMenu` builds on `MenuTrigger` and `window.use_keyed_state` so standalone
//! trigger buttons need no local open/close state in their parent view.

use std::panic::Location;
use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, Bounds, DispatchPhase, Element, ElementId, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, InteractiveElement, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Point, RenderOnce, SharedString, Styled, Window,
    anchored, deferred, div, point, px,
};

use crate::context_menu::{ContextMenu, ContextMenuItem};
use crate::overlay_host::OVERLAY_PRIORITY_CONTEXT_MENU;
use crate::overlay_transition::{AnimatedPresence, OverlayMotion, overlay_surface_transition};
use crate::theme::ActiveTheme;

type TriggerOpenHandler = Rc<dyn Fn(Bounds<Pixels>, &mut Window, &mut App)>;

type TriggerBuilder = Box<dyn FnOnce(bool, &mut Window, &mut App) -> AnyElement>;

type MenuItemsBuilder = Box<dyn FnOnce(&mut Window, &mut App) -> Vec<ContextMenuItem>>;

type PopoverContentBuilder = Box<dyn FnOnce(&mut Window, &mut App) -> AnyElement>;

/// Layout-transparent trigger wrapper that supplies its painted bounds on left mouse-down
/// and avoids re-opening when `open` is already true.
pub struct MenuTrigger {
    child: Option<AnyElement>,
    open: bool,
    on_open: Option<TriggerOpenHandler>,
}

impl MenuTrigger {
    pub fn new(child: impl IntoElement) -> Self {
        Self {
            child: Some(child.into_any_element()),
            open: false,
            on_open: None,
        }
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;

        self
    }

    pub fn on_open(
        mut self,
        handler: impl Fn(Bounds<Pixels>, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_open = Some(Rc::new(handler));

        self
    }
}

impl Element for MenuTrigger {
    type RequestLayoutState = ();

    type PrepaintState = Hitbox;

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
            .expect("MenuTrigger child should exist during layout")
            .request_layout(window, cx);

        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if let Some(child) = self.child.as_mut() {
            child.prepaint(window, cx);
        }

        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(mut child) = self.child.take() {
            child.paint(window, cx);
        }

        let hitbox = hitbox.clone();
        let open = self.open;
        let on_open = self.on_open.clone();

        // Register after child paint so Bubble dispatch reaches the trigger before
        // ancestor row/titlebar handlers, stopping propagation in both open and closed states.
        window.on_mouse_event_with_offset(
            move |event: &MouseDownEvent, offset, phase, window, cx| {
                if phase == DispatchPhase::Bubble
                    && event.button == MouseButton::Left
                    && hitbox.is_hovered(window)
                {
                    cx.stop_propagation();

                    if !open && let Some(handler) = &on_open {
                        let translated =
                            Bounds::new(hitbox.bounds.origin + offset, hitbox.bounds.size);
                        handler(translated, window, cx);
                    }
                }
            },
        );
    }
}

#[derive(Default)]
struct PopoverMenuState {
    presence: AnimatedPresence<Bounds<Pixels>>,
}

enum PopoverMenuBody {
    Items(MenuItemsBuilder),
    Content {
        builder: PopoverContentBuilder,
        debug_selector: Option<SharedString>,
    },
}

/// Self-contained trigger button with an attached `ContextMenu` or custom popover surface.
#[derive(IntoElement)]
pub struct PopoverMenu {
    id: SharedString,
    trigger: Option<TriggerBuilder>,
    body: Option<PopoverMenuBody>,
    attach: Anchor,
    anchor: Anchor,
    offset: Point<Pixels>,
    priority: usize,
    min_width: Option<Pixels>,
}

impl PopoverMenu {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            trigger: None,
            body: None,
            attach: Anchor::BottomLeft,
            anchor: Anchor::TopLeft,
            offset: point(px(0.0), px(4.0)),
            priority: OVERLAY_PRIORITY_CONTEXT_MENU,
            min_width: None,
        }
    }

    pub fn attach(mut self, corner: Anchor) -> Self {
        self.attach = corner;

        self
    }

    pub fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = anchor;

        self
    }

    pub fn offset(mut self, offset: Point<Pixels>) -> Self {
        self.offset = offset;

        self
    }

    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;

        self
    }

    pub fn min_width(mut self, width: Pixels) -> Self {
        self.min_width = Some(width);

        self
    }

    pub fn trigger(mut self, element: impl IntoElement + 'static) -> Self {
        self.trigger = Some(Box::new(move |_open, _window, _cx| {
            element.into_any_element()
        }));

        self
    }

    pub fn trigger_with_open<E: IntoElement>(
        mut self,
        builder: impl FnOnce(bool, &mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.trigger = Some(Box::new(move |open, window, cx| {
            builder(open, window, cx).into_any_element()
        }));

        self
    }

    pub fn items(
        mut self,
        builder: impl FnOnce(&mut Window, &mut App) -> Vec<ContextMenuItem> + 'static,
    ) -> Self {
        self.body = Some(PopoverMenuBody::Items(Box::new(builder)));

        self
    }

    pub fn content<E: IntoElement>(
        mut self,
        builder: impl FnOnce(&mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.body = Some(PopoverMenuBody::Content {
            builder: Box::new(move |window, cx| builder(window, cx).into_any_element()),
            debug_selector: None,
        });

        self
    }

    pub fn content_with_debug_selector<E: IntoElement>(
        mut self,
        selector: impl Into<SharedString>,
        builder: impl FnOnce(&mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.body = Some(PopoverMenuBody::Content {
            builder: Box::new(move |window, cx| builder(window, cx).into_any_element()),
            debug_selector: Some(selector.into()),
        });

        self
    }
}

impl RenderOnce for PopoverMenu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(
            (ElementId::from(self.id.clone()), "popover-menu-state"),
            cx,
            |_window, _cx| PopoverMenuState::default(),
        );

        let (mounted_bounds, is_open, open_epoch) = {
            let guard = state.read(cx);

            match guard.presence.current() {
                Some((&bounds, open)) => (Some(bounds), open, guard.presence.open_epoch()),
                None => (None, false, guard.presence.open_epoch()),
            }
        };

        let trigger_el = match self.trigger {
            Some(builder) => builder(is_open, window, cx),
            None => div().into_any_element(),
        };

        let state_open = state.clone();

        let trigger =
            MenuTrigger::new(trigger_el)
                .open(is_open)
                .on_open(move |bounds, _window, cx| {
                    state_open.update(cx, |state, cx| {
                        state.presence.open(bounds, cx);
                    });
                });

        let mut container = div().flex().items_center().flex_shrink_0().child(trigger);

        if let (Some(bounds), Some(body)) = (mounted_bounds, self.body) {
            let state_dismiss = state.clone();

            let overlay = match body {
                PopoverMenuBody::Items(builder) => {
                    let items = builder(window, cx);

                    let mut menu = ContextMenu::attached(
                        self.id,
                        bounds,
                        self.attach,
                        self.anchor,
                        self.offset,
                        items,
                    )
                    .open(is_open)
                    .transition_key(open_epoch)
                    .on_dismiss(move |_window, cx| {
                        state_dismiss.update(cx, |state, cx| {
                            state.presence.close(
                                OverlayMotion::POPOVER_EXIT_DURATION,
                                |state| &mut state.presence,
                                cx,
                            );
                        });
                    });

                    if let Some(min_width) = self.min_width {
                        menu = menu.min_width(min_width);
                    }

                    menu.into_any_element()
                }
                PopoverMenuBody::Content {
                    builder,
                    debug_selector,
                } => {
                    let content = builder(window, cx);
                    let theme = cx.theme();

                    let mut sheet = popover_surface_div(theme).child(content);

                    if let Some(selector) = debug_selector {
                        sheet = sheet.debug_selector(move || selector.to_string());
                    }

                    if is_open {
                        sheet = sheet
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                                cx.stop_propagation();
                            })
                            .on_mouse_down_out(move |_event, _window, cx| {
                                state_dismiss.update(cx, |state, cx| {
                                    state.presence.close(
                                        OverlayMotion::POPOVER_EXIT_DURATION,
                                        |state| &mut state.presence,
                                        cx,
                                    );
                                });
                            });
                    }

                    let (pivot, anim_offset_y) = popover_motion_params(self.anchor);

                    let animated = overlay_surface_transition(
                        (ElementId::from((self.id, open_epoch as usize)), "sheet"),
                        is_open,
                        OverlayMotion::popover(pivot, anim_offset_y),
                        sheet,
                    );

                    deferred(
                        anchored()
                            .attach(bounds, self.attach)
                            .anchor(self.anchor)
                            .offset(self.offset)
                            .snap_to_window_with_margin(px(8.0))
                            .child(animated),
                    )
                    .with_priority(self.priority)
                    .into_any_element()
                }
            };

            container = container.child(overlay);
        }

        container
    }
}

pub(crate) fn popover_surface_div(theme: &crate::theme::Theme) -> gpui::Div {
    div()
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.bg_popover)
        .shadow(theme.shadow_popover.clone())
}

pub(crate) fn popover_motion_params(anchor: Anchor) -> (Point<f32>, Pixels) {
    let pivot = match anchor {
        Anchor::TopLeft => point(0.0, 0.0),
        Anchor::TopCenter => point(0.5, 0.0),
        Anchor::TopRight => point(1.0, 0.0),
        Anchor::LeftCenter => point(0.0, 0.5),
        Anchor::RightCenter => point(1.0, 0.5),
        Anchor::BottomLeft => point(0.0, 1.0),
        Anchor::BottomCenter => point(0.5, 1.0),
        Anchor::BottomRight => point(1.0, 1.0),
    };

    let offset_y = match anchor {
        Anchor::BottomLeft | Anchor::BottomCenter | Anchor::BottomRight => px(4.0),
        Anchor::TopLeft
        | Anchor::TopCenter
        | Anchor::TopRight
        | Anchor::LeftCenter
        | Anchor::RightCenter => px(-4.0),
    };

    (pivot, offset_y)
}
