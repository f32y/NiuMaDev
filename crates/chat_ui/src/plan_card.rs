//! Inline task checklist card rendered directly inside the latest turn of the transcript,
//! paired with the globally synchronized 2x2 clockwise dot-chase spinner for active steps.

use gpui::{
    AnyElement, App, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, Styled, div, px,
};
use nmd_protocol::chat::PlanStepStatus;
use nmd_ui::{ActiveTheme, AgentDotSpinner, Icon, IconName};

use crate::grouper::PlanCardRow;

/// Renders a crisp 2x2 four-dot clockwise progress indicator (`::`) synchronized via
/// `nmd_ui::AnimationClock`. Stays static under `reduce_motion` or when `!active`.
pub fn render_plan_dots_indicator(
    id: impl Into<ElementId>,
    active: bool,
    color: Hsla,
    _cx: &App,
) -> AnyElement {
    AgentDotSpinner::new(id)
        .size(px(14.0))
        .color(color)
        .active(active)
        .into_any_element()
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
                    .color(theme.fg_muted)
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
