//! Inline task checklist card for active turns and compact settled-turn progress chips
//! paired with a circular ring indicator and collapsible step list.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, Pixels, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{PlanStep, PlanStepStatus};
use nmd_ui::{
    ActiveTheme, Badge, CardShell, CollapsibleReveal, DotPulseSpinner, Icon, IconName,
    ProgressRing, ScrollArea, StyledExt, UiTone, center_box, h_between, h_flex, h_stack,
    render_rotating_chevron, shrink0_text, text_el, v_flex,
};

use crate::disclosures::{
    DisclosureKind, DisclosureState, DisclosureToggleHandler, attach_disclosure_toggle,
};
use crate::grouper::{PlanCardRow, PlanChipRow, count_completed_plan_steps};
use crate::utils::disclosure_reveal_box;

pub const PLAN_CARD_RADIUS_PX: f32 = 14.0;
pub const PLAN_CARD_PADDING_X_PX: f32 = 14.0;
pub const PLAN_CARD_PADDING_Y_PX: f32 = 12.0;
pub const PLAN_STEP_LIST_GAP_PX: f32 = 8.0;
pub const PLAN_STEP_ROW_GAP_PX: f32 = 10.0;
pub const PLAN_STEP_ICON_SIZE_PX: f32 = 14.0;
pub const PLAN_STEP_FONT_SIZE_PX: f32 = 13.5;
pub const PLAN_STEP_LINE_HEIGHT_PX: f32 = 20.0;
const PLAN_CHIP_RING_SIZE_PX: f32 = 12.0;
const PLAN_BAR_HEADER_HEIGHT_PX: f32 = 40.0;
const PLAN_BAR_MARGIN_BOTTOM_PX: f32 = 6.0;

pub(crate) const PLAN_BAR_COLLAPSED_CHROME_HEIGHT_PX: f32 =
    PLAN_BAR_HEADER_HEIGHT_PX + 2.0 + PLAN_BAR_MARGIN_BOTTOM_PX;

const PLAN_BAR_STEPS_MAX_HEIGHT_PX: f32 = 220.0;

pub type PlanToggleFn = Rc<dyn Fn(&mut Window, &mut App)>;

pub type PlanHeightChangeFn = Rc<dyn Fn(Pixels, &mut Window, &mut App)>;

/// Renders a crisp 2x2 four-dot clockwise progress indicator (`::`) synchronized via
/// `nmd_ui::AnimationClock`. Stays static under `reduce_motion` or when `!active`.
pub(crate) fn render_plan_dots_indicator(
    id: impl Into<ElementId>,
    active: bool,
    color: Hsla,
) -> AnyElement {
    DotPulseSpinner::new(id)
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
            render_plan_dots_indicator(dots_id, active, theme.fg_secondary),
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
            center_box()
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
            text_el(PLAN_STEP_FONT_SIZE_PX, text_color, step.content.clone())
                .flex_min_w_0()
                .line_height(px(PLAN_STEP_LINE_HEIGHT_PX))
                .font_weight(weight),
        );

    if let Some(selector) = debug_selector {
        row = row.debug_selector(move || selector.clone());
    }

    row.into_any_element()
}

/// Renders the bordered step checklist card body shared by the live inline card and
/// expanded settled-turn plan chips.
pub fn render_plan_steps_card(
    key: &str,
    steps: &[PlanStep],
    active: bool,
    card_selector: String,
    step_selector_prefix: &str,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let mut card = CardShell::inset()
        .radius(px(PLAN_CARD_RADIUS_PX))
        .border_color(theme.border_subtle)
        .bg(theme.elevated_surface())
        .debug_selector(move || card_selector.clone())
        .gap(px(PLAN_STEP_LIST_GAP_PX))
        .padding(PLAN_CARD_PADDING_X_PX, PLAN_CARD_PADDING_Y_PX);

    for (idx, step) in steps.iter().enumerate() {
        card = card.child(render_plan_step_row(
            step,
            SharedString::from(format!("{key}-dots-{idx}")),
            active,
            Some(format!("{step_selector_prefix}:{idx}")),
            cx,
        ));
    }

    card.into_any_element()
}

/// Renders the live inline task checklist card for the active turn.
pub fn render_plan_card(row: &PlanCardRow, cx: &App) -> AnyElement {
    div()
        .w_full()
        .my(px(8.0))
        .child(render_plan_steps_card(
            row.key.as_ref(),
            &row.steps,
            row.streaming,
            "inline-plan-card".to_string(),
            "inline-plan-step",
            cx,
        ))
        .into_any_element()
}

/// Renders the compact settled-turn step progress chip (`[ring] X/Y steps >`) placed beside
/// `Worked for` or on a standalone fallback row.
pub(crate) fn render_plan_progress_chip(
    key: &SharedString,
    completed: usize,
    total: usize,
    expanded: bool,
    on_toggle: Option<DisclosureToggleHandler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let ratio = if total == 0 {
        0.0
    } else {
        completed as f32 / total as f32
    };

    let fg = if expanded {
        theme.fg_primary
    } else {
        theme.fg_muted
    };

    let hover_fg = theme.fg_primary;
    let hover_bg = theme.bg_control;

    let ring_color = if expanded || (total > 0 && completed == total) {
        theme.fg_secondary
    } else {
        theme.fg_muted
    };

    let selector_key = key.clone();

    attach_disclosure_toggle(
        h_stack(5.0)
            .id(SharedString::from(format!("{key}-plan-chip")))
            .debug_selector(move || format!("plan-chip:{selector_key}"))
            .h(px(22.0))
            .px(px(7.0))
            .rounded_full()
            .border_1()
            .border_color(if expanded {
                theme.border_strong
            } else {
                theme.border_subtle
            })
            .bg(if expanded {
                theme.bg_control
            } else {
                theme.bg_control.opacity(0.6)
            })
            .text_size(px(12.0))
            .line_height(px(16.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            .child(
                ProgressRing::new(ratio)
                    .size(PLAN_CHIP_RING_SIZE_PX)
                    .color(ring_color),
            )
            .child(tr!(
                cx,
                "chat.steps_progress",
                done = completed,
                total = total
            ))
            .child(render_rotating_chevron(
                SharedString::from(format!("{key}-plan-chip-chevron")),
                expanded,
                px(11.0),
                fg,
            )),
        DisclosureKind::PlanChip,
        key.clone(),
        on_toggle.as_ref(),
    )
    .into_any_element()
}

/// Renders a standalone settled-turn plan chip row when the turn recorded steps without a
/// `WorkGroup` row to host the chip inline beside `Worked for`.
pub(crate) fn render_standalone_plan_chip(
    row: &PlanChipRow,
    open: bool,
    mounted: bool,
    initial_open: bool,
    on_toggle: Option<DisclosureToggleHandler>,
    cx: &App,
) -> AnyElement {
    let completed = count_completed_plan_steps(&row.steps);
    let root_selector = row.key.clone();

    let mut root = v_flex()
        .debug_selector(move || format!("plan-chip-row:{root_selector}"))
        .w_full()
        .my(px(6.0))
        .child(h_flex().min_h(px(24.0)).child(render_plan_progress_chip(
            &row.key,
            completed,
            row.steps.len(),
            open,
            on_toggle,
            cx,
        )));

    if mounted {
        root = root.child(render_plan_chip_reveal(
            &row.key,
            &row.steps,
            open,
            initial_open,
            cx,
        ));
    }

    root.into_any_element()
}

pub(crate) fn render_plan_chip_reveal(
    key: &SharedString,
    steps: &[PlanStep],
    open: bool,
    initial_open: bool,
    cx: &App,
) -> AnyElement {
    let reveal_selector = key.clone();

    let body = div()
        .w_full()
        .pt(px(6.0))
        .pb(px(2.0))
        .child(render_plan_steps_card(
            key.as_ref(),
            steps,
            false,
            format!("plan-chip-card:{key}"),
            "plan-chip-step",
            cx,
        ));

    disclosure_reveal_box(
        move || format!("plan-chip-reveal:{reveal_selector}"),
        format!("{key}-plan-reveal"),
        DisclosureState {
            open,
            mounted: true,
            initial_open,
        },
        body,
    )
}

/// Renders a compact collapsible `PlanBar` directly above the floating composer card.
/// Smoothly reveals and collapses the step list, unmounting it once collapsed.
#[allow(clippy::too_many_arguments)]
pub fn render_plan_bar(
    steps: &[PlanStep],
    active: bool,
    open: bool,
    mounted: bool,
    initial_open: bool,
    on_toggle: PlanToggleFn,
    on_height_change: PlanHeightChangeFn,
    cx: &App,
) -> Option<AnyElement> {
    if steps.is_empty() {
        return None;
    }

    let theme = cx.theme();
    let total = steps.len();
    let completed = count_completed_plan_steps(steps);
    let active_step = steps
        .iter()
        .find(|step| step.status == PlanStepStatus::InProgress);
    let hover_bg = theme.bg_control;

    let leading_indicator: AnyElement = if active_step.is_some() {
        render_plan_dots_indicator("composer-plan-header-dots", active, theme.fg_secondary)
    } else {
        let icon = if completed == total && total > 0 {
            IconName::CircleCheck
        } else {
            IconName::Layers
        };

        Icon::new(icon)
            .size(px(PLAN_STEP_ICON_SIZE_PX))
            .color(theme.fg_muted)
            .into_any_element()
    };

    let mut header_content = h_stack(8.0)
        .flex_min_w_0()
        .child(
            shrink0_text(
                PLAN_STEP_FONT_SIZE_PX,
                theme.fg_primary,
                tr!(cx, "prompt.plan_title"),
            )
            .line_height(px(PLAN_STEP_LINE_HEIGHT_PX))
            .font_weight(FontWeight::MEDIUM),
        )
        .child(Badge::new(format!("{completed}/{total}")).tone(UiTone::Neutral));

    if !open && let Some(step) = active_step {
        header_content = header_content.child(
            text_el(PLAN_STEP_FONT_SIZE_PX, theme.fg_muted, step.content.clone())
                .ellipsis()
                .line_height(px(PLAN_STEP_LINE_HEIGHT_PX)),
        );
    }

    let mut header = h_between()
        .id("composer-plan-toggle")
        .debug_selector(|| "composer-plan-toggle".to_string())
        .gap(px(8.0))
        .h(px(PLAN_BAR_HEADER_HEIGHT_PX))
        .px(px(PLAN_CARD_PADDING_X_PX))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_event: &ClickEvent, window, cx| on_toggle(window, cx))
        .child(
            h_stack(PLAN_STEP_ROW_GAP_PX)
                .flex_min_w_0()
                .child(div().flex_shrink_0().child(leading_indicator))
                .child(header_content),
        )
        .child(render_rotating_chevron(
            "composer-plan-chevron",
            open,
            px(PLAN_STEP_ICON_SIZE_PX),
            theme.fg_muted,
        ));

    header = if mounted {
        header.rounded_t(px(PLAN_CARD_RADIUS_PX - 1.0))
    } else {
        header.rounded(px(PLAN_CARD_RADIUS_PX - 1.0))
    };

    let mut bar = CardShell::inset()
        .radius(px(PLAN_CARD_RADIUS_PX))
        .border_color(theme.border_subtle)
        .bg(theme.elevated_surface())
        .debug_selector(|| "composer-plan-bar".to_string())
        .child(header);

    if mounted {
        let mut list = ScrollArea::keyed("composer-plan-steps")
            .debug_selector(|| "composer-plan-steps".to_string())
            .gap(px(PLAN_STEP_LIST_GAP_PX))
            .max_h(px(PLAN_BAR_STEPS_MAX_HEIGHT_PX))
            .pad_xy(PLAN_CARD_PADDING_X_PX, PLAN_CARD_PADDING_Y_PX);

        for (idx, step) in steps.iter().enumerate() {
            list = list.child(render_plan_step_row(
                step,
                SharedString::from(format!("composer-plan-step-dots-{idx}")),
                active,
                Some(format!("composer-plan-step:{idx}")),
                cx,
            ));
        }

        let list_panel = div()
            .w_full()
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(list);

        bar = bar.child(
            div()
                .w_full()
                .debug_selector(|| "composer-plan-reveal".to_string())
                .child(
                    CollapsibleReveal::new("composer-plan-reveal", open, list_panel)
                        .initial_open(initial_open)
                        .on_height_change(move |height, window, cx| {
                            on_height_change(height, window, cx);
                        }),
                ),
        );
    }

    Some(
        div()
            .w_full()
            .mb(px(PLAN_BAR_MARGIN_BOTTOM_PX))
            .child(bar)
            .into_any_element(),
    )
}
