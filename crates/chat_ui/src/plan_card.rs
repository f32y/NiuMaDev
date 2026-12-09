//! Inline task checklist card rendered directly inside the latest turn of the transcript,
//! paired with the globally synchronized 2x2 clockwise dot-chase spinner for active steps.

use gpui::{
    AnyElement, App, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, Styled, div, px,
};
use nmd_protocol::chat::{PlanStep, PlanStepStatus};
use nmd_ui::{ActiveTheme, AgentDotSpinner, Icon, IconName};

use crate::grouper::PlanCardRow;

pub const PLAN_CARD_RADIUS_PX: f32 = 14.0;
pub const PLAN_CARD_PADDING_X_PX: f32 = 14.0;
pub const PLAN_CARD_PADDING_Y_PX: f32 = 12.0;
pub const PLAN_STEP_LIST_GAP_PX: f32 = 8.0;
pub const PLAN_STEP_ROW_GAP_PX: f32 = 10.0;
pub const PLAN_STEP_ICON_SIZE_PX: f32 = 14.0;
pub const PLAN_STEP_FONT_SIZE_PX: f32 = 13.5;
pub const PLAN_STEP_LINE_HEIGHT_PX: f32 = 20.0;

/// Renders a crisp 2x2 four-dot clockwise progress indicator (`::`) synchronized via
/// `nmd_ui::AnimationClock`. Stays static under `reduce_motion` or when `!active`.
pub fn render_plan_dots_indicator(
    id: impl Into<ElementId>,
    active: bool,
    color: Hsla,
    _cx: &App,
) -> AnyElement {
    AgentDotSpinner::new(id)
        .size(px(PLAN_STEP_ICON_SIZE_PX))
        .color(color)
        .active(active)
        .into_any_element()
}

/// Renders a single checklist step row using the shared task card typography, spacing, and
/// indicator geometry so inline and docked task lists stay visually aligned.
pub fn render_plan_step_row(
    step: &PlanStep,
    dots_id: impl Into<ElementId>,
    active: bool,
    debug_selector: Option<String>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let (indicator, text_color, weight): (AnyElement, Hsla, FontWeight) = match step.status {
        PlanStepStatus::InProgress => (
            render_plan_dots_indicator(dots_id, active, theme.fg_secondary, cx),
            theme.fg_primary,
            FontWeight::MEDIUM,
        ),
        PlanStepStatus::Completed => (
            Icon::new(IconName::CircleCheck)
                .size(px(PLAN_STEP_ICON_SIZE_PX))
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
                .size(px(PLAN_STEP_ICON_SIZE_PX))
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

    let mut row = div()
        .flex()
        .items_start()
        .gap(px(PLAN_STEP_ROW_GAP_PX))
        .w_full()
        .child(div().pt(px(3.0)).flex_shrink_0().child(indicator))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(PLAN_STEP_FONT_SIZE_PX))
                .line_height(px(PLAN_STEP_LINE_HEIGHT_PX))
                .font_weight(weight)
                .text_color(text_color)
                .child(step.content.clone()),
        );

    if let Some(selector) = debug_selector {
        row = row.debug_selector(move || selector.clone());
    }

    row.into_any_element()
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
        .gap(px(PLAN_STEP_LIST_GAP_PX))
        .w_full()
        .my(px(8.0))
        .px(px(PLAN_CARD_PADDING_X_PX))
        .py(px(PLAN_CARD_PADDING_Y_PX))
        .rounded(px(PLAN_CARD_RADIUS_PX))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(surface);

    for (idx, step) in row.steps.iter().enumerate() {
        card = card.child(render_plan_step_row(
            step,
            SharedString::from(format!("{}-dots-{idx}", row.key)),
            row.streaming,
            Some(format!("inline-plan-step:{idx}")),
            cx,
        ));
    }

    card.into_any_element()
}
