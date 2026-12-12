use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, Edges, FontWeight, Hsla, IntoElement,
    ParentElement, Pixels, RenderOnce, SharedString, Styled, Window, canvas, div, fill, point, px,
    quad, size,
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
    glass: bool,
    hairline: bool,
    padding: f32,
    children: Vec<AnyElement>,
}

impl Card {
    pub fn new() -> Self {
        Self {
            elevated: false,
            glass: false,
            hairline: false,
            padding: 14.0,
            children: Vec::new(),
        }
    }

    pub fn elevated(mut self) -> Self {
        self.elevated = true;

        self
    }

    pub fn glass(mut self) -> Self {
        self.glass = true;

        self
    }

    pub fn hairline(mut self) -> Self {
        self.hairline = true;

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
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .p(px(self.padding))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel);

        if self.glass {
            card = card.shadow(theme.shadow_glass.clone());
        } else if self.elevated {
            card = card.shadow(theme.shadow_card.clone());
        }

        if self.glass || self.hairline {
            let mut rim = SurfaceRim::new(px(12.0));

            if self.glass {
                rim = rim.top_specular(theme.surface_specular_top);
            }

            if self.hairline {
                rim = rim.hairline(theme.surface_hairline);
            }

            card = card.child(rim);
        }

        for child in self.children {
            card = card.child(child);
        }

        card
    }
}

/// Non-interactive GPU overlay reproducing Onyx inset specular highlights, button bevels,
/// and 0.5px hairline rims inside any `.relative()` container.
#[derive(IntoElement)]
pub struct SurfaceRim {
    radius: Pixels,
    top_specular: Option<Hsla>,
    bottom_bevel: Option<Hsla>,
    hairline: Option<Hsla>,
}

impl SurfaceRim {
    pub fn new(radius: Pixels) -> Self {
        Self {
            radius,
            top_specular: None,
            bottom_bevel: None,
            hairline: None,
        }
    }

    pub fn specular_top(radius: Pixels, color: Hsla) -> Self {
        Self::new(radius).top_specular(color)
    }

    pub fn button_bevel(radius: Pixels, top_color: Hsla, bottom_color: Hsla) -> Self {
        Self::new(radius)
            .top_specular(top_color)
            .bottom_bevel(bottom_color)
    }

    pub fn inset_hairline(radius: Pixels, color: Hsla) -> Self {
        Self::new(radius).hairline(color)
    }

    pub fn top_specular(mut self, color: Hsla) -> Self {
        self.top_specular = Some(color);

        self
    }

    pub fn bottom_bevel(mut self, color: Hsla) -> Self {
        self.bottom_bevel = Some(color);

        self
    }

    pub fn hairline(mut self, color: Hsla) -> Self {
        self.hairline = Some(color);

        self
    }
}

impl RenderOnce for SurfaceRim {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let radius = self.radius;
        let top_specular = self.top_specular;
        let bottom_bevel = self.bottom_bevel;
        let hairline = self.hairline;

        canvas(
            |_bounds, _window, _cx| {},
            move |bounds, _state, window, _cx| {
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);

                if width <= 2.0 || height <= 2.0 {
                    return;
                }

                let clamped_radius = f32::from(radius).min(width * 0.5).min(height * 0.5);

                if let Some(color) = hairline {
                    window.paint_quad(quad(
                        bounds,
                        Corners::all(px(clamped_radius)),
                        Hsla::transparent_black(),
                        Edges::all(px(0.5)),
                        color,
                        BorderStyle::default(),
                    ));
                }

                // Inset horizontal highlight spans clear of rounded corners so they never bleed.
                let horizontal_inset = (clamped_radius * 0.55).min(width * 0.35);
                let span_width = (width - horizontal_inset * 2.0).max(0.0);

                if span_width > 1.0 {
                    if let Some(color) = top_specular {
                        let line_bounds = Bounds::new(
                            point(bounds.left() + px(horizontal_inset), bounds.top() + px(0.5)),
                            size(px(span_width), px(1.0)),
                        );

                        window.paint_quad(
                            fill(line_bounds, color).corner_radii(Corners::all(px(0.5))),
                        );
                    }

                    if let Some(color) = bottom_bevel {
                        let line_bounds = Bounds::new(
                            point(
                                bounds.left() + px(horizontal_inset),
                                bounds.bottom() - px(1.5),
                            ),
                            size(px(span_width), px(1.25)),
                        );

                        window.paint_quad(
                            fill(line_bounds, color).corner_radii(Corners::all(px(0.5))),
                        );
                    }
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

/// Direction from which an `EdgeFadeMask` fades from opaque surface color to transparent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EdgeFadeDirection {
    Top,
    Bottom,
    Right,
}

/// Non-interactive smooth alpha scrim reproducing CSS `mask-image` / scroll-edge fade masks.
#[derive(IntoElement)]
pub struct EdgeFadeMask {
    direction: EdgeFadeDirection,
    color: Hsla,
    extent: Pixels,
}

impl EdgeFadeMask {
    pub fn top(color: Hsla, height: Pixels) -> Self {
        Self {
            direction: EdgeFadeDirection::Top,
            color,
            extent: height,
        }
    }

    pub fn bottom(color: Hsla, height: Pixels) -> Self {
        Self {
            direction: EdgeFadeDirection::Bottom,
            color,
            extent: height,
        }
    }

    pub fn right(color: Hsla, width: Pixels) -> Self {
        Self {
            direction: EdgeFadeDirection::Right,
            color,
            extent: width,
        }
    }
}

impl RenderOnce for EdgeFadeMask {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let angle = match self.direction {
            EdgeFadeDirection::Top => 180.0,
            EdgeFadeDirection::Bottom => 0.0,
            EdgeFadeDirection::Right => 270.0,
        };

        let gradient = gpui::linear_gradient(
            angle,
            gpui::linear_color_stop(self.color, 0.0),
            gpui::linear_color_stop(self.color.opacity(0.0), 1.0),
        );

        let el = div().bg(gradient);

        match self.direction {
            EdgeFadeDirection::Top => el.absolute().top_0().left_0().right_0().h(self.extent),
            EdgeFadeDirection::Bottom => el.absolute().bottom_0().left_0().right_0().h(self.extent),
            EdgeFadeDirection::Right => el.absolute().top_0().bottom_0().right_0().w(self.extent),
        }
    }
}

/// Semantic inline banner for warnings, errors, and informational notices.
#[derive(IntoElement)]
pub struct Banner {
    tone: UiTone,
    icon: Option<IconName>,
    title: Option<SharedString>,
    message: SharedString,
    action: Option<AnyElement>,
    compact: bool,
    flat: bool,
}

impl Banner {
    pub fn new(tone: UiTone, message: impl Into<SharedString>) -> Self {
        Self {
            tone,
            icon: None,
            title: None,
            message: message.into(),
            action: None,
            compact: false,
            flat: false,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);

        self
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());

        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());

        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;

        self
    }

    /// Renders as a full-bleed flat strip with a bottom hairline instead of a rounded inset card.
    pub fn flat(mut self) -> Self {
        self.flat = true;

        self
    }
}

impl RenderOnce for Banner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let (bg, tone_fg) = self.tone.soft_colors(theme);
        let fg = if self.tone == UiTone::Neutral {
            theme.fg_primary
        } else {
            tone_fg
        };

        let icon = self.icon.unwrap_or(match self.tone {
            UiTone::Neutral | UiTone::Accent => IconName::Info,
            UiTone::Ok => IconName::CircleCheck,
            UiTone::Warn => IconName::TriangleAlert,
            UiTone::Danger => IconName::CircleAlert,
        });

        let mut text_col = div().flex().flex_col().gap(px(2.0)).flex_1().min_w_0();

        if let Some(title) = self.title {
            text_col = text_col.child(
                div()
                    .text_size(px(if self.compact { 12.0 } else { 13.0 }))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child(title),
            );
        }

        text_col = text_col.child(
            div()
                .text_size(px(if self.compact { 11.5 } else { 12.0 }))
                .text_color(theme.fg_primary)
                .child(self.message),
        );

        let (pad_x, pad_y, gap, icon_sz) = if self.compact {
            (10.0, 6.0, 8.0, 13.5)
        } else {
            (14.0, 10.0, 10.0, 15.0)
        };

        let mut banner = div()
            .flex()
            .items_center()
            .gap(px(gap))
            .w_full()
            .px(px(pad_x))
            .py(px(pad_y))
            .bg(bg);

        if self.flat {
            banner = banner.border_b_1().border_color(fg.opacity(0.22));
        } else {
            banner = banner
                .rounded(px(10.0))
                .border_1()
                .border_color(fg.opacity(0.22));
        }

        banner = banner
            .child(
                div()
                    .flex_shrink_0()
                    .child(Icon::new(icon).size(px(icon_sz)).color(fg)),
            )
            .child(text_col);

        if let Some(action) = self.action {
            banner = banner.child(div().flex_shrink_0().child(action));
        }

        banner
    }
}

enum DividerCenter {
    Label(SharedString),
    Pill {
        icon: Option<(IconName, Option<Hsla>)>,
        label: SharedString,
    },
}

/// 1px hairline divider, optionally carrying a centered muted text label or bordered pill.
#[derive(IntoElement)]
pub struct Divider {
    vertical: bool,
    center: Option<DividerCenter>,
    margin_y: Option<Pixels>,
}

impl Divider {
    pub fn horizontal() -> Self {
        Self {
            vertical: false,
            center: None,
            margin_y: None,
        }
    }

    pub fn vertical() -> Self {
        Self {
            vertical: true,
            center: None,
            margin_y: None,
        }
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.center = Some(DividerCenter::Label(label.into()));

        self
    }

    pub fn pill(mut self, icon: Option<IconName>, label: impl Into<SharedString>) -> Self {
        self.center = Some(DividerCenter::Pill {
            icon: icon.map(|name| (name, None)),
            label: label.into(),
        });

        self
    }

    pub fn pill_with_accent_icon(mut self, icon: IconName, label: impl Into<SharedString>) -> Self {
        self.center = Some(DividerCenter::Pill {
            icon: Some((icon, None)),
            label: label.into(),
        });

        self
    }

    pub fn margin_y(mut self, margin_y: Pixels) -> Self {
        self.margin_y = Some(margin_y);

        self
    }
}

impl RenderOnce for Divider {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let color = theme.border_subtle;

        if self.vertical {
            return div().w(px(1.0)).h_full().bg(color).flex_shrink_0();
        }

        let Some(center) = self.center else {
            let mut line = div().w_full().h(px(1.0)).bg(color).flex_shrink_0();

            if let Some(my) = self.margin_y {
                line = line.my(my);
            }

            return line;
        };

        let center_el = match center {
            DividerCenter::Label(label) => div()
                .flex_shrink_0()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(theme.fg_muted)
                .child(label),
            DividerCenter::Pill { icon, label } => {
                let mut pill = div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .flex_shrink_0()
                    .px(px(10.0))
                    .py(px(3.0))
                    .rounded_full()
                    .border_1()
                    .border_color(color)
                    .bg(theme.bg_panel)
                    .text_size(px(11.0))
                    .line_height(px(15.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_muted);

                if let Some((icon_name, icon_color)) = icon {
                    pill = pill.child(
                        Icon::new(icon_name)
                            .size(px(11.5))
                            .color(icon_color.unwrap_or(theme.accent)),
                    );
                }

                pill.child(label)
            }
        };

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .w_full()
            .child(div().flex_1().h(px(1.0)).bg(color))
            .child(center_el)
            .child(div().flex_1().h(px(1.0)).bg(color));

        if let Some(my) = self.margin_y {
            row = row.my(my);
        }

        row
    }
}

/// Centered placeholder shown when a list or view has no content yet.
#[derive(IntoElement)]
pub struct EmptyState {
    icon: IconName,
    icon_tone: UiTone,
    title: SharedString,
    subtitle: Option<SharedString>,
    description: Option<SharedString>,
    badges: Vec<AnyElement>,
    actions: Vec<AnyElement>,
    card: bool,
    compact: bool,
}

impl EmptyState {
    pub fn new(icon: IconName, title: impl Into<SharedString>) -> Self {
        Self {
            icon,
            icon_tone: UiTone::Neutral,
            title: title.into(),
            subtitle: None,
            description: None,
            badges: Vec::new(),
            actions: Vec::new(),
            card: false,
            compact: false,
        }
    }

    pub fn icon_tone(mut self, tone: UiTone) -> Self {
        self.icon_tone = tone;

        self
    }

    pub fn subtitle(mut self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle = Some(subtitle.into());

        self
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());

        self
    }

    pub fn badge(mut self, badge: impl IntoElement) -> Self {
        self.badges.push(badge.into_any_element());

        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());

        self
    }

    pub fn card(mut self) -> Self {
        self.card = true;

        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;

        self
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let (icon_bg, icon_fg) = self.icon_tone.soft_colors(theme);
        let (pad, gap, circle_sz, icon_sz, title_sz) = if self.compact {
            (16.0, 6.0, 30.0, 15.0, 13.0)
        } else {
            (24.0, 8.0, 36.0, 18.0, 14.0)
        };

        let mut column = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(gap))
            .p(px(pad))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(circle_sz))
                    .rounded_full()
                    .bg(icon_bg)
                    .child(Icon::new(self.icon).size(px(icon_sz)).color(icon_fg)),
            )
            .child(
                div()
                    .text_size(px(title_sz))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(self.title),
            );

        if let Some(subtitle) = self.subtitle {
            column = column.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.fg_secondary)
                    .child(subtitle),
            );
        }

        if let Some(description) = self.description {
            column = column.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(description),
            );
        }

        if !self.badges.is_empty() {
            let mut row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .pt(px(2.0));

            for badge in self.badges {
                row = row.child(badge);
            }

            column = column.child(row);
        }

        if !self.actions.is_empty() {
            let mut row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .pt(px(6.0));

            for action in self.actions {
                row = row.child(action);
            }

            column = column.child(row);
        }

        if self.card {
            column = column
                .rounded(px(14.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel);
        }

        column
    }
}
