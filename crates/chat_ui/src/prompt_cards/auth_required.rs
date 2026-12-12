//! `AuthRequired` recovery guidance and interactive card renderer.

use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, ParentElement, Styled, div, px,
};
use nmd_i18n::tr;
use nmd_protocol::provider::{ProviderConfig, ProviderKind, ProviderOptions};
use nmd_ui::{ActiveTheme, Badge, Button, Icon, IconName, UiSize, UiTone, blend_hsla};

use super::{CopyCommandFn, WindowActionFn, prompt_card_shell, truncate_preview};

/// Provider-specific authentication guidance rendered inside the `AuthRequired` recovery card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthRequiredGuidance {
    pub provider_name: String,
    pub login_command: Option<String>,
    pub env_var_hint: Option<&'static str>,
}

pub struct AuthRequiredCardHandlers {
    pub on_reconnect: WindowActionFn,
    pub on_open_settings: Option<WindowActionFn>,
    pub on_copy_command: CopyCommandFn,
}

/// Resolves human-readable provider identity, CLI login command, and API key hint for auth errors.
pub fn resolve_auth_required_guidance(
    provider: Option<&ProviderConfig>,
    fallback_kind: Option<ProviderKind>,
) -> AuthRequiredGuidance {
    let kind = provider.map(ProviderConfig::kind).or(fallback_kind);

    let provider_name = provider
        .map(|entry| entry.name.trim())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_provider_display_name(kind).to_string());

    let (login_command, env_var_hint) = match provider.map(|entry| &entry.options) {
        Some(ProviderOptions::Claude(opts)) => (
            Some(format_cli_login_command(
                &opts.binary_path,
                "claude",
                "auth login",
            )),
            Some("ANTHROPIC_API_KEY"),
        ),
        Some(ProviderOptions::Codex(opts)) => (
            Some(format_cli_login_command(
                &opts.binary_path,
                "codex",
                "login",
            )),
            Some("OPENAI_API_KEY"),
        ),
        Some(ProviderOptions::Dsh(_)) => (None, Some("DEEPSEEK_API_KEY")),
        Some(ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_)) => (None, None),
        None => match kind {
            Some(ProviderKind::Claude) => (
                Some("claude auth login".to_string()),
                Some("ANTHROPIC_API_KEY"),
            ),
            Some(ProviderKind::Codex) => (Some("codex login".to_string()), Some("OPENAI_API_KEY")),
            Some(ProviderKind::Dsh) => (None, Some("DEEPSEEK_API_KEY")),
            Some(ProviderKind::Antigravity | ProviderKind::Acp) | None => (None, None),
        },
    };

    AuthRequiredGuidance {
        provider_name,
        login_command,
        env_var_hint,
    }
}

fn default_provider_display_name(kind: Option<ProviderKind>) -> &'static str {
    match kind {
        Some(ProviderKind::Claude) => "Claude Code",
        Some(ProviderKind::Codex) => "Codex",
        Some(ProviderKind::Dsh) => "DeepSeek",
        Some(ProviderKind::Antigravity) => "Antigravity",
        Some(ProviderKind::Acp) | None => "Provider",
    }
}

fn format_cli_login_command(binary_path: &str, default_bin: &str, subcommand: &str) -> String {
    let trimmed = binary_path.trim();

    let executable = if trimmed.is_empty() {
        default_bin
    } else {
        trimmed
    };

    if executable.chars().any(char::is_whitespace) {
        format!("\"{executable}\" {subcommand}")
    } else {
        format!("{executable} {subcommand}")
    }
}

/// Renders an inline authentication recovery card above the composer when a provider requires login.
#[allow(clippy::too_many_arguments)]
pub fn render_auth_required_card(
    guidance: &AuthRequiredGuidance,
    provider_kind: Option<ProviderKind>,
    error_detail: Option<&str>,
    reconnecting: bool,
    has_retry_prompt: bool,
    handlers: AuthRequiredCardHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = theme.elevated_surface();
    let border_color = blend_hsla(theme.border_strong, theme.warn, 0.5);

    let hint_text = match (&guidance.login_command, guidance.env_var_hint) {
        (Some(command), Some(env_var)) => tr!(
            cx,
            "auth_required.hint_cli_or_env",
            command = command.as_str(),
            env_var = env_var
        ),
        (None, Some(env_var)) => tr!(
            cx,
            "auth_required.hint_env_or_cli",
            provider = guidance.provider_name.as_str(),
            env_var = env_var
        ),
        _ if provider_kind == Some(ProviderKind::Antigravity) => {
            tr!(cx, "auth_required.hint_antigravity")
        }
        _ => tr!(
            cx,
            "auth_required.hint_generic",
            provider = guidance.provider_name.as_str()
        ),
    };

    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    Icon::new(IconName::KeyRound)
                        .size(px(14.0))
                        .color(theme.warn),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "auth_required.title")),
                )
                .child(Badge::new(guidance.provider_name.clone()).tone(UiTone::Warn)),
        );

    let mut card = prompt_card_shell(border_color, surface, theme)
        .debug_selector(|| "auth-required-card".to_string())
        .gap(px(8.0))
        .mb(px(8.0))
        .p(px(12.0))
        .child(header)
        .child(
            div()
                .text_size(px(12.5))
                .line_height(px(18.0))
                .text_color(theme.fg_secondary)
                .child(hint_text),
        );

    if let Some(command) = &guidance.login_command {
        let command_to_copy = command.clone();
        let on_copy = Rc::clone(&handlers.on_copy_command);

        card = card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_code)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .flex_1()
                        .child(
                            Icon::new(IconName::Terminal)
                                .size(px(12.0))
                                .color(theme.fg_muted),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(11.5))
                                .text_color(theme.fg_primary)
                                .child(command.clone()),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "auth-copy-command-btn".to_string())
                        .flex_shrink_0()
                        .child(
                            Button::new("auth-copy-command", tr!(cx, "auth_required.copy_command"))
                                .icon(IconName::Copy)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(move |_event, window, cx| {
                                    on_copy(command_to_copy.clone(), window, cx);
                                }),
                        ),
                ),
        );
    }

    if let Some(detail) = error_detail.map(str::trim).filter(|msg| !msg.is_empty()) {
        card = card.child(
            div()
                .debug_selector(|| "auth-required-error-detail".to_string())
                .flex()
                .items_start()
                .gap(px(6.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(theme.danger_soft)
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(theme.danger)
                .child(
                    div().pt(px(2.0)).flex_shrink_0().child(
                        Icon::new(IconName::CircleAlert)
                            .size(px(12.0))
                            .color(theme.danger),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(truncate_preview(detail, 280)),
                ),
        );
    }

    let mut footer = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .pt(px(2.0));

    if let Some(on_open_settings) = handlers.on_open_settings {
        footer = footer.child(
            div()
                .debug_selector(|| "auth-open-settings-btn".to_string())
                .child(
                    Button::new("auth-open-settings", tr!(cx, "auth_required.open_settings"))
                        .icon(IconName::Settings)
                        .size(UiSize::Sm)
                        .secondary()
                        .on_click(move |_event, window, cx| {
                            on_open_settings(window, cx);
                        }),
                ),
        );
    }

    let reconnect_label = if reconnecting {
        tr!(cx, "auth_required.reconnecting")
    } else if has_retry_prompt {
        tr!(cx, "auth_required.reconnect_and_retry")
    } else {
        tr!(cx, "auth_required.reconnect")
    };

    let on_reconnect = Rc::clone(&handlers.on_reconnect);

    footer = footer.child(
        div()
            .debug_selector(|| "auth-reconnect-btn".to_string())
            .child(
                Button::new("auth-reconnect", reconnect_label)
                    .icon(IconName::RefreshCw)
                    .size(UiSize::Sm)
                    .primary()
                    .loading(reconnecting)
                    .on_click(move |_event, window, cx| {
                        on_reconnect(window, cx);
                    }),
            ),
    );

    card.child(footer).into_any_element()
}

/// Estimates additional height needed above the composer for the `AuthRequired` recovery card.
pub fn estimate_auth_required_card_height(has_login_command: bool, has_error_detail: bool) -> f32 {
    let mut height = 122.0f32;

    if has_login_command {
        height += 38.0;
    }

    if has_error_detail {
        height += 38.0;
    }

    height
}
