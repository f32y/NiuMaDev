use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window,
    div,
};

type CancelHandler = Box<dyn Fn(&mut Window, &mut App) + 'static>;
type OutsideClickHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;
type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Protective wrapper for inline rename inputs that occludes pointer events,
/// stops mouse-down propagation into parent row click handlers, cancels on `Escape`,
/// and commits/cancels on outside clicks.
#[derive(IntoElement)]
pub struct InlineEditFrame {
    id: SharedString,
    width: Option<Pixels>,
    flex_1: bool,
    debug_selector: Option<DebugSelectorFn>,
    on_escape: Option<CancelHandler>,
    on_mouse_down_out: Option<OutsideClickHandler>,
    child: AnyElement,
}

impl InlineEditFrame {
    pub fn new(id: impl Into<SharedString>, child: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            width: None,
            flex_1: false,
            debug_selector: None,
            on_escape: None,
            on_mouse_down_out: None,
            child: child.into_any_element(),
        }
    }

    pub fn width(mut self, width: Pixels) -> Self {
        self.width = Some(width);

        self
    }

    pub fn flex_1(mut self) -> Self {
        self.flex_1 = true;

        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));

        self
    }

    pub fn on_escape(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_escape = Some(Box::new(handler));

        self
    }

    pub fn on_mouse_down_out(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_mouse_down_out = Some(Box::new(handler));

        self
    }
}

impl RenderOnce for InlineEditFrame {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut frame = div()
            .id(self.id)
            .min_w_0()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            })
            .on_click(|_event, _window, cx| {
                cx.stop_propagation();
            });

        if let Some(width) = self.width {
            frame = frame.w(width);
        }

        if self.flex_1 {
            frame = frame.flex_1();
        }

        if let Some(selector) = self.debug_selector {
            frame = frame.debug_selector(move || selector());
        }

        if let Some(on_escape) = self.on_escape {
            frame = frame.on_key_down(move |event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();

                    on_escape(window, cx);
                }
            });
        }

        if let Some(on_out) = self.on_mouse_down_out {
            frame = frame.on_mouse_down_out(move |event, window, cx| {
                on_out(event, window, cx);
            });
        }

        frame.child(self.child)
    }
}
