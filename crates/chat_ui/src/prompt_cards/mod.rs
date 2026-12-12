//! Agent interactive approval cards (`PermissionPrompt`, `QuestionPrompt`, `UrlPrompt`),
//! `AuthRequired` recovery guidance, and the `WorkspaceTrust` repository-script approval modal.

pub use self::auth_required::{
    AuthRequiredCardHandlers, AuthRequiredGuidance, estimate_auth_required_card_height,
    render_auth_required_card, resolve_auth_required_guidance,
};
pub use self::panel::{PromptCardsPanel, PromptCardsPanelEvent, PromptCardsPanelStyle};
pub use self::permission::render_permission_card;
pub use self::question_card::{
    QuestionCardHandlers, QuestionDisclosureState, render_question_card,
};
pub use self::question_state::{
    QuestionDraftState, QuestionFieldValidation, QuestionInputCallbackEvent,
    effective_choice_options,
};
pub use self::url_card::{is_safe_http_url, render_url_card};
pub use self::workspace_trust::{
    TrustModalHandlers, WorkspaceTrustModalData, render_workspace_trust_modal,
};
pub use crate::plan_card::{PlanHeightChangeFn, PlanToggleFn, render_plan_bar};

mod auth_required;
mod panel;
mod permission;
mod question_card;
mod question_state;
mod url_card;
mod workspace_trust;

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_protocol::chat::{
    PermissionDecision, PermissionPrompt, PlanStep, QuestionFieldKind, QuestionPrompt, UrlDecision,
    UrlPrompt,
};
use nmd_protocol::id::SubagentId;
use nmd_protocol::trust::RepoScriptApprovalMode;
use nmd_ui::{Icon, IconName, SurfaceRim, Theme, blend_hsla};

use crate::plan_card::PLAN_BAR_COLLAPSED_CHROME_HEIGHT_PX;

pub(super) const MAX_PREVIEW_CHARS: usize = 1200;
pub const OTHER_OPTION_SENTINEL: &str = "__nmt_other__";
const MAX_PROMPT_STACK_HEIGHT_PX: f32 = 360.0;

pub type PermissionRespondFn = Rc<dyn Fn(String, PermissionDecision, &mut Window, &mut App)>;

pub type UrlRespondFn = Rc<dyn Fn(String, UrlDecision, &mut Window, &mut App)>;

pub type ChoicePickFn = Rc<dyn Fn(String, String, usize, &mut Window, &mut App)>;

pub type StepSelectFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub type CollapsedToggleFn = Rc<dyn Fn(bool, &mut Window, &mut App)>;

pub type CopyCodeFn = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub type TrustApproveFn = Rc<dyn Fn(RepoScriptApprovalMode, &mut Window, &mut App)>;

pub type TrustSelectFileFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub type WindowActionFn = Rc<dyn Fn(&mut Window, &mut App)>;

pub type CopyCommandFn = Rc<dyn Fn(String, &mut Window, &mut App)>;

pub type SubagentOpenFn = Rc<dyn Fn(SubagentId, &mut Window, &mut App)>;

/// Controls how subagent attribution pills appear on approval, question, and URL cards.
#[derive(Clone, Default)]
pub struct PromptSubagentContext {
    pub hide_pill: bool,
    pub on_open_subagent: Option<SubagentOpenFn>,
}

pub(super) fn prompt_card_shell(border_color: Hsla, surface: Hsla, theme: &Theme) -> gpui::Div {
    div()
        .relative()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(14.0))
        .border_1()
        .border_color(border_color)
        .bg(surface)
        .shadow(theme.shadow_glass.clone())
        .child(SurfaceRim::specular_top(
            px(14.0),
            theme.surface_specular_top,
        ))
}

pub(super) fn render_subagent_pill(
    id_prefix: &str,
    label: &str,
    subagent_id: Option<&SubagentId>,
    ctx: &PromptSubagentContext,
    theme: &Theme,
) -> Option<AnyElement> {
    if ctx.hide_pill {
        return None;
    }

    let base = div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .flex_shrink_0()
        .px(px(7.0))
        .py(px(1.5))
        .rounded_full()
        .bg(theme.accent_soft)
        .text_size(px(10.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.accent)
        .child(Icon::new(IconName::Bot).size(px(11.0)).color(theme.accent))
        .child(label.to_string());

    if let (Some(id), Some(on_open)) = (subagent_id, ctx.on_open_subagent.as_ref()) {
        let target_id = id.clone();
        let selector_id = id.clone();
        let open_cb = Rc::clone(on_open);
        let hover_bg = blend_hsla(theme.accent_soft, theme.accent, 0.14);

        return Some(
            base.id(SharedString::from(format!(
                "{id_prefix}-subagent-pill-{}",
                id.as_str()
            )))
            .debug_selector(move || format!("prompt-subagent-pill:{}", selector_id.as_str()))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_event, window, cx| {
                cx.stop_propagation();

                open_cb(target_id.clone(), window, cx);
            })
            .into_any_element(),
        );
    }

    Some(base.into_any_element())
}

/// Estimates additional height needed above the composer card for active prompt cards and `PlanBar`.
#[allow(clippy::too_many_arguments)]
pub fn estimate_prompt_stack_height(
    pending_permissions: &[PermissionPrompt],
    pending_questions: &[QuestionPrompt],
    question_collapsed: bool,
    question_body_height_px: Option<f32>,
    pending_urls: &[UrlPrompt],
    plan: &[PlanStep],
    plan_docked: bool,
    plan_steps_height_px: f32,
) -> f32 {
    let mut cards_height = 0.0f32;
    let mut card_count = 0usize;

    for perm in pending_permissions {
        let mut h = 112.0;

        if perm
            .raw_input_preview
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        {
            h += 88.0;
        }

        if perm.options.iter().any(|opt| opt.warning.is_some()) {
            h += 32.0;
        }

        cards_height += h;
        card_count += 1;
    }

    if let Some(question) = pending_questions.first() {
        if let Some(body_height) = question_body_height_px {
            cards_height += 44.0 + body_height.max(0.0);
        } else if question_collapsed {
            cards_height += 44.0;
        } else if let Some(field) = question.questions.first() {
            let option_rows = match field.input_kind {
                QuestionFieldKind::Boolean => 2usize,
                QuestionFieldKind::SingleSelect | QuestionFieldKind::MultiSelect => {
                    field.options.len() + usize::from(field.allow_other)
                }
                QuestionFieldKind::Text
                | QuestionFieldKind::Number
                | QuestionFieldKind::Integer => 1usize,
            };

            cards_height += (136.0 + (option_rows.min(4) as f32) * 44.0).min(330.0);
        } else {
            cards_height += 140.0;
        }

        card_count += 1;
    }

    for _ in pending_urls {
        cards_height += 152.0;
        card_count += 1;
    }

    if card_count > 1 {
        cards_height += (card_count - 1) as f32 * 8.0;
    }

    let mut extra = cards_height.min(MAX_PROMPT_STACK_HEIGHT_PX);

    if card_count > 0 {
        extra += 8.0;
    }

    if plan_docked && !plan.is_empty() {
        extra += PLAN_BAR_COLLAPSED_CHROME_HEIGHT_PX + plan_steps_height_px.max(0.0);
    }

    extra
}

pub(super) fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();

    let prefix: String = chars.by_ref().take(max_chars).collect();

    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}
