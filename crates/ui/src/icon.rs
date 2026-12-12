use std::time::Duration;

use gpui::{
    App, Hsla, IntoElement, Pixels, RenderOnce, Styled, TimedTransformation, Transformation,
    Window, px, svg,
};

use crate::assets::IconName;
use crate::theme::ActiveTheme;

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
