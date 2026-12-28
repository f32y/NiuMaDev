//! Empty-state, loading-card, and centered status-placeholder primitives.

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::badge::Badge;
use crate::card::Card;
use crate::icon::{Icon, Spinner};
use crate::styled_ext::{UiTone, center_box, h_stack, text_el, v_flex, v_stack};
use crate::theme::ActiveTheme;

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
        let (icon_bg, icon_fg) = UiTone::Neutral.soft_colors(theme);

        let mut column = v_stack(8.0)
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(
                center_box()
                    .size(px(36.0))
                    .rounded_full()
                    .bg(icon_bg)
                    .child(Icon::new(self.icon).size(px(18.0)).color(icon_fg)),
            )
            .child(text_el(14.0, theme.fg_primary, self.title).font_weight(FontWeight::MEDIUM));

        if let Some(description) = self.description {
            column = column.child(text_el(12.0, theme.fg_muted, description));
        }

        if let Some(action) = self.action {
            column = column.child(div().pt(px(4.0)).child(action));
        }

        column
    }
}

/// Centered placeholder card featuring a circular icon badge, heading stack, optional neutral
/// badges, and action buttons.
#[derive(IntoElement)]
pub struct StatusPlaceholderCard {
    icon: IconName,
    icon_tone: UiTone,
    title: SharedString,
    display_title: Option<SharedString>,
    subtitle: Option<SharedString>,
    badges: Vec<SharedString>,
    actions: Vec<AnyElement>,
    debug_selector: Option<&'static str>,
}

impl StatusPlaceholderCard {
    pub fn new(icon: IconName, title: impl Into<SharedString>) -> Self {
        Self {
            icon,
            icon_tone: UiTone::Neutral,
            title: title.into(),
            display_title: None,
            subtitle: None,
            badges: Vec::new(),
            actions: Vec::new(),
            debug_selector: None,
        }
    }

    pub fn icon_tone(mut self, tone: UiTone) -> Self {
        self.icon_tone = tone;
        self
    }

    pub fn display_title(mut self, text: impl Into<SharedString>) -> Self {
        self.display_title = Some(text.into());
        self
    }

    pub fn subtitle(mut self, text: impl Into<SharedString>) -> Self {
        self.subtitle = Some(text.into());
        self
    }

    pub fn badge(mut self, label: impl Into<SharedString>) -> Self {
        self.badges.push(label.into());
        self
    }

    pub fn action(mut self, element: impl IntoElement) -> Self {
        self.actions.push(element.into_any_element());
        self
    }

    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.debug_selector = Some(selector);
        self
    }
}

impl RenderOnce for StatusPlaceholderCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let (icon_bg, icon_fg) = self.icon_tone.soft_colors(theme);

        let mut text_stack = v_stack(4.0)
            .items_center()
            .child(text_el(16.0, theme.fg_primary, self.title).font_weight(FontWeight::SEMIBOLD));

        if let Some(display_title) = self.display_title {
            text_stack = text_stack.child(text_el(13.0, theme.fg_secondary, display_title));
        }

        if let Some(subtitle) = self.subtitle {
            text_stack = text_stack.child(text_el(12.0, theme.fg_muted, subtitle));
        }

        let mut content = v_stack(14.0)
            .items_center()
            .child(
                center_box()
                    .size(px(44.0))
                    .rounded_full()
                    .bg(icon_bg)
                    .child(Icon::new(self.icon).size(px(20.0)).color(icon_fg)),
            )
            .child(text_stack);

        if !self.badges.is_empty() {
            let mut row = h_stack(8.0);

            for label in self.badges {
                row = row.child(Badge::new(label).tone(UiTone::Neutral));
            }

            content = content.child(row);
        }

        if !self.actions.is_empty() {
            let mut row = h_stack(8.0);

            for action in self.actions {
                row = row.child(action);
            }

            content = content.child(row);
        }

        let mut wrapper = div().w_full().max_w(px(460.0));

        if let Some(selector) = self.debug_selector {
            wrapper = wrapper.debug_selector(move || selector.to_string());
        }

        v_flex()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(wrapper.child(Card::new().padding(24.0).child(content)))
    }
}

/// Centered hairline loading card displaying a spinner, title, and optional description.
#[derive(IntoElement)]
pub struct LoadingCard {
    title: SharedString,
    description: Option<SharedString>,
    padding: f32,
}

impl LoadingCard {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            description: None,
            padding: 20.0,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn optional_description(mut self, description: Option<SharedString>) -> Self {
        self.description = description;
        self
    }

    pub fn padding(mut self, padding: f32) -> Self {
        self.padding = padding;
        self
    }
}

impl RenderOnce for LoadingCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut content = v_stack(8.0)
            .items_center()
            .child(Spinner::new().size(px(20.0)).color(theme.fg_muted))
            .child(text_el(13.0, theme.fg_primary, self.title).font_weight(FontWeight::SEMIBOLD));

        if let Some(desc) = self.description {
            content = content.child(text_el(11.5, theme.fg_muted, desc));
        }

        Card::new().hairline().padding(self.padding).child(content)
    }
}
