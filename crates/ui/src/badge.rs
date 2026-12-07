use gpui::{
    App, FontWeight, Hsla, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window,
    div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::UiTone;
use crate::theme::{ActiveTheme, Theme};

/// Compact pill status badge using semantic surface tints.
#[derive(IntoElement)]
pub struct Badge {
    label: SharedString,
    tone: UiTone,
    icon: Option<IconName>,
}

impl Badge {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tone: UiTone::Neutral,
            icon: None,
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
}

impl RenderOnce for Badge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (bg, fg) = tone_colors(cx.theme(), self.tone);

        let mut badge = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(2.0))
            .rounded_full()
            .bg(bg)
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .flex_shrink_0();

        if let Some(icon) = self.icon {
            badge = badge.child(Icon::new(icon).size(px(11.0)).color(fg));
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
    monospace: bool,
}

impl Chip {
    pub fn code(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            accent: false,
            monospace: true,
        }
    }

    pub fn file(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            icon: Some(IconName::FileCode),
            accent: true,
            monospace: true,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);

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

        if self.monospace {
            chip = chip.font_family(theme.mono_font_family.clone());
        }

        if let Some(icon) = self.icon {
            chip = chip.child(Icon::new(icon).size(px(12.0)).color(fg));
        }

        chip.child(self.label)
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
        let theme = cx.theme();

        let color = match self.tone {
            UiTone::Neutral => theme.fg_muted,
            UiTone::Accent => theme.accent,
            UiTone::Ok => theme.ok,
            UiTone::Warn => theme.warn,
            UiTone::Danger => theme.danger,
        };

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

fn tone_colors(theme: &Theme, tone: UiTone) -> (Hsla, Hsla) {
    match tone {
        UiTone::Neutral => (theme.bg_control, theme.fg_muted),
        UiTone::Accent => (theme.accent_soft, theme.accent),
        UiTone::Ok => (theme.ok_soft, theme.ok),
        UiTone::Warn => (theme.warn_soft, theme.warn),
        UiTone::Danger => (theme.danger_soft, theme.danger),
    }
}
