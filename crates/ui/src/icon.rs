use std::time::Duration;

use gpui::{
    App, Hsla, IntoElement, ParentElement, Pixels, RenderOnce, Styled, TimedTransformation,
    Transformation, Window, div, px, svg,
};

use crate::assets::{IconName, ProviderLogo};
use crate::theme::{ActiveTheme, parse_css_color};

/// Monochrome vector icon rendered from the embedded Lucide SVG set.
#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size: Pixels,
    color: Option<Hsla>,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: px(16.0),
            color: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;

        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);

        self
    }
}

impl RenderOnce for Icon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_primary);

        svg()
            .path(self.name.path())
            .size(self.size)
            .flex_shrink_0()
            .text_color(color)
    }
}

/// GPU-animated spinning loader using GPUI timed scene transformations.
/// Produces zero view re-renders while spinning and pauses automatically
/// when `reduce_motion` is active.
#[derive(IntoElement)]
pub struct Spinner {
    size: Pixels,
    color: Option<Hsla>,
    period_ms: u64,
}

impl Spinner {
    pub fn new() -> Self {
        Self {
            size: px(14.0),
            color: None,
            period_ms: 900,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;

        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);

        self
    }

    pub fn period_ms(mut self, period_ms: u64) -> Self {
        self.period_ms = period_ms.max(120);

        self
    }
}

impl Default for Spinner {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Spinner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_muted);

        svg()
            .path(IconName::LoaderCircle.path())
            .size(self.size)
            .flex_shrink_0()
            .text_color(color)
            .with_timed_transformation(TimedTransformation::rotation(
                Duration::from_millis(self.period_ms),
                Transformation::default(),
            ))
    }
}

/// Monochrome AI provider logo with an optional corner accent indicator dot.
#[derive(IntoElement)]
pub struct ProviderIcon {
    logo: Option<ProviderLogo>,
    size: Pixels,
    color: Option<Hsla>,
    accent_dot: Option<Hsla>,
}

impl ProviderIcon {
    pub fn new(logo: Option<ProviderLogo>) -> Self {
        Self {
            logo,
            size: px(16.0),
            color: None,
            accent_dot: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;

        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);

        self
    }

    pub fn accent_dot(mut self, color: Option<Hsla>) -> Self {
        self.accent_dot = color;

        self
    }

    pub fn accent_css(mut self, css_color: Option<&str>) -> Self {
        self.accent_dot = css_color.and_then(parse_css_color);

        self
    }
}

impl RenderOnce for ProviderIcon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let color = self.color.unwrap_or(theme.fg_primary);
        let path = self.logo.map_or(IconName::Bot.path(), ProviderLogo::path);

        let glyph = svg()
            .path(path)
            .size(self.size)
            .flex_shrink_0()
            .text_color(color);

        let Some(dot_color) = self.accent_dot else {
            return glyph.into_any_element();
        };

        div()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(glyph)
            .child(
                div()
                    .absolute()
                    .right(px(-2.0))
                    .bottom(px(-2.0))
                    .size(px(8.0))
                    .rounded_full()
                    .bg(dot_color)
                    .border(px(1.5))
                    .border_color(theme.bg_panel),
            )
            .into_any_element()
    }
}
