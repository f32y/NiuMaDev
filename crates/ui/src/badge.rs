use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled,
    Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::UiTone;
use crate::theme::ActiveTheme;

type ChipRemoveHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Compact pill status badge using semantic surface tints.
#[derive(IntoElement)]
pub struct Badge {
    label: SharedString,
    tone: UiTone,
    icon: Option<IconName>,
    leading: Option<AnyElement>,
    compact: bool,
}

impl Badge {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tone: UiTone::Neutral,
            icon: None,
            leading: None,
            compact: false,
        }
    }

    pub fn tone(mut self, tone: UiTone) -> Self {
        self.tone = tone;

        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);

        self
    }

    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());

        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;

        self
    }
}

impl RenderOnce for Badge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (bg, fg) = self.tone.soft_colors(cx.theme());
        let (px_val, py_val, text_sz, icon_sz) = if self.compact {
            (6.0, 1.0, 10.5, 10.5)
        } else {
            (8.0, 2.0, 11.0, 11.0)
        };

        let mut badge = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(px_val))
            .py(px(py_val))
            .rounded_full()
            .bg(bg)
            .text_size(px(text_sz))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .flex_shrink_0();

        if let Some(leading) = self.leading {
            badge = badge.child(leading);
        } else if let Some(icon) = self.icon {
            badge = badge.child(Icon::new(icon).size(px(icon_sz)).color(fg));
        }

        badge.child(self.label)
    }
}

/// Inline code or file-reference chip matching the soft cool-gray transcript pills.
#[derive(IntoElement)]
pub struct Chip {
    label: SharedString,
    icon: Option<IconName>,
    accent: bool,
    bordered: bool,
    proportional: bool,
    remove: Option<(ElementId, ChipRemoveHandler)>,
}

impl Chip {
    pub fn code(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            accent: false,
            bordered: false,
            proportional: false,
            remove: None,
        }
    }

    pub fn file(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            icon: Some(IconName::FileCode),
            accent: true,
            bordered: false,
            proportional: false,
            remove: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);

        self
    }

    pub fn bordered(mut self) -> Self {
        self.bordered = true;

        self
    }

    pub fn proportional(mut self) -> Self {
        self.proportional = true;

        self
    }

    pub fn on_remove(
        mut self,
        id: impl Into<ElementId>,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.remove = Some((id.into(), Box::new(handler)));

        self
    }
}

impl RenderOnce for Chip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let fg = if self.accent {
            theme.accent
        } else {
            theme.fg_primary
        };

        let mut chip = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(6.0))
            .py(px(1.5))
            .rounded(px(5.0))
            .bg(theme.bg_inline_code)
            .text_size(px(12.0))
            .text_color(fg)
            .flex_shrink_0();

        if !self.proportional {
            chip = chip.font_family(theme.mono_font_family.clone());
        }

        if self.bordered {
            chip = chip.border_1().border_color(theme.border_subtle);
        }

        if let Some(icon) = self.icon {
            chip = chip.child(Icon::new(icon).size(px(12.0)).color(fg));
        }

        chip = chip.child(self.label);

        if let Some((remove_id, on_remove)) = self.remove {
            let hover_bg = theme.bg_control_hover;
            let muted = theme.fg_muted;

            chip = chip.child(
                div()
                    .id(remove_id)
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(16.0))
                    .rounded_full()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |event, window, cx| {
                        cx.stop_propagation();

                        on_remove(event, window, cx);
                    })
                    .child(Icon::new(IconName::X).size(px(10.0)).color(muted)),
            );
        }

        chip
    }
}

/// Small semantic status dot.
#[derive(IntoElement)]
pub struct StatusDot {
    tone: UiTone,
    size: f32,
}

impl StatusDot {
    pub fn new(tone: UiTone) -> Self {
        Self { tone, size: 7.0 }
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;

        self
    }
}

impl RenderOnce for StatusDot {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.tone.color(cx.theme());

        div()
            .size(px(self.size))
            .rounded_full()
            .bg(color)
            .flex_shrink_0()
    }
}

/// Compact keycap label for shortcut hints.
#[derive(IntoElement)]
pub struct Kbd {
    label: SharedString,
}

impl Kbd {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
        }
    }
}

impl RenderOnce for Kbd {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        div()
            .flex()
            .items_center()
            .justify_center()
            .px(px(6.0))
            .py(px(2.0))
            .rounded(px(5.0))
            .bg(theme.bg_control)
            .border_1()
            .border_color(theme.border_subtle)
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_muted)
            .flex_shrink_0()
            .child(self.label)
    }
}
