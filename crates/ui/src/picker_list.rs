use std::rc::Rc;

use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Pixels, RenderOnce, ScrollHandle, SharedString, Styled, Window, div, px,
};

use crate::scroll_area::ScrollArea;
use crate::styled_ext::{StyledExt, h_stack, v_flex};
use crate::text_input::TextInputView;
use crate::theme::ActiveTheme;

type MoveSelectionHandler = Rc<dyn Fn(isize, &mut Window, &mut App)>;

type KeyActionHandler = Rc<dyn Fn(&mut Window, &mut App)>;

enum PickerListHeight {
    Fixed(Pixels),
    Max(Pixels),
}

/// Fixed- or max-height scrollable picker result list paired with an overlay vertical scrollbar.
#[derive(IntoElement)]
pub struct PickerList {
    scroll_id: SharedString,
    scroll_handle: Option<ScrollHandle>,
    height: PickerListHeight,
    padding: Option<Pixels>,
    gap: Option<Pixels>,
    children: Vec<AnyElement>,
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
            scroll_handle: Some(scroll_handle),
            height: PickerListHeight::Fixed(height),
            padding: None,
            gap: None,
            children: vec![content.into_any_element()],
        }
    }

    /// Creates a picker list that shrinks to its content up to `max_height` while binding
    /// an external `ScrollHandle` for programmatic `scroll_to_item` navigation.
    pub fn with_max_height(
        scroll_id: impl Into<SharedString>,
        scroll_handle: ScrollHandle,
        max_height: Pixels,
    ) -> Self {
        Self {
            scroll_id: scroll_id.into(),
            scroll_handle: Some(scroll_handle),
            height: PickerListHeight::Max(max_height),
            padding: None,
            gap: None,
            children: Vec::new(),
        }
    }

    /// Creates a self-keyed picker list that shrinks to its content up to `max_height`.
    pub fn keyed_max_height(scroll_id: impl Into<SharedString>, max_height: Pixels) -> Self {
        Self {
            scroll_id: scroll_id.into(),
            scroll_handle: None,
            height: PickerListHeight::Max(max_height),
            padding: None,
            gap: None,
            children: Vec::new(),
        }
    }

    pub fn p(mut self, padding: Pixels) -> Self {
        self.padding = Some(padding);
        self
    }

    pub fn gap(mut self, gap: Pixels) -> Self {
        self.gap = Some(gap);
        self
    }
}

impl ParentElement for PickerList {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for PickerList {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut area = match (self.scroll_handle, self.height) {
            (Some(handle), PickerListHeight::Fixed(h)) => {
                ScrollArea::new(self.scroll_id, handle).h(h)
            }
            (Some(handle), PickerListHeight::Max(max_h)) => ScrollArea::keyed(self.scroll_id)
                .handle(handle)
                .max_h(max_h),
            (None, PickerListHeight::Fixed(h)) => ScrollArea::keyed(self.scroll_id).h(h),
            (None, PickerListHeight::Max(max_h)) => ScrollArea::keyed(self.scroll_id).max_h(max_h),
        };

        if let Some(padding) = self.padding {
            area = area.p(padding);
        }
        if let Some(gap) = self.gap {
            area = area.gap(gap);
        }

        area.children(self.children)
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

/// Standard modal or popover picker body combining an optional search input, optional header
/// chrome, filter toolbar, scrollable `PickerList`, optional footer, and Up/Down/Tab/Escape
/// keyboard dispatch.
#[derive(IntoElement)]
pub struct SearchablePickerBody {
    search_input: Option<Entity<TextInputView>>,
    header_leading: Option<AnyElement>,
    header_trailing: Option<AnyElement>,
    toolbar: Option<AnyElement>,
    footer: Option<AnyElement>,
    scroll_id: SharedString,
    scroll_handle: Option<ScrollHandle>,
    list_height: PickerListHeight,
    list_padding: Option<Pixels>,
    list_gap: Option<Pixels>,
    list_content: AnyElement,
    gap: Pixels,
    debug_selector: Option<SharedString>,
    on_move_selection: Option<MoveSelectionHandler>,
    on_tab: Option<KeyActionHandler>,
    on_escape: Option<KeyActionHandler>,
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
            search_input: Some(search_input),
            header_leading: None,
            header_trailing: None,
            toolbar: None,
            footer: None,
            scroll_id: scroll_id.into(),
            scroll_handle: Some(scroll_handle),
            list_height: PickerListHeight::Fixed(list_height),
            list_padding: None,
            list_gap: None,
            list_content: list_content.into_any_element(),
            gap: px(10.0),
            debug_selector: None,
            on_move_selection: None,
            on_tab: None,
            on_escape: None,
        }
    }

    /// Creates a picker body without an embedded search input (such as completion or short menus).
    pub fn without_search(
        scroll_id: impl Into<SharedString>,
        scroll_handle: Option<ScrollHandle>,
        max_height: Pixels,
        list_content: impl IntoElement,
    ) -> Self {
        Self {
            search_input: None,
            header_leading: None,
            header_trailing: None,
            toolbar: None,
            footer: None,
            scroll_id: scroll_id.into(),
            scroll_handle,
            list_height: PickerListHeight::Max(max_height),
            list_padding: None,
            list_gap: None,
            list_content: list_content.into_any_element(),
            gap: px(0.0),
            debug_selector: None,
            on_move_selection: None,
            on_tab: None,
            on_escape: None,
        }
    }

    pub fn max_height(mut self, max_height: Pixels) -> Self {
        self.list_height = PickerListHeight::Max(max_height);
        self
    }

    pub fn list_padding(mut self, padding: Pixels) -> Self {
        self.list_padding = Some(padding);
        self
    }

    pub fn list_gap(mut self, gap: Pixels) -> Self {
        self.list_gap = Some(gap);
        self
    }

    pub fn header_leading(mut self, leading: impl IntoElement) -> Self {
        self.header_leading = Some(leading.into_any_element());
        self
    }

    pub fn header_trailing(mut self, trailing: impl IntoElement) -> Self {
        self.header_trailing = Some(trailing.into_any_element());
        self
    }

    pub fn toolbar(mut self, toolbar: impl IntoElement) -> Self {
        self.toolbar = Some(toolbar.into_any_element());
        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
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

    pub fn on_tab(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_tab = Some(Rc::new(handler));
        self
    }

    pub fn on_escape(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_escape = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for SearchablePickerBody {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let on_move = self.on_move_selection;
        let on_tab = self.on_tab;
        let on_escape = self.on_escape;

        let mut body = v_flex().w_full().gap(self.gap);

        if let Some(selector) = self.debug_selector {
            body = body.debug_selector(move || selector.to_string());
        }

        if on_move.is_some() || on_tab.is_some() || on_escape.is_some() {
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
                    "tab" => {
                        if let Some(handler) = &on_tab {
                            cx.stop_propagation();
                            handler(window, cx);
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

        if let Some(search_input) = self.search_input {
            if self.header_leading.is_some() || self.header_trailing.is_some() {
                let mut header = h_stack(8.0)
                    .w_full()
                    .pad_xy(12.0, 9.0)
                    .border_b_1()
                    .border_color(cx.theme().border_subtle);

                if let Some(leading) = self.header_leading {
                    header = header.child(leading);
                }

                header = header.child(div().flex_min_w_0().child(search_input));

                if let Some(trailing) = self.header_trailing {
                    header = header.child(trailing);
                }

                body = body.child(header);
            } else {
                body = body.child(search_input);
            }
        }

        if let Some(toolbar) = self.toolbar {
            body = body.child(toolbar);
        }

        let mut list = match (self.scroll_handle, self.list_height) {
            (Some(handle), PickerListHeight::Fixed(h)) => {
                PickerList::new(self.scroll_id, handle, h, self.list_content)
            }
            (Some(handle), PickerListHeight::Max(max_h)) => {
                PickerList::with_max_height(self.scroll_id, handle, max_h).child(self.list_content)
            }
            (None, PickerListHeight::Max(max_h) | PickerListHeight::Fixed(max_h)) => {
                PickerList::keyed_max_height(self.scroll_id, max_h).child(self.list_content)
            }
        };

        if let Some(padding) = self.list_padding {
            list = list.p(padding);
        }
        if let Some(gap) = self.list_gap {
            list = list.gap(gap);
        }

        body = body.child(list);

        if let Some(footer) = self.footer {
            body = body.child(footer);
        }

        body
    }
}
