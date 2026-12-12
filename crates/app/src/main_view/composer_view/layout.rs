//! Pure layout height calculation and config-option partitioning helpers for `ComposerView`.

use std::collections::HashSet;

use gpui::{App, Pixels, SharedString, px};
use nmd_chat_ui::{
    ProviderLogo, VISIBLE_QUEUE_ROWS, estimate_auth_required_card_height,
    estimate_prompt_stack_height, is_queued_item_expandable, resolve_auth_required_guidance,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{ChatConfigOption, ChatConfigOptionType, ChatPhase};
use nmd_protocol::provider::ProviderConfig;
use nmd_protocol::state::SendShortcut;
use nmd_ui::{AnimatedPresence, SubmitShortcut};

use super::{ActiveDropdown, ComposerSessionState};
use crate::shortcuts::send_shortcut_label;

pub(super) fn map_submit_shortcut(shortcut: SendShortcut) -> SubmitShortcut {
    match shortcut {
        SendShortcut::Enter => SubmitShortcut::Enter,
        SendShortcut::ModEnter => SubmitShortcut::CmdEnter,
    }
}

pub(super) fn composer_placeholder(shortcut: SendShortcut, cx: &App) -> SharedString {
    match shortcut {
        SendShortcut::Enter => tr!(cx, "composer.placeholder_enter"),
        SendShortcut::ModEnter => {
            let label = send_shortcut_label(SendShortcut::ModEnter, cx);

            tr!(cx, "composer.placeholder_cmd_enter", shortcut = label)
        }
    }
}

pub(super) fn dropdown_state(
    presence: &AnimatedPresence<ActiveDropdown>,
    target: ActiveDropdown,
) -> (bool, bool) {
    match presence.current() {
        Some((active, open)) if *active == target => (true, open),
        _ => (false, false),
    }
}

pub(super) struct PartitionedConfigOptions<'a> {
    pub(super) mode: Option<&'a ChatConfigOption>,
    pub(super) model: Option<&'a ChatConfigOption>,
    pub(super) extras: Vec<&'a ChatConfigOption>,
}

fn is_mode_option(opt: &ChatConfigOption) -> bool {
    opt.id.eq_ignore_ascii_case("mode")
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
}

fn is_model_option(opt: &ChatConfigOption) -> bool {
    opt.id.eq_ignore_ascii_case("model")
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
}

pub(super) fn resolve_provider_logo(provider: &ProviderConfig) -> Option<ProviderLogo> {
    ProviderLogo::resolve(Some(provider.kind()), Some(&provider.icon))
        .or_else(|| ProviderLogo::resolve(Some(provider.kind()), Some(&provider.name)))
}

pub(crate) fn is_full_access_mode(value: &str, name: Option<&str>) -> bool {
    let lower_val = value.to_ascii_lowercase();

    if matches!(
        lower_val.as_str(),
        "full-access" | "full_access" | "danger-full-access" | "bypasspermissions"
    ) {
        return true;
    }

    name.is_some_and(|label| label.trim().eq_ignore_ascii_case("full access"))
}

pub(super) fn partition_config_options(
    options: &[ChatConfigOption],
) -> PartitionedConfigOptions<'_> {
    let mut mode = None;
    let mut model = None;
    let mut extras = Vec::new();

    for opt in options {
        if mode.is_none() && is_mode_option(opt) {
            mode = Some(opt);
        } else if model.is_none() && is_model_option(opt) {
            model = Some(opt);
        } else if opt.option_type == ChatConfigOptionType::Boolean || !opt.options.is_empty() {
            extras.push(opt);
        }
    }

    PartitionedConfigOptions {
        mode,
        model,
        extras,
    }
}

fn estimate_expanded_queued_row_height(text: &str) -> f32 {
    let explicit_lines = text.lines().count().max(1);
    let wrapped_lines = text.chars().count().div_ceil(68).max(1);
    let estimated_lines = explicit_lines.max(wrapped_lines).min(8) as f32;

    (estimated_lines * 17.0 + 18.0).min(152.0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_composer_height_with_prompt_state(
    textarea_height: Pixels,
    session: &ComposerSessionState,
    question_collapsed: bool,
    question_body_height_px: Option<f32>,
    active_provider: Option<&ProviderConfig>,
    plan_steps_height_px: f32,
    attachment_count: usize,
    reference_count: usize,
    show_all_queued: bool,
    expanded_queued_ids: &HashSet<String>,
    is_editing_queued: bool,
    cache_expired_banner: bool,
) -> Pixels {
    // 6px top padding + 2px card borders + 44px bottom toolbar (36px min-h + 8px bottom pad).
    let mut height = 52.0 + f32::from(textarea_height);

    if is_editing_queued {
        height += 34.0;
    } else if cache_expired_banner {
        height += 36.0;
    }

    if attachment_count > 0 {
        height += 62.0;
    } else if reference_count > 0 {
        height += 40.0;
    }

    height += estimate_prompt_stack_height(
        &session.pending_permissions,
        &session.pending_questions,
        question_collapsed,
        question_body_height_px,
        &session.pending_url_elicitations,
        &session.plan,
        session.plan_docked,
        plan_steps_height_px,
    );

    if session.phase == ChatPhase::AuthRequired {
        let has_error_detail = session
            .last_error
            .as_deref()
            .is_some_and(|msg| !msg.trim().is_empty());

        let guidance = resolve_auth_required_guidance(active_provider, session.provider_kind);

        height +=
            estimate_auth_required_card_height(guidance.login_command.is_some(), has_error_detail);
    }

    if !session.queued_prompts.is_empty() {
        let total = session.queued_prompts.len();

        let visible_count = if show_all_queued {
            total
        } else {
            total.min(VISIBLE_QUEUE_ROWS)
        };

        let expanded_extra: f32 = session
            .queued_prompts
            .iter()
            .take(visible_count)
            .filter(|item| {
                is_queued_item_expandable(&item.text) && expanded_queued_ids.contains(&item.id)
            })
            .map(|item| estimate_expanded_queued_row_height(&item.text))
            .sum();

        let overflow_bar = if total > VISIBLE_QUEUE_ROWS {
            26.0
        } else {
            0.0
        };

        height += 52.0 + visible_count as f32 * 34.0 + expanded_extra + overflow_bar;
    }

    px(height.ceil())
}
