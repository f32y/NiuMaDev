//! Inline task checklist card rendered directly inside the latest turn of the transcript,
//! paired with a low-power animated 4-dot indicator for active `InProgress` steps.

use std::f32::consts::TAU;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt, AnyElement, App, ElementId, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, SharedString, Styled, div, px,
};
use nmd_protocol::chat::PlanStepStatus;
use nmd_ui::{ActiveTheme, Icon, IconName};

use crate::grouper::PlanCardRow;

const DOTS_PERIOD_MS: u64 = 1000;
const DOTS_QUANTIZE_STEPS: f32 = 12.0;

/// Renders a crisp 2x2 four-dot progress indicator (`::`) for active plan steps.
/// Pulses clockwise smoothly when `active` is true and stays static under `reduce_motion`.
pub fn render_plan_dots_indicator(
    id: impl Into<ElementId>,
    active: bool,
    color: Hsla,
    cx: &App,
) -> AnyElement {
    let reduce_motion = cx.reduce_motion();

    if !active || reduce_motion {
        return render_four_dots(color, [0.9, 0.55, 0.35, 0.7]).into_any_element();
    }

    div()
        .flex_shrink_0()
        .with_animation(
            id,
            Animation::new(Duration::from_millis(DOTS_PERIOD_MS)).repeat(),
            move |slot, delta| {
                let stepped = (delta * DOTS_QUANTIZE_STEPS).floor() / DOTS_QUANTIZE_STEPS;
                let phase = stepped * TAU;

                // Clockwise wave: top-left (0), top-right (1), bottom-right (2), bottom-left (3).
                let dot_alpha = |idx: usize| -> f32 {
                    let offset = (idx as f32) * (TAU * 0.25);
                    let wave = ((phase - offset).cos() + 1.0) * 0.5;

                    0.28 + 0.72 * wave
                };

                slot.child(render_four_dots(
                    color,
                    [dot_alpha(0), dot_alpha(1), dot_alpha(3), dot_alpha(2)],
                ))
            },
        )
        .into_any_element()
}

fn render_four_dots(color: Hsla, alphas: [f32; 4]) -> impl IntoElement {
    let dot = |alpha: f32| div().size(px(3.5)).rounded_full().bg(color.opacity(alpha));

    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .size(px(14.0))
        .gap(px(2.5))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.5))
                .child(dot(alphas[0]))
                .child(dot(alphas[1])),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(2.5))
                .child(dot(alphas[2]))
                .child(dot(alphas[3])),
        )
}

/// Renders the inline task checklist card for the latest turn right below the user message.
pub fn render_plan_card(row: &PlanCardRow, cx: &App) -> AnyElement {
    let theme = cx.theme();

    let surface = if theme.is_dark() {
        theme.bg_popover
    } else {
        theme.bg_panel
    };

    let mut card = div()
        .debug_selector(|| "inline-plan-card".to_string())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .my(px(8.0))
        .px(px(14.0))
        .py(px(12.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(surface);

    for (idx, step) in row.steps.iter().enumerate() {
        let (indicator, text_color, weight): (AnyElement, Hsla, FontWeight) = match step.status {
            PlanStepStatus::InProgress => (
                render_plan_dots_indicator(
                    SharedString::from(format!("{}-dots-{idx}", row.key)),
                    row.streaming,
                    theme.fg_secondary,
                    cx,
                ),
                theme.fg_primary,
                FontWeight::MEDIUM,
            ),
            PlanStepStatus::Completed => (
                Icon::new(IconName::CircleCheck)
                    .size(px(14.0))
                    .color(theme.ok)
                    .into_any_element(),
                theme.fg_muted,
                FontWeight::NORMAL,
            ),
            PlanStepStatus::Pending => (
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(14.0))
                    .child(
                        div()
                            .size(px(12.5))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.fg_muted.opacity(0.6)),
                    )
                    .into_any_element(),
                theme.fg_primary.opacity(0.9),
                FontWeight::NORMAL,
            ),
        };

        card = card.child(
            div()
                .debug_selector(move || format!("inline-plan-step:{idx}"))
                .flex()
                .items_start()
                .gap(px(10.0))
                .w_full()
                .child(div().pt(px(3.0)).flex_shrink_0().child(indicator))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(13.5))
                        .line_height(px(20.0))
                        .font_weight(weight)
                        .text_color(text_color)
                        .child(step.content.clone()),
                ),
        );
    }

    card.into_any_element()
}
