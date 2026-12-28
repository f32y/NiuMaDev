//! Empty-state, loading-card, and centered status-placeholder primitives.

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, Pixels,
    RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::badge::Badge;
use crate::card::Card;
use crate::icon::{Icon, Spinner};
use crate::styled_ext::{StyledExt, UiTone, center_box, h_stack, text_el, v_flex, v_stack};
use crate::theme::ActiveTheme;

type DebugSelectorFn = Box<dyn FnOnce() -> String + 'static>;

enum EmptyStateIconStyle {
    CircleBadge,
    Tile,
    BorderedTile,
}

/// Centered placeholder shown when a list or view has no content yet.
#[derive(IntoElement)]
pub struct EmptyState {
    icon: IconName,
    title: SharedString,
    description: Option<SharedString>,
    description_max_width: Option<Pixels>,
    action: Option<AnyElement>,
    footer: Option<AnyElement>,
    compact: bool,
    muted_title: bool,
    icon_style: EmptyStateIconStyle,
    fill_parent: bool,
    fill_overlay: bool,
    debug_selector: Option<DebugSelectorFn>,
}

impl EmptyState {
    pub fn new(icon: IconName, title: impl Into<SharedString>) -> Self {
        Self {
            icon,
            title: title.into(),
            description: None,
            description_max_width: None,
            action: None,
            footer: None,
            compact: false,
            muted_title: false,
            icon_style: EmptyStateIconStyle::CircleBadge,
            fill_parent: false,
            fill_overlay: false,
            debug_selector: None,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn description_max_width(mut self, width: Pixels) -> Self {
        self.description_max_width = Some(width);
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());
        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn muted_title(mut self) -> Self {
        self.muted_title = true;
        self
    }

    /// Renders the icon inside a rounded-square control tile instead of a circular badge.
    pub fn icon_tile(mut self) -> Self {
        self.icon_style = EmptyStateIconStyle::Tile;
        self
    }

    /// Renders the icon inside a bordered rounded-square control tile.
    pub fn icon_tile_bordered(mut self) -> Self {
        self.icon_style = EmptyStateIconStyle::BorderedTile;
        self
    }

    pub fn fill_parent(mut self) -> Self {
        self.fill_parent = true;
        self
    }

    /// Positions the empty state as an absolute centered overlay covering its relative parent.
    pub fn fill_overlay(mut self) -> Self {
        self.fill_overlay = true;
        self
    }

    pub fn debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let (icon_bg, icon_fg) = UiTone::Neutral.soft_colors(theme);

        let icon_el = match self.icon_style {
            EmptyStateIconStyle::CircleBadge => {
                let (box_sz, glyph_sz) = if self.compact {
                    (32.0, 16.0)
                } else {
                    (36.0, 18.0)
                };

                center_box()
                    .size(px(box_sz))
                    .rounded_full()
                    .bg(icon_bg)
                    .child(Icon::new(self.icon).size(px(glyph_sz)).color(icon_fg))
            }
            EmptyStateIconStyle::Tile => {
                let (box_sz, glyph_sz) = if self.compact {
                    (36.0, 16.0)
                } else {
                    (40.0, 18.0)
                };

                center_box()
                    .size(px(box_sz))
                    .rounded(px(10.0))
                    .bg(theme.bg_control)
                    .child(
                        Icon::new(self.icon)
                            .size(px(glyph_sz))
                            .color(theme.fg_muted),
                    )
            }
            EmptyStateIconStyle::BorderedTile => {
                let (box_sz, glyph_sz) = if self.compact {
                    (36.0, 16.0)
                } else {
                    (40.0, 18.0)
                };

                center_box()
                    .size(px(box_sz))
                    .surface(10.0, theme.border_subtle, theme.bg_control)
                    .child(
                        Icon::new(self.icon)
                            .size(px(glyph_sz))
                            .color(theme.fg_muted),
                    )
            }
        };

        let (gap, title_size, title_weight) = if self.compact {
            (8.0, 12.5, FontWeight::MEDIUM)
        } else if matches!(self.icon_style, EmptyStateIconStyle::Tile) {
            (12.0, 13.5, FontWeight::SEMIBOLD)
        } else {
            (8.0, 14.0, FontWeight::MEDIUM)
        };

        let title_color = if self.muted_title {
            theme.fg_muted
        } else {
            theme.fg_primary
        };

        let mut column = v_stack(gap)
            .items_center()
            .justify_center()
            .child(icon_el)
            .child(
                text_el(title_size, title_color, self.title)
                    .line_height(px(18.0))
                    .font_weight(title_weight)
                    .text_center(),
            );

        if self.fill_overlay {
            column = column.absolute().inset_0().px(px(20.0));
        } else if self.fill_parent {
            column = column.size_full().pad_xy(20.0, 24.0);
        } else if self.compact {
            column = column.pad_xy(20.0, 16.0);
        } else {
            column = column.p(px(24.0));
        }

        if let Some(selector) = self.debug_selector {
            column = column.debug_selector(selector);
        }

        if let Some(description) = self.description {
            let mut desc = text_el(12.0, theme.fg_muted, description)
                .line_height(px(18.0))
                .text_center();

            if let Some(max_w) = self.description_max_width {
                desc = desc.max_w(max_w);
            }

            column = column.child(desc);
        }

        if let Some(action) = self.action {
            column = column.child(div().pt(px(4.0)).child(action));
        }

        if let Some(footer) = self.footer {
            column = column.child(footer);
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
