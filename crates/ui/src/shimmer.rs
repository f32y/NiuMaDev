use std::ops::Range;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt, App, ElementId, FontWeight, HighlightStyle, Hsla, IntoElement,
    ParentElement, Pixels, RenderOnce, SharedString, Styled, StyledText, Window, div, px,
};

use crate::theme::{ActiveTheme, blend_hsla};

const SHIMMER_DURATION_MS: u64 = 1800;
const SHIMMER_MAX_FPS: f32 = 30.0;
const SHIMMER_BAND_HALF_WIDTH: f32 = 0.24;
const SHIMMER_QUANTIZE_LEVELS: f32 = 6.0;

/// Muted status label with a low-power sweeping highlight band for active streaming states.
/// Renders static muted text with zero frame scheduling when `active` is false or
/// `App::reduce_motion` is enabled.
#[derive(IntoElement)]
pub struct ShimmerText {
    id: ElementId,
    text: SharedString,
    active: bool,
    font_size: Pixels,
    font_weight: FontWeight,
    base_color: Option<Hsla>,
    highlight_color: Option<Hsla>,
}

impl ShimmerText {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            active: true,
            font_size: px(13.0),
            font_weight: FontWeight::NORMAL,
            base_color: None,
            highlight_color: None,
        }
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;

        self
    }

    pub fn font_size(mut self, font_size: Pixels) -> Self {
        self.font_size = font_size;

        self
    }

    pub fn font_weight(mut self, weight: FontWeight) -> Self {
        self.font_weight = weight;

        self
    }

    pub fn colors(mut self, base: Hsla, highlight: Hsla) -> Self {
        self.base_color = Some(base);
        self.highlight_color = Some(highlight);

        self
    }
}

impl RenderOnce for ShimmerText {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let base_color = self.base_color.unwrap_or(theme.fg_muted);
        let highlight_color = self.highlight_color.unwrap_or(theme.fg_primary);
        let text = self.text;
        let font_size = self.font_size;
        let font_weight = self.font_weight;

        if !self.active || text.is_empty() || cx.reduce_motion() {
            return div()
                .text_size(font_size)
                .font_weight(font_weight)
                .text_color(base_color)
                .child(text)
                .into_any_element();
        }

        let anim = Animation::new(Duration::from_millis(SHIMMER_DURATION_MS))
            .repeat()
            .with_max_fps(SHIMMER_MAX_FPS);

        div()
            .text_size(font_size)
            .font_weight(font_weight)
            .text_color(base_color)
            .with_animation(self.id, anim, move |el, phase| {
                let highlights =
                    build_shimmer_highlights(&text, phase, base_color, highlight_color);

                el.child(StyledText::new(text.clone()).with_highlights(highlights))
            })
            .into_any_element()
    }
}

fn build_shimmer_highlights(
    text: &str,
    phase: f32,
    base_color: Hsla,
    highlight_color: Hsla,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let char_count = text.chars().count();

    if char_count == 0 {
        return Vec::new();
    }

    let center = -0.25 + phase * 1.5;
    let denom = (char_count.saturating_sub(1)).max(1) as f32;

    let mut runs: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut active_range: Option<(usize, usize, u8)> = None;

    for (idx, (byte_start, ch)) in text.char_indices().enumerate() {
        let byte_end = byte_start + ch.len_utf8();
        let pos = idx as f32 / denom;
        let distance = (pos - center).abs();

        let level = if distance < SHIMMER_BAND_HALF_WIDTH {
            let norm = 1.0 - (distance / SHIMMER_BAND_HALF_WIDTH);
            let smooth = norm * norm * (3.0 - 2.0 * norm);

            (smooth * SHIMMER_QUANTIZE_LEVELS).round() as u8
        } else {
            0
        };

        if level == 0 {
            if let Some((start, end, prev_level)) = active_range.take() {
                push_shimmer_run(
                    &mut runs,
                    start..end,
                    prev_level,
                    base_color,
                    highlight_color,
                );
            }

            continue;
        }

        match active_range {
            Some((start, ref mut end, prev_level)) if prev_level == level => {
                *end = byte_end;

                let _ = start;
            }
            Some((start, end, prev_level)) => {
                push_shimmer_run(
                    &mut runs,
                    start..end,
                    prev_level,
                    base_color,
                    highlight_color,
                );

                active_range = Some((byte_start, byte_end, level));
            }
            None => {
                active_range = Some((byte_start, byte_end, level));
            }
        }
    }

    if let Some((start, end, prev_level)) = active_range {
        push_shimmer_run(
            &mut runs,
            start..end,
            prev_level,
            base_color,
            highlight_color,
        );
    }

    runs
}

fn push_shimmer_run(
    runs: &mut Vec<(Range<usize>, HighlightStyle)>,
    range: Range<usize>,
    level: u8,
    base_color: Hsla,
    highlight_color: Hsla,
) {
    let ratio = (f32::from(level) / SHIMMER_QUANTIZE_LEVELS).clamp(0.0, 1.0);
    let color = blend_hsla(base_color, highlight_color, ratio * 0.85);

    runs.push((
        range,
        HighlightStyle {
            color: Some(color),
            ..HighlightStyle::default()
        },
    ));
}
