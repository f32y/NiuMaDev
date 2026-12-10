use std::f32::consts::{FRAC_PI_2, TAU};

use gpui::{
    App, Hsla, IntoElement, ParentElement, Path, PathBuilder, Pixels, Point, RenderOnce, Styled,
    Window, canvas, div, point, px, relative,
};

use crate::styled_ext::UiTone;
use crate::theme::ActiveTheme;

/// Horizontal capsule progress bar.
#[derive(IntoElement)]
pub struct ProgressBar {
    ratio: f32,
    tone: UiTone,
    height: f32,
}

impl ProgressBar {
    pub fn new(ratio: f32) -> Self {
        Self {
            ratio: ratio.clamp(0.0, 1.0),
            tone: UiTone::Accent,
            height: 6.0,
        }
    }

    pub fn tone(mut self, tone: UiTone) -> Self {
        self.tone = tone;

        self
    }

    pub fn height(mut self, height: f32) -> Self {
        self.height = height.max(2.0);

        self
    }
}

impl RenderOnce for ProgressBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let fill = match self.tone {
            UiTone::Neutral => theme.fg_muted,
            UiTone::Accent => theme.accent,
            UiTone::Ok => theme.ok,
            UiTone::Warn => theme.warn,
            UiTone::Danger => theme.danger,
        };

        div()
            .w_full()
            .h(px(self.height))
            .rounded_full()
            .bg(theme.bg_control)
            .overflow_hidden()
            .child(
                div()
                    .h_full()
                    .w(relative(self.ratio))
                    .rounded_full()
                    .bg(fill),
            )
    }
}

/// 18px circular vector progress ring for context window usage.
/// Shifts to `warn` at >= 65% and `danger` at >= 85%.
#[derive(IntoElement)]
pub struct ContextUsageRing {
    ratio: f32,
    size: f32,
    stroke_width: f32,
}

impl ContextUsageRing {
    pub fn new(ratio: f32) -> Self {
        Self {
            ratio: ratio.clamp(0.0, 1.0),
            size: 18.0,
            stroke_width: 2.0,
        }
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size.max(10.0);

        self
    }
}

impl RenderOnce for ContextUsageRing {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let track_color = theme.border_strong;

        let fill_color = if self.ratio >= 0.85 {
            theme.danger
        } else if self.ratio >= 0.65 {
            theme.warn
        } else {
            theme.accent
        };

        let ratio = self.ratio;
        let stroke_width = self.stroke_width;

        canvas(
            |_bounds, _window, _cx| {},
            move |bounds, _state, window, _cx| {
                let center = bounds.center();
                let diameter = bounds.size.width.min(bounds.size.height);
                let radius = (f32::from(diameter) - stroke_width).max(2.0) * 0.5;

                if let Some(track) = build_arc_path(center, radius, 1.0, stroke_width) {
                    window.paint_path(track, track_color);
                }

                if ratio > 0.005
                    && let Some(progress) = build_arc_path(center, radius, ratio, stroke_width)
                {
                    window.paint_path(progress, fill_color);
                }
            },
        )
        .size(px(self.size))
        .flex_shrink_0()
    }
}

/// Compact circular progress ring using a translucent track and solid progress arc.
#[derive(IntoElement)]
pub struct ProgressRing {
    ratio: f32,
    size: f32,
    stroke_width: f32,
    color: Option<Hsla>,
    track_color: Option<Hsla>,
}

impl ProgressRing {
    pub fn new(ratio: f32) -> Self {
        Self {
            ratio: ratio.clamp(0.0, 1.0),
            size: 12.0,
            stroke_width: 1.75,
            color: None,
            track_color: None,
        }
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size.max(8.0);

        self
    }

    pub fn stroke_width(mut self, width: f32) -> Self {
        self.stroke_width = width.max(1.0);

        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);

        self
    }

    pub fn track_color(mut self, color: Hsla) -> Self {
        self.track_color = Some(color);

        self
    }
}

impl RenderOnce for ProgressRing {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let fill_color = self.color.unwrap_or(theme.fg_muted);
        let track_color = self.track_color.unwrap_or_else(|| fill_color.opacity(0.25));
        let ratio = self.ratio;
        let stroke_width = self.stroke_width;

        canvas(
            |_bounds, _window, _cx| {},
            move |bounds, _state, window, _cx| {
                let center = bounds.center();
                let diameter = bounds.size.width.min(bounds.size.height);
                let radius = (f32::from(diameter) - stroke_width).max(1.5) * 0.5;

                if let Some(track) = build_arc_path(center, radius, 1.0, stroke_width) {
                    window.paint_path(track, track_color);
                }

                if ratio > 0.005
                    && let Some(progress) = build_arc_path(center, radius, ratio, stroke_width)
                {
                    window.paint_path(progress, fill_color);
                }
            },
        )
        .size(px(self.size))
        .flex_shrink_0()
    }
}

fn build_arc_path(
    center: Point<Pixels>,
    radius: f32,
    ratio: f32,
    stroke_width: f32,
) -> Option<Path> {
    let clamped = ratio.clamp(0.0, 1.0);
    let segments = ((clamped * 36.0).ceil() as usize).max(4);
    let sweep = TAU * clamped;
    let cx = f32::from(center.x);
    let cy = f32::from(center.y);

    let mut builder = PathBuilder::stroke(px(stroke_width));

    for step in 0..=segments {
        let angle = -FRAC_PI_2 + sweep * (step as f32 / segments as f32);
        let pt = point(px(cx + radius * angle.cos()), px(cy + radius * angle.sin()));

        if step == 0 {
            builder.move_to(pt);
        } else {
            builder.line_to(pt);
        }
    }

    builder.build().ok()
}
