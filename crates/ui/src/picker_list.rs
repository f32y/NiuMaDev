use std::rc::Rc;

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Pixels, RenderOnce, ScrollHandle, SharedString, Styled, Window, div, px,
};

use crate::scroll_area::ScrollArea;
use crate::styled_ext::v_flex;
use crate::text_input::TextInputView;
use crate::theme::ActiveTheme;

type MoveSelectionHandler = Rc<dyn Fn(isize, &mut Window, &mut App)>;

type EscapeHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Fixed-height scrollable picker result list paired with an overlay vertical scrollbar.
#[derive(IntoElement)]
pub struct PickerList {
    scroll_id: SharedString,
    scroll_handle: ScrollHandle,
    height: Pixels,
    content: AnyElement,
}

impl PickerList {
    pub fn new(
        scroll_id: impl Into<SharedString>,
        scroll_handle: ScrollHandle,
        height: Pixels,
        content: impl IntoElement,
    ) -> Self {
        Self {
            scroll_id: scroll_id.into(),
            scroll_handle,
            height,
            content: content.into_any_element(),
        }
    }
}

impl RenderOnce for PickerList {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        ScrollArea::new(self.scroll_id, self.scroll_handle)
            .h(self.height)
            .child(self.content)
    }
}

/// Muted section header inside a command palette or session picker list.
#[derive(IntoElement)]
pub struct PickerSectionLabel {
    label: SharedString,
}

impl PickerSectionLabel {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
        }
    }
}

impl RenderOnce for PickerSectionLabel {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .px(px(10.0))
            .pt(px(8.0))
            .pb(px(4.0))
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().fg_muted)
            .child(self.label)
    }
}

/// Standard modal picker body combining a search input, optional filter toolbar, scrollable
/// `PickerList`, and Up/Down/Escape keyboard dispatch.
#[derive(IntoElement)]
pub struct SearchablePickerBody {
    search_input: Entity<TextInputView>,
    toolbar: Option<AnyElement>,
    scroll_id: SharedString,
    scroll_handle: ScrollHandle,
    list_height: Pixels,
    list_content: AnyElement,
    gap: Pixels,
    debug_selector: Option<SharedString>,
    on_move_selection: Option<MoveSelectionHandler>,
    on_escape: Option<EscapeHandler>,
}

impl SearchablePickerBody {
    pub fn new(
        search_input: Entity<TextInputView>,
        scroll_id: impl Into<SharedString>,
        scroll_handle: ScrollHandle,
        list_height: Pixels,
        list_content: impl IntoElement,
    ) -> Self {
        Self {
            search_input,
            toolbar: None,
            scroll_id: scroll_id.into(),
            scroll_handle,
            list_height,
            list_content: list_content.into_any_element(),
            gap: px(10.0),
            debug_selector: None,
            on_move_selection: None,
            on_escape: None,
        }
    }

    pub fn toolbar(mut self, toolbar: impl IntoElement) -> Self {
        self.toolbar = Some(toolbar.into_any_element());
        self
    }

    pub fn gap(mut self, gap: Pixels) -> Self {
        self.gap = gap;
        self
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }

    pub fn on_move_selection(
        mut self,
        handler: impl Fn(isize, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_move_selection = Some(Rc::new(handler));
        self
    }

    pub fn on_escape(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_escape = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for SearchablePickerBody {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let on_move = self.on_move_selection;
        let on_escape = self.on_escape;

        let mut body = v_flex().gap(self.gap);

        if let Some(selector) = self.debug_selector {
            body = body.debug_selector(move || selector.to_string());
        }

        if on_move.is_some() || on_escape.is_some() {
            body = body.on_key_down(move |event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "down" => {
                        if let Some(handler) = &on_move {
                            cx.stop_propagation();
                            handler(1, window, cx);
                        }
                    }
                    "up" => {
                        if let Some(handler) = &on_move {
                            cx.stop_propagation();
                            handler(-1, window, cx);
                        }
                    }
                    "escape" => {
                        if let Some(handler) = &on_escape {
                            cx.stop_propagation();
                            handler(window, cx);
                        }
                    }
                    _ => {}
                }
            });
        }

        body = body.child(self.search_input);

        if let Some(toolbar) = self.toolbar {
            body = body.child(toolbar);
        }

        body.child(PickerList::new(
            self.scroll_id,
            self.scroll_handle,
            self.list_height,
            self.list_content,
        ))
    }
}
