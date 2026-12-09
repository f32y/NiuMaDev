use gpui::{
    AnyView, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::card::SurfaceRim;
use crate::icon::{Icon, Spinner};
use crate::styled_ext::{Disableable, Selectable, UiSize};
use crate::theme::{ActiveTheme, Theme};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type TooltipBuilder = Box<dyn Fn(&mut Window, &mut App) -> AnyView + 'static>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    #[default]
    Soft,
    Outline,
    Ghost,
    Warning,
    Danger,
}

/// Stateless Antigravity-style action button defaulting to a full capsule pill.
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: Option<SharedString>,
    leading_icon: Option<IconName>,
    trailing_icon: Option<IconName>,
    variant: ButtonVariant,
    size: UiSize,
    pill: bool,
    loading: bool,
    disabled: bool,
    selected: bool,
    on_click: Option<ClickHandler>,
    tooltip: Option<TooltipBuilder>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: Some(label.into()),
            leading_icon: None,
            trailing_icon: None,
            variant: ButtonVariant::Soft,
            size: UiSize::Md,
            pill: true,
            loading: false,
            disabled: false,
            selected: false,
            on_click: None,
            tooltip: None,
        }
    }

    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;

        self
    }

    pub fn primary(mut self) -> Self {
        self.variant = ButtonVariant::Primary;

        self
    }

    pub fn secondary(mut self) -> Self {
        self.variant = ButtonVariant::Secondary;

        self
    }

    pub fn soft(mut self) -> Self {
        self.variant = ButtonVariant::Soft;

        self
    }

    pub fn outline(mut self) -> Self {
        self.variant = ButtonVariant::Outline;

        self
    }

    pub fn ghost(mut self) -> Self {
        self.variant = ButtonVariant::Ghost;

        self
    }

    pub fn warning(mut self) -> Self {
        self.variant = ButtonVariant::Warning;

        self
    }

    pub fn danger(mut self) -> Self {
        self.variant = ButtonVariant::Danger;

        self
    }

    pub fn size(mut self, size: UiSize) -> Self {
        self.size = size;

        self
    }

    pub fn pill(mut self) -> Self {
        self.pill = true;

        self
    }

    pub fn rounded_rect(mut self) -> Self {
        self.pill = false;

        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.leading_icon = Some(icon);

        self
    }

    pub fn trailing_icon(mut self, icon: IconName) -> Self {
        self.trailing_icon = Some(icon);

        self
    }

    pub fn loading(mut self, loading: bool) -> Self {
        self.loading = loading;

        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));

        self
    }

    pub fn tooltip(mut self, builder: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self {
        self.tooltip = Some(Box::new(builder));

        self
    }
}

impl Disableable for Button {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl Selectable for Button {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;

        self
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let style = resolve_button_colors(theme, self.variant, self.selected);
        let inactive = self.disabled || self.loading;

        let mut element = div()
            .id(self.id)
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .h(self.size.height())
            .px(self.size.padding_x())
            .bg(style.bg)
            .text_color(style.fg)
            .text_size(self.size.text_size())
            .font_weight(FontWeight::MEDIUM)
            .flex_shrink_0();

        let corner_radius = if self.pill {
            self.size.height() * 0.5
        } else {
            px(8.0)
        };

        if self.pill {
            element = element.rounded_full();
        } else {
            element = element.rounded(px(8.0));
        }

        if let Some(border) = style.border {
            element = element.border_1().border_color(border);
        }

        if style.use_shadow && !inactive {
            if self.variant == ButtonVariant::Primary {
                element = element.shadow(theme.shadow_send_button.clone()).child(
                    SurfaceRim::button_bevel(
                        corner_radius,
                        theme.button_bevel_top,
                        theme.button_bevel_bottom,
                    ),
                );
            } else {
                element = element.shadow(theme.shadow_button.clone());
            }
        }

        if inactive {
            element = element.opacity(0.5);
        } else {
            let hover_bg = style.hover_bg;
            let hover_fg = style.hover_fg;

            element = element
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg));

            if let Some(handler) = self.on_click {
                element = element.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        if let Some(builder) = self.tooltip {
            element = element.tooltip(move |window, cx| builder(window, cx));
        }

        if self.loading {
            element = element.child(Spinner::new().size(self.size.icon_size()).color(style.fg));
        } else if let Some(icon) = self.leading_icon {
            element = element.child(Icon::new(icon).size(self.size.icon_size()).color(style.fg));
        }

        if let Some(label) = self.label {
            element = element.child(label);
        }

        if let Some(icon) = self.trailing_icon {
            element = element.child(Icon::new(icon).size(self.size.icon_size()).color(style.fg));
        }

        element
    }
}

/// Square or circular icon-only button for titlebars, toolbars, and composer actions.
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: IconName,
    variant: ButtonVariant,
    size: UiSize,
    rounded_full: bool,
    disabled: bool,
    selected: bool,
    on_click: Option<ClickHandler>,
    tooltip: Option<TooltipBuilder>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: IconName) -> Self {
        Self {
            id: id.into(),
            icon,
            variant: ButtonVariant::Ghost,
            size: UiSize::Md,
            rounded_full: false,
            disabled: false,
            selected: false,
            on_click: None,
            tooltip: None,
        }
    }

    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;

        self
    }

    pub fn primary(mut self) -> Self {
        self.variant = ButtonVariant::Primary;

        self
    }

    pub fn soft(mut self) -> Self {
        self.variant = ButtonVariant::Soft;

        self
    }

    pub fn outline(mut self) -> Self {
        self.variant = ButtonVariant::Outline;

        self
    }

    pub fn ghost(mut self) -> Self {
        self.variant = ButtonVariant::Ghost;

        self
    }

    pub fn size(mut self, size: UiSize) -> Self {
        self.size = size;

        self
    }

    pub fn rounded_full(mut self) -> Self {
        self.rounded_full = true;

        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));

        self
    }

    pub fn tooltip(mut self, builder: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self {
        self.tooltip = Some(Box::new(builder));

        self
    }
}

impl Disableable for IconButton {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl Selectable for IconButton {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;

        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let style = resolve_button_colors(theme, self.variant, self.selected);
        let side = self.size.height();

        let mut element = div()
            .id(self.id)
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size(side)
            .bg(style.bg)
            .flex_shrink_0();

        let corner_radius = if self.rounded_full {
            side * 0.5
        } else {
            px(8.0)
        };

        if self.rounded_full {
            element = element.rounded_full();
        } else {
            element = element.rounded(px(8.0));
        }

        if let Some(border) = style.border {
            element = element.border_1().border_color(border);
        }

        if style.use_shadow && !self.disabled {
            if self.variant == ButtonVariant::Primary {
                element = element.shadow(theme.shadow_send_button.clone()).child(
                    SurfaceRim::button_bevel(
                        corner_radius,
                        theme.button_bevel_top,
                        theme.button_bevel_bottom,
                    ),
                );
            } else {
                element = element.shadow(theme.shadow_button.clone());
            }
        }

        if self.disabled {
            element = element.opacity(0.45);
        } else {
            let hover_bg = style.hover_bg;

            element = element.cursor_pointer().hover(move |s| s.bg(hover_bg));

            if let Some(handler) = self.on_click {
                element = element.on_click(move |event, window, cx| handler(event, window, cx));
            }
        }

        if let Some(builder) = self.tooltip {
            element = element.tooltip(move |window, cx| builder(window, cx));
        }

        element.child(
            Icon::new(self.icon)
                .size(self.size.icon_size())
                .color(style.fg),
        )
    }
}

struct ResolvedButtonColors {
    bg: Hsla,
    hover_bg: Hsla,
    fg: Hsla,
    hover_fg: Hsla,
    border: Option<Hsla>,
    use_shadow: bool,
}

fn resolve_button_colors(
    theme: &Theme,
    variant: ButtonVariant,
    selected: bool,
) -> ResolvedButtonColors {
    match variant {
        ButtonVariant::Primary => ResolvedButtonColors {
            bg: theme.accent,
            hover_bg: theme.accent_hover,
            fg: theme.accent_fg,
            hover_fg: theme.accent_fg,
            border: None,
            use_shadow: true,
        },
        ButtonVariant::Secondary | ButtonVariant::Soft => ResolvedButtonColors {
            bg: if selected {
                theme.bg_control_hover
            } else {
                theme.bg_control
            },
            hover_bg: theme.bg_control_hover,
            fg: if selected {
                theme.fg_primary
            } else {
                theme.fg_secondary
            },
            hover_fg: theme.fg_primary,
            border: None,
            use_shadow: false,
        },
        ButtonVariant::Outline => ResolvedButtonColors {
            bg: if selected {
                theme.bg_control
            } else {
                theme.bg_panel
            },
            hover_bg: theme.bg_control,
            fg: theme.fg_primary,
            hover_fg: theme.fg_primary,
            border: Some(theme.border_strong),
            use_shadow: false,
        },
        ButtonVariant::Ghost => ResolvedButtonColors {
            bg: if selected {
                theme.bg_control
            } else {
                Hsla::transparent_black()
            },
            hover_bg: theme.bg_control,
            fg: if selected {
                theme.fg_primary
            } else {
                theme.fg_muted
            },
            hover_fg: theme.fg_primary,
            border: None,
            use_shadow: false,
        },
        ButtonVariant::Warning => ResolvedButtonColors {
            bg: theme.warn_soft,
            hover_bg: theme.warn.opacity(0.22),
            fg: theme.warn,
            hover_fg: theme.warn,
            border: None,
            use_shadow: false,
        },
        ButtonVariant::Danger => ResolvedButtonColors {
            bg: theme.danger_soft,
            hover_bg: theme.danger.opacity(0.20),
            fg: theme.danger,
            hover_fg: theme.danger,
            border: None,
            use_shadow: false,
        },
    }
}
