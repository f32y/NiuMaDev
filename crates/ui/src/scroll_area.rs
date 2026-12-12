use gpui::{
    AnyElement, App, ElementId, InteractiveElement, IntoElement, ParentElement, Pixels, RenderOnce,
    ScrollHandle, StatefulInteractiveElement, Styled, Window, div,
};

use crate::scrollbar::Scrollbar;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Vertically scrollable container paired with an auto-hiding overlay [`Scrollbar::vertical`].
#[derive(IntoElement)]
pub struct ScrollArea {
    id: ElementId,
    handle: ScrollHandle,
    padding: Option<Pixels>,
    padding_x: Option<Pixels>,
    padding_y: Option<Pixels>,
    gap: Option<Pixels>,
    height: Option<Pixels>,
    max_height: Option<Pixels>,
    debug_selector: Option<DebugSelectorFn>,
    children: Vec<AnyElement>,
}

impl ScrollArea {
    pub fn new(id: impl Into<ElementId>, handle: ScrollHandle) -> Self {
        Self {
            id: id.into(),
            handle,
            padding: None,
            padding_x: None,
            padding_y: None,
            gap: None,
            height: None,
            max_height: None,
            debug_selector: None,
            children: Vec::new(),
        }
    }

    pub fn p(mut self, padding: Pixels) -> Self {
        self.padding = Some(padding);

        self
    }

    pub fn px(mut self, padding: Pixels) -> Self {
        self.padding_x = Some(padding);

        self
    }

    pub fn py(mut self, padding: Pixels) -> Self {
        self.padding_y = Some(padding);

        self
    }

    pub fn gap(mut self, gap: Pixels) -> Self {
        self.gap = Some(gap);

        self
    }

    pub fn h(mut self, height: Pixels) -> Self {
        self.height = Some(height);

        self
    }

    pub fn max_h(mut self, max_height: Pixels) -> Self {
        self.max_height = Some(max_height);

        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));

        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());

        self
    }

    pub fn children<I, E>(mut self, children: I) -> Self
    where
        I: IntoIterator<Item = E>,
        E: IntoElement,
    {
        self.children
            .extend(children.into_iter().map(IntoElement::into_any_element));

        self
    }
}

impl RenderOnce for ScrollArea {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut scroller = div()
            .id(self.id)
            .flex()
            .flex_col()
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.handle);

        if let Some(selector) = self.debug_selector {
            scroller = scroller.debug_selector(move || selector());
        }

        if let Some(p) = self.padding {
            scroller = scroller.p(p);
        }

        if let Some(px_val) = self.padding_x {
            scroller = scroller.px(px_val);
        }

        if let Some(py_val) = self.padding_y {
            scroller = scroller.py(py_val);
        }

        if let Some(gap) = self.gap {
            scroller = scroller.gap(gap);
        }

        for child in self.children {
            scroller = scroller.child(child);
        }

        let mut wrapper = div().relative().w_full().overflow_hidden();

        if let Some(h) = self.height {
            wrapper = wrapper.h(h);
        } else {
            wrapper = wrapper.flex_1().min_h_0();
        }

        if let Some(max_h) = self.max_height {
            wrapper = wrapper.max_h(max_h);
        }

        wrapper
            .child(scroller)
            .child(Scrollbar::vertical(self.handle))
    }
}
