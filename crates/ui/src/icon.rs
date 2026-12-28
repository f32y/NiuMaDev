use std::time::Duration;

use gpui::{
    App, Hsla, InteractiveElement, IntoElement, Pixels, RenderOnce, SharedString, Styled,
    TimedTransformation, Transformation, Window, px, svg,
};

use crate::assets::IconName;
use crate::status_indicator::STATUS_INDICATOR_MAX_FPS;
use crate::theme::ActiveTheme;

/// Monochrome vector icon rendered from the embedded Lucide SVG set.
#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size: Pixels,
    color: Option<Hsla>,
    group_hover_color: Option<(SharedString, Hsla)>,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: px(16.0),
            color: None,
            group_hover_color: None,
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

    /// Overrides the icon tint when an ancestor `.group(group)` is hovered.
    pub fn group_hover_color(mut self, group: impl Into<SharedString>, color: Hsla) -> Self {
        self.group_hover_color = Some((group.into(), color));
        self
    }
}

impl RenderOnce for Icon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_primary);

        let mut el = svg()
            .path(self.name.path())
            .size(self.size)
            .flex_shrink_0()
            .text_color(color);

        if let Some((group, hover_color)) = self.group_hover_color {
            el = el.group_hover(group, move |s| s.text_color(hover_color));
        }

        el
    }
}

/// GPU-animated spinning loader using GPUI timed scene transformations.
/// Produces zero view re-renders while spinning and pauses automatically
/// when `reduce_motion` is active.
#[derive(IntoElement)]
pub struct Spinner {
    size: Pixels,
    color: Option<Hsla>,
}

impl Spinner {
    pub fn new() -> Self {
        Self {
            size: px(14.0),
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
            .with_timed_transformation(
                TimedTransformation::rotation(
                    Duration::from_millis(900),
                    Transformation::default(),
                )
                .with_max_fps(STATUS_INDICATOR_MAX_FPS),
            )
    }
}
