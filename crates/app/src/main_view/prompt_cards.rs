//! Agent interactive approval cards (`PermissionPrompt`, `QuestionPrompt`, `UrlPrompt`),
//! collapsible `PlanBar`, and the `WorkspaceTrust` repository-script approval modal.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, Pixels, SharedString, StatefulInteractiveElement, Styled,
    Subscription, WeakEntity, Window, div, px,
};
use nmt_chat_ui::{ChatView, render_plan_dots_indicator};
use nmt_protocol::chat::{
    BlobRef, FileReference, PermissionOptionKind, PermissionPrompt, PlanStep, PlanStepStatus,
    QuestionField, QuestionFieldKind, QuestionPrompt, UrlPrompt,
};
use nmt_protocol::id::{ChatId, TranscriptItemId, WorkspaceId};
use nmt_protocol::provider::{ProviderConfig, ProviderKind, ProviderOptions};
use nmt_protocol::trust::{InspectedRepoScriptFile, RepoScriptApprovalMode, RepoScriptFileStatus};
use nmt_protocol::workspace::WorkspaceConfig;
use nmt_runtime::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use nmt_ui::{
    ActiveTheme, Badge, Button, Checkbox, CollapsibleReveal, Disableable, Icon, IconName,
    ModalDialog, OVERLAY_PRIORITY_DIALOG, Radio, TextInputEvent, TextInputView, Theme,
    ToggleSwitch, UiSize, UiTone, blend_hsla, render_rotating_chevron, tr,
};
use serde_json::{Number, Value};

const MAX_PREVIEW_CHARS: usize = 1200;
const OTHER_OPTION_SENTINEL: &str = "__nmt_other__";

pub(crate) type PermissionRespondFn = Rc<dyn Fn(String, PermissionDecision, &mut Window, &mut App)>;

pub(crate) type QuestionRespondFn = Rc<dyn Fn(String, QuestionDecision, &mut Window, &mut App)>;

pub(crate) type UrlRespondFn = Rc<dyn Fn(String, UrlDecision, &mut Window, &mut App)>;

pub(crate) type PlanToggleFn = Rc<dyn Fn(&mut Window, &mut App)>;

pub(crate) type PlanHeightChangeFn = Rc<dyn Fn(Pixels, &mut Window, &mut App)>;

pub(crate) type SelectSingleFn = Rc<dyn Fn(String, String, &mut Window, &mut App)>;

pub(crate) type ToggleMultiFn = Rc<dyn Fn(String, String, Option<u32>, &mut Window, &mut App)>;

pub(crate) type SetBooleanFn = Rc<dyn Fn(String, bool, &mut Window, &mut App)>;

pub(crate) type TrustApproveFn = Rc<dyn Fn(RepoScriptApprovalMode, &mut Window, &mut App)>;

pub(crate) type WindowActionFn = Rc<dyn Fn(&mut Window, &mut App)>;

pub(crate) type CopyCommandFn = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Provider-specific authentication guidance rendered inside the `AuthRequired` recovery card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AuthRequiredGuidance {
    pub provider_name: String,
    pub login_command: Option<String>,
    pub env_var_hint: Option<&'static str>,
}

pub(crate) struct AuthRequiredCardHandlers {
    pub on_reconnect: WindowActionFn,
    pub on_open_settings: Option<WindowActionFn>,
    pub on_copy_command: CopyCommandFn,
}

/// Resolves human-readable provider identity, CLI login command, and API key hint for auth errors.
pub(crate) fn resolve_auth_required_guidance(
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
pub(crate) fn render_auth_required_card(
    guidance: &AuthRequiredGuidance,
    provider_kind: Option<ProviderKind>,
    error_detail: Option<&str>,
    reconnecting: bool,
    has_retry_prompt: bool,
    handlers: AuthRequiredCardHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = card_surface(theme);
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

    let mut card = div()
        .debug_selector(|| "auth-required-card".to_string())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .mb(px(8.0))
        .p(px(12.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(border_color)
        .bg(surface)
        .shadow(theme.shadow_card.clone())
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
pub(crate) fn estimate_auth_required_card_height(
    has_login_command: bool,
    has_error_detail: bool,
) -> f32 {
    let mut height = 122.0f32;

    if has_login_command {
        height += 38.0;
    }

    if has_error_detail {
        height += 38.0;
    }

    height
}

/// Mutable form draft maintained for the currently active `QuestionPrompt`.
pub(crate) struct QuestionDraftState {
    request_id: String,
    fields: HashMap<String, QuestionFieldDraft>,
    _subscriptions: Vec<Subscription>,
}

enum QuestionFieldDraft {
    SingleSelect {
        selected: Option<String>,
        other_input: Option<Entity<TextInputView>>,
    },
    MultiSelect {
        selected: HashSet<String>,
        use_other: bool,
        other_input: Option<Entity<TextInputView>>,
    },
    Boolean(bool),
    Text(Entity<TextInputView>),
}

impl QuestionDraftState {
    pub(crate) fn new<V: 'static>(prompt: &QuestionPrompt, cx: &mut Context<V>) -> Self {
        let mut fields = HashMap::with_capacity(prompt.questions.len());
        let mut subscriptions = Vec::new();

        for field in &prompt.questions {
            let draft = match field.input_kind {
                QuestionFieldKind::SingleSelect => {
                    let selected = field
                        .default_value
                        .clone()
                        .or_else(|| {
                            field
                                .options
                                .iter()
                                .find(|opt| opt.recommended == Some(true))
                                .map(|opt| opt.id.clone())
                        })
                        .or_else(|| {
                            (field.required && !field.options.is_empty())
                                .then(|| field.options[0].id.clone())
                        });

                    let other_input = if field.allow_other {
                        let placeholder = field
                            .other_placeholder
                            .as_deref()
                            .map(SharedString::from)
                            .unwrap_or_else(|| tr!(cx, "prompt.other_placeholder"));

                        let input = cx.new(|cx| {
                            TextInputView::new(cx)
                                .rounded_rect()
                                .placeholder(placeholder)
                        });

                        subscriptions.push(cx.subscribe(
                            &input,
                            |_this, _input, event: &TextInputEvent, cx| {
                                if matches!(event, TextInputEvent::Changed(_)) {
                                    cx.notify();
                                }
                            },
                        ));

                        Some(input)
                    } else {
                        None
                    };

                    QuestionFieldDraft::SingleSelect {
                        selected,
                        other_input,
                    }
                }
                QuestionFieldKind::MultiSelect => {
                    let mut selected = HashSet::new();

                    if let Some(default) = &field.default_value {
                        for entry in default.split(',') {
                            let trimmed = entry.trim();

                            if !trimmed.is_empty() {
                                selected.insert(trimmed.to_string());
                            }
                        }
                    }

                    let other_input = if field.allow_other {
                        let placeholder = field
                            .other_placeholder
                            .as_deref()
                            .map(SharedString::from)
                            .unwrap_or_else(|| tr!(cx, "prompt.other_placeholder"));

                        let input = cx.new(|cx| {
                            TextInputView::new(cx)
                                .rounded_rect()
                                .placeholder(placeholder)
                        });

                        subscriptions.push(cx.subscribe(
                            &input,
                            |_this, _input, event: &TextInputEvent, cx| {
                                if matches!(event, TextInputEvent::Changed(_)) {
                                    cx.notify();
                                }
                            },
                        ));

                        Some(input)
                    } else {
                        None
                    };

                    QuestionFieldDraft::MultiSelect {
                        selected,
                        use_other: false,
                        other_input,
                    }
                }
                QuestionFieldKind::Boolean => {
                    let initial = field
                        .default_value
                        .as_deref()
                        .is_some_and(|raw| raw.eq_ignore_ascii_case("true") || raw == "1");

                    QuestionFieldDraft::Boolean(initial)
                }
                QuestionFieldKind::Text
                | QuestionFieldKind::Number
                | QuestionFieldKind::Integer => {
                    let placeholder = field
                        .other_placeholder
                        .as_deref()
                        .map(SharedString::from)
                        .unwrap_or_else(|| tr!(cx, "prompt.text_placeholder"));

                    let default_val = field.default_value.clone().unwrap_or_default();

                    let input = cx.new(|cx| {
                        let view = TextInputView::new(cx)
                            .rounded_rect()
                            .placeholder(placeholder);

                        if default_val.is_empty() {
                            view
                        } else {
                            view.value(default_val)
                        }
                    });

                    subscriptions.push(cx.subscribe(
                        &input,
                        |_this, _input, event: &TextInputEvent, cx| {
                            if matches!(event, TextInputEvent::Changed(_)) {
                                cx.notify();
                            }
                        },
                    ));

                    QuestionFieldDraft::Text(input)
                }
            };

            fields.insert(field.id.clone(), draft);
        }

        Self {
            request_id: prompt.question_request_id.clone(),
            fields,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    pub(crate) fn select_single(&mut self, field_id: &str, option_id: String) {
        if let Some(QuestionFieldDraft::SingleSelect { selected, .. }) =
            self.fields.get_mut(field_id)
        {
            *selected = Some(option_id);
        }
    }

    pub(crate) fn toggle_multi(&mut self, field_id: &str, option_id: &str, max_items: Option<u32>) {
        if let Some(QuestionFieldDraft::MultiSelect {
            selected,
            use_other,
            ..
        }) = self.fields.get_mut(field_id)
        {
            if option_id == OTHER_OPTION_SENTINEL {
                if *use_other {
                    *use_other = false;
                } else {
                    let current = selected.len();

                    if max_items.is_none_or(|limit| current < limit as usize) {
                        *use_other = true;
                    }
                }

                return;
            }

            if !selected.remove(option_id) {
                let current = selected.len() + usize::from(*use_other);

                if max_items.is_none_or(|limit| current < limit as usize) {
                    selected.insert(option_id.to_string());
                }
            }
        }
    }

    pub(crate) fn set_boolean(&mut self, field_id: &str, value: bool) {
        if let Some(QuestionFieldDraft::Boolean(current)) = self.fields.get_mut(field_id) {
            *current = value;
        }
    }

    pub(crate) fn can_submit(&self, prompt: &QuestionPrompt, cx: &App) -> bool {
        for field in &prompt.questions {
            if !self.is_field_valid(field, cx) {
                return false;
            }
        }

        true
    }

    pub(crate) fn build_answers(
        &self,
        prompt: &QuestionPrompt,
        cx: &App,
    ) -> BTreeMap<String, Value> {
        let mut answers = BTreeMap::new();

        for field in &prompt.questions {
            let Some(draft) = self.fields.get(&field.id) else {
                continue;
            };

            match (field.input_kind, draft) {
                (
                    QuestionFieldKind::SingleSelect,
                    QuestionFieldDraft::SingleSelect {
                        selected: Some(sel),
                        other_input,
                    },
                ) => {
                    if sel == OTHER_OPTION_SENTINEL {
                        if let Some(input) = other_input {
                            let text = input.read(cx).text().trim().to_string();

                            if !text.is_empty() {
                                answers.insert(field.id.clone(), Value::String(text));
                            }
                        }
                    } else {
                        answers.insert(field.id.clone(), Value::String(sel.clone()));
                    }
                }
                (
                    QuestionFieldKind::MultiSelect,
                    QuestionFieldDraft::MultiSelect {
                        selected,
                        use_other,
                        other_input,
                    },
                ) => {
                    let mut values: Vec<Value> = field
                        .options
                        .iter()
                        .filter(|opt| selected.contains(&opt.id))
                        .map(|opt| Value::String(opt.id.clone()))
                        .collect();

                    if *use_other && let Some(input) = other_input {
                        let text = input.read(cx).text().trim().to_string();

                        if !text.is_empty() {
                            values.push(Value::String(text));
                        }
                    }

                    if !values.is_empty() || field.required {
                        answers.insert(field.id.clone(), Value::Array(values));
                    }
                }
                (QuestionFieldKind::Boolean, QuestionFieldDraft::Boolean(val)) => {
                    answers.insert(field.id.clone(), Value::Bool(*val));
                }
                (QuestionFieldKind::Text, QuestionFieldDraft::Text(input)) => {
                    let text = input.read(cx).text().trim().to_string();

                    if !text.is_empty() || field.required {
                        answers.insert(field.id.clone(), Value::String(text));
                    }
                }
                (QuestionFieldKind::Integer, QuestionFieldDraft::Text(input)) => {
                    let raw = input.read(cx).text().trim().to_string();

                    if let Ok(parsed) = raw.parse::<i64>() {
                        answers.insert(field.id.clone(), Value::Number(Number::from(parsed)));
                    }
                }
                (QuestionFieldKind::Number, QuestionFieldDraft::Text(input)) => {
                    let raw = input.read(cx).text().trim().to_string();

                    if let Ok(parsed) = raw.parse::<f64>()
                        && let Some(number) = Number::from_f64(parsed)
                    {
                        answers.insert(field.id.clone(), Value::Number(number));
                    }
                }
                _ => {}
            }
        }

        answers
    }

    fn is_field_valid(&self, field: &QuestionField, cx: &App) -> bool {
        let Some(draft) = self.fields.get(&field.id) else {
            return !field.required;
        };

        match (field.input_kind, draft) {
            (
                QuestionFieldKind::SingleSelect,
                QuestionFieldDraft::SingleSelect {
                    selected,
                    other_input,
                },
            ) => match selected.as_deref() {
                None => !field.required,
                Some(OTHER_OPTION_SENTINEL) => {
                    let text_len = other_input
                        .as_ref()
                        .map_or(0, |input| input.read(cx).text().trim().chars().count());

                    let min_len = field.min_length.unwrap_or(1) as usize;

                    text_len >= min_len
                }
                Some(_) => true,
            },
            (
                QuestionFieldKind::MultiSelect,
                QuestionFieldDraft::MultiSelect {
                    selected,
                    use_other,
                    other_input,
                },
            ) => {
                let other_valid = if *use_other {
                    other_input
                        .as_ref()
                        .is_some_and(|input| !input.read(cx).text().trim().is_empty())
                } else {
                    false
                };

                if *use_other && !other_valid {
                    return false;
                }

                let total = selected.len() + usize::from(other_valid);
                let min_items = field.min_items.unwrap_or(u32::from(field.required)) as usize;

                total >= min_items && field.max_items.is_none_or(|max| total <= max as usize)
            }
            (QuestionFieldKind::Boolean, QuestionFieldDraft::Boolean(_)) => true,
            (QuestionFieldKind::Text, QuestionFieldDraft::Text(input)) => {
                let text = input.read(cx).text().trim().to_string();

                if text.is_empty() {
                    return !field.required;
                }

                field
                    .min_length
                    .is_none_or(|min| text.chars().count() >= min as usize)
            }
            (QuestionFieldKind::Integer, QuestionFieldDraft::Text(input)) => {
                let raw = input.read(cx).text().trim().to_string();

                if raw.is_empty() {
                    return !field.required;
                }

                raw.parse::<i64>().is_ok()
            }
            (QuestionFieldKind::Number, QuestionFieldDraft::Text(input)) => {
                let raw = input.read(cx).text().trim().to_string();

                if raw.is_empty() {
                    return !field.required;
                }

                raw.parse::<f64>().is_ok_and(f64::is_finite)
            }
            _ => true,
        }
    }
}

/// Interactive callbacks exposed by `QuestionPromptCard` back to `ComposerView`.
pub(crate) struct QuestionCardHandlers {
    pub on_select_single: SelectSingleFn,
    pub on_toggle_multi: ToggleMultiFn,
    pub on_set_boolean: SetBooleanFn,
    pub on_respond: QuestionRespondFn,
}

/// Renders a permission approval card for the head of `pending_permissions`.
pub(crate) fn render_permission_card(
    prompt: &PermissionPrompt,
    pending_count: usize,
    on_respond: PermissionRespondFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = card_surface(theme);

    let mut header_left = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .child(Icon::new(IconName::Shield).size(px(14.0)).color(theme.warn))
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(tr!(cx, "prompt.permission_title")),
        );

    if let Some(subagent_label) = &prompt.subagent_label {
        header_left = header_left.child(Badge::new(subagent_label.clone()).tone(UiTone::Neutral));
    }

    let mut header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(header_left);

    if pending_count > 1 {
        header = header.child(Badge::new(format!("1 / {pending_count}")).tone(UiTone::Warn));
    }

    let mut card = div()
        .debug_selector(|| "permission-prompt-card".to_string())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .mb(px(8.0))
        .p(px(12.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(surface)
        .shadow(theme.shadow_card.clone())
        .child(header)
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(prompt.title.clone()),
        );

    if let Some(preview) = prompt
        .raw_input_preview
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let display = truncate_preview(preview, MAX_PREVIEW_CHARS);

        card = card.child(
            div()
                .id("permission-preview-scroll")
                .max_h(px(88.0))
                .overflow_y_scroll()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_code)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(theme.fg_secondary)
                .child(display),
        );
    }

    for warning in prompt
        .options
        .iter()
        .filter_map(|opt| opt.warning.as_deref())
    {
        card = card.child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .text_size(px(11.5))
                .text_color(theme.warn)
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(12.0))
                        .color(theme.warn),
                )
                .child(warning.to_string()),
        );
    }

    let mut actions = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .pt(px(2.0));

    let has_reject_option = prompt.options.iter().any(|opt| {
        matches!(
            opt.kind,
            PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways
        )
    });

    if !has_reject_option {
        let req_id = prompt.permission_request_id.clone();
        let respond = Rc::clone(&on_respond);

        actions = actions.child(
            Button::new("permission-deny-fallback", tr!(cx, "prompt.deny"))
                .size(UiSize::Sm)
                .ghost()
                .on_click(move |_event, window, cx| {
                    respond(req_id.clone(), PermissionDecision::Cancelled, window, cx);
                }),
        );
    }

    for (idx, option) in prompt.options.iter().enumerate() {
        let req_id = prompt.permission_request_id.clone();
        let option_id = option.option_id.clone();
        let respond = Rc::clone(&on_respond);

        let mut btn = Button::new(
            SharedString::from(format!("permission-opt-{idx}-{}", option.option_id)),
            option.name.clone(),
        )
        .size(UiSize::Sm);

        btn = match option.kind {
            PermissionOptionKind::AllowOnce => btn.primary(),
            PermissionOptionKind::AllowAlways | PermissionOptionKind::Other => btn.secondary(),
            PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways => btn.danger(),
        };

        let selector_id = option.option_id.clone();

        actions = actions.child(
            div()
                .debug_selector(move || format!("permission-opt:{selector_id}"))
                .child(btn.on_click(move |_event, window, cx| {
                    respond(
                        req_id.clone(),
                        PermissionDecision::Selected {
                            option_id: option_id.clone(),
                        },
                        window,
                        cx,
                    );
                })),
        );
    }

    card.child(actions).into_any_element()
}

/// Renders an interactive `QuestionPrompt` form card with single/multi-select, boolean, and text fields.
pub(crate) fn render_question_card(
    prompt: &QuestionPrompt,
    pending_count: usize,
    draft: &QuestionDraftState,
    handlers: QuestionCardHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = card_surface(theme);
    let can_submit = draft.can_submit(prompt, cx);

    let mut header_left = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .child(Icon::new(IconName::Info).size(px(14.0)).color(theme.accent))
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(tr!(cx, "prompt.question_title")),
        );

    if let Some(subagent_label) = &prompt.subagent_label {
        header_left = header_left.child(Badge::new(subagent_label.clone()).tone(UiTone::Neutral));
    }

    let mut header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(header_left);

    if pending_count > 1 {
        header = header.child(Badge::new(format!("1 / {pending_count}")).tone(UiTone::Accent));
    }

    let mut form_body = div()
        .id("question-form-scroll")
        .flex()
        .flex_col()
        .gap(px(10.0))
        .max_h(px(188.0))
        .overflow_y_scroll();

    if let Some(message) = prompt
        .message
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        form_body = form_body.child(
            div()
                .text_size(px(12.5))
                .text_color(theme.fg_secondary)
                .child(message.to_string()),
        );
    }

    for field in &prompt.questions {
        form_body = form_body.child(render_question_field(field, draft, &handlers, cx));
    }

    let req_decline = prompt.question_request_id.clone();
    let respond_decline = Rc::clone(&handlers.on_respond);
    let req_submit = prompt.question_request_id.clone();
    let respond_submit = Rc::clone(&handlers.on_respond);

    let answers_for_submit = if can_submit {
        Some(draft.build_answers(prompt, cx))
    } else {
        None
    };

    let footer = div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .pt(px(2.0))
        .child(
            div()
                .debug_selector(|| "question-decline-btn".to_string())
                .child(
                    Button::new("question-decline", tr!(cx, "prompt.decline"))
                        .size(UiSize::Sm)
                        .ghost()
                        .on_click(move |_event, window, cx| {
                            respond_decline(
                                req_decline.clone(),
                                QuestionDecision::Declined,
                                window,
                                cx,
                            );
                        }),
                ),
        )
        .child(
            div()
                .debug_selector(|| "question-submit-btn".to_string())
                .child(
                    Button::new("question-submit", tr!(cx, "prompt.submit"))
                        .size(UiSize::Sm)
                        .primary()
                        .disabled(!can_submit)
                        .on_click(move |_event, window, cx| {
                            if let Some(answers) = answers_for_submit.clone() {
                                respond_submit(
                                    req_submit.clone(),
                                    QuestionDecision::Accepted { answers },
                                    window,
                                    cx,
                                );
                            }
                        }),
                ),
        );

    div()
        .debug_selector(|| "question-prompt-card".to_string())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .mb(px(8.0))
        .p(px(12.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(surface)
        .shadow(theme.shadow_card.clone())
        .child(header)
        .child(form_body)
        .child(footer)
        .into_any_element()
}

fn render_question_field(
    field: &QuestionField,
    draft: &QuestionDraftState,
    handlers: &QuestionCardHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let mut section = div().flex().flex_col().gap(px(5.0));

    let mut label_row = div().flex().items_center().gap(px(6.0));

    if let Some(header) = &field.header {
        label_row = label_row.child(Badge::new(header.clone()).tone(UiTone::Neutral));
    }

    label_row = label_row.child(
        div()
            .flex_1()
            .min_w_0()
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_primary)
            .child(field.prompt.clone()),
    );

    section = section.child(label_row);

    let Some(field_draft) = draft.fields.get(&field.id) else {
        return section.into_any_element();
    };

    match (field.input_kind, field_draft) {
        (
            QuestionFieldKind::SingleSelect,
            QuestionFieldDraft::SingleSelect {
                selected,
                other_input,
            },
        ) => {
            let mut list = div().flex().flex_col().gap(px(4.0)).pl(px(2.0));

            for option in &field.options {
                let is_selected = selected.as_deref() == Some(option.id.as_str());
                let field_id = field.id.clone();
                let opt_id = option.id.clone();
                let on_select = Rc::clone(&handlers.on_select_single);

                let label = if option.recommended == Some(true) {
                    format!("{} ({})", option.label, tr!(cx, "prompt.recommended"))
                } else {
                    option.label.clone()
                };

                let mut radio = Radio::new(
                    SharedString::from(format!("q-radio-{}-{}", field.id, option.id)),
                    label,
                    is_selected,
                )
                .on_click(move |_event, window, cx| {
                    on_select(field_id.clone(), opt_id.clone(), window, cx);
                });

                if let Some(desc) = &option.description {
                    radio = radio.description(desc.clone());
                }

                let dbg_field = field.id.clone();
                let dbg_opt = option.id.clone();

                list = list.child(
                    div()
                        .debug_selector(move || format!("question-opt:{dbg_field}:{dbg_opt}"))
                        .child(radio),
                );
            }

            if field.allow_other {
                let is_other = selected.as_deref() == Some(OTHER_OPTION_SENTINEL);
                let field_id = field.id.clone();
                let on_select = Rc::clone(&handlers.on_select_single);

                list = list.child(
                    Radio::new(
                        SharedString::from(format!("q-radio-{}-other", field.id)),
                        tr!(cx, "prompt.other_option"),
                        is_other,
                    )
                    .on_click(move |_event, window, cx| {
                        on_select(
                            field_id.clone(),
                            OTHER_OPTION_SENTINEL.to_string(),
                            window,
                            cx,
                        );
                    }),
                );

                if is_other && let Some(input) = other_input {
                    list = list.child(div().pl(px(24.0)).child(input.clone()));
                }
            }

            section = section.child(list);
        }
        (
            QuestionFieldKind::MultiSelect,
            QuestionFieldDraft::MultiSelect {
                selected,
                use_other,
                other_input,
            },
        ) => {
            let mut list = div().flex().flex_col().gap(px(4.0)).pl(px(2.0));

            for option in &field.options {
                let checked = selected.contains(&option.id);
                let field_id = field.id.clone();
                let opt_id = option.id.clone();
                let max_items = field.max_items;
                let on_toggle = Rc::clone(&handlers.on_toggle_multi);

                let label = if let Some(desc) = &option.description {
                    format!("{} - {}", option.label, desc)
                } else {
                    option.label.clone()
                };

                list = list.child(
                    Checkbox::new(
                        SharedString::from(format!("q-check-{}-{}", field.id, option.id)),
                        checked,
                    )
                    .label(label)
                    .on_toggle(move |_checked, window, cx| {
                        on_toggle(field_id.clone(), opt_id.clone(), max_items, window, cx);
                    }),
                );
            }

            if field.allow_other {
                let field_id = field.id.clone();
                let max_items = field.max_items;
                let on_toggle = Rc::clone(&handlers.on_toggle_multi);

                list = list.child(
                    Checkbox::new(
                        SharedString::from(format!("q-check-{}-other", field.id)),
                        *use_other,
                    )
                    .label(tr!(cx, "prompt.other_option"))
                    .on_toggle(move |_checked, window, cx| {
                        on_toggle(
                            field_id.clone(),
                            OTHER_OPTION_SENTINEL.to_string(),
                            max_items,
                            window,
                            cx,
                        );
                    }),
                );

                if *use_other && let Some(input) = other_input {
                    list = list.child(div().pl(px(24.0)).child(input.clone()));
                }
            }

            section = section.child(list);
        }
        (QuestionFieldKind::Boolean, QuestionFieldDraft::Boolean(val)) => {
            let field_id = field.id.clone();
            let on_set = Rc::clone(&handlers.on_set_boolean);

            let label = if *val {
                tr!(cx, "prompt.yes")
            } else {
                tr!(cx, "prompt.no")
            };

            section = section.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        ToggleSwitch::new(SharedString::from(format!("q-bool-{}", field.id)), *val)
                            .on_toggle(move |next, window, cx| {
                                on_set(field_id.clone(), *next, window, cx);
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.fg_secondary)
                            .child(label),
                    ),
            );
        }
        (
            QuestionFieldKind::Text | QuestionFieldKind::Number | QuestionFieldKind::Integer,
            QuestionFieldDraft::Text(input),
        ) => {
            section = section.child(input.clone());
        }
        _ => {}
    }

    section.into_any_element()
}

/// Renders an external URL elicitation approval card for the head of `pending_url_elicitations`.
pub(crate) fn render_url_card(
    prompt: &UrlPrompt,
    pending_count: usize,
    on_respond: UrlRespondFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = card_surface(theme);

    let mut header_left = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .child(
            Icon::new(IconName::Globe)
                .size(px(14.0))
                .color(theme.accent),
        )
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(tr!(cx, "prompt.url_title")),
        )
        .child(Badge::new(prompt.display_host.clone()).tone(UiTone::Accent));

    if let Some(subagent_label) = &prompt.subagent_label {
        header_left = header_left.child(Badge::new(subagent_label.clone()).tone(UiTone::Neutral));
    }

    let mut header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(header_left);

    if pending_count > 1 {
        header = header.child(Badge::new(format!("1 / {pending_count}")).tone(UiTone::Accent));
    }

    let req_decline = prompt.elicitation_request_id.clone();
    let respond_decline = Rc::clone(&on_respond);
    let req_accept = prompt.elicitation_request_id.clone();
    let respond_accept = Rc::clone(&on_respond);
    let url_to_open = prompt.url.clone();

    let footer = div()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .pt(px(2.0))
        .child(
            div()
                .debug_selector(|| "url-decline-btn".to_string())
                .child(
                    Button::new("url-decline", tr!(cx, "prompt.decline"))
                        .size(UiSize::Sm)
                        .ghost()
                        .on_click(move |_event, window, cx| {
                            respond_decline(req_decline.clone(), UrlDecision::Declined, window, cx);
                        }),
                ),
        )
        .child(
            div().debug_selector(|| "url-accept-btn".to_string()).child(
                Button::new("url-accept", tr!(cx, "prompt.open_and_allow"))
                    .trailing_icon(IconName::ExternalLink)
                    .size(UiSize::Sm)
                    .primary()
                    .on_click(move |_event, window, cx| {
                        if is_safe_http_url(&url_to_open) {
                            cx.open_url(&url_to_open);
                        }

                        respond_accept(req_accept.clone(), UrlDecision::Accepted, window, cx);
                    }),
            ),
        );

    div()
        .debug_selector(|| "url-prompt-card".to_string())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .mb(px(8.0))
        .p(px(12.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(theme.border_strong)
        .bg(surface)
        .shadow(theme.shadow_card.clone())
        .child(header)
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme.fg_secondary)
                .child(prompt.message.clone()),
        )
        .child(
            div()
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_code)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.5))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(theme.fg_secondary)
                .child(prompt.url.clone()),
        )
        .child(footer)
        .into_any_element()
}

/// Renders a compact collapsible `PlanBar` directly above the floating composer card.
/// Smoothly reveals and collapses the step list, unmounting it once collapsed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_plan_bar(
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

    let completed = steps
        .iter()
        .filter(|step| step.status == PlanStepStatus::Completed)
        .count();

    let active_step = steps
        .iter()
        .find(|step| step.status == PlanStepStatus::InProgress);

    let hover_bg = theme.bg_control_hover;

    let leading_indicator: AnyElement = if active_step.is_some() {
        render_plan_dots_indicator("composer-plan-header-dots", active, theme.fg_secondary, cx)
    } else if completed == total {
        Icon::new(IconName::CircleCheck)
            .size(px(13.5))
            .color(theme.ok)
            .into_any_element()
    } else {
        Icon::new(IconName::Layers)
            .size(px(13.0))
            .color(theme.fg_muted)
            .into_any_element()
    };

    let mut header_left = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .flex_1()
        .min_w_0()
        .child(leading_indicator)
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_secondary)
                .child(tr!(cx, "prompt.plan_title")),
        )
        .child(
            Badge::new(format!("{completed}/{total}")).tone(if completed == total {
                UiTone::Ok
            } else {
                UiTone::Neutral
            }),
        );

    if !open && let Some(step) = active_step {
        header_left = header_left.child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(step.content.clone()),
        );
    }

    let header = div()
        .id("composer-plan-toggle")
        .debug_selector(|| "composer-plan-toggle".to_string())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .h(px(32.0))
        .px(px(10.0))
        .rounded(px(10.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(window, cx);
        })
        .child(header_left)
        .child(render_rotating_chevron(
            "composer-plan-chevron",
            open,
            px(12.5),
            theme.fg_muted,
        ));

    let mut bar = div()
        .debug_selector(|| "composer-plan-bar".to_string())
        .flex()
        .flex_col()
        .w_full()
        .mb(px(6.0))
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control)
        .overflow_hidden()
        .child(header);

    if mounted {
        let mut list = div()
            .id("composer-plan-steps")
            .debug_selector(|| "composer-plan-steps".to_string())
            .flex()
            .flex_col()
            .gap(px(4.0))
            .max_h(px(150.0))
            .overflow_y_scroll()
            .px(px(10.0))
            .pb(px(8.0))
            .pt(px(4.0))
            .border_t_1()
            .border_color(theme.border_subtle);

        for (idx, step) in steps.iter().enumerate() {
            let (icon_el, text_color): (AnyElement, _) = match step.status {
                PlanStepStatus::Completed => (
                    Icon::new(IconName::CircleCheck)
                        .size(px(13.0))
                        .color(theme.ok)
                        .into_any_element(),
                    theme.fg_muted,
                ),
                PlanStepStatus::InProgress => (
                    render_plan_dots_indicator(
                        SharedString::from(format!("composer-plan-step-dots-{idx}")),
                        active,
                        theme.fg_secondary,
                        cx,
                    ),
                    theme.fg_primary,
                ),
                PlanStepStatus::Pending => (
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(14.0))
                        .child(
                            div()
                                .size(px(11.5))
                                .rounded_full()
                                .border_1()
                                .border_color(theme.fg_muted.opacity(0.6)),
                        )
                        .into_any_element(),
                    theme.fg_secondary,
                ),
            };

            list = list.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.0))
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(text_color)
                    .child(div().pt(px(2.0)).flex_shrink_0().child(icon_el))
                    .child(div().flex_1().min_w_0().child(step.content.clone())),
            );
        }

        let height_cb = Rc::clone(&on_height_change);

        bar = bar.child(
            div()
                .w_full()
                .debug_selector(|| "composer-plan-reveal".to_string())
                .child(
                    CollapsibleReveal::new("composer-plan-reveal", open, list)
                        .initial_open(initial_open)
                        .on_height_change(move |height, window, cx| {
                            height_cb(height, window, cx);
                        }),
                ),
        );
    }

    Some(bar.into_any_element())
}

/// Pending workspace script trust confirmation paired with the deferred prompt submission.
#[derive(Clone)]
pub(crate) struct PendingTrustApproval {
    pub workspace: WorkspaceConfig,
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider: ProviderConfig,
    pub text: String,
    pub attachments: Vec<BlobRef>,
    pub references: Vec<FileReference>,
    pub steer: bool,
    pub optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    pub bundle_hash: String,
    pub previously_approved: bool,
    pub files: Vec<InspectedRepoScriptFile>,
}

/// Renders the `WorkspaceTrust` modal dialog when a workspace contains unapproved repo scripts.
pub(crate) fn render_workspace_trust_modal(
    pending: &PendingTrustApproval,
    open: bool,
    on_approve: TrustApproveFn,
    on_continue_without: WindowActionFn,
    on_cancel: WindowActionFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let subtitle = if pending.previously_approved {
        tr!(
            cx,
            "prompt.trust_changed_subtitle",
            workspace = pending.workspace.name.as_str()
        )
    } else {
        tr!(
            cx,
            "prompt.trust_subtitle",
            workspace = pending.workspace.name.as_str(),
            provider = pending.provider.name.as_str()
        )
    };

    let mut file_list = div()
        .id("workspace-trust-files")
        .flex()
        .flex_col()
        .gap(px(8.0))
        .max_h(px(280.0))
        .overflow_y_scroll();

    for file in &pending.files {
        let (status_label, tone) = match file.status {
            RepoScriptFileStatus::New => (tr!(cx, "prompt.trust_status_new"), UiTone::Warn),
            RepoScriptFileStatus::Modified => {
                (tr!(cx, "prompt.trust_status_modified"), UiTone::Danger)
            }
            RepoScriptFileStatus::Unchanged => {
                (tr!(cx, "prompt.trust_status_unchanged"), UiTone::Neutral)
            }
        };

        let preview = truncate_preview(file.content.trim(), 320);

        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(10.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(file.display_path.clone()),
                    )
                    .child(Badge::new(status_label).tone(tone)),
            );

        if !preview.is_empty() {
            card = card.child(
                div()
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_code)
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(11.0))
                    .line_height(px(15.0))
                    .text_color(theme.fg_secondary)
                    .child(preview),
            );
        }

        file_list = file_list.child(card);
    }

    let cancel_close = Rc::clone(&on_cancel);
    let cancel_btn = Rc::clone(&on_cancel);
    let continue_btn = Rc::clone(&on_continue_without);
    let approve_hash = Rc::clone(&on_approve);
    let approve_always = Rc::clone(&on_approve);

    let footer = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(
            div()
                .debug_selector(|| "trust-cancel-btn".to_string())
                .child(
                    Button::new("trust-cancel", tr!(cx, "common.cancel"))
                        .size(UiSize::Sm)
                        .ghost()
                        .on_click(move |_event, window, cx| {
                            cancel_btn(window, cx);
                        }),
                ),
        )
        .child(
            div()
                .debug_selector(|| "trust-without-btn".to_string())
                .child(
                    Button::new("trust-without", tr!(cx, "prompt.trust_continue_without"))
                        .size(UiSize::Sm)
                        .secondary()
                        .on_click(move |_event, window, cx| {
                            continue_btn(window, cx);
                        }),
                ),
        )
        .child(
            div()
                .debug_selector(|| "trust-always-btn".to_string())
                .child(
                    Button::new("trust-always", tr!(cx, "prompt.trust_always"))
                        .size(UiSize::Sm)
                        .secondary()
                        .on_click(move |_event, window, cx| {
                            approve_always(RepoScriptApprovalMode::Always, window, cx);
                        }),
                ),
        )
        .child(
            div()
                .debug_selector(|| "trust-approve-btn".to_string())
                .child(
                    Button::new("trust-approve", tr!(cx, "prompt.trust_approve_hash"))
                        .size(UiSize::Sm)
                        .primary()
                        .on_click(move |_event, window, cx| {
                            approve_hash(RepoScriptApprovalMode::Hash, window, cx);
                        }),
                ),
        );

    ModalDialog::new("workspace-trust-modal")
        .title(tr!(cx, "prompt.trust_title"))
        .subtitle(subtitle)
        .width(px(560.0))
        .priority(OVERLAY_PRIORITY_DIALOG)
        .open(open)
        .body(file_list)
        .footer(footer)
        .on_close(move |window, cx| {
            cancel_close(window, cx);
        })
        .into_any_element()
}

/// Estimates additional height needed above the composer card for active prompt cards and `PlanBar`.
pub(crate) fn estimate_prompt_stack_height(
    pending_permissions: &[PermissionPrompt],
    pending_questions: &[QuestionPrompt],
    pending_urls: &[UrlPrompt],
    plan: &[PlanStep],
    plan_docked: bool,
    plan_steps_height_px: f32,
) -> f32 {
    let mut extra = 0.0f32;

    if let Some(perm) = pending_permissions.first() {
        extra += 116.0;

        if perm
            .raw_input_preview
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        {
            extra += 84.0;
        }

        if perm.options.iter().any(|opt| opt.warning.is_some()) {
            extra += 24.0;
        }
    } else if let Some(question) = pending_questions.first() {
        let field_rows = question.questions.len().min(3) as f32;

        extra += 112.0 + (field_rows * 68.0).min(196.0);
    } else if !pending_urls.is_empty() {
        extra += 156.0;
    }

    if plan_docked && !plan.is_empty() {
        extra += 40.0 + plan_steps_height_px.max(0.0);
    }

    extra
}

fn card_surface(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        theme.bg_popover
    } else {
        theme.bg_panel
    }
}

fn is_safe_http_url(url: &str) -> bool {
    let trimmed = url.trim();

    trimmed.starts_with("https://") || trimmed.starts_with("http://")
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();

    let prefix: String = chars.by_ref().take(max_chars).collect();

    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}
