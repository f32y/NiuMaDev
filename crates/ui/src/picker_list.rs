use gpui::{
    AnyElement, App, FontWeight, IntoElement, ParentElement, Pixels, RenderOnce, ScrollHandle,
    SharedString, Styled, Window, div, px,
};

use crate::scroll_area::ScrollArea;
use crate::theme::ActiveTheme;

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
