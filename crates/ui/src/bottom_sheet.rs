use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement,
    Styled, Window, deferred, div, point, px, relative,
};

use crate::overlay_host::OverlayLayer;
use crate::overlay_transition::{
    OverlayMotion, overlay_backdrop_transition, overlay_surface_transition,
};
use crate::surface::SurfaceRim;
use crate::theme::ActiveTheme;

type CloseHandler = Rc<dyn Fn(&mut Window, &mut App)>;

type KeyDownHandler = Rc<dyn Fn(&KeyDownEvent, &mut Window, &mut App)>;

type PanelClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Anchored bottom drawer overlay with a translucent backdrop, specular top rim,
/// focus tracking, and Escape/backdrop dismissal.
#[derive(IntoElement)]
pub struct BottomSheet {
    id: SharedString,
    min_height: Option<Pixels>,
    backdrop_px: Pixels,
    backdrop_pt: Option<Pixels>,
    specular_top: bool,
    open: bool,
    priority: usize,
    focus_handle: Option<FocusHandle>,
    panel_debug_selector: Option<DebugSelectorFn>,
    backdrop_debug_selector: Option<DebugSelectorFn>,
    on_close: Option<CloseHandler>,
    on_key_down: Option<KeyDownHandler>,
    on_panel_click: Option<PanelClickHandler>,
    children: Vec<AnyElement>,
}

impl BottomSheet {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            min_height: None,
            backdrop_px: px(16.0),
            backdrop_pt: None,
            specular_top: true,
            open: true,
            priority: OverlayLayer::Sheet.priority(),
            focus_handle: None,
            panel_debug_selector: None,
            backdrop_debug_selector: None,
            on_close: None,
            on_key_down: None,
            on_panel_click: None,
            children: Vec::new(),
        }
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;
        self
    }

    pub fn min_height(mut self, min_height: Pixels) -> Self {
        self.min_height = Some(min_height);
        self
    }

    pub fn backdrop_px(mut self, padding: Pixels) -> Self {
        self.backdrop_px = padding;
        self
    }

    pub fn backdrop_pt(mut self, padding: Pixels) -> Self {
        self.backdrop_pt = Some(padding);
        self
    }

    pub fn specular_top(mut self, enabled: bool) -> Self {
        self.specular_top = enabled;
        self
    }

    pub fn focus_handle(mut self, handle: FocusHandle) -> Self {
        self.focus_handle = Some(handle);
        self
    }

    pub fn panel_debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.panel_debug_selector = Some(Box::new(selector));
        self
    }

    pub fn backdrop_debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.backdrop_debug_selector = Some(Box::new(selector));
        self
    }

    pub fn on_close(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(handler));
        self
    }

    pub fn on_key_down(
        mut self,
        handler: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_key_down = Some(Rc::new(handler));
        self
    }

    pub fn on_panel_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_panel_click = Some(Rc::new(handler));
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl RenderOnce for BottomSheet {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let on_close_key = self.on_close.as_ref().map(Rc::clone);
        let on_close_backdrop = self.on_close;
        let on_key_down = self.on_key_down;
        let on_panel_click = self.on_panel_click;

        let mut panel = div()
            .id((self.id.clone(), 1usize))
            .relative()
            .occlude()
            .flex()
            .flex_col()
            .w_full()
            .h(relative(0.84))
            .rounded_t(px(14.0))
            .border_t_1()
            .border_x_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_canvas)
            .shadow(theme.shadow_dialog.clone())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |event, window, cx| {
                cx.stop_propagation();
                if let Some(handler) = &on_panel_click {
                    handler(event, window, cx);
                }
            });

        if let Some(selector) = self.panel_debug_selector {
            panel = panel.debug_selector(selector);
        }
        if let Some(min_h) = self.min_height {
            panel = panel.min_h(min_h);
        }

        if self.specular_top {
            panel = panel.child(SurfaceRim::specular_top(
                px(14.0),
                theme.surface_specular_top,
            ));
        }

        for child in self.children {
            panel = panel.child(child);
        }

        let sheet_motion = OverlayMotion {
            scale_enter: 0.985,
            scale_exit: 0.99,
            offset_enter: point(px(0.0), px(18.0)),
            offset_exit: point(px(0.0), px(12.0)),
            pivot: point(0.5, 1.0),
            ..OverlayMotion::dialog()
        };

        let animated_panel =
            overlay_surface_transition((self.id.clone(), 100usize), self.open, sheet_motion, panel);

        let mut backdrop = div()
            .id((self.id.clone(), 0usize))
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .justify_end()
            .px(self.backdrop_px);

        if let Some(selector) = self.backdrop_debug_selector {
            backdrop = backdrop.debug_selector(selector);
        }
        if let Some(pt) = self.backdrop_pt {
            backdrop = backdrop.pt(pt);
        }
        if let Some(handle) = self.focus_handle {
            backdrop = backdrop.track_focus(&handle);
        }

        if self.open {
            backdrop = backdrop.occlude();

            if let Some(handler) = on_key_down {
                backdrop = backdrop.on_key_down(move |event, window, cx| {
                    handler(event, window, cx);
                });
            } else if let Some(close) = on_close_key {
                backdrop = backdrop.on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        close(window, cx);
                    }
                });
            }

            if let Some(close) = on_close_backdrop {
                backdrop = backdrop.on_click(move |_event, window, cx| {
                    close(window, cx);
                });
            }
        }

        deferred(overlay_backdrop_transition(
            (self.id, 101usize),
            self.open,
            theme.backdrop_dialog,
            backdrop.child(animated_panel),
        ))
        .with_priority(self.priority)
    }
}
