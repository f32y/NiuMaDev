use gpui::{
    AnyView, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement,
    Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::{Icon, Spinner};
use crate::styled_ext::{DISABLED_OPACITY, Disableable, Selectable, UiSize, center_box, h_stack};
use crate::surface::SurfaceRim;
use crate::theme::{ActiveTheme, Theme};
use crate::tooltip::tooltip_text;

const BUTTON_HOVER_GROUP: SharedString = SharedString::new_static("nmd-btn");

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type TooltipBuilder = Box<dyn Fn(&mut Window, &mut App) -> AnyView + 'static>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ButtonVariant {
    Primary,
    #[default]
    Secondary,
    Outline,
    Ghost,
    Warning,
    Danger,
}

struct ButtonCommon {
    id: ElementId,
    variant: ButtonVariant,
    size: UiSize,
    disabled: bool,
    selected: bool,
    stop_propagation: bool,
    prevent_default: bool,
    debug_selector: Option<DebugSelectorFn>,
    on_click: Option<ClickHandler>,
    tooltip: Option<TooltipBuilder>,
}

impl ButtonCommon {
    fn new(id: ElementId, variant: ButtonVariant) -> Self {
        Self {
            id,
            variant,
            size: UiSize::Md,
            disabled: false,
            selected: false,
            stop_propagation: false,
            prevent_default: false,
            debug_selector: None,
            on_click: None,
            tooltip: None,
        }
    }
}

macro_rules! impl_button_common_builders {
    ($ty:ty) => {
        impl $ty {
            pub fn variant(mut self, variant: ButtonVariant) -> Self {
                self.common.variant = variant;
                self
            }

            pub fn primary(mut self) -> Self {
                self.common.variant = ButtonVariant::Primary;
                self
            }

            pub fn secondary(mut self) -> Self {
                self.common.variant = ButtonVariant::Secondary;
                self
            }

            pub fn outline(mut self) -> Self {
                self.common.variant = ButtonVariant::Outline;
                self
            }

            pub fn ghost(mut self) -> Self {
                self.common.variant = ButtonVariant::Ghost;
                self
            }

            pub fn warning(mut self) -> Self {
                self.common.variant = ButtonVariant::Warning;
                self
            }

            pub fn danger(mut self) -> Self {
                self.common.variant = ButtonVariant::Danger;
                self
            }

            pub fn size(mut self, size: UiSize) -> Self {
                self.common.size = size;
                self
            }

            pub fn stop_propagation(mut self) -> Self {
                self.common.stop_propagation = true;
                self
            }

            pub fn prevent_default(mut self) -> Self {
                self.common.prevent_default = true;
                self
            }

            pub fn debug_selector(self, selector: impl Fn() -> String + 'static) -> Self {
                self.debug_selector_boxed(Box::new(selector))
            }

            #[inline(never)]
            fn debug_selector_boxed(mut self, selector: DebugSelectorFn) -> Self {
                self.common.debug_selector = Some(selector);
                self
            }

            pub fn on_click(
                self,
                handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
            ) -> Self {
                self.on_click_boxed(Box::new(handler))
            }

            #[inline(never)]
            fn on_click_boxed(mut self, handler: ClickHandler) -> Self {
                self.common.on_click = Some(handler);
                self
            }

            pub fn tooltip(
                self,
                builder: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
            ) -> Self {
                self.tooltip_boxed(Box::new(builder))
            }

            pub fn tooltip_text(self, text: impl Into<SharedString>) -> Self {
                self.tooltip(tooltip_text(text.into()))
            }

            #[inline(never)]
            fn tooltip_boxed(mut self, builder: TooltipBuilder) -> Self {
                self.common.tooltip = Some(builder);
                self
            }
        }

        impl Disableable for $ty {
            fn disabled(mut self, disabled: bool) -> Self {
                self.common.disabled = disabled;
                self
            }
        }

        impl Selectable for $ty {
            fn selected(mut self, selected: bool) -> Self {
                self.common.selected = selected;
                self
            }
        }
    };
}

/// Stateless Antigravity-style action button defaulting to a full capsule pill.
#[derive(IntoElement)]
pub struct Button {
    common: ButtonCommon,
    label: SharedString,
    leading_icon: Option<IconName>,
    trailing_icon: Option<IconName>,
    pill: bool,
    loading: bool,
}

impl_button_common_builders!(Button);

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new_inner(id.into(), label.into())
    }

    #[inline(never)]
    fn new_inner(id: ElementId, label: SharedString) -> Self {
        Self {
            common: ButtonCommon::new(id, ButtonVariant::Secondary),
            label,
            leading_icon: None,
            trailing_icon: None,
            pill: true,
            loading: false,
        }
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
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let style = resolve_button_colors(theme, self.common.variant, self.common.selected);
        let size = self.common.size;
        let inactive = self.common.disabled || self.loading;

        let mut element = apply_button_chrome(
            h_stack(6.0)
                .id(self.common.id)
                .relative()
                .justify_center()
                .h(size.height())
                .px(size.padding_x())
                .text_color(style.fg)
                .text_size(size.text_size())
                .font_weight(FontWeight::MEDIUM)
                .flex_shrink_0(),
            theme,
            self.common.variant,
            &style,
            self.pill,
            size.height(),
            inactive,
            self.common.stop_propagation,
            self.common.prevent_default,
            self.common.debug_selector,
            self.common.on_click,
            self.common.tooltip,
        );

        let icon_hover_fg = (!inactive && style.hover_fg != style.fg).then_some(style.hover_fg);

        if icon_hover_fg.is_some()
            && !self.loading
            && (self.leading_icon.is_some() || self.trailing_icon.is_some())
        {
            element = element.group(BUTTON_HOVER_GROUP);
        }

        if self.loading {
            element = element.child(Spinner::new().size(size.icon_size()).color(style.fg));
        } else if let Some(icon) = self.leading_icon {
            let mut icon_el = Icon::new(icon).size(size.icon_size()).color(style.fg);
            if let Some(hover_fg) = icon_hover_fg {
                icon_el = icon_el.group_hover_color(BUTTON_HOVER_GROUP, hover_fg);
            }
            element = element.child(icon_el);
        }

        element = element.child(self.label);

        if let Some(icon) = self.trailing_icon {
            let mut icon_el = Icon::new(icon).size(size.icon_size()).color(style.fg);
            if let Some(hover_fg) = icon_hover_fg {
                icon_el = icon_el.group_hover_color(BUTTON_HOVER_GROUP, hover_fg);
            }
            element = element.child(icon_el);
        }

        element
    }
}

/// Square or circular icon-only button for titlebars, toolbars, and composer actions.
#[derive(IntoElement)]
pub struct IconButton {
    common: ButtonCommon,
    icon: IconName,
    icon_color: Option<Hsla>,
    hover_icon_color: Option<Hsla>,
    hover_bg: Option<Hsla>,
    icon_size: Option<Pixels>,
    accent_selected: bool,
    indicator_dot: Option<Hsla>,
    rounded_full: bool,
}

impl_button_common_builders!(IconButton);

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: IconName) -> Self {
        Self::new_inner(id.into(), icon)
    }

    #[inline(never)]
    fn new_inner(id: ElementId, icon: IconName) -> Self {
        Self {
            common: ButtonCommon::new(id, ButtonVariant::Ghost),
            icon,
            icon_color: None,
            hover_icon_color: None,
            hover_bg: None,
            icon_size: None,
            accent_selected: false,
            indicator_dot: None,
            rounded_full: false,
        }
    }

    pub fn icon_color(mut self, color: Hsla) -> Self {
        self.icon_color = Some(color);
        self
    }

    pub fn hover_icon_color(mut self, color: Hsla) -> Self {
        self.hover_icon_color = Some(color);
        self
    }

    pub fn hover_bg(mut self, color: Hsla) -> Self {
        self.hover_bg = Some(color);
        self
    }

    pub fn icon_size(mut self, size: Pixels) -> Self {
        self.icon_size = Some(size);
        self
    }

    /// Highlights the active toggle state with `theme.accent_soft` fill and `theme.accent` icon tint.
    pub fn accent_selected(mut self, active: bool) -> Self {
        self.accent_selected = active;
        self
    }

    /// Renders a small status indicator dot at the top-right corner of the button.
    pub fn indicator_dot(mut self, color: Option<Hsla>) -> Self {
        self.indicator_dot = color;
        self
    }

    pub fn rounded_full(mut self) -> Self {
        self.rounded_full = true;
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let mut style = resolve_button_colors(theme, self.common.variant, self.common.selected);

        if self.accent_selected {
            style.bg = theme.accent_soft;
            style.hover_bg = theme.accent_soft;
            style.fg = theme.accent;
            style.hover_fg = theme.accent;
        }

        if let Some(hover_bg) = self.hover_bg {
            style.hover_bg = hover_bg;
        }

        let size = self.common.size;
        let side = size.height();
        let icon_size = self.icon_size.unwrap_or_else(|| size.icon_size());
        let icon_color = self.icon_color.unwrap_or(style.fg);
        let hover_icon_color = self
            .hover_icon_color
            .or_else(|| self.icon_color.is_none().then_some(style.hover_fg))
            .filter(|&hc| !self.common.disabled && hc != icon_color);

        let mut element = apply_button_chrome(
            center_box()
                .id(self.common.id)
                .relative()
                .size(side)
                .text_color(icon_color)
                .flex_shrink_0(),
            theme,
            self.common.variant,
            &style,
            self.rounded_full,
            side,
            self.common.disabled,
            self.common.stop_propagation,
            self.common.prevent_default,
            self.common.debug_selector,
            self.common.on_click,
            self.common.tooltip,
        );

        let mut icon_el = Icon::new(self.icon).size(icon_size).color(icon_color);

        if let Some(hover_fg) = hover_icon_color {
            element = element.group(BUTTON_HOVER_GROUP);
            icon_el = icon_el.group_hover_color(BUTTON_HOVER_GROUP, hover_fg);
        }

        element = element.child(icon_el);

        if let Some(dot_color) = self.indicator_dot {
            element = element.child(
                div()
                    .absolute()
                    .top(px(3.0))
                    .right(px(3.0))
                    .size(px(6.0))
                    .rounded_full()
                    .bg(dot_color),
            );
        }

        element
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_button_chrome(
    mut element: gpui::Stateful<gpui::Div>,
    theme: &Theme,
    variant: ButtonVariant,
    style: &ResolvedButtonColors,
    rounded_full: bool,
    height: gpui::Pixels,
    inactive: bool,
    stop_propagation: bool,
    prevent_default: bool,
    debug_selector: Option<DebugSelectorFn>,
    on_click: Option<ClickHandler>,
    tooltip: Option<TooltipBuilder>,
) -> gpui::Stateful<gpui::Div> {
    if let Some(selector) = debug_selector {
        element = element.debug_selector(selector);
    }

    element = element.bg(style.bg);

    let corner_radius = if rounded_full {
        element = element.rounded_full();
        height * 0.5
    } else {
        let radius = if height <= px(24.0) { px(6.0) } else { px(8.0) };
        element = element.rounded(radius);
        radius
    };

    if let Some(border) = style.border {
        element = element.border_1().border_color(border);
    }

    if variant == ButtonVariant::Primary && !inactive {
        element = element
            .shadow(theme.shadow_primary_cta.clone())
            .child(SurfaceRim::button_bevel(
                corner_radius,
                theme.button_bevel_top,
                theme.button_bevel_bottom,
            ));
    }

    if stop_propagation || prevent_default {
        element = element.on_mouse_down(MouseButton::Left, move |_event, window, cx| {
            if stop_propagation {
                cx.stop_propagation();
            }
            if prevent_default {
                window.prevent_default();
            }
        });
    }

    if inactive {
        element = element.opacity(DISABLED_OPACITY);
    } else {
        let hover_bg = style.hover_bg;
        let hover_fg = style.hover_fg;
        element = element
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg));

        if let Some(handler) = on_click {
            element = element.on_click(move |event, window, cx| {
                if stop_propagation {
                    cx.stop_propagation();
                }
                handler(event, window, cx);
            });
        }
    }

    if let Some(builder) = tooltip {
        element = element.tooltip(move |window, cx| builder(window, cx));
    }

    element
}

struct ResolvedButtonColors {
    bg: Hsla,
    hover_bg: Hsla,
    fg: Hsla,
    hover_fg: Hsla,
    border: Option<Hsla>,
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
        },
        ButtonVariant::Secondary => ResolvedButtonColors {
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
        },
        ButtonVariant::Warning => ResolvedButtonColors {
            bg: theme.warn_soft,
            hover_bg: theme.warn.opacity(0.22),
            fg: theme.warn,
            hover_fg: theme.warn,
            border: None,
        },
        ButtonVariant::Danger => ResolvedButtonColors {
            bg: theme.danger_soft,
            hover_bg: theme.danger.opacity(0.20),
            fg: theme.danger,
            hover_fg: theme.danger,
            border: None,
        },
    }
}
