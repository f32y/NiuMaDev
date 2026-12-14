use std::sync::LazyLock;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Easing, ElementId, Hsla, InteractiveElement, IntoElement, ParentElement,
    Pixels, RenderOnce, Styled, TimedTransformation, Transformation, Window, div, px, size, svg,
};

use crate::assets::{
    PRIMITIVE_DOT_CIRCLE_SVG, PRIMITIVE_TERMINAL_CARET_SVG, PRIMITIVE_TERMINAL_CHEVRON_SVG,
};
use crate::theme::ActiveTheme;

/// Global cycle period for the 2x2 clockwise dot-chase spinner (`1400ms`).
pub const DOT_SPINNER_PERIOD_MS: u64 = 1_400;

/// Global cycle period for the blinking terminal caret (`2800ms`).
pub const TERMINAL_CARET_PERIOD_MS: u64 = 2_800;

/// Global cycle period for the pulsing attention ping ring (`1600ms`).
pub const PING_DOT_PERIOD_MS: u64 = 1_600;

/// Shared low-power frame cap for status indicator animations.
pub const STATUS_INDICATOR_MAX_FPS: f32 = 30.0;

const DOT_MIN_OPACITY: f32 = 0.20;
const DOT_MAX_OPACITY: f32 = 1.0;

const DOT_PEAK_FRACTION: f32 = 0.30;

const DOT_REDUCED_OPACITY: f32 = 0.80;

// Staggered cycle offsets matching CSS negative animation delays
// `[TL: 0s, TR: -1.05s, BL: -0.35s, BR: -0.70s]` over a `1.4s` cycle.
// Peak moves clockwise every `350ms`: BL (0.05) -> TL (0.30) -> TR (0.55) -> BR (0.80).
const DOT_PHASE_OFFSETS: [f32; 4] = [0.0, 0.75, 0.25, 0.50];

static GLOBAL_ANIMATION_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Process-wide shared animation clock keeping cycle timing aligned across every mounted
/// `DotPulseSpinner`, `PromptCaretIndicator`, `UnreadPingDot`, and `ShimmerText`.
pub struct AnimationClock;

impl AnimationClock {
    /// Returns the normalized `[0.0, 1.0)` cycle progress at the current wall-clock time for `period`.
    pub fn cycle_phase(period: Duration) -> f32 {
        Self::cycle_phase_at(GLOBAL_ANIMATION_EPOCH.elapsed(), period)
    }

    /// Deterministic cycle progress calculation for `elapsed` and `period` (in `[0.0, 1.0)`).
    pub fn cycle_phase_at(elapsed: Duration, period: Duration) -> f32 {
        let period_secs = period.as_secs_f64();

        if period_secs <= f64::EPSILON {
            return 0.0;
        }

        let phase = (elapsed.as_secs_f64() % period_secs) / period_secs;

        (phase as f32).clamp(0.0, 1.0)
    }

    /// Returns the delay until the next quantized `interval` boundary on the shared animation
    /// clock so concurrent animated widgets in the same window wake together instead of
    /// staggering independent timers.
    pub fn delay_until_next_tick(interval: Duration) -> Duration {
        let interval_nanos = interval.as_nanos();

        if interval_nanos == 0 {
            return Duration::ZERO;
        }

        let elapsed_nanos = GLOBAL_ANIMATION_EPOCH.elapsed().as_nanos();
        let remainder = elapsed_nanos % interval_nanos;
        let remaining = interval_nanos - remainder;

        Duration::from_nanos(remaining.min(u64::MAX as u128) as u64)
    }

    /// Smooth cubic ease-in-out curve matching CSS `ease-in-out`.
    pub fn ease_in_out(t: f32) -> f32 {
        let x = t.clamp(0.0, 1.0);

        if x < 0.5 {
            4.0 * x * x * x
        } else {
            1.0 - (-2.0 * x + 2.0).powi(3) * 0.5
        }
    }
}

/// Computes `(dot_diameter_px, gap_px)` for a `DotPulseSpinner` of `size_px`.
pub fn dot_spinner_geometry(size_px: f32) -> (f32, f32) {
    let dot = (size_px / 4.0).round().max(3.0);
    let gap = (size_px / 8.0).round().max(2.0);

    (dot, gap)
}

/// Computes `[top_left, top_right, bottom_left, bottom_right]` dot opacities at `global_phase`.
#[cfg(test)]
pub fn compute_dot_spinner_opacities(global_phase: f32) -> [f32; 4] {
    let base = global_phase.rem_euclid(1.0);

    DOT_PHASE_OFFSETS.map(|offset| {
        let local = (base + offset).rem_euclid(1.0);

        if local <= DOT_PEAK_FRACTION {
            let t = AnimationClock::ease_in_out(local / DOT_PEAK_FRACTION);

            DOT_MIN_OPACITY + (DOT_MAX_OPACITY - DOT_MIN_OPACITY) * t
        } else {
            let t = AnimationClock::ease_in_out(
                (local - DOT_PEAK_FRACTION) / (1.0 - DOT_PEAK_FRACTION),
            );

            DOT_MAX_OPACITY - (DOT_MAX_OPACITY - DOT_MIN_OPACITY) * t
        }
    })
}

/// 2x2 dot-grid clockwise chasing loader (`1400ms` cycle, globally phase-synchronized).
/// Falls back to static `0.8` opacity dots with zero frame scheduling when `!active` or
/// `App::reduce_motion` is enabled.
#[derive(IntoElement)]
pub struct DotPulseSpinner {
    id: ElementId,
    size: Pixels,
    color: Option<Hsla>,
    active: bool,
}

impl DotPulseSpinner {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            size: px(16.0),
            color: None,
            active: true,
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

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;

        self
    }
}

fn dot_spinner_dot_animation(phase_offset: f32) -> TimedTransformation {
    TimedTransformation::new(Duration::from_millis(DOT_SPINNER_PERIOD_MS))
        .from(Transformation::alpha(DOT_MIN_OPACITY))
        .to(Transformation::alpha(DOT_MAX_OPACITY))
        .alternate_with_peak(DOT_PEAK_FRACTION)
        .with_phase_offset(phase_offset)
        .with_alpha_easing(Easing::EaseInOut)
        .with_max_fps(STATUS_INDICATOR_MAX_FPS)
}

impl RenderOnce for DotPulseSpinner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_secondary);
        let size_px = f32::from(self.size).max(8.0);
        let (dot_px, gap_px) = dot_spinner_geometry(size_px);

        if !self.active || cx.reduce_motion() {
            return render_dot_grid(size_px, dot_px, gap_px, color, [DOT_REDUCED_OPACITY; 4])
                .into_any_element();
        }

        let grid_extent = dot_px * 2.0 + gap_px;
        let origin = ((size_px - grid_extent) * 0.5).max(0.0);
        let step = dot_px + gap_px;

        // Animate the 2x2 dot grid purely inside GPUI's scene animator so the
        // enclosing `PaneSlot` cache stays valid with zero Rust re-renders while
        // preserving the clockwise staggered chase (`BL -> TL -> TR -> BR`).
        let dot = |dx: f32, dy: f32, phase_offset: f32| {
            svg()
                .path(PRIMITIVE_DOT_CIRCLE_SVG)
                .absolute()
                .left(px(origin + dx))
                .top(px(origin + dy))
                .size(px(dot_px))
                .text_color(color)
                .with_timed_transformation(dot_spinner_dot_animation(phase_offset))
        };

        div()
            .id(self.id)
            .debug_selector(|| "dot-spinner".to_string())
            .relative()
            .size(px(size_px))
            .flex_shrink_0()
            .child(dot(0.0, 0.0, DOT_PHASE_OFFSETS[0]))
            .child(dot(step, 0.0, DOT_PHASE_OFFSETS[1]))
            .child(dot(0.0, step, DOT_PHASE_OFFSETS[2]))
            .child(dot(step, step, DOT_PHASE_OFFSETS[3]))
            .into_any_element()
    }
}

fn render_dot_grid(
    size_px: f32,
    dot_px: f32,
    gap_px: f32,
    color: Hsla,
    alphas: [f32; 4],
) -> impl IntoElement {
    gpui::canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _, window, _cx| {
            let grid_extent = dot_px * 2.0 + gap_px;

            let origin_x =
                f32::from(bounds.left()) + (f32::from(bounds.size.width) - grid_extent) * 0.5;

            let origin_y =
                f32::from(bounds.top()) + (f32::from(bounds.size.height) - grid_extent) * 0.5;

            let step = dot_px + gap_px;
            let radius = gpui::Corners::all(px(dot_px * 0.5));
            let dot_size = gpui::size(px(dot_px), px(dot_px));

            let offsets = [(0.0, 0.0), (step, 0.0), (0.0, step), (step, step)];

            for ((dx, dy), alpha) in offsets.into_iter().zip(alphas) {
                let dot_bounds =
                    gpui::Bounds::new(gpui::point(px(origin_x + dx), px(origin_y + dy)), dot_size);

                window.paint_quad(gpui::quad(
                    dot_bounds,
                    radius,
                    color.opacity(color.a * alpha),
                    gpui::Edges::default(),
                    Hsla::transparent_black(),
                    gpui::BorderStyle::default(),
                ));
            }
        },
    )
    .size(px(size_px))
    .flex_shrink_0()
}

/// Vector `>_` command prompt indicator with a globally synchronized blinking underscore caret
/// (`2800ms` cycle) for active background tasks and busy shells.
#[derive(IntoElement)]
pub struct PromptCaretIndicator {
    id: ElementId,
    size: Pixels,
    color: Option<Hsla>,
    active: bool,
}

impl PromptCaretIndicator {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            size: px(16.0),
            color: None,
            active: true,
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

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;

        self
    }
}

impl RenderOnce for PromptCaretIndicator {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_secondary);
        let icon_size = self.size;
        let animate = self.active && !cx.reduce_motion();

        let chevron = svg()
            .path(PRIMITIVE_TERMINAL_CHEVRON_SVG)
            .size(icon_size)
            .text_color(color);

        let mut caret = svg()
            .path(PRIMITIVE_TERMINAL_CARET_SVG)
            .size(icon_size)
            .text_color(color);

        if animate {
            caret = caret.with_timed_transformation(
                TimedTransformation::new(Duration::from_millis(TERMINAL_CARET_PERIOD_MS))
                    .from(Transformation::alpha(1.0))
                    .to(Transformation::alpha(0.0))
                    .alternate()
                    .with_alpha_easing(Easing::EaseInOut)
                    .with_max_fps(STATUS_INDICATOR_MAX_FPS),
            );
        }

        div()
            .id(self.id)
            .debug_selector(|| "prompt-caret-indicator".to_string())
            .relative()
            .size(icon_size)
            .flex_shrink_0()
            .child(div().absolute().inset_0().child(chevron))
            .child(div().absolute().inset_0().child(caret))
            .into_any_element()
    }
}

/// Pulsing attention ping dot (`warn` or `accent`) used on pending-interaction badges.
#[derive(IntoElement)]
pub struct UnreadPingDot {
    id: ElementId,
    size: Pixels,
    color: Option<Hsla>,
    animate: bool,
}

impl UnreadPingDot {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            size: px(6.0),
            color: None,
            animate: true,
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

    pub fn animate(mut self, animate: bool) -> Self {
        self.animate = animate;

        self
    }
}

impl RenderOnce for UnreadPingDot {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().warn);
        let core_px = f32::from(self.size).max(4.0);
        let outer_px = core_px * 2.0;

        let mut container = div()
            .id(self.id)
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size(px(outer_px))
            .flex_shrink_0();

        if self.animate && !cx.reduce_motion() {
            container = container.child(
                svg()
                    .path(PRIMITIVE_DOT_CIRCLE_SVG)
                    .absolute()
                    .size(px(core_px))
                    .text_color(color)
                    .with_timed_transformation(
                        TimedTransformation::new(Duration::from_millis(PING_DOT_PERIOD_MS))
                            .from(Transformation::scale(size(1.0, 1.0)).with_alpha(0.55))
                            .to(Transformation::scale(size(2.0, 2.0)).with_alpha(0.0))
                            .with_alpha_easing(Easing::Quadratic)
                            .with_max_fps(STATUS_INDICATOR_MAX_FPS),
                    ),
            );
        }

        container
            .child(div().size(px(core_px)).rounded_full().bg(color))
            .into_any_element()
    }
}

/// Helper converting an optional `AnyElement` for callers that need dynamic sizing.
pub fn render_status_dot_ring(color: Hsla, size: Pixels) -> AnyElement {
    let size_px = f32::from(size).max(8.0);
    let core = (size_px * 0.5).clamp(4.0, 8.0);

    div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(size_px))
        .rounded_full()
        .bg(color.opacity(0.20))
        .flex_shrink_0()
        .child(div().size(px(core)).rounded_full().bg(color))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn dot_spinner_peaks_move_clockwise_every_quarter_cycle() {
        // Expected clockwise peaks: BL (idx 2) at 0.05, TL (idx 0) at 0.30,
        // TR (idx 1) at 0.55, BR (idx 3) at 0.80.
        let expected_peaks = [
            (0.05, 2usize),
            (0.30, 0usize),
            (0.55, 1usize),
            (0.80, 3usize),
        ];

        for (phase, expected_idx) in expected_peaks {
            let opacities = compute_dot_spinner_opacities(phase);

            let (max_idx, max_val) = opacities
                .iter()
                .copied()
                .enumerate()
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .expect("four dots");

            assert_eq!(max_idx, expected_idx, "peak mismatch at phase={phase}");
            assert!(
                (max_val - 1.0).abs() < 1e-4,
                "expected peak ~1.0 at phase={phase}, got {max_val}"
            );
        }
    }

    #[test]
    fn dot_spinner_dots_have_four_distinct_staggered_scene_animations() {
        let anims = DOT_PHASE_OFFSETS.map(dot_spinner_dot_animation);

        for i in 0..anims.len() {
            for j in (i + 1)..anims.len() {
                assert_ne!(
                    anims[i], anims[j],
                    "dots {i} and {j} must not share the same phase animation"
                );
            }
        }
    }

    #[test]
    fn dot_spinner_geometry_respects_minimum_floors() {
        assert_eq!(dot_spinner_geometry(10.0), (3.0, 2.0));
        assert_eq!(dot_spinner_geometry(12.0), (3.0, 2.0));
        assert_eq!(dot_spinner_geometry(16.0), (4.0, 2.0));
        assert_eq!(dot_spinner_geometry(24.0), (6.0, 3.0));
    }

    #[test]
    fn animation_clock_wraps_cleanly() {
        let period = Duration::from_millis(1_400);

        assert!(
            (AnimationClock::cycle_phase_at(Duration::from_millis(0), period) - 0.0).abs() < 1e-5
        );
        assert!(
            (AnimationClock::cycle_phase_at(Duration::from_millis(700), period) - 0.5).abs() < 1e-4
        );
        assert!(
            (AnimationClock::cycle_phase_at(Duration::from_millis(2_100), period) - 0.5).abs()
                < 1e-4
        );
    }
}
