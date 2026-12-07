use gpui::{
    AnyView, App, AppContext, Context, FontWeight, IntoElement, ParentElement, Render,
    SharedString, Styled, Window, div, px,
};

use crate::theme::{ActiveTheme, hex_hsla};

/// Compact floating tooltip view returned to GPUI's `.tooltip(...)` element hook.
pub struct TooltipView {
    label: SharedString,
    shortcut: Option<SharedString>,
}

impl TooltipView {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            shortcut: None,
        }
    }

    pub fn shortcut(mut self, shortcut: impl Into<SharedString>) -> Self {
        self.shortcut = Some(shortcut.into());

        self
    }
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let (bg, fg, muted) = if theme.is_dark() {
            (hex_hsla(0x26262c), hex_hsla(0xffffff), hex_hsla(0xa1a1aa))
        } else {
            (hex_hsla(0x18181b), hex_hsla(0xffffff), hex_hsla(0xa1a1aa))
        };

        let mut pill = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(9.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .bg(bg)
            .shadow(theme.shadow_popover.clone())
            .font(theme.ui_font())
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .child(self.label.clone());

        if let Some(shortcut) = &self.shortcut {
            pill = pill.child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(muted)
                    .child(shortcut.clone()),
            );
        }

        pill
    }
}

/// Builds a `.tooltip(...)` closure displaying a single label.
pub fn tooltip_text(
    label: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = label.into();

    move |_window, cx| cx.new(|_| TooltipView::new(text.clone())).into()
}

/// Builds a `.tooltip(...)` closure displaying a label alongside a shortcut hint.
pub fn tooltip_with_shortcut(
    label: impl Into<SharedString>,
    shortcut: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = label.into();
    let key = shortcut.into();

    move |_window, cx| {
        cx.new(|_| TooltipView::new(text.clone()).shortcut(key.clone()))
            .into()
    }
}
