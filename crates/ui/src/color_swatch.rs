use gpui::{
    App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::styled_ext::{Selectable, StyledExt, h_stack, text_el};
use crate::theme::{ActiveTheme, parse_css_color};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Compact pill displaying a color swatch square alongside its uppercase hex code.
#[derive(IntoElement)]
pub struct ColorSwatchPill {
    id: ElementId,
    color: Hsla,
    hex_label: SharedString,
    selected: bool,
    on_click: Option<ClickHandler>,
}

impl ColorSwatchPill {
    pub fn new(id: impl Into<ElementId>, hex: impl AsRef<str>) -> Self {
        let raw = hex.as_ref().trim();
        let color = parse_css_color(raw).unwrap_or_else(Hsla::transparent_black);

        Self {
            id: id.into(),
            color,
            hex_label: SharedString::from(raw.to_ascii_uppercase()),
            selected: false,
            on_click: None,
        }
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl Selectable for ColorSwatchPill {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
}

impl RenderOnce for ColorSwatchPill {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let (bg, border) = if self.selected {
            (theme.accent_soft, theme.accent)
        } else {
            (theme.bg_control, theme.border_subtle)
        };

        let mut pill = h_stack(6.0)
            .id(self.id)
            .h(px(30.0))
            .px(px(10.0))
            .rounded_full()
            .border_1()
            .border_color(border)
            .bg(bg)
            .flex_shrink_0()
            .child(
                div()
                    .size(px(12.0))
                    .surface(4.0, theme.border_subtle, self.color),
            )
            .child(
                text_el(11.5, theme.fg_primary, self.hex_label)
                    .font_family(theme.mono_font_family.clone())
                    .font_weight(FontWeight::MEDIUM),
            );

        if let Some(handler) = self.on_click {
            pill = pill
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |event, window, cx| handler(event, window, cx));
        }

        pill
    }
}
