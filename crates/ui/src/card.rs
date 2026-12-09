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
        let direction = self.direction;
        let color = self.color;

        let el = canvas(
            |_bounds, _window, _cx| {},
            move |bounds, _state, window, _cx| {
                const BANDS: usize = 12;

                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);

                if width <= 0.5 || height <= 0.5 {
                    return;
                }

                for i in 0..BANDS {
                    let t0 = i as f32 / BANDS as f32;
                    let t1 = (i + 1) as f32 / BANDS as f32;
                    let mid = (t0 + t1) * 0.5;
                    // Smooth quadratic ease-out so the fade dissolves imperceptibly.
                    let inv = 1.0 - mid;
                    let alpha = (inv * inv) * color.a;

                    if alpha <= 0.002 {
                        continue;
                    }

                    let band_bounds = match direction {
                        EdgeFadeDirection::Top => Bounds::new(
                            point(bounds.left(), bounds.top() + px(height * t0)),
                            size(px(width), px(height * (t1 - t0) + 0.5)),
                        ),
                        EdgeFadeDirection::Bottom => Bounds::new(
                            point(bounds.left(), bounds.bottom() - px(height * t1)),
                            size(px(width), px(height * (t1 - t0) + 0.5)),
                        ),
                        EdgeFadeDirection::Right => Bounds::new(
                            point(bounds.right() - px(width * t1), bounds.top()),
                            size(px(width * (t1 - t0) + 0.5), px(height)),
                        ),
                    };

                    window.paint_quad(fill(band_bounds, color.opacity(alpha)));
                }
            },
        );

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
