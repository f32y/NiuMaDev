use std::sync::LazyLock;
use std::time::{Duration, Instant};

use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, ElementId, Hsla, InteractiveElement,
    IntoElement, LineCap, LineJoin, ParentElement, Path, PathBuilder, PathStyle, Pixels,
    RenderOnce, StrokeOptions, Styled, Window, canvas, div, point, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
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
/// `AgentDotSpinner`, `TerminalCaretIndicator`, `UnreadPingDot`, and `ShimmerText`.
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

/// Computes `(dot_diameter_px, gap_px)` for an `AgentDotSpinner` of `size_px`.
pub fn dot_spinner_geometry(size_px: f32) -> (f32, f32) {
    let dot = (size_px / 4.0).round().max(3.0);
    let gap = (size_px / 8.0).round().max(2.0);

    (dot, gap)
}

/// Computes `[top_left, top_right, bottom_left, bottom_right]` dot opacities at `global_phase`.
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

/// Computes the blinking underline caret opacity (`0.0..=1.0`) at `global_phase`
/// (`0%..50% -> 1.0`, `75% -> 0.0`, `100% -> 1.0`).
pub fn compute_terminal_caret_opacity(global_phase: f32) -> f32 {
    let p = global_phase.rem_euclid(1.0);

    if p <= 0.50 {
        1.0
    } else if p <= 0.75 {
        1.0 - AnimationClock::ease_in_out((p - 0.50) / 0.25)
    } else {
        AnimationClock::ease_in_out((p - 0.75) / 0.25)
    }
}

/// 2x2 dot-grid clockwise chasing loader (`1400ms` cycle, globally phase-synchronized).
/// Falls back to static `0.8` opacity dots with zero frame scheduling when `!active` or
/// `App::reduce_motion` is enabled.
#[derive(IntoElement)]
pub struct AgentDotSpinner {
    id: ElementId,
    size: Pixels,
    color: Option<Hsla>,
    active: bool,
}

impl AgentDotSpinner {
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

impl RenderOnce for AgentDotSpinner {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_secondary);
        let size_px = f32::from(self.size).max(8.0);
        let (dot_px, gap_px) = dot_spinner_geometry(size_px);

        if !self.active || cx.reduce_motion() {
            return render_dot_grid(size_px, dot_px, gap_px, color, [DOT_REDUCED_OPACITY; 4])
                .into_any_element();
        }

        let period = Duration::from_millis(DOT_SPINNER_PERIOD_MS);

        let anim = Animation::new(period)
            .repeat()
            .with_max_fps(STATUS_INDICATOR_MAX_FPS);

        div()
            .debug_selector(|| "agent-dot-spinner".to_string())
            .flex_shrink_0()
            .with_animation(self.id, anim, move |slot, _delta| {
                let phase = AnimationClock::cycle_phase(period);
                let alphas = compute_dot_spinner_opacities(phase);

                slot.child(render_dot_grid(size_px, dot_px, gap_px, color, alphas))
            })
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
    let dot = |alpha: f32| {
        div()
            .size(px(dot_px))
            .rounded_full()
            .bg(color.opacity(color.a * alpha))
    };

    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size(px(size_px))
        .gap(px(gap_px))
        .flex_shrink_0()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(gap_px))
                .child(dot(alphas[0]))
                .child(dot(alphas[1])),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(gap_px))
                .child(dot(alphas[2]))
                .child(dot(alphas[3])),
        )
}

/// Vector `>_` terminal indicator with a globally synchronized blinking underscore caret
/// (`2800ms` cycle) for active background tasks and busy shells.
#[derive(IntoElement)]
pub struct TerminalCaretIndicator {
    id: ElementId,
    size: Pixels,
    color: Option<Hsla>,
    active: bool,
}

impl TerminalCaretIndicator {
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

impl RenderOnce for TerminalCaretIndicator {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.color.unwrap_or(cx.theme().fg_secondary);
        let size = self.size;

        if !self.active || cx.reduce_motion() {
            return render_terminal_caret_canvas(size, color, 1.0).into_any_element();
        }

        let period = Duration::from_millis(TERMINAL_CARET_PERIOD_MS);

        let anim = Animation::new(period)
            .repeat()
            .with_max_fps(STATUS_INDICATOR_MAX_FPS);

        div()
            .debug_selector(|| "terminal-caret-indicator".to_string())
            .flex_shrink_0()
            .with_animation(self.id, anim, move |slot, _delta| {
                let phase = AnimationClock::cycle_phase(period);
                let caret_opacity = compute_terminal_caret_opacity(phase);

                slot.child(render_terminal_caret_canvas(size, color, caret_opacity))
            })
            .into_any_element()
    }
}

fn render_terminal_caret_canvas(size: Pixels, color: Hsla, caret_opacity: f32) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _state, window, _cx| {
            if let Some(chevron) = build_terminal_chevron_path(bounds) {
                window.paint_path(chevron, color);
            }

            if caret_opacity > 0.01
                && let Some(caret) = build_terminal_caret_path(bounds)
            {
                window.paint_path(caret, color.opacity(color.a * caret_opacity));
            }
        },
    )
    .size(size)
    .flex_shrink_0()
}

fn terminal_viewbox_metrics(bounds: Bounds<Pixels>) -> (f32, f32, f32, f32) {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    let side = w.min(h).max(1.0);
    let scale = side / 16.0;
    let ox = f32::from(bounds.origin.x) + (w - side) * 0.5;
    let oy = f32::from(bounds.origin.y) + (h - side) * 0.5;

    (ox, oy, scale, (1.4 * scale).max(1.0))
}

fn build_terminal_chevron_path(bounds: Bounds<Pixels>) -> Option<Path> {
    let (ox, oy, scale, line_width) = terminal_viewbox_metrics(bounds);
    let pt = |x: f32, y: f32| point(px(ox + x * scale), px(oy + y * scale));

    let mut builder = PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
        line_width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }));

    builder.move_to(pt(3.7, 5.2));
    builder.line_to(pt(6.7, 8.0));
    builder.line_to(pt(3.7, 10.8));

    builder.build().ok()
}

fn build_terminal_caret_path(bounds: Bounds<Pixels>) -> Option<Path> {
    let (ox, oy, scale, line_width) = terminal_viewbox_metrics(bounds);
    let pt = |x: f32, y: f32| point(px(ox + x * scale), px(oy + y * scale));

    let mut builder = PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
        line_width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }));

    builder.move_to(pt(8.3, 10.8));
    builder.line_to(pt(12.3, 10.8));

    builder.build().ok()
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

        if !self.animate || cx.reduce_motion() {
            return div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(outer_px))
                .flex_shrink_0()
                .child(div().size(px(core_px)).rounded_full().bg(color))
                .into_any_element();
        }

        let period = Duration::from_millis(PING_DOT_PERIOD_MS);

        let anim = Animation::new(period)
            .repeat()
            .with_max_fps(STATUS_INDICATOR_MAX_FPS);

        div()
            .flex_shrink_0()
            .with_animation(self.id, anim, move |slot, _delta| {
                let phase = AnimationClock::cycle_phase(period);
                let ring_px = core_px + (outer_px - core_px) * phase;
                let ring_alpha = (1.0 - phase).powi(2) * 0.55;

                slot.child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(outer_px))
                        .child(
                            div()
                                .absolute()
                                .size(px(ring_px))
                                .rounded_full()
                                .bg(color.opacity(ring_alpha)),
                        )
                        .child(div().size(px(core_px)).rounded_full().bg(color)),
                )
            })
            .into_any_element()
    }
}

/// Unified visual state for sessions, subagents, and background tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentVisualStatus {
    /// Highest priority: awaiting user approval, question response, or URL confirmation.
    PendingInteraction { icon: IconName },
    /// Running background shell / workflow / monitor work (`>_` blinking caret).
    BackgroundWorking,
    /// Active LLM generation or subagent execution (2x2 dot-grid chase).
    Loading,
    /// Completed in background with unread output (layered accent dot).
    Unread,
    /// Settled successfully.
    Completed,
    /// Settled with error.
    Failed,
    /// Stopped by user.
    Stopped,
    /// Cancelled before completion.
    Cancelled,
    /// Idle fallback with optional glyph.
    Idle { icon: Option<IconName> },
}

/// Resolves `AgentVisualStatus` using the strict WebUI precedence order:
/// `PendingInteraction > BackgroundWorking > Loading > Unread > terminal/idle`.
pub fn resolve_agent_visual_status(
    pending_interaction_icon: Option<IconName>,
    is_background_working: bool,
    is_loading: bool,
    is_unread: bool,
    idle_fallback: AgentVisualStatus,
) -> AgentVisualStatus {
    if let Some(icon) = pending_interaction_icon {
        return AgentVisualStatus::PendingInteraction { icon };
    }

    if is_background_working {
        return AgentVisualStatus::BackgroundWorking;
    }

    if is_loading {
        return AgentVisualStatus::Loading;
    }

    if is_unread {
        return AgentVisualStatus::Unread;
    }

    idle_fallback
}

/// Renders the canonical status glyph for an `AgentVisualStatus`.
#[derive(IntoElement)]
pub struct AgentStatusIcon {
    id: ElementId,
    status: AgentVisualStatus,
    size: Pixels,
    color: Option<Hsla>,
    active: bool,
}

impl AgentStatusIcon {
    pub fn new(id: impl Into<ElementId>, status: AgentVisualStatus) -> Self {
        Self {
            id: id.into(),
            status,
            size: px(14.0),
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

impl RenderOnce for AgentStatusIcon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let size_px = f32::from(self.size).max(10.0);

        match self.status {
            AgentVisualStatus::PendingInteraction { icon } => {
                let icon_color = self.color.unwrap_or(theme.warn);
                let ping_size = (size_px * 0.36).clamp(4.0, 6.0);

                div()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(size_px))
                    .flex_shrink_0()
                    .child(Icon::new(icon).size(px(size_px)).color(icon_color))
                    .child(
                        div()
                            .absolute()
                            .top(px(-ping_size * 0.65))
                            .right(px(-ping_size * 0.65))
                            .child(
                                UnreadPingDot::new((self.id, "ping"))
                                    .size(px(ping_size))
                                    .color(theme.warn)
                                    .animate(self.active),
                            ),
                    )
                    .into_any_element()
            }
            AgentVisualStatus::BackgroundWorking => TerminalCaretIndicator::new(self.id)
                .size(self.size)
                .color(self.color.unwrap_or(theme.accent))
                .active(self.active)
                .into_any_element(),
            AgentVisualStatus::Loading => AgentDotSpinner::new(self.id)
                .size(self.size)
                .color(self.color.unwrap_or(theme.accent))
                .active(self.active)
                .into_any_element(),
            AgentVisualStatus::Unread => {
                let accent = self.color.unwrap_or(theme.accent);
                let core = (size_px * 0.44).clamp(5.0, 7.5);
                let ring = (core * 1.9).min(size_px);

                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(size_px))
                    .flex_shrink_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(ring))
                            .rounded_full()
                            .bg(accent.opacity(0.20))
                            .child(div().size(px(core)).rounded_full().bg(accent)),
                    )
                    .into_any_element()
            }
            AgentVisualStatus::Completed => Icon::new(IconName::CircleCheck)
                .size(self.size)
                .color(self.color.unwrap_or(theme.ok))
                .into_any_element(),
            AgentVisualStatus::Failed => Icon::new(IconName::CircleAlert)
                .size(self.size)
                .color(self.color.unwrap_or(theme.danger))
                .into_any_element(),
            AgentVisualStatus::Stopped => Icon::new(IconName::Square)
                .size(self.size)
                .color(self.color.unwrap_or(theme.fg_muted))
                .into_any_element(),
            AgentVisualStatus::Cancelled => Icon::new(IconName::X)
                .size(self.size)
                .color(self.color.unwrap_or(theme.fg_muted))
                .into_any_element(),
            AgentVisualStatus::Idle { icon } => match icon {
                Some(name) => Icon::new(name)
                    .size(self.size)
                    .color(self.color.unwrap_or(theme.fg_muted))
                    .into_any_element(),
                None => div().size(self.size).flex_shrink_0().into_any_element(),
            },
        }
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
    fn dot_spinner_geometry_respects_minimum_floors() {
        assert_eq!(dot_spinner_geometry(10.0), (3.0, 2.0));
        assert_eq!(dot_spinner_geometry(12.0), (3.0, 2.0));
        assert_eq!(dot_spinner_geometry(16.0), (4.0, 2.0));
        assert_eq!(dot_spinner_geometry(24.0), (6.0, 3.0));
    }

    #[test]
    fn terminal_caret_opacity_matches_blink_keyframes() {
        assert!((compute_terminal_caret_opacity(0.0) - 1.0).abs() < 1e-4);
        assert!((compute_terminal_caret_opacity(0.25) - 1.0).abs() < 1e-4);
        assert!((compute_terminal_caret_opacity(0.50) - 1.0).abs() < 1e-4);
        assert!(
            compute_terminal_caret_opacity(0.625) > 0.3
                && compute_terminal_caret_opacity(0.625) < 0.7
        );
        assert!(compute_terminal_caret_opacity(0.75) < 1e-4);
        assert!((compute_terminal_caret_opacity(0.9999) - 1.0).abs() < 1e-3);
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

    #[test]
    fn agent_visual_status_enforces_strict_precedence() {
        let idle = AgentVisualStatus::Completed;

        assert_eq!(
            resolve_agent_visual_status(Some(IconName::Shield), true, true, true, idle),
            AgentVisualStatus::PendingInteraction {
                icon: IconName::Shield
            }
        );
        assert_eq!(
            resolve_agent_visual_status(None, true, true, true, idle),
            AgentVisualStatus::BackgroundWorking
        );
        assert_eq!(
            resolve_agent_visual_status(None, false, true, true, idle),
            AgentVisualStatus::Loading
        );
        assert_eq!(
            resolve_agent_visual_status(None, false, false, true, idle),
            AgentVisualStatus::Unread
        );
        assert_eq!(
            resolve_agent_visual_status(None, false, false, false, idle),
            AgentVisualStatus::Completed
        );
    }
}
