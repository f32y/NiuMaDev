//! Reusable menu trigger and self-contained popover menu primitives.

use std::panic::Location;
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, App, Bounds, ClickEvent, DispatchPhase, Element, ElementId,
    GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Window, div, point, px,
};

use crate::checkbox::Checkbox;
use crate::context_menu::{ContextMenu, ContextMenuItem};
use crate::overlay_host::{
    OVERLAY_PRIORITY_CONTEXT_MENU, OverlayPlacement, TransientOverlayKind, anchored_overlay,
    close_presence_overlay, open_presence_overlay, transient_popover_surface,
};
use crate::overlay_transition::AnimatedPresence;
use crate::styled_ext::{StyledExt, h_flex, h_stack, text_el};
use crate::theme::ActiveTheme;

type TriggerOpenHandler = Rc<dyn Fn(Bounds<Pixels>, &mut Window, &mut App)>;

type TriggerBuilder = Box<dyn FnOnce(bool, &mut Window, &mut App) -> AnyElement>;

type MenuItemsBuilder = Box<dyn FnOnce(&mut Window, &mut App) -> Vec<ContextMenuItem>>;

type PopoverContentBuilder = Box<dyn FnOnce(&mut Window, &mut App) -> AnyElement>;

/// Layout-transparent trigger wrapper supplying painted bounds on left mouse-down while
/// suppressing re-open when `open` is already true.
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

    define_setters!(@val open(bool) => open;);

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
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let child = self.child.as_mut().expect("MenuTrigger child missing");
        (child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        if let Some(child) = self.child.as_mut() {
            child.prepaint(window, cx);
        }

        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(mut child) = self.child.take() {
            child.paint(window, cx);
        }

        let (hitbox, open, on_open) = (hitbox.clone(), self.open, self.on_open.clone());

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
                        let bounds = Bounds::new(hitbox.bounds.origin + offset, hitbox.bounds.size);
                        handler(bounds, window, cx);
                    }
                }
            },
        );
    }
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

    define_setters!(@val
        attach(Anchor) => attach;
        anchor(Anchor) => anchor;
        offset(Point<Pixels>) => offset;
        priority(usize) => priority;
    );

    define_setters!(@opt min_width(Pixels) => min_width;);

    pub fn trigger(self, element: impl IntoElement + 'static) -> Self {
        self.trigger_with_open(move |_, _, _| element)
    }

    pub fn trigger_with_open<E: IntoElement>(
        mut self,
        builder: impl FnOnce(bool, &mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.trigger = Some(Box::new(move |open, w, cx| {
            builder(open, w, cx).into_any_element()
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
        self,
        builder: impl FnOnce(&mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.set_content(None, builder)
    }

    pub fn content_with_debug_selector<E: IntoElement>(
        self,
        selector: impl Into<SharedString>,
        builder: impl FnOnce(&mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.set_content(Some(selector.into()), builder)
    }

    fn set_content<E: IntoElement>(
        mut self,
        debug_selector: Option<SharedString>,
        builder: impl FnOnce(&mut Window, &mut App) -> E + 'static,
    ) -> Self {
        self.body = Some(PopoverMenuBody::Content {
            builder: Box::new(move |w, cx| builder(w, cx).into_any_element()),
            debug_selector,
        });
        self
    }
}

impl RenderOnce for PopoverMenu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(
            (ElementId::from(self.id.clone()), "popover-menu-state"),
            cx,
            |_, _| AnimatedPresence::<Bounds<Pixels>>::closed(),
        );

        let (mounted_bounds, is_open, open_epoch) = {
            let guard = state.read(cx);

            match guard.current() {
                Some((&bounds, open)) => (Some(bounds), open, guard.open_epoch()),
                None => (None, false, guard.open_epoch()),
            }
        };

        let trigger_el = self
            .trigger
            .map_or_else(|| div().into_any_element(), |b| b(is_open, window, cx));
        let (state_open, menu_id) = (state.clone(), self.id.clone());

        let trigger = MenuTrigger::new(trigger_el)
            .open(is_open)
            .on_open(move |bounds, _, cx| {
                open_presence_overlay(
                    TransientOverlayKind::PopoverMenu,
                    menu_id.clone(),
                    &state_open,
                    bounds,
                    cx,
                );
            });

        let container = h_flex().flex_shrink_0().child(trigger);

        let Some((bounds, body)) = mounted_bounds.zip(self.body) else {
            return container;
        };

        let state_dismiss = state.clone();

        let overlay = match body {
            PopoverMenuBody::Items(builder) => {
                let mut menu = ContextMenu::attached(
                    self.id,
                    bounds,
                    self.attach,
                    self.anchor,
                    self.offset,
                    builder(window, cx),
                )
                .priority(self.priority)
                .open(is_open)
                .transition_key(open_epoch)
                .on_dismiss(move |_, cx| {
                    close_presence_overlay(TransientOverlayKind::PopoverMenu, &state_dismiss, cx)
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

                let sheet = transient_popover_surface(
                    cx.theme(),
                    is_open,
                    false,
                    Some(Rc::new(move |_, cx| {
                        close_presence_overlay(
                            TransientOverlayKind::PopoverMenu,
                            &state_dismiss,
                            cx,
                        )
                    })),
                )
                .child(content)
                .when_some(debug_selector, |s, sel| {
                    s.debug_selector(move || sel.to_string())
                });

                anchored_overlay(
                    (ElementId::from((self.id, open_epoch as usize)), "sheet"),
                    OverlayPlacement::Attached {
                        target: bounds,
                        corner: self.attach,
                        anchor: self.anchor,
                        offset: self.offset,
                    },
                    is_open,
                    self.priority,
                    px(8.0),
                    sheet,
                )
            }
        };

        container.child(overlay)
    }
}

type ChecklistToggleHandler = Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// Hover-highlighted checklist row for configuration and filter popovers.
#[derive(IntoElement)]
pub struct PopoverChecklistRow {
    id: ElementId,
    toggle_id: ElementId,
    label: SharedString,
    checked: bool,
    debug_selector: Option<SharedString>,
    on_toggle: Option<ChecklistToggleHandler>,
}

impl PopoverChecklistRow {
    pub fn new(
        id: impl Into<ElementId>,
        toggle_id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        checked: bool,
    ) -> Self {
        Self {
            id: id.into(),
            toggle_id: toggle_id.into(),
            label: label.into(),
            checked,
            debug_selector: None,
            on_toggle: None,
        }
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }

    pub fn on_toggle(mut self, handler: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for PopoverChecklistRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let row_hover = theme.bg_control;
        let next_checked = !self.checked;

        let mut row = h_stack(8.0)
            .id(self.id)
            .w_full()
            .pad_xy(8.0, 6.0)
            .rounded(px(8.0))
            .cursor_pointer()
            .hover(move |s| s.bg(row_hover))
            .child(Checkbox::new(self.toggle_id, self.checked))
            .child(text_el(12.5, theme.fg_primary, self.label));

        if let Some(selector) = self.debug_selector {
            row = row.debug_selector(move || selector.to_string());
        }

        if let Some(handler) = self.on_toggle {
            row = row.on_click(move |_event: &ClickEvent, window, cx| {
                handler(&next_checked, window, cx);
            });
        }

        row
    }
}
