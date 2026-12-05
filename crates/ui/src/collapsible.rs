use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Minimalist collapsible section whose closed body is omitted from the element tree
/// so collapsed thought/tool/diff subtrees do not inflate layout or memory.
#[derive(IntoElement)]
pub struct Collapsible {
    id: ElementId,
    summary: SharedString,
    open: bool,
    body: Option<AnyElement>,
    on_toggle: Option<ClickHandler>,
}

impl Collapsible {
    pub fn new(id: impl Into<ElementId>, summary: impl Into<SharedString>, open: bool) -> Self {
        Self {
            id: id.into(),
            summary: summary.into(),
            open,
            body: None,
            on_toggle: None,
        }
    }

    pub fn body(mut self, body: impl IntoElement) -> Self {
        if self.open {
            self.body = Some(body.into_any_element());
        }

        self
    }

    pub fn body_lazy(mut self, build: impl FnOnce() -> AnyElement) -> Self {
        if self.open {
            self.body = Some(build());
        }

        self
    }

    pub fn on_toggle(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle = Some(Box::new(handler));

        self
    }
}

impl RenderOnce for Collapsible {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_fg = theme.fg_primary;

        let chevron = if self.open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        };

        let mut header = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(5.0))
            .py(px(4.0))
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_muted)
            .cursor_pointer()
            .hover(move |s| s.text_color(hover_fg))
            .child(self.summary)
            .child(Icon::new(chevron).size(px(13.0)).color(theme.fg_muted));

        if let Some(handler) = self.on_toggle {
            header = header.on_click(move |event, window, cx| handler(event, window, cx));
        }

        let mut container = div().flex().flex_col().w_full().child(header);

        if self.open
            && let Some(body) = self.body
        {
            container = container.child(div().pt(px(6.0)).child(body));
        }

        container
    }
}
