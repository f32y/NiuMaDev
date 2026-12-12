//! Centered status/placeholder card for hibernated sessions, error states, and empty panes.

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::badge::Badge;
use crate::card::Card;
use crate::icon::Icon;
use crate::styled_ext::UiTone;
use crate::theme::ActiveTheme;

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

    pub fn badges(mut self, labels: impl IntoIterator<Item = SharedString>) -> Self {
        self.badges.extend(labels);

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

        let (icon_bg, icon_fg) = match self.icon_tone {
            UiTone::Danger => (theme.danger_soft, theme.danger),
            UiTone::Warn => (theme.warn_soft, theme.warn),
            UiTone::Accent => (theme.accent_soft, theme.accent),
            UiTone::Ok => (theme.ok_soft, theme.ok),
            UiTone::Neutral => (theme.bg_control, theme.fg_secondary),
        };

        let mut text_stack = div().flex().flex_col().items_center().gap(px(4.0)).child(
            div()
                .text_size(px(16.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(self.title),
        );

        if let Some(display_title) = self.display_title {
            text_stack = text_stack.child(
                div()
                    .text_size(px(13.0))
                    .text_color(theme.fg_secondary)
                    .child(display_title),
            );
        }

        if let Some(subtitle) = self.subtitle {
            text_stack = text_stack.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(subtitle),
            );
        }

        let mut content = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(44.0))
                    .rounded_full()
                    .bg(icon_bg)
                    .child(Icon::new(self.icon).size(px(20.0)).color(icon_fg)),
            )
            .child(text_stack);

        if !self.badges.is_empty() {
            let mut row = div().flex().items_center().gap(px(8.0));

            for label in self.badges {
                row = row.child(Badge::new(label).tone(UiTone::Neutral));
            }

            content = content.child(row);
        }

        if !self.actions.is_empty() {
            let mut row = div().flex().items_center().gap(px(8.0));

            for action in self.actions {
                row = row.child(action);
            }

            content = content.child(row);
        }

        let mut wrapper = div().w_full().max_w(px(460.0));

        if let Some(selector) = self.debug_selector {
            wrapper = wrapper.debug_selector(move || selector.to_string());
        }

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(wrapper.child(Card::new().padding(24.0).child(content)))
    }
}
