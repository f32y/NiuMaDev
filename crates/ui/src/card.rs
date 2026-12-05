use gpui::{
    AnyElement, App, FontWeight, IntoElement, ParentElement, RenderOnce, SharedString, Styled,
    Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::UiTone;
use crate::theme::ActiveTheme;

/// Rounded inset main canvas panel seated inside the unified outer chrome frame.
#[derive(IntoElement)]
pub struct InsetCanvas {
    children: Vec<AnyElement>,
}

impl InsetCanvas {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());

        self
    }
}

impl Default for InsetCanvas {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for InsetCanvas {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut canvas = div()
            .flex()
            .flex_col()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_canvas)
            .overflow_hidden();

        for child in self.children {
            canvas = canvas.child(child);
        }

        canvas
    }
}

/// Clean rounded card container used for summaries, diff rollups, and dialogs.
#[derive(IntoElement)]
pub struct Card {
    elevated: bool,
    padding: f32,
    children: Vec<AnyElement>,
}

impl Card {
    pub fn new() -> Self {
        Self {
            elevated: false,
            padding: 14.0,
            children: Vec::new(),
        }
    }

    pub fn elevated(mut self) -> Self {
        self.elevated = true;

        self
    }

    pub fn padding(mut self, padding: f32) -> Self {
        self.padding = padding;

        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());

        self
    }
}

impl Default for Card {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Card {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut card = div()
            .flex()
            .flex_col()
            .w_full()
            .p(px(self.padding))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel);

        if self.elevated {
            card = card.shadow(theme.shadow_card.clone());
        }

        for child in self.children {
            card = card.child(child);
        }

        card
    }
}

/// Semantic inline banner for warnings, errors, and informational notices.
#[derive(IntoElement)]
pub struct Banner {
    tone: UiTone,
    title: Option<SharedString>,
    message: SharedString,
}

impl Banner {
    pub fn new(tone: UiTone, message: impl Into<SharedString>) -> Self {
        Self {
            tone,
            title: None,
            message: message.into(),
        }
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());

        self
    }
}

impl RenderOnce for Banner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let (bg, fg, icon) = match self.tone {
            UiTone::Neutral => (theme.bg_control, theme.fg_primary, IconName::Info),
            UiTone::Accent => (theme.accent_soft, theme.accent, IconName::Info),
            UiTone::Ok => (theme.ok_soft, theme.ok, IconName::CircleCheck),
            UiTone::Warn => (theme.warn_soft, theme.warn, IconName::TriangleAlert),
            UiTone::Danger => (theme.danger_soft, theme.danger, IconName::CircleAlert),
        };

        let mut text_col = div().flex().flex_col().gap(px(2.0)).flex_1().min_w_0();

        if let Some(title) = self.title {
            text_col = text_col.child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child(title),
            );
        }

        text_col = text_col.child(
            div()
                .text_size(px(12.0))
                .text_color(theme.fg_primary)
                .child(self.message),
        );

        div()
            .flex()
            .items_start()
            .gap(px(10.0))
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(10.0))
            .bg(bg)
            .border_1()
            .border_color(fg.opacity(0.22))
            .child(
                div()
                    .pt(px(1.0))
                    .child(Icon::new(icon).size(px(15.0)).color(fg)),
            )
            .child(text_col)
    }
}

/// 1px hairline divider.
#[derive(IntoElement)]
pub struct Divider {
    vertical: bool,
}

impl Divider {
    pub fn horizontal() -> Self {
        Self { vertical: false }
    }

    pub fn vertical() -> Self {
        Self { vertical: true }
    }
}

impl RenderOnce for Divider {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = cx.theme().border_subtle;

        if self.vertical {
            div().w(px(1.0)).h_full().bg(color).flex_shrink_0()
        } else {
            div().w_full().h(px(1.0)).bg(color).flex_shrink_0()
        }
    }
}

/// Centered placeholder shown when a list or view has no content yet.
#[derive(IntoElement)]
pub struct EmptyState {
    icon: IconName,
    title: SharedString,
    description: Option<SharedString>,
    action: Option<AnyElement>,
}

impl EmptyState {
    pub fn new(icon: IconName, title: impl Into<SharedString>) -> Self {
        Self {
            icon,
            title: title.into(),
            description: None,
            action: None,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());

        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());

        self
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut column = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .p(px(24.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(36.0))
                    .rounded_full()
                    .bg(theme.bg_control)
                    .child(Icon::new(self.icon).size(px(18.0)).color(theme.fg_muted)),
            )
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(self.title),
            );

        if let Some(description) = self.description {
            column = column.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(description),
            );
        }

        if let Some(action) = self.action {
            column = column.child(div().pt(px(6.0)).child(action));
        }

        column
    }
}
