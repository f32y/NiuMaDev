//! Unified card shells, expandable footer bars, and collapsible disclosure cards.

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement,
    Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::collapsible::{CollapsibleReveal, render_rotating_chevron};
use crate::icon::Icon;
use crate::styled_ext::{StyledExt, h_between_gap, h_stack, v_flex};
use crate::surface::SurfaceRim;
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn FnOnce() -> String + 'static>;

type SharedDebugSelectorFn = Box<dyn Fn() -> String + 'static>;

type HeightChangeHandler = Box<dyn FnOnce(Pixels, &mut Window, &mut App) + 'static>;

/// Surface elevation preset for [`CardShell`] and [`DisclosureCard`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CardVariant {
    #[default]
    Panel,
    Elevated,
    Glass,
    Inset,
}

/// Position of the animated disclosure chevron inside a [`DisclosureCard`] header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChevronPlacement {
    #[default]
    None,
    Left,
    Right,
    InlineAfterTitle,
}

/// Rounded card surface container with consistent border, shadow, overflow clipping, and
/// inset hairline rim presets.
#[derive(IntoElement)]
pub struct CardShell {
    variant: CardVariant,
    radius: Pixels,
    border_color: Option<Hsla>,
    hover_border_color: Option<Hsla>,
    bg: Option<Hsla>,
    gap: Option<Pixels>,
    padding: Option<(f32, f32)>,
    debug_selector: Option<DebugSelectorFn>,
    children: Vec<AnyElement>,
}

impl CardShell {
    pub fn new(variant: CardVariant) -> Self {
        Self {
            variant,
            radius: px(12.0),
            border_color: None,
            hover_border_color: None,
            bg: None,
            gap: None,
            padding: None,
            debug_selector: None,
            children: Vec::new(),
        }
    }

    pub fn elevated() -> Self {
        Self::new(CardVariant::Elevated)
    }

    pub fn panel() -> Self {
        Self::new(CardVariant::Panel)
    }

    pub fn glass() -> Self {
        Self::new(CardVariant::Glass)
    }

    pub fn inset() -> Self {
        Self::new(CardVariant::Inset)
    }

    pub fn radius(mut self, radius: Pixels) -> Self {
        self.radius = radius;
        self
    }

    pub fn border_color(mut self, color: Hsla) -> Self {
        self.border_color = Some(color);
        self
    }

    pub fn hover_border_color(mut self, color: Hsla) -> Self {
        self.hover_border_color = Some(color);
        self
    }

    pub fn bg(mut self, bg: Hsla) -> Self {
        self.bg = Some(bg);
        self
    }

    pub fn gap(mut self, gap: Pixels) -> Self {
        self.gap = Some(gap);
        self
    }

    pub fn padding(mut self, pad_x: f32, pad_y: f32) -> Self {
        self.padding = Some((pad_x, pad_y));
        self
    }

    pub fn debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }
}

impl ParentElement for CardShell {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for CardShell {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let radius_px = f32::from(self.radius);

        let default_border = match self.variant {
            CardVariant::Glass => theme.border_strong,
            CardVariant::Panel | CardVariant::Elevated | CardVariant::Inset => theme.border_subtle,
        };

        let default_bg = match self.variant {
            CardVariant::Panel | CardVariant::Inset => theme.bg_panel,
            CardVariant::Elevated => theme.elevated_surface(),
            CardVariant::Glass => theme.bg_popover,
        };

        let border = self.border_color.unwrap_or(default_border);
        let bg = self.bg.unwrap_or(default_bg);

        let mut card = v_flex()
            .relative()
            .w_full()
            .surface(radius_px, border, bg)
            .overflow_hidden();

        if let Some(gap) = self.gap {
            card = card.gap(gap);
        }
        if let Some((pad_x, pad_y)) = self.padding {
            card = card.pad_xy(pad_x, pad_y);
        }

        card = match self.variant {
            CardVariant::Elevated | CardVariant::Panel => card
                .shadow(theme.shadow_card.clone())
                .child(SurfaceRim::inset_hairline(
                    self.radius,
                    theme.surface_hairline,
                )),
            CardVariant::Glass => card.shadow(theme.shadow_glass.clone()),
            CardVariant::Inset => card,
        };

        if let Some(hover_border) = self.hover_border_color {
            card = card.hover(move |s| s.border_color(hover_border));
        }

        if let Some(selector) = self.debug_selector {
            card = card.debug_selector(selector);
        }

        card.children(self.children)
    }
}

/// Full-width top-bordered centered expand/collapse footer bar for bounded cards and lists.
#[derive(IntoElement)]
pub struct ExpandFooterBar {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    height: Pixels,
    text_size: Pixels,
    bg: Option<Hsla>,
    rounded_b: Option<Pixels>,
    fg: Option<Hsla>,
    hover_bg: Option<Hsla>,
    hover_fg: Option<Hsla>,
    stop_propagation: bool,
    prevent_default: bool,
    debug_selector: Option<SharedDebugSelectorFn>,
    on_click: Option<ClickHandler>,
}

impl ExpandFooterBar {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            height: px(28.0),
            text_size: px(11.5),
            bg: None,
            rounded_b: None,
            fg: None,
            hover_bg: None,
            hover_fg: None,
            stop_propagation: true,
            prevent_default: false,
            debug_selector: None,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn optional_icon(mut self, icon: Option<IconName>) -> Self {
        self.icon = icon;
        self
    }

    pub fn height(mut self, height: Pixels) -> Self {
        self.height = height;
        self
    }

    pub fn text_size(mut self, size: Pixels) -> Self {
        self.text_size = size;
        self
    }

    pub fn bg(mut self, bg: Hsla) -> Self {
        self.bg = Some(bg);
        self
    }

    pub fn rounded_b(mut self, radius: Pixels) -> Self {
        self.rounded_b = Some(radius);
        self
    }

    pub fn text_color(mut self, color: Hsla) -> Self {
        self.fg = Some(color);
        self
    }

    pub fn hover_bg(mut self, bg: Hsla) -> Self {
        self.hover_bg = Some(bg);
        self
    }

    pub fn hover_text_color(mut self, color: Hsla) -> Self {
        self.hover_fg = Some(color);
        self
    }

    pub fn optional_hover_text_color(mut self, color: Option<Hsla>) -> Self {
        self.hover_fg = color;
        self
    }

    pub fn prevent_default(mut self, prevent: bool) -> Self {
        self.prevent_default = prevent;
        self
    }

    pub fn stop_propagation(mut self, stop: bool) -> Self {
        self.stop_propagation = stop;
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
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

impl RenderOnce for ExpandFooterBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let fg = self.fg.unwrap_or(theme.fg_muted);
        let hover_bg = self.hover_bg.unwrap_or(theme.bg_control_hover);
        let hover_fg = self.hover_fg;

        let mut bar = h_stack(5.0)
            .id(self.id)
            .justify_center()
            .w_full()
            .h(self.height)
            .border_t_1()
            .border_color(theme.border_subtle)
            .text_size(self.text_size)
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .cursor_pointer()
            .hover(move |s| {
                let s = s.bg(hover_bg);

                match hover_fg {
                    Some(color) => s.text_color(color),
                    None => s,
                }
            });

        if let Some(bg) = self.bg {
            bar = bar.bg(bg);
        }
        if let Some(radius) = self.rounded_b {
            bar = bar.rounded_b(radius);
        }

        if let Some(selector) = self.debug_selector {
            bar = bar.debug_selector(selector);
        }

        if let Some(icon) = self.icon {
            bar = bar.child(Icon::new(icon).size(px(12.0)).color(theme.fg_muted));
        }

        bar = bar.child(self.label);

        if let Some(handler) = self.on_click {
            let stop = self.stop_propagation;
            let prevent = self.prevent_default;

            if stop || prevent {
                bar = bar.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    if prevent {
                        window.prevent_default();
                    }
                    if stop {
                        cx.stop_propagation();
                    }
                });
            }

            bar = bar.on_click(move |ev, window, cx| {
                if stop {
                    cx.stop_propagation();
                }
                handler(ev, window, cx);
            });
        }

        bar
    }
}

/// Composable collapsible card pairing [`CardShell`], an interactive header with an animated
/// rotating chevron, a [`CollapsibleReveal`] body, and an optional footer strip.
#[derive(IntoElement)]
pub struct DisclosureCard {
    id: SharedString,
    variant: CardVariant,
    radius: Pixels,
    border_color: Option<Hsla>,
    hover_border_color: Option<Hsla>,
    bg: Option<Hsla>,
    open: bool,
    mounted: bool,
    initial_open: bool,
    chevron: ChevronPlacement,
    header_pad: (f32, f32),
    header_hover_bg: Option<Hsla>,
    leading: Option<AnyElement>,
    title: Option<AnyElement>,
    badges: Vec<AnyElement>,
    trailing: Option<AnyElement>,
    body: Option<AnyElement>,
    footer: Option<AnyElement>,
    debug_selector: Option<DebugSelectorFn>,
    header_debug_selector: Option<SharedDebugSelectorFn>,
    body_debug_selector: Option<SharedDebugSelectorFn>,
    on_toggle: Option<ClickHandler>,
    on_height_change: Option<HeightChangeHandler>,
}

impl DisclosureCard {
    pub fn new(id: impl Into<SharedString>, open: bool) -> Self {
        Self {
            id: id.into(),
            variant: CardVariant::Panel,
            radius: px(12.0),
            border_color: None,
            hover_border_color: None,
            bg: None,
            open,
            mounted: open,
            initial_open: open,
            chevron: ChevronPlacement::Right,
            header_pad: (12.0, 9.0),
            header_hover_bg: None,
            leading: None,
            title: None,
            badges: Vec::new(),
            trailing: None,
            body: None,
            footer: None,
            debug_selector: None,
            header_debug_selector: None,
            body_debug_selector: None,
            on_toggle: None,
            on_height_change: None,
        }
    }

    pub fn variant(mut self, variant: CardVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn radius(mut self, radius: Pixels) -> Self {
        self.radius = radius;
        self
    }

    pub fn border_color(mut self, color: Hsla) -> Self {
        self.border_color = Some(color);
        self
    }

    pub fn hover_border_color(mut self, color: Hsla) -> Self {
        self.hover_border_color = Some(color);
        self
    }

    pub fn bg(mut self, bg: Hsla) -> Self {
        self.bg = Some(bg);
        self
    }

    pub fn mounted(mut self, mounted: bool) -> Self {
        self.mounted = mounted;
        self
    }

    pub fn initial_open(mut self, initial_open: bool) -> Self {
        self.initial_open = initial_open;
        self
    }

    pub fn chevron(mut self, placement: ChevronPlacement) -> Self {
        self.chevron = placement;
        self
    }

    pub fn header_padding(mut self, pad_x: f32, pad_y: f32) -> Self {
        self.header_pad = (pad_x, pad_y);
        self
    }

    pub fn header_hover_bg(mut self, bg: Hsla) -> Self {
        self.header_hover_bg = Some(bg);
        self
    }

    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());
        self
    }

    pub fn title(mut self, title: impl IntoElement) -> Self {
        self.title = Some(title.into_any_element());
        self
    }

    pub fn badge(mut self, badge: impl IntoElement) -> Self {
        self.badges.push(badge.into_any_element());
        self
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    pub fn body(mut self, body: impl IntoElement) -> Self {
        self.body = Some(body.into_any_element());
        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
        self
    }

    pub fn debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }

    pub fn header_debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.header_debug_selector = Some(Box::new(selector));
        self
    }

    pub fn body_debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.body_debug_selector = Some(Box::new(selector));
        self
    }

    pub fn on_toggle(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle = Some(Box::new(handler));
        self
    }

    pub fn on_height_change(
        mut self,
        handler: impl FnOnce(Pixels, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_height_change = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for DisclosureCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = self.header_hover_bg.unwrap_or(theme.bg_control_hover);

        let mut chevron = (self.chevron != ChevronPlacement::None).then(|| {
            render_rotating_chevron(
                SharedString::from(format!("{}-chevron", self.id)),
                self.open,
                px(13.0),
                theme.fg_muted,
            )
        });

        let mut left = h_stack(8.0).flex_min_w_0();

        if self.chevron == ChevronPlacement::Left
            && let Some(el) = chevron.take()
        {
            left = left.child(el);
        }

        if let Some(leading) = self.leading {
            left = left.child(div().flex_shrink_0().child(leading));
        }
        if let Some(title) = self.title {
            left = left.child(title);
        }

        if self.chevron == ChevronPlacement::InlineAfterTitle
            && let Some(el) = chevron.take()
        {
            left = left.child(el);
        }

        for badge in self.badges {
            left = left.child(badge);
        }

        let mut right = h_stack(6.0).flex_shrink_0();

        if let Some(trailing) = self.trailing {
            right = right.child(trailing);
        }

        if self.chevron == ChevronPlacement::Right
            && let Some(el) = chevron.take()
        {
            right = right.child(el);
        }

        let mut header = h_between_gap(8.0)
            .id(SharedString::from(format!("{}-header", self.id)))
            .w_full()
            .pad_xy(self.header_pad.0, self.header_pad.1)
            .child(left)
            .child(right);

        if let Some(selector) = self.header_debug_selector {
            header = header.debug_selector(selector);
        }

        if let Some(on_toggle) = self.on_toggle {
            header = header
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |ev, window, cx| on_toggle(ev, window, cx));
        }

        let mut shell = CardShell::new(self.variant).radius(self.radius);

        if let Some(border) = self.border_color {
            shell = shell.border_color(border);
        }
        if let Some(hover_border) = self.hover_border_color {
            shell = shell.hover_border_color(hover_border);
        }
        if let Some(bg) = self.bg {
            shell = shell.bg(bg);
        }
        if let Some(selector) = self.debug_selector {
            shell = shell.debug_selector(selector);
        }

        shell = shell.child(header);

        if self.mounted
            && let Some(body) = self.body
        {
            let mut reveal = CollapsibleReveal::new(
                SharedString::from(format!("{}-reveal", self.id)),
                self.open,
                body,
            )
            .initial_open(self.initial_open);

            if let Some(on_height) = self.on_height_change {
                reveal = reveal.on_height_change(on_height);
            }

            let mut body_wrap = div().w_full().child(reveal);

            if let Some(selector) = self.body_debug_selector {
                body_wrap = body_wrap.debug_selector(selector);
            }

            shell = shell.child(body_wrap);
        }

        if let Some(footer) = self.footer {
            shell = shell.child(footer);
        }

        shell
    }
}
