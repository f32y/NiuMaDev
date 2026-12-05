use gpui::{
    AnyElement, App, IntoElement, ParentElement, RenderOnce, Styled, Window, deferred, div,
};

pub const OVERLAY_PRIORITY_SELECT: usize = 20;
pub const OVERLAY_PRIORITY_POPOVER: usize = 30;
pub const OVERLAY_PRIORITY_CONTEXT_MENU: usize = 40;
pub const OVERLAY_PRIORITY_DIALOG: usize = 50;
pub const OVERLAY_PRIORITY_LIGHTBOX: usize = 60;
pub const OVERLAY_PRIORITY_CONFIRM: usize = 70;
pub const OVERLAY_PRIORITY_TOAST: usize = 90;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OverlayLayer {
    Select,
    Popover,
    ContextMenu,
    Dialog,
    Lightbox,
    Confirm,
    Toast,
}

impl OverlayLayer {
    pub const fn priority(self) -> usize {
        match self {
            Self::Select => OVERLAY_PRIORITY_SELECT,
            Self::Popover => OVERLAY_PRIORITY_POPOVER,
            Self::ContextMenu => OVERLAY_PRIORITY_CONTEXT_MENU,
            Self::Dialog => OVERLAY_PRIORITY_DIALOG,
            Self::Lightbox => OVERLAY_PRIORITY_LIGHTBOX,
            Self::Confirm => OVERLAY_PRIORITY_CONFIRM,
            Self::Toast => OVERLAY_PRIORITY_TOAST,
        }
    }
}

struct OverlaySlot {
    layer: OverlayLayer,
    element: AnyElement,
    wrap_deferred: bool,
}

/// Root-level overlay container enforcing consistent stacking priorities across popovers,
/// context menus, modal dialogs, lightboxes, confirmations, and toasts.
#[derive(IntoElement)]
pub struct OverlayHost {
    slots: Vec<OverlaySlot>,
}

impl Default for OverlayHost {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayHost {
    pub fn new() -> Self {
        Self { slots: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Mounts a component that already defers itself (such as `ModalDialog`, `ConfirmDialog`,
    /// `ContextMenu`, or `ToastViewport`) while keeping layer declaration centralized.
    pub fn mount(mut self, layer: OverlayLayer, element: impl IntoElement) -> Self {
        self.slots.push(OverlaySlot {
            layer,
            element: element.into_any_element(),
            wrap_deferred: false,
        });

        self
    }

    /// Mounts a plain element wrapped in `deferred(...).with_priority(layer.priority())`.
    pub fn mount_deferred(mut self, layer: OverlayLayer, element: impl IntoElement) -> Self {
        self.slots.push(OverlaySlot {
            layer,
            element: element.into_any_element(),
            wrap_deferred: true,
        });

        self
    }

    pub fn maybe_mount<E: IntoElement>(mut self, layer: OverlayLayer, element: Option<E>) -> Self {
        if let Some(el) = element {
            self = self.mount(layer, el);
        }

        self
    }

    pub fn maybe_mount_deferred<E: IntoElement>(
        mut self,
        layer: OverlayLayer,
        element: Option<E>,
    ) -> Self {
        if let Some(el) = element {
            self = self.mount_deferred(layer, el);
        }

        self
    }
}

impl RenderOnce for OverlayHost {
    fn render(mut self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        if self.slots.is_empty() {
            return div().absolute().size_0().into_any_element();
        }

        self.slots.sort_by_key(|slot| slot.layer);

        // Full-window non-occluding container so deferred children using `.absolute().inset_0()`
        // or corner offsets lay out against the full window instead of a collapsed 0x0 box.
        let mut host = div().absolute().inset_0();

        for slot in self.slots {
            if slot.wrap_deferred {
                host = host.child(deferred(slot.element).with_priority(slot.layer.priority()));
            } else {
                host = host.child(slot.element);
            }
        }

        host.into_any_element()
    }
}
