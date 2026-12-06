use gpui::{
    App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::{IconName, ProviderLogo};
use crate::icon::{Icon, ProviderIcon};
use crate::styled_ext::Selectable;
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

enum ChoiceCardIcon {
    Icon(IconName),
    Provider(Option<ProviderLogo>),
}

/// Large rounded visual selection card with soft accent highlight when active.
#[derive(IntoElement)]
pub struct ChoiceCard {
    id: ElementId,
    icon: Option<ChoiceCardIcon>,
    title: SharedString,
    description: SharedString,
    selected: bool,
    on_click: Option<ClickHandler>,
}

impl ChoiceCard {
    pub fn new(
        id: impl Into<ElementId>,
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            icon: None,
            title: title.into(),
            description: description.into(),
            selected: false,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(ChoiceCardIcon::Icon(icon));

        self
    }

    pub fn provider_logo(mut self, logo: Option<ProviderLogo>) -> Self {
        self.icon = Some(ChoiceCardIcon::Provider(logo));

        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));

        self
    }
}

impl Selectable for ChoiceCard {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;

        self
    }
}

impl RenderOnce for ChoiceCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let bg = if self.selected {
            theme.accent_soft
        } else {
            theme.bg_panel
        };

        let border = if self.selected {
            theme.accent_border
        } else {
            theme.border_subtle
        };

        let hover_border = if self.selected {
            theme.accent_border
        } else {
            theme.border_strong
        };

        let icon_color = if self.selected {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let mut card = div()
            .id(self.id)
            .flex()
            .flex_col()
            .flex_1()
            .gap(px(6.0))
            .p(px(14.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(border)
            .bg(bg)
            .cursor_pointer()
            .hover(move |s| s.border_color(hover_border));

        match self.icon {
            Some(ChoiceCardIcon::Icon(icon)) => {
                card = card.child(Icon::new(icon).size(px(16.0)).color(icon_color));
            }
            Some(ChoiceCardIcon::Provider(logo)) => {
                card = card.child(ProviderIcon::new(logo).size(px(16.0)).color(icon_color));
            }
            None => {}
        }

        card = card
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(self.title),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.fg_muted)
                    .child(self.description),
            );

        if let Some(handler) = self.on_click {
            card = card.on_click(move |event, window, cx| handler(event, window, cx));
        }

        card
    }
}
