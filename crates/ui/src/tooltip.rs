use gpui::{
    AnyView, App, AppContext, Context, Div, FontWeight, IntoElement, ParentElement, Render,
    SharedString, Styled, Window, px,
};

use crate::popover_menu::popover_surface_div;
use crate::styled_ext::{StyledExt, text_el};
use crate::theme::{ActiveTheme, Theme};

/// Builds the themed floating surface container shared by standard and custom tooltips.
pub fn tooltip_surface(theme: &Theme) -> Div {
    popover_surface_div(theme)
        .rounded(px(8.0))
        .font(theme.ui_font())
        .text_color(theme.fg_primary)
}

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

        let mut pill = tooltip_surface(theme)
            .flex()
            .items_center()
            .gap(px(6.0))
            .pad_xy(9.0, 5.0)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .child(self.label.clone());

        if let Some(shortcut) = &self.shortcut {
            pill = pill.child(
                text_el(11.0, theme.fg_muted, shortcut.clone()).font_weight(FontWeight::NORMAL),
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
