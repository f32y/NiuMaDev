//! Pure layout height calculation and config-option partitioning helpers for `ComposerView`.

use std::collections::HashSet;

use gpui::{App, Pixels, SharedString, px};
use nmd_chat::drivers::resolve_auth_guidance;
use nmd_chat_ui::{
    AuthRequiredCardModel, ProviderLogo, VISIBLE_QUEUE_ROWS, estimate_auth_required_card_height,
    estimate_prompt_stack_height, is_queued_item_expandable,
};
use nmd_i18n::{ActiveLocale, tr};
use nmd_protocol::chat::{ChatConfigOption, ChatConfigOptionType, ChatPhase};
use nmd_protocol::provider::ProviderType;
use nmd_storage::preferences::SendShortcut;
use nmd_storage::provider::ProviderConfig;
use nmd_ui::{AnimatedPresence, SubmitShortcut};

use super::{ActiveDropdown, ComposerSessionState};
use crate::shortcuts::send_shortcut_label;
use crate::utils;

pub(crate) fn map_submit_shortcut(shortcut: SendShortcut) -> SubmitShortcut {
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

pub(super) fn resolve_provider_logo(provider: &ProviderConfig) -> Option<ProviderLogo> {
    utils::resolve_provider_logo(Some(provider.ty()), Some(&provider.icon))
        .or_else(|| utils::resolve_provider_logo(Some(provider.ty()), Some(&provider.name)))
}

pub(super) fn build_auth_required_card_model(
    provider: Option<&ProviderConfig>,
    fallback_kind: Option<ProviderType>,
    error_detail: Option<&str>,
    reconnecting: bool,
    has_retry_prompt: bool,
    cx: &App,
) -> AuthRequiredCardModel {
    let guidance = resolve_auth_guidance(provider, fallback_kind);

    let hint_text = match (
        &guidance.login_command,
        guidance.env_var_hint,
        guidance.custom_hint_i18n_key,
    ) {
        (Some(command), Some(env_var), _) => tr!(
            cx,
            "auth_required.hint_cli_or_env",
            command = command.as_str(),
            env_var = env_var
        ),
        (None, Some(env_var), _) => tr!(
            cx,
            "auth_required.hint_env_or_cli",
            provider = guidance.provider_name.as_str(),
            env_var = env_var
        ),
        (_, _, Some(custom_key)) => cx.t(custom_key),
        _ => tr!(
            cx,
            "auth_required.hint_generic",
            provider = guidance.provider_name.as_str()
        ),
    };

    AuthRequiredCardModel {
        provider_name: SharedString::from(guidance.provider_name),
        hint_text,
        login_command: guidance.login_command,
        error_detail: error_detail.map(str::to_string),
        reconnecting,
        has_retry_prompt,
    }
}

pub(super) fn partition_config_options(
    options: &[ChatConfigOption],
) -> PartitionedConfigOptions<'_> {
    let mut mode = None;
    let mut model = None;
    let mut extras = Vec::new();

    for opt in options {
        if mode.is_none() && opt.is_mode() {
            mode = Some(opt);
        } else if model.is_none() && opt.is_model() {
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
    const MAX_LINES: usize = 8;
    const CHARS_PER_LINE: usize = 68;
    const MAX_SCANNED_CHARS: usize = (MAX_LINES - 1) * CHARS_PER_LINE + 1;

    let mut explicit_lines = 0usize;
    let mut chars = 0usize;
    let mut saw_non_newline_after_break = false;

    for ch in text.chars() {
        chars += 1;

        if ch == '\n' {
            explicit_lines += 1;
            saw_non_newline_after_break = false;
        } else if ch != '\r' {
            saw_non_newline_after_break = true;
        }

        if explicit_lines >= MAX_LINES || chars >= MAX_SCANNED_CHARS {
            return (MAX_LINES as f32 * 17.0 + 18.0).min(152.0);
        }
    }

    let explicit_total = if saw_non_newline_after_break {
        explicit_lines + 1
    } else {
        explicit_lines.max(1)
    };

    let wrapped_lines = chars.div_ceil(CHARS_PER_LINE).max(1);
    let estimated_lines = explicit_total.max(wrapped_lines).min(MAX_LINES) as f32;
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
        let guidance = resolve_auth_guidance(active_provider, session.provider_type);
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
                expanded_queued_ids.contains(&item.id) && is_queued_item_expandable(&item.text)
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

#[cfg(test)]
mod tests {
    use super::estimate_expanded_queued_row_height;

    #[test]
    fn estimate_expanded_queued_row_height_matches_exact_cap_without_full_scan() {
        assert_eq!(estimate_expanded_queued_row_height(""), 35.0);
        assert_eq!(estimate_expanded_queued_row_height("hello"), 35.0);
        assert_eq!(
            estimate_expanded_queued_row_height("a\nb\nc"),
            3.0 * 17.0 + 18.0
        );
        assert_eq!(
            estimate_expanded_queued_row_height(&"x".repeat(69)),
            2.0 * 17.0 + 18.0
        );
        assert_eq!(
            estimate_expanded_queued_row_height(&"x".repeat(5_000)),
            152.0
        );
        assert_eq!(
            estimate_expanded_queued_row_height(&"a\n".repeat(100)),
            152.0
        );
    }

    #[test]
    fn auth_required_composer_height_reserves_card_and_command_space() {
        use std::collections::HashSet;

        use gpui::px;
        use nmd_base::id::ProviderId;
        use nmd_protocol::chat::ChatPhase;
        use nmd_protocol::provider::ProviderType;
        use nmd_storage::provider::{
            AcpProviderOptions, ClaudeProviderOptions, ProviderConfig, ProviderOptions,
        };

        use super::super::{ComposerSessionState, compute_composer_height_with_prompt_state};

        let claude = ProviderConfig {
            id: ProviderId::from("claude"),
            name: "Claude Code".to_string(),
            icon: "claudecode".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Claude(ClaudeProviderOptions {
                binary_path: String::new(),
                config_dir: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        };

        let acp = ProviderConfig {
            id: ProviderId::from("gemini-acp"),
            name: "Gemini CLI".to_string(),
            icon: "geminicli".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options: ProviderOptions::Acp(AcpProviderOptions {
                preset: Some("gemini-cli".to_string()),
                command: "gemini".to_string(),
                args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 4,
        };

        let error_session = ComposerSessionState {
            provider_id: Some(claude.id.clone()),
            provider_type: Some(ProviderType::Claude),
            phase: ChatPhase::Error,
            last_error: Some("401 unauthorized".to_string()),
            ..ComposerSessionState::default()
        };

        let auth_session = ComposerSessionState {
            phase: ChatPhase::AuthRequired,
            ..error_session.clone()
        };
        let empty_expanded = HashSet::new();

        let error_height = compute_composer_height_with_prompt_state(
            px(56.0),
            &error_session,
            false,
            None,
            Some(&claude),
            0.0,
            0,
            0,
            false,
            &empty_expanded,
            false,
            false,
        );

        let auth_claude_height = compute_composer_height_with_prompt_state(
            px(56.0),
            &auth_session,
            false,
            None,
            Some(&claude),
            0.0,
            0,
            0,
            false,
            &empty_expanded,
            false,
            false,
        );

        let auth_acp_height = compute_composer_height_with_prompt_state(
            px(56.0),
            &auth_session,
            false,
            None,
            Some(&acp),
            0.0,
            0,
            0,
            false,
            &empty_expanded,
            false,
            false,
        );

        assert!(
            auth_claude_height > error_height,
            "auth recovery card must reserve more vertical space than the 1-line error strip"
        );
        assert!(
            auth_claude_height > auth_acp_height,
            "providers with a CLI login command row must reserve space for the command snippet"
        );
    }
}
