//! Reusable drag preview pill and 6-dot drag grip primitives.

use gpui::{
    AnyElement, App, Hsla, IntoElement, ParentElement, Pixels, Point, RenderOnce, SharedString,
    Styled, Window, div, px,
};

use crate::theme::ActiveTheme;

/// Floating cursor-following drag preview pill used by sidebar tabs, queued prompts, and
/// reorderable lists.
#[derive(IntoElement)]
pub struct DragPreviewPill {
    leading: Option<AnyElement>,
    label: SharedString,
    max_width: Option<Pixels>,
    accent_border: bool,
    cursor_offset: Option<Point<Pixels>>,
}

impl DragPreviewPill {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            leading: None,
            label: label.into(),
            max_width: None,
            accent_border: false,
            cursor_offset: None,
        }
    }

    pub fn leading(mut self, element: impl IntoElement) -> Self {
        self.leading = Some(element.into_any_element());

        self
    }

    pub fn max_width(mut self, width: Pixels) -> Self {
        self.max_width = Some(width);

        self
    }

    /// Uses `theme.accent` (strong border) instead of `theme.accent_border`.
    pub fn strong_accent_border(mut self) -> Self {
        self.accent_border = true;

        self
    }

    pub fn cursor_offset(mut self, offset: Point<Pixels>) -> Self {
        self.cursor_offset = Some(offset);

        self
    }
}

impl RenderOnce for DragPreviewPill {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let border_color = if self.accent_border {
            theme.accent
        } else {
            theme.accent_border
        };

        let mut pill = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(border_color)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone());

        if let Some(leading) = self.leading {
            pill = pill.child(leading);
        }

        pill = pill.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(12.5))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(self.label),
        );

        if let Some(max_w) = self.max_width {
            pill = pill.max_w(max_w);
        }

        if let Some(offset) = self.cursor_offset {
            div()
                .pl(offset.x + px(12.0))
                .pt(offset.y + px(8.0))
                .child(pill)
                .into_any_element()
        } else {
            pill.into_any_element()
        }
    }
}

/// Compact 2x3 dot matrix drag handle.
#[derive(IntoElement)]
pub struct DragGrip {
    color: Hsla,
}

impl DragGrip {
    pub fn new(color: Hsla) -> Self {
        Self { color }
    }
}

impl RenderOnce for DragGrip {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let color = self.color;
        let dot = || div().size(px(2.0)).rounded_full().bg(color);

        div()
            .flex()
            .gap(px(2.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(dot())
                    .child(dot())
                    .child(dot()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(dot())
                    .child(dot())
                    .child(dot()),
            )
    }
}
