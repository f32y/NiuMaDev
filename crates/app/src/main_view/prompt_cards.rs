//! Agent interactive approval cards (`PermissionPrompt`, `QuestionPrompt`, `UrlPrompt`),
//! collapsible `PlanBar`, and the `WorkspaceTrust` repository-script approval modal.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::f32::consts::PI;
use std::rc::Rc;

use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, AppContext, ClickEvent, Context, Entity,
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, SharedString, SpringAnimation, StatefulInteractiveElement, Styled,
    Subscription, Task, Transformation, WeakEntity, Window, div, px, radians, svg,
};
use nmd_chat_ui::{
    ChatView, MarkdownBlock, MarkdownPendingRequests, MarkdownRenderContext,
    PLAN_CARD_PADDING_X_PX, PLAN_CARD_PADDING_Y_PX, PLAN_CARD_RADIUS_PX, PLAN_STEP_FONT_SIZE_PX,
    PLAN_STEP_ICON_SIZE_PX, PLAN_STEP_LINE_HEIGHT_PX, PLAN_STEP_LIST_GAP_PX, PLAN_STEP_ROW_GAP_PX,
    parse_markdown_blocks, render_markdown_blocks, render_plan_dots_indicator,
    render_plan_step_row,
};
use nmd_protocol::chat::{
    BlobRef, FileReference, MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID,
    PermissionOptionKind, PermissionPrompt, PlanStep, PlanStepStatus, QuestionField,
    QuestionFieldKind, QuestionOption, QuestionPrompt, UrlPrompt,
};
use nmd_protocol::id::{ChatId, SubagentId, TranscriptItemId, WorkspaceId};
use nmd_protocol::provider::{ProviderConfig, ProviderKind, ProviderOptions};
use nmd_protocol::trust::{InspectedRepoScriptFile, RepoScriptApprovalMode, RepoScriptFileStatus};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_runtime::agent_client::{PermissionDecision, UrlDecision};
use nmd_ui::{
    ActiveTheme, Badge, Button, CollapsibleMotion, CollapsibleReveal, Disableable, Icon,
    IconButton, IconName, ModalDialog, OVERLAY_PRIORITY_DIALOG, SubmitShortcut, SurfaceRim,
    TextAreaView, TextInputEvent, TextInputView, Theme, UiSize, UiTone, blend_hsla,
    render_rotating_chevron, tooltip_text, tr,
};
use serde_json::{Number, Value};

const MAX_PREVIEW_CHARS: usize = 1200;
pub(crate) const OTHER_OPTION_SENTINEL: &str = "__nmt_other__";
const MAX_PROMPT_STACK_HEIGHT_PX: f32 = 360.0;
const PLAN_BAR_HEADER_HEIGHT_PX: f32 = 40.0;
const PLAN_BAR_MARGIN_BOTTOM_PX: f32 = 6.0;

const PLAN_BAR_COLLAPSED_CHROME_HEIGHT_PX: f32 =
    PLAN_BAR_HEADER_HEIGHT_PX + 2.0 + PLAN_BAR_MARGIN_BOTTOM_PX;

const PLAN_BAR_STEPS_MAX_HEIGHT_PX: f32 = 220.0;

pub(crate) type PermissionRespondFn = Rc<dyn Fn(String, PermissionDecision, &mut Window, &mut App)>;

pub(crate) type UrlRespondFn = Rc<dyn Fn(String, UrlDecision, &mut Window, &mut App)>;

pub(crate) type PlanToggleFn = Rc<dyn Fn(&mut Window, &mut App)>;

pub(crate) type PlanHeightChangeFn = Rc<dyn Fn(Pixels, &mut Window, &mut App)>;

pub(crate) type ChoicePickFn = Rc<dyn Fn(String, String, usize, &mut Window, &mut App)>;

pub(crate) type StepSelectFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub(crate) type CollapsedToggleFn = Rc<dyn Fn(bool, &mut Window, &mut App)>;

pub(crate) type CopyCodeFn = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

pub(crate) type TrustApproveFn = Rc<dyn Fn(RepoScriptApprovalMode, &mut Window, &mut App)>;

pub(crate) type TrustSelectFileFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub(crate) type WindowActionFn = Rc<dyn Fn(&mut Window, &mut App)>;

pub(crate) type CopyCommandFn = Rc<dyn Fn(String, &mut Window, &mut App)>;

pub(crate) type SubagentOpenFn = Rc<dyn Fn(SubagentId, &mut Window, &mut App)>;

/// Controls how subagent attribution pills appear on approval, question, and URL cards.
#[derive(Clone, Default)]
pub(crate) struct PromptSubagentContext {
    pub hide_pill: bool,
    pub on_open_subagent: Option<SubagentOpenFn>,
}

pub(crate) struct TrustModalHandlers {
    pub on_select_file: TrustSelectFileFn,
    pub on_copy_file: CopyCommandFn,
    pub on_approve: TrustApproveFn,
    pub on_continue_without: WindowActionFn,
    pub on_cancel: WindowActionFn,
}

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
        .relative()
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
        .shadow(theme.shadow_glass.clone())
        .child(SurfaceRim::specular_top(
            px(14.0),
            theme.surface_specular_top,
        ))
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

/// Events forwarded from embedded inputs inside `QuestionDraftState` to `ComposerView`.
#[derive(Clone, Debug)]
pub(crate) enum QuestionInputCallbackEvent {
    OtherChanged {
        field_id: String,
        text: SharedString,
    },
    TextChanged,
    Submit,
    Escape,
}

/// Validation result for a single `QuestionField`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuestionFieldValidation {
    pub valid: bool,
    pub answered: bool,
    pub error: Option<SharedString>,
}

/// Mutable form draft and stepper state maintained for the currently active `QuestionPrompt`.
pub(crate) struct QuestionDraftState {
    request_id: String,
    step_index: usize,
    collapsed: bool,
    submitting: bool,
    auto_advance_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    fields: HashMap<String, QuestionFieldDraft>,
    prompt_blocks: HashMap<String, Vec<MarkdownBlock>>,
    expanded_code_blocks: HashSet<SharedString>,
    mermaid_code_blocks: HashSet<SharedString>,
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
    Boolean(Option<bool>),
    TextArea(Entity<TextAreaView>),
    NumberInput(Entity<TextInputView>),
}

impl QuestionDraftState {
    pub(crate) fn new<V, F>(prompt: &QuestionPrompt, on_input_event: F, cx: &mut Context<V>) -> Self
    where
        V: 'static,
        F: Fn(&mut V, QuestionInputCallbackEvent, &mut Context<V>) + Clone + 'static,
    {
        let mut fields = HashMap::with_capacity(prompt.questions.len());
        let mut prompt_blocks = HashMap::with_capacity(prompt.questions.len());
        let mut subscriptions = Vec::new();

        let focus_handle = cx.focus_handle();

        for field in &prompt.questions {
            prompt_blocks.insert(
                field.id.clone(),
                parse_markdown_blocks(&field.prompt, false),
            );

            let draft = match field.input_kind {
                QuestionFieldKind::SingleSelect => {
                    let selected = field
                        .default_value
                        .as_deref()
                        .map(str::trim)
                        .filter(|raw| !raw.is_empty())
                        .map(str::to_string);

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

                        let field_id = field.id.clone();
                        let cb = on_input_event.clone();

                        subscriptions.push(cx.subscribe(
                            &input,
                            move |this, _input, event: &TextInputEvent, cx| match event {
                                TextInputEvent::Changed(text) => cb(
                                    this,
                                    QuestionInputCallbackEvent::OtherChanged {
                                        field_id: field_id.clone(),
                                        text: text.clone(),
                                    },
                                    cx,
                                ),
                                TextInputEvent::Submit(_) => {
                                    cb(this, QuestionInputCallbackEvent::Submit, cx);
                                }
                                TextInputEvent::Escape => {
                                    cb(this, QuestionInputCallbackEvent::Escape, cx);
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

                        let field_id = field.id.clone();
                        let cb = on_input_event.clone();

                        subscriptions.push(cx.subscribe(
                            &input,
                            move |this, _input, event: &TextInputEvent, cx| match event {
                                TextInputEvent::Changed(text) => cb(
                                    this,
                                    QuestionInputCallbackEvent::OtherChanged {
                                        field_id: field_id.clone(),
                                        text: text.clone(),
                                    },
                                    cx,
                                ),
                                TextInputEvent::Submit(_) => {
                                    cb(this, QuestionInputCallbackEvent::Submit, cx);
                                }
                                TextInputEvent::Escape => {
                                    cb(this, QuestionInputCallbackEvent::Escape, cx);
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
                        .map(str::trim)
                        .and_then(parse_boolean_string);

                    QuestionFieldDraft::Boolean(initial)
                }
                QuestionFieldKind::Text => {
                    let placeholder = field
                        .other_placeholder
                        .as_deref()
                        .map(SharedString::from)
                        .unwrap_or_else(|| tr!(cx, "prompt.text_placeholder"));

                    let default_val = field.default_value.clone().unwrap_or_default();

                    let input = cx.new(|cx| {
                        let view = TextAreaView::new(cx)
                            .min_lines(2)
                            .max_lines(5)
                            .submit_shortcut(SubmitShortcut::Enter)
                            .placeholder(placeholder);

                        if default_val.is_empty() {
                            view
                        } else {
                            view.value(default_val)
                        }
                    });

                    let cb = on_input_event.clone();

                    subscriptions.push(cx.subscribe(
                        &input,
                        move |this, _input, event: &TextInputEvent, cx| match event {
                            TextInputEvent::Changed(_) => {
                                cb(this, QuestionInputCallbackEvent::TextChanged, cx);
                            }
                            TextInputEvent::Submit(_) => {
                                cb(this, QuestionInputCallbackEvent::Submit, cx);
                            }
                            TextInputEvent::Escape => {
                                cb(this, QuestionInputCallbackEvent::Escape, cx);
                            }
                        },
                    ));

                    QuestionFieldDraft::TextArea(input)
                }
                QuestionFieldKind::Number | QuestionFieldKind::Integer => {
                    let placeholder = field
                        .other_placeholder
                        .as_deref()
                        .map(SharedString::from)
                        .unwrap_or_else(|| {
                            if field.input_kind == QuestionFieldKind::Integer {
                                tr!(cx, "prompt.integer_placeholder")
                            } else {
                                tr!(cx, "prompt.number_placeholder")
                            }
                        });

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

                    let cb = on_input_event.clone();

                    subscriptions.push(cx.subscribe(
                        &input,
                        move |this, _input, event: &TextInputEvent, cx| match event {
                            TextInputEvent::Changed(_) => {
                                cb(this, QuestionInputCallbackEvent::TextChanged, cx);
                            }
                            TextInputEvent::Submit(_) => {
                                cb(this, QuestionInputCallbackEvent::Submit, cx);
                            }
                            TextInputEvent::Escape => {
                                cb(this, QuestionInputCallbackEvent::Escape, cx);
                            }
                        },
                    ));

                    QuestionFieldDraft::NumberInput(input)
                }
            };

            fields.insert(field.id.clone(), draft);
        }

        Self {
            request_id: prompt.question_request_id.clone(),
            step_index: 0,
            collapsed: false,
            submitting: false,
            auto_advance_task: None,
            focus_handle,
            fields,
            prompt_blocks,
            expanded_code_blocks: HashSet::new(),
            mermaid_code_blocks: HashSet::new(),
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    pub(crate) fn safe_step_index(&self, total: usize) -> usize {
        if total == 0 {
            0
        } else {
            self.step_index.min(total - 1)
        }
    }

    pub(crate) fn set_step_index(&mut self, index: usize, total: usize) {
        self.clear_auto_advance();

        self.step_index = if total == 0 { 0 } else { index.min(total - 1) };
    }

    pub(crate) fn is_collapsed(&self) -> bool {
        self.collapsed
    }

    pub(crate) fn set_collapsed(&mut self, collapsed: bool) {
        self.clear_auto_advance();

        self.collapsed = collapsed;
    }

    pub(crate) fn is_submitting(&self) -> bool {
        self.submitting
    }

    pub(crate) fn set_submitting(&mut self, submitting: bool) {
        if submitting {
            self.clear_auto_advance();
        }

        self.submitting = submitting;
    }

    pub(crate) fn clear_auto_advance(&mut self) {
        self.auto_advance_task = None;
    }

    pub(crate) fn set_auto_advance_task(&mut self, task: Task<()>) {
        self.auto_advance_task = Some(task);
    }

    /// Returns whether focus is currently inside any embedded text or number input of this draft.
    pub(crate) fn is_any_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.fields.values().any(|draft| match draft {
            QuestionFieldDraft::SingleSelect {
                other_input: Some(input),
                ..
            }
            | QuestionFieldDraft::MultiSelect {
                other_input: Some(input),
                ..
            }
            | QuestionFieldDraft::NumberInput(input) => input.focus_handle(cx).is_focused(window),
            QuestionFieldDraft::TextArea(input) => input.focus_handle(cx).is_focused(window),
            _ => false,
        })
    }

    /// Returns the preferred focus handle for the active step (input for text/number, card for choices).
    pub(crate) fn active_focus_handle(&self, prompt: &QuestionPrompt, cx: &App) -> FocusHandle {
        let Some(field) = prompt
            .questions
            .get(self.safe_step_index(prompt.questions.len()))
        else {
            return self.focus_handle.clone();
        };

        match self.fields.get(&field.id) {
            Some(QuestionFieldDraft::SingleSelect {
                selected: Some(sel),
                other_input: Some(input),
            }) if sel == OTHER_OPTION_SENTINEL => input.focus_handle(cx),
            Some(QuestionFieldDraft::TextArea(input)) => input.focus_handle(cx),
            Some(QuestionFieldDraft::NumberInput(input)) => input.focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }

    /// Returns the focus handle for a field's inline "Other" text input, if present.
    pub(crate) fn other_input_focus_handle(&self, field_id: &str, cx: &App) -> Option<FocusHandle> {
        match self.fields.get(field_id) {
            Some(QuestionFieldDraft::SingleSelect {
                other_input: Some(input),
                ..
            })
            | Some(QuestionFieldDraft::MultiSelect {
                other_input: Some(input),
                ..
            }) => Some(input.focus_handle(cx)),
            _ => None,
        }
    }

    /// Picks a choice option on the given field. Returns `true` if the field should auto-advance.
    pub(crate) fn pick_choice(
        &mut self,
        field: &QuestionField,
        option_id: String,
        option_index: usize,
    ) -> bool {
        self.clear_auto_advance();

        let Some(draft) = self.fields.get_mut(&field.id) else {
            return false;
        };

        match (field.input_kind, draft) {
            (
                QuestionFieldKind::SingleSelect,
                QuestionFieldDraft::SingleSelect { selected, .. },
            ) => {
                let is_other = option_id == OTHER_OPTION_SENTINEL;

                *selected = Some(option_id);

                !is_other
            }
            (
                QuestionFieldKind::MultiSelect,
                QuestionFieldDraft::MultiSelect {
                    selected,
                    use_other,
                    ..
                },
            ) => {
                if option_id == OTHER_OPTION_SENTINEL {
                    *use_other = !*use_other;
                } else if !selected.remove(&option_id) {
                    selected.insert(option_id);
                }

                false
            }
            (QuestionFieldKind::Boolean, QuestionFieldDraft::Boolean(current)) => {
                *current = Some(parse_boolean_option_id(&option_id, option_index));

                true
            }
            _ => false,
        }
    }

    pub(crate) fn on_other_text_changed(&mut self, field_id: &str, text: &str) {
        self.clear_auto_advance();

        let has_text = !text.trim().is_empty();

        match self.fields.get_mut(field_id) {
            Some(QuestionFieldDraft::SingleSelect { selected, .. }) => {
                if has_text {
                    *selected = Some(OTHER_OPTION_SENTINEL.to_string());
                } else if selected.as_deref() == Some(OTHER_OPTION_SENTINEL) {
                    *selected = None;
                }
            }
            Some(QuestionFieldDraft::MultiSelect { use_other, .. }) => {
                *use_other = has_text;
            }
            _ => {}
        }
    }

    pub(crate) fn validate_field(
        &self,
        field: &QuestionField,
        cx: &App,
    ) -> QuestionFieldValidation {
        let Some(draft) = self.fields.get(&field.id) else {
            return QuestionFieldValidation {
                valid: !field.required,
                answered: false,
                error: None,
            };
        };

        match (field.input_kind, draft) {
            (
                QuestionFieldKind::SingleSelect,
                QuestionFieldDraft::SingleSelect {
                    selected,
                    other_input,
                },
            ) => match selected.as_deref() {
                None => QuestionFieldValidation {
                    valid: !field.required,
                    answered: false,
                    error: None,
                },
                Some(OTHER_OPTION_SENTINEL) => {
                    let text = other_input
                        .as_ref()
                        .map(|input| input.read(cx).text().to_string())
                        .unwrap_or_default();

                    let trimmed = text.trim();

                    if trimmed.is_empty() {
                        return QuestionFieldValidation {
                            valid: !field.required,
                            answered: false,
                            error: None,
                        };
                    }

                    if let Some(min_len) = field.min_length
                        && trimmed.chars().count() < min_len as usize
                    {
                        return QuestionFieldValidation {
                            valid: false,
                            answered: true,
                            error: Some(tr!(cx, "prompt.min_length_error", count = min_len)),
                        };
                    }

                    QuestionFieldValidation {
                        valid: true,
                        answered: true,
                        error: None,
                    }
                }
                Some(_) => QuestionFieldValidation {
                    valid: true,
                    answered: true,
                    error: None,
                },
            },
            (
                QuestionFieldKind::MultiSelect,
                QuestionFieldDraft::MultiSelect {
                    selected,
                    use_other,
                    other_input,
                },
            ) => {
                let has_other = *use_other
                    && other_input
                        .as_ref()
                        .is_some_and(|input| !input.read(cx).text().trim().is_empty());

                let count = selected.len() + usize::from(has_other);

                if count == 0 {
                    return QuestionFieldValidation {
                        valid: !field.required,
                        answered: false,
                        error: None,
                    };
                }

                if let Some(min_items) = field.min_items
                    && count < min_items as usize
                {
                    return QuestionFieldValidation {
                        valid: false,
                        answered: true,
                        error: Some(tr!(cx, "prompt.min_items_error", count = min_items)),
                    };
                }

                if let Some(max_items) = field.max_items
                    && count > max_items as usize
                {
                    return QuestionFieldValidation {
                        valid: false,
                        answered: true,
                        error: Some(tr!(cx, "prompt.max_items_error", count = max_items)),
                    };
                }

                QuestionFieldValidation {
                    valid: true,
                    answered: true,
                    error: None,
                }
            }
            (QuestionFieldKind::Boolean, QuestionFieldDraft::Boolean(val)) => {
                let answered = val.is_some();

                QuestionFieldValidation {
                    valid: answered || !field.required,
                    answered,
                    error: None,
                }
            }
            (QuestionFieldKind::Text, QuestionFieldDraft::TextArea(input)) => {
                let raw = input.read(cx).text().to_string();
                let trimmed = raw.trim();

                if trimmed.is_empty() {
                    return QuestionFieldValidation {
                        valid: !field.required,
                        answered: false,
                        error: None,
                    };
                }

                if let Some(min_len) = field.min_length
                    && raw.chars().count() < min_len as usize
                {
                    return QuestionFieldValidation {
                        valid: false,
                        answered: true,
                        error: Some(tr!(cx, "prompt.min_length_error", count = min_len)),
                    };
                }

                QuestionFieldValidation {
                    valid: true,
                    answered: true,
                    error: None,
                }
            }
            (
                QuestionFieldKind::Integer | QuestionFieldKind::Number,
                QuestionFieldDraft::NumberInput(input),
            ) => {
                let raw = input.read(cx).text().to_string();
                let trimmed = raw.trim();

                if trimmed.is_empty() {
                    return QuestionFieldValidation {
                        valid: !field.required,
                        answered: false,
                        error: None,
                    };
                }

                let Ok(parsed_f64) = trimmed.parse::<f64>() else {
                    return QuestionFieldValidation {
                        valid: false,
                        answered: true,
                        error: Some(tr!(cx, "prompt.valid_number_error")),
                    };
                };

                if !parsed_f64.is_finite() {
                    return QuestionFieldValidation {
                        valid: false,
                        answered: true,
                        error: Some(tr!(cx, "prompt.valid_number_error")),
                    };
                }

                if field.input_kind == QuestionFieldKind::Integer && trimmed.parse::<i64>().is_err()
                {
                    return QuestionFieldValidation {
                        valid: false,
                        answered: true,
                        error: Some(tr!(cx, "prompt.whole_number_error")),
                    };
                }

                QuestionFieldValidation {
                    valid: true,
                    answered: true,
                    error: None,
                }
            }
            _ => QuestionFieldValidation {
                valid: true,
                answered: false,
                error: None,
            },
        }
    }

    pub(crate) fn find_first_invalid_index(
        &self,
        prompt: &QuestionPrompt,
        cx: &App,
    ) -> Option<usize> {
        prompt
            .questions
            .iter()
            .position(|field| !self.validate_field(field, cx).valid)
    }

    pub(crate) fn answered_count(&self, prompt: &QuestionPrompt, cx: &App) -> usize {
        prompt
            .questions
            .iter()
            .filter(|field| self.validate_field(field, cx).answered)
            .count()
    }

    pub(crate) fn can_submit(&self, prompt: &QuestionPrompt, cx: &App) -> bool {
        self.find_first_invalid_index(prompt, cx).is_none()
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
                                let target_id =
                                    field.other_field_id.as_ref().unwrap_or(&field.id).clone();

                                answers.insert(target_id, Value::String(text));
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

                    let mut separate_other_written = false;

                    if *use_other && let Some(input) = other_input {
                        let text = input.read(cx).text().trim().to_string();

                        if !text.is_empty() {
                            if let Some(other_id) = &field.other_field_id {
                                answers.insert(other_id.clone(), Value::String(text));

                                separate_other_written = true;
                            } else {
                                values.push(Value::String(text));
                            }
                        }
                    }

                    if !values.is_empty() || (field.required && !separate_other_written) {
                        answers.insert(field.id.clone(), Value::Array(values));
                    }
                }
                (QuestionFieldKind::Boolean, QuestionFieldDraft::Boolean(Some(val))) => {
                    answers.insert(field.id.clone(), Value::Bool(*val));
                }
                (QuestionFieldKind::Text, QuestionFieldDraft::TextArea(input)) => {
                    let text = input.read(cx).text().trim().to_string();

                    if !text.is_empty() || field.required {
                        answers.insert(field.id.clone(), Value::String(text));
                    }
                }
                (QuestionFieldKind::Integer, QuestionFieldDraft::NumberInput(input)) => {
                    let raw = input.read(cx).text().trim().to_string();

                    if let Ok(parsed) = raw.parse::<i64>() {
                        answers.insert(field.id.clone(), Value::Number(Number::from(parsed)));
                    }
                }
                (QuestionFieldKind::Number, QuestionFieldDraft::NumberInput(input)) => {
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
}

/// Resolves display choices for a `QuestionField`, synthesizing Yes/No options for `Boolean` fields.
pub(crate) fn effective_choice_options(field: &QuestionField, cx: &App) -> Vec<QuestionOption> {
    match field.input_kind {
        QuestionFieldKind::SingleSelect | QuestionFieldKind::MultiSelect => field.options.clone(),
        QuestionFieldKind::Boolean => {
            if !field.options.is_empty() {
                field.options.clone()
            } else {
                vec![
                    QuestionOption {
                        id: "true".to_string(),
                        label: tr!(cx, "prompt.yes").to_string(),
                        description: None,
                        recommended: None,
                    },
                    QuestionOption {
                        id: "false".to_string(),
                        label: tr!(cx, "prompt.no").to_string(),
                        description: None,
                        recommended: None,
                    },
                ]
            }
        }
        QuestionFieldKind::Text | QuestionFieldKind::Number | QuestionFieldKind::Integer => {
            Vec::new()
        }
    }
}

fn parse_boolean_string(raw: &str) -> Option<bool> {
    if raw.eq_ignore_ascii_case("true") || raw == "1" || raw.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") || raw == "0" || raw.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

fn parse_boolean_option_id(option_id: &str, option_index: usize) -> bool {
    parse_boolean_string(option_id).unwrap_or(option_index == 0)
}

/// Animated disclosure visibility state for `QuestionPromptCard`'s collapsible body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QuestionDisclosureState {
    pub open: bool,
    pub mounted: bool,
    pub initial_open: bool,
}

/// Interactive callbacks exposed by `QuestionPromptCard` back to `ComposerView`.
pub(crate) struct QuestionCardHandlers {
    pub on_pick_choice: ChoicePickFn,
    pub on_set_step: StepSelectFn,
    pub on_set_collapsed: CollapsedToggleFn,
    pub on_height_change: PlanHeightChangeFn,
    pub on_confirm_step: WindowActionFn,
    pub on_cancel: WindowActionFn,
    pub on_copy_code: CopyCodeFn,
}

fn render_question_chevron(id: SharedString, open: bool, color: Hsla) -> AnyElement {
    let target = if open { 0.0 } else { 1.0 };

    svg()
        .path(IconName::ChevronDown.path())
        .size(px(14.0))
        .flex_shrink_0()
        .text_color(color)
        .with_spring(
            id,
            SpringAnimation::new(CollapsibleMotion::CHEVRON_SPRING)
                .to(AnimationPhase(target))
                .with_epsilon(CollapsibleMotion::EPSILON),
            |icon, anim: AnimationPhase| {
                let angle = anim.0.clamp(0.0, 1.0) * PI;

                icon.with_transformation(Transformation::rotate(radians(angle)))
            },
        )
        .into_any_element()
}

fn render_subagent_pill(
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

/// Renders an individual permission approval card (supports stacking multiple pending requests).
pub(crate) fn render_permission_card(
    prompt: &PermissionPrompt,
    submitting: bool,
    on_respond: PermissionRespondFn,
    subagent_ctx: &PromptSubagentContext,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = card_surface(theme);
    let req_id_key = &prompt.permission_request_id;

    let (header_icon, icon_color, title_text, border_color) = if prompt.is_question {
        (
            IconName::Info,
            theme.accent,
            tr!(cx, "prompt.question_title"),
            blend_hsla(theme.border_strong, theme.accent, 0.4),
        )
    } else {
        (
            IconName::Shield,
            theme.warn,
            tr!(cx, "prompt.permission_title"),
            blend_hsla(theme.border_strong, theme.warn, 0.45),
        )
    };

    let mut title_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(title_text),
        );

    if let Some(mcp_target) = &prompt.mcp_target {
        title_row = title_row.child(
            div()
                .debug_selector(|| "permission-mcp-badge".to_string())
                .child(
                    Badge::new(tr!(
                        cx,
                        "prompt.mcp_badge",
                        server = mcp_target.server_name.as_str()
                    ))
                    .tone(UiTone::Accent),
                ),
        );
    }

    if let Some(subagent_label) = &prompt.subagent_label
        && let Some(pill) = render_subagent_pill(
            &format!("perm-{req_id_key}"),
            subagent_label,
            prompt.subagent_id.as_ref(),
            subagent_ctx,
            theme,
        )
    {
        title_row = title_row.child(pill);
    }

    let cancel_req_id = prompt.permission_request_id.clone();
    let cancel_respond = Rc::clone(&on_respond);

    let cancel_dbg_id = prompt.permission_request_id.clone();

    let header = div()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(8.0))
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .pt(px(2.0))
                        .flex_shrink_0()
                        .child(Icon::new(header_icon).size(px(14.0)).color(icon_color)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w_0()
                        .flex_1()
                        .child(title_row)
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.fg_secondary)
                                .child(prompt.title.clone()),
                        ),
                ),
        )
        .child(
            div()
                .debug_selector(move || format!("permission-cancel:{cancel_dbg_id}"))
                .flex_shrink_0()
                .child(
                    IconButton::new(
                        SharedString::from(format!("permission-cancel-{req_id_key}")),
                        IconName::X,
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .disabled(submitting)
                    .on_click(move |_event, window, cx| {
                        cancel_respond(
                            cancel_req_id.clone(),
                            PermissionDecision::Cancelled,
                            window,
                            cx,
                        );
                    }),
                ),
        );

    let card_dbg_id = prompt.permission_request_id.clone();

    let mut card = div()
        .debug_selector(|| "permission-prompt-card".to_string())
        .relative()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .p(px(12.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(border_color)
        .bg(surface)
        .shadow(theme.shadow_glass.clone())
        .child(SurfaceRim::specular_top(
            px(14.0),
            theme.surface_specular_top,
        ))
        .child(
            div()
                .debug_selector(move || format!("permission-card:{card_dbg_id}"))
                .child(header),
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
                .id(SharedString::from(format!(
                    "permission-preview-scroll-{req_id_key}"
                )))
                .max_h(px(96.0))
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

    let warnings: Vec<(&str, &str)> = prompt
        .options
        .iter()
        .filter_map(|opt| opt.warning.as_deref().map(|warn| (opt.name.as_str(), warn)))
        .collect();

    if !warnings.is_empty() {
        let mut warn_box = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.warn.opacity(0.3))
            .bg(theme.warn.opacity(0.1));

        for (opt_name, warning) in warnings {
            warn_box = warn_box.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.0))
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(theme.warn)
                    .child(
                        div().pt(px(2.0)).flex_shrink_0().child(
                            Icon::new(IconName::TriangleAlert)
                                .size(px(12.0))
                                .color(theme.warn),
                        ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(format!("{opt_name}: {warning}")),
                    ),
            );
        }

        card = card.child(warn_box);
    }

    let mut actions = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(6.0))
        .pt(px(2.0));

    if prompt.options.is_empty() {
        let req_id = prompt.permission_request_id.clone();
        let respond = Rc::clone(&on_respond);

        actions = actions.child(
            Button::new(
                SharedString::from(format!("permission-deny-fallback-{req_id_key}")),
                tr!(cx, "prompt.deny"),
            )
            .size(UiSize::Sm)
            .ghost()
            .disabled(submitting)
            .on_click(move |_event, window, cx| {
                respond(req_id.clone(), PermissionDecision::Cancelled, window, cx);
            }),
        );
    }

    for (idx, option) in prompt.options.iter().enumerate() {
        let req_id = prompt.permission_request_id.clone();
        let option_id = option.option_id.clone();
        let respond = Rc::clone(&on_respond);

        let option_label: SharedString = match option.option_id.as_str() {
            MCP_ALLOW_SESSION_OPTION_ID => tr!(cx, "prompt.mcp_allow_session"),
            MCP_ALLOW_ALWAYS_OPTION_ID => tr!(cx, "prompt.mcp_allow_always"),
            _ => SharedString::from(option.name.clone()),
        };

        let mut btn = Button::new(
            SharedString::from(format!(
                "permission-opt-{req_id_key}-{idx}-{}",
                option.option_id
            )),
            option_label,
        )
        .size(UiSize::Sm)
        .disabled(submitting);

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

/// Renders an interactive `QuestionPrompt` single-step wizard card with spring collapse,
/// 180-degree rotating chevron, shortcuts, Markdown prompt rendering, and inline validation.
pub(crate) fn render_question_card(
    prompt: &QuestionPrompt,
    pending_count: usize,
    draft: &QuestionDraftState,
    disclosure: QuestionDisclosureState,
    handlers: QuestionCardHandlers,
    subagent_ctx: &PromptSubagentContext,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = card_surface(theme);
    let border_color = blend_hsla(theme.border_strong, theme.accent, 0.4);
    let total = prompt.questions.len();
    let safe_index = draft.safe_step_index(total);
    let submitting = draft.is_submitting();
    let open = disclosure.open;

    let Some(active_field) = prompt.questions.get(safe_index) else {
        return div().into_any_element();
    };

    let active_validation = draft.validate_field(active_field, cx);
    let answered_count = draft.answered_count(prompt, cx);
    let all_valid = draft.can_submit(prompt, cx);
    let is_last = safe_index + 1 >= total;

    let preview_title = active_field
        .header
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(active_field.prompt.as_str());

    let header_hover = theme.bg_control_hover;

    let header_title = if open {
        active_field
            .header
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(SharedString::from)
            .unwrap_or_else(|| tr!(cx, "prompt.question_title"))
    } else {
        tr!(cx, "prompt.question_title")
    };

    let header_left = if open {
        let mut content = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .flex_1()
            .child(
                div()
                    .debug_selector(|| "question-header-title".to_string())
                    .min_w_0()
                    .max_w_full()
                    .text_size(px(12.5))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(header_title),
            );

        if let Some(subagent_label) = &prompt.subagent_label
            && let Some(pill) = render_subagent_pill(
                &format!("question-{}", prompt.question_request_id),
                subagent_label,
                prompt.subagent_id.as_ref(),
                subagent_ctx,
                theme,
            )
        {
            content = content.child(pill);
        }

        if total > 1 {
            content = content.child(
                div()
                    .debug_selector(|| "question-step-counter".to_string())
                    .child(
                        Badge::new(format!("{} / {total}", safe_index + 1)).tone(UiTone::Accent),
                    ),
            );
        }

        if !active_field.required {
            content = content.child(Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral));
        }

        if pending_count > 1 {
            content = content.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "prompt.more_pending", count = pending_count - 1)),
            );
        }

        div()
            .flex()
            .items_start()
            .gap(px(6.0))
            .min_w_0()
            .flex_1()
            .child(
                div()
                    .pt(px(2.0))
                    .flex_shrink_0()
                    .child(Icon::new(IconName::Info).size(px(14.0)).color(theme.accent)),
            )
            .child(content)
    } else {
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .flex_1()
            .child(Icon::new(IconName::Info).size(px(14.0)).color(theme.accent))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .child(header_title),
            );

        if total > 1 {
            row =
                row.child(Badge::new(format!("{}/{}", safe_index + 1, total)).tone(UiTone::Accent));
        }

        row.child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(preview_title.to_string()),
        )
    };

    let on_toggle = Rc::clone(&handlers.on_set_collapsed);
    let on_cancel = Rc::clone(&handlers.on_cancel);

    let mut header_right = div()
        .debug_selector(|| "question-header-right".to_string())
        .flex()
        .items_center()
        .gap(px(4.0))
        .flex_shrink_0();

    if open && total > 1 {
        header_right = header_right.child(
            div()
                .mr(px(4.0))
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(tr!(
                    cx,
                    "prompt.answered_progress",
                    answered = answered_count,
                    total = total
                )),
        );
    }

    let chevron_id = SharedString::from(format!("question-chevron-{}", prompt.question_request_id));

    header_right = header_right
        .child(
            div()
                .debug_selector(|| "question-collapse-btn".to_string())
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(px(6.0))
                .child(render_question_chevron(chevron_id, open, theme.fg_muted)),
        )
        .child(
            div()
                .debug_selector(|| "question-cancel-btn".to_string())
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .child(
                    IconButton::new("question-cancel", IconName::X)
                        .size(UiSize::Xs)
                        .ghost()
                        .disabled(submitting)
                        .on_click(move |_event, window, cx| {
                            cx.stop_propagation();

                            on_cancel(window, cx);
                        }),
                ),
        );

    let mut header = div()
        .id("question-header-toggle")
        .debug_selector(|| "question-header-toggle".to_string())
        .flex()
        .justify_between()
        .gap(px(8.0))
        .w_full()
        .min_w_0()
        .px(px(12.0))
        .py(px(8.0))
        .cursor_pointer()
        .hover(move |s| s.bg(header_hover))
        .on_click(move |_event, window, cx| {
            on_toggle(open, window, cx);
        })
        .child(header_left)
        .child(header_right);

    if open {
        header = header.items_start();
    } else {
        header = header.items_center();
    }

    if disclosure.mounted {
        header = header
            .rounded_t(px(13.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control.opacity(0.45));
    } else {
        header = header.rounded(px(13.0));
    }

    let card_focus = draft.focus_handle().clone();
    let card_focus_click = card_focus.clone();

    let mut card = div()
        .debug_selector(move || {
            if open {
                "question-prompt-card".to_string()
            } else {
                "question-card-collapsed".to_string()
            }
        })
        .track_focus(&card_focus)
        .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
            if open && !card_focus_click.contains_focused(window, cx) {
                window.focus(&card_focus_click, cx);
            }
        })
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
        .child(header);

    if !disclosure.mounted {
        return card.into_any_element();
    }

    let mut body = div()
        .id("question-form-scroll")
        .debug_selector(|| "question-form-body".to_string())
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .min_w_0()
        .max_h(px(260.0))
        .overflow_y_scroll()
        .px(px(14.0))
        .py(px(10.0));

    if safe_index == 0
        && let Some(message) = prompt
            .message
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    {
        body = body.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(theme.fg_muted)
                .child(message.to_string()),
        );
    }

    body = body.child(render_question_prompt_markdown(
        prompt,
        active_field,
        draft,
        Rc::clone(&handlers.on_copy_code),
        cx,
    ));

    body = body.child(render_active_question_controls(
        active_field,
        draft,
        &handlers,
        cx,
    ));

    if let Some(error_text) = &active_validation.error {
        body = body.child(
            div()
                .debug_selector(|| "question-validation-error".to_string())
                .w_full()
                .min_w_0()
                .text_size(px(11.5))
                .text_color(theme.danger)
                .child(error_text.clone()),
        );
    }

    let is_choice_field = matches!(
        active_field.input_kind,
        QuestionFieldKind::SingleSelect
            | QuestionFieldKind::MultiSelect
            | QuestionFieldKind::Boolean
    );

    let shortcut_hint = if is_choice_field {
        tr!(cx, "prompt.choice_shortcuts_hint")
    } else if active_field.input_kind == QuestionFieldKind::Text {
        tr!(cx, "prompt.multiline_shortcuts_hint")
    } else {
        tr!(cx, "prompt.text_shortcuts_hint")
    };

    let mut footer_left = div().flex().items_center().gap(px(8.0)).min_w_0();

    if total > 1 {
        let on_back = Rc::clone(&handlers.on_set_step);
        let prev_step = safe_index.saturating_sub(1);

        footer_left = footer_left.child(
            div()
                .debug_selector(|| "question-back-btn".to_string())
                .child(
                    Button::new("question-back", tr!(cx, "prompt.back"))
                        .icon(IconName::ChevronLeft)
                        .size(UiSize::Sm)
                        .secondary()
                        .disabled(safe_index == 0 || submitting)
                        .on_click(move |_event, window, cx| {
                            on_back(prev_step, window, cx);
                        }),
                ),
        );
    }

    footer_left = footer_left.child(
        div()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_size(px(11.0))
            .text_color(theme.fg_muted)
            .child(shortcut_hint),
    );

    let mut footer_right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

    if !active_field.required && !active_validation.answered && !is_last {
        let on_skip = Rc::clone(&handlers.on_set_step);
        let next_step = (safe_index + 1).min(total - 1);

        footer_right = footer_right.child(
            div()
                .debug_selector(|| "question-skip-btn".to_string())
                .child(
                    Button::new("question-skip", tr!(cx, "prompt.skip"))
                        .size(UiSize::Sm)
                        .ghost()
                        .disabled(submitting)
                        .on_click(move |_event, window, cx| {
                            on_skip(next_step, window, cx);
                        }),
                ),
        );
    }

    let primary_label = if is_last {
        if !active_field.required && !active_validation.answered && total > 1 {
            tr!(cx, "prompt.skip_and_submit")
        } else {
            tr!(cx, "prompt.submit")
        }
    } else {
        tr!(cx, "prompt.next")
    };

    let primary_disabled = submitting || !active_validation.valid || (is_last && !all_valid);
    let on_confirm = Rc::clone(&handlers.on_confirm_step);

    let mut primary_btn = Button::new("question-submit", primary_label)
        .size(UiSize::Sm)
        .primary()
        .loading(submitting)
        .disabled(primary_disabled);

    if !is_last && !submitting {
        primary_btn = primary_btn.trailing_icon(IconName::ChevronRight);
    }

    footer_right = footer_right.child(
        div()
            .debug_selector(|| "question-submit-btn".to_string())
            .child(primary_btn.on_click(move |_event, window, cx| {
                on_confirm(window, cx);
            })),
    );

    let footer = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded_b(px(13.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_control.opacity(0.35))
        .child(footer_left)
        .child(footer_right);

    let reveal_content = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .child(body)
        .child(footer);

    let height_cb = Rc::clone(&handlers.on_height_change);
    let reveal_id = SharedString::from(format!("question-reveal-{}", prompt.question_request_id));

    card = card.child(
        div()
            .w_full()
            .debug_selector(|| "question-body-reveal".to_string())
            .child(
                CollapsibleReveal::new(reveal_id, open, reveal_content)
                    .initial_open(disclosure.initial_open)
                    .on_height_change(move |height, window, cx| {
                        height_cb(height, window, cx);
                    }),
            ),
    );

    card.into_any_element()
}

fn render_question_prompt_markdown(
    prompt: &QuestionPrompt,
    field: &QuestionField,
    draft: &QuestionDraftState,
    on_copy_code: CopyCodeFn,
    cx: &App,
) -> AnyElement {
    let Some(blocks) = draft.prompt_blocks.get(&field.id) else {
        return div()
            .w_full()
            .min_w_0()
            .text_size(px(13.0))
            .line_height(px(19.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().fg_primary)
            .child(field.prompt.clone())
            .into_any_element();
    };

    if blocks.is_empty() {
        return div()
            .w_full()
            .min_w_0()
            .text_size(px(13.0))
            .line_height(px(19.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().fg_primary)
            .child(field.prompt.clone())
            .into_any_element();
    }

    let row_key = format!("question-md-{}-{}", prompt.question_request_id, field.id);

    let mut pending_highlights = Vec::new();
    let mut pending_images = Vec::new();
    let mut pending_mermaid = Vec::new();

    let mut pending = MarkdownPendingRequests {
        highlights: &mut pending_highlights,
        images: &mut pending_images,
        mermaid: &mut pending_mermaid,
    };

    let md_ctx = MarkdownRenderContext {
        row_key: &row_key,
        workspace_root: None,
        expanded_code_blocks: &draft.expanded_code_blocks,
        mermaid_code_blocks: &draft.mermaid_code_blocks,
        selection: None,
        stream_fade: None,
        stable_block_count: blocks.len(),
        on_copy_code: Some(on_copy_code),
        on_toggle_code_expand: None,
        on_toggle_mermaid_code: None,
        on_open_image: None,
        on_open_mermaid: None,
        on_open_url: Some(Rc::new(|url, _window, cx| {
            if is_safe_http_url(url.as_ref()) {
                cx.open_url(url.as_ref());
            }
        })),
    };

    render_markdown_blocks(blocks, &md_ctx, &mut pending, cx)
}

fn render_active_question_controls(
    field: &QuestionField,
    draft: &QuestionDraftState,
    handlers: &QuestionCardHandlers,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let submitting = draft.is_submitting();

    let Some(field_draft) = draft.fields.get(&field.id) else {
        return div().into_any_element();
    };

    let mut section = div().flex().flex_col().gap(px(6.0)).w_full().min_w_0();

    if field.input_kind == QuestionFieldKind::MultiSelect {
        let mut hint = tr!(cx, "prompt.select_all_that_apply").to_string();

        if let Some(min_items) = field.min_items {
            hint.push_str(&tr!(cx, "prompt.min_constraint", count = min_items));
        }

        if let Some(max_items) = field.max_items {
            hint.push_str(&tr!(cx, "prompt.max_constraint", count = max_items));
        }

        section = section.child(
            div()
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(hint),
        );
    }

    match (field.input_kind, field_draft) {
        (
            QuestionFieldKind::SingleSelect,
            QuestionFieldDraft::SingleSelect {
                selected,
                other_input,
            },
        ) => {
            let options = effective_choice_options(field, cx);

            for (idx, option) in options.iter().enumerate() {
                let is_selected = selected.as_deref() == Some(option.id.as_str());

                section = section.child(render_choice_option_card(
                    field,
                    option,
                    idx,
                    is_selected,
                    false,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }

            if field.allow_other
                && let Some(input) = other_input
            {
                let is_selected = selected.as_deref() == Some(OTHER_OPTION_SENTINEL);

                section = section.child(render_inline_other_box(
                    field,
                    options.len(),
                    input,
                    is_selected,
                    false,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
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
            let options = effective_choice_options(field, cx);

            for (idx, option) in options.iter().enumerate() {
                let is_selected = selected.contains(&option.id);

                section = section.child(render_choice_option_card(
                    field,
                    option,
                    idx,
                    is_selected,
                    true,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }

            if field.allow_other
                && let Some(input) = other_input
            {
                section = section.child(render_inline_other_box(
                    field,
                    options.len(),
                    input,
                    *use_other,
                    true,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }
        }
        (QuestionFieldKind::Boolean, QuestionFieldDraft::Boolean(val)) => {
            let options = effective_choice_options(field, cx);

            for (idx, option) in options.iter().enumerate() {
                let opt_bool = parse_boolean_option_id(&option.id, idx);
                let is_selected = *val == Some(opt_bool);

                section = section.child(render_choice_option_card(
                    field,
                    option,
                    idx,
                    is_selected,
                    false,
                    submitting,
                    Rc::clone(&handlers.on_pick_choice),
                    cx,
                ));
            }
        }
        (QuestionFieldKind::Text, QuestionFieldDraft::TextArea(input)) => {
            let mut box_wrap = div().w_full();

            if submitting {
                box_wrap = box_wrap.opacity(0.6);
            }

            section = section.child(box_wrap.child(input.clone()));
        }
        (
            QuestionFieldKind::Number | QuestionFieldKind::Integer,
            QuestionFieldDraft::NumberInput(input),
        ) => {
            let mut box_wrap = div().w_full();

            if submitting {
                box_wrap = box_wrap.opacity(0.6);
            }

            section = section.child(box_wrap.child(input.clone()));
        }
        _ => {}
    }

    section.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_choice_option_card(
    field: &QuestionField,
    option: &QuestionOption,
    idx: usize,
    is_selected: bool,
    is_multi: bool,
    submitting: bool,
    on_pick: ChoicePickFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control;
    let hover_border = theme.accent.opacity(0.6);

    let indicator: AnyElement = if is_multi {
        let mut box_el = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .rounded(px(4.0))
            .border_1();

        if is_selected {
            box_el = box_el.border_color(theme.accent).bg(theme.accent).child(
                Icon::new(IconName::Check)
                    .size(px(11.0))
                    .color(theme.accent_fg),
            );
        } else {
            box_el = box_el
                .border_color(theme.fg_muted.opacity(0.55))
                .bg(theme.bg_panel);
        }

        box_el.into_any_element()
    } else {
        let mut circle = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .rounded_full()
            .border_1();

        if is_selected {
            circle = circle
                .border_color(theme.accent)
                .bg(theme.accent)
                .child(div().size(px(6.0)).rounded_full().bg(theme.accent_fg));
        } else {
            circle = circle
                .border_color(theme.fg_muted.opacity(0.55))
                .bg(theme.bg_panel);
        }

        circle.into_any_element()
    };

    let dbg_field = field.id.clone();
    let dbg_opt = option.id.clone();
    let dbg_field_lbl = field.id.clone();
    let dbg_opt_lbl = option.id.clone();
    let dbg_field_kbd = field.id.clone();
    let dbg_opt_kbd = option.id.clone();

    let mut label_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .min_w_0()
        .child(
            div()
                .debug_selector(move || format!("question-opt-label:{dbg_field_lbl}:{dbg_opt_lbl}"))
                .min_w_0()
                .max_w_full()
                .text_size(px(12.5))
                .line_height(px(18.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(option.label.clone()),
        );

    if option.recommended == Some(true) {
        label_row = label_row.child(Badge::new(tr!(cx, "prompt.recommended")).tone(UiTone::Accent));
    }

    let mut text_col = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .min_w_0()
        .flex_1()
        .child(label_row);

    if let Some(desc) = option
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        text_col = text_col.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(theme.fg_muted)
                .child(desc.to_string()),
        );
    }

    let mut row = div()
        .id(SharedString::from(format!(
            "question-choice-{}-{idx}-{}",
            field.id, option.id
        )))
        .debug_selector(move || format!("question-opt:{dbg_field}:{dbg_opt}"))
        .flex()
        .items_start()
        .gap(px(10.0))
        .w_full()
        .min_w_0()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .child(div().pt(px(2.0)).flex_shrink_0().child(indicator))
        .child(text_col);

    if is_selected {
        row = row
            .border_color(theme.accent)
            .bg(theme.accent_soft.opacity(0.6));
    } else {
        row = row
            .border_color(theme.border_subtle)
            .bg(theme.bg_control.opacity(0.4))
            .hover(move |s| s.border_color(hover_border).bg(hover_bg));
    }

    if idx < 9 {
        row = row.child(
            div()
                .debug_selector(move || format!("question-opt-kbd:{dbg_field_kbd}:{dbg_opt_kbd}"))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .min_w(px(20.0))
                .h(px(20.0))
                .px(px(4.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.5))
                .text_color(theme.fg_muted)
                .child(format!("{}", idx + 1)),
        );
    }

    if submitting {
        row = row.opacity(0.5);
    } else {
        let field_id = field.id.clone();
        let opt_id = option.id.clone();

        row = row
            .cursor_pointer()
            .on_click(move |_event: &ClickEvent, window, cx| {
                on_pick(field_id.clone(), opt_id.clone(), idx, window, cx);
            });
    }

    row.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_inline_other_box(
    field: &QuestionField,
    idx: usize,
    input: &Entity<TextInputView>,
    is_selected: bool,
    is_multi: bool,
    submitting: bool,
    on_pick: ChoicePickFn,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control;
    let hover_border = theme.accent.opacity(0.6);

    let indicator: AnyElement = if is_multi {
        let mut box_el = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .rounded(px(4.0))
            .border_1();

        if is_selected {
            box_el = box_el.border_color(theme.accent).bg(theme.accent).child(
                Icon::new(IconName::Check)
                    .size(px(11.0))
                    .color(theme.accent_fg),
            );
        } else {
            box_el = box_el
                .border_color(theme.fg_muted.opacity(0.55))
                .bg(theme.bg_panel);
        }

        box_el.into_any_element()
    } else {
        let mut circle = div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .rounded_full()
            .border_1();

        if is_selected {
            circle = circle
                .border_color(theme.accent)
                .bg(theme.accent)
                .child(div().size(px(6.0)).rounded_full().bg(theme.accent_fg));
        } else {
            circle = circle
                .border_color(theme.fg_muted.opacity(0.55))
                .bg(theme.bg_panel);
        }

        circle.into_any_element()
    };

    let mut input_wrap = div().w_full().min_w_0().child(input.clone());

    if is_multi && is_selected {
        input_wrap = input_wrap.on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        });
    }

    let content_col = div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .min_w_0()
        .flex_1()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .w_full()
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .max_w_full()
                        .text_size(px(12.5))
                        .line_height(px(18.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(tr!(cx, "prompt.other_custom_answer")),
                )
                .child(Badge::new(tr!(cx, "prompt.optional")).tone(UiTone::Neutral)),
        )
        .child(input_wrap);

    let mut wrap = div()
        .id(SharedString::from(format!("question-other-{}", field.id)))
        .debug_selector(|| "question-other-box".to_string())
        .flex()
        .items_start()
        .gap(px(10.0))
        .w_full()
        .min_w_0()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .child(div().pt(px(2.0)).flex_shrink_0().child(indicator))
        .child(content_col);

    if is_selected {
        wrap = wrap
            .border_color(theme.accent)
            .bg(theme.accent_soft.opacity(0.6));
    } else {
        wrap = wrap
            .border_color(theme.border_subtle)
            .bg(theme.bg_control.opacity(0.4))
            .hover(move |s| s.border_color(hover_border).bg(hover_bg));
    }

    if idx < 9 {
        wrap = wrap.child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .min_w(px(20.0))
                .h(px(20.0))
                .px(px(4.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(10.5))
                .text_color(theme.fg_muted)
                .child(format!("{}", idx + 1)),
        );
    }

    if submitting {
        wrap = wrap.opacity(0.6);
    } else {
        let field_id = field.id.clone();

        wrap = wrap
            .cursor_pointer()
            .on_click(move |_event: &ClickEvent, window, cx| {
                on_pick(
                    field_id.clone(),
                    OTHER_OPTION_SENTINEL.to_string(),
                    idx,
                    window,
                    cx,
                );
            });
    }

    wrap.into_any_element()
}

/// Renders an external URL elicitation approval card (supports stacking multiple pending requests).
pub(crate) fn render_url_card(
    prompt: &UrlPrompt,
    submitting: bool,
    on_respond: UrlRespondFn,
    subagent_ctx: &PromptSubagentContext,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = card_surface(theme);
    let border_color = blend_hsla(theme.border_strong, theme.accent, 0.4);
    let req_id_key = &prompt.elicitation_request_id;

    let mut title_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .min_w_0()
        .child(
            div()
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(tr!(cx, "prompt.url_title")),
        );

    if let Some(subagent_label) = &prompt.subagent_label
        && let Some(pill) = render_subagent_pill(
            &format!("url-{req_id_key}"),
            subagent_label,
            prompt.subagent_id.as_ref(),
            subagent_ctx,
            theme,
        )
    {
        title_row = title_row.child(pill);
    }

    let req_cancel = prompt.elicitation_request_id.clone();
    let respond_cancel = Rc::clone(&on_respond);

    let url_cancel_dbg = prompt.elicitation_request_id.clone();

    let header = div()
        .flex()
        .items_start()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(8.0))
                .min_w_0()
                .flex_1()
                .child(
                    div().pt(px(2.0)).flex_shrink_0().child(
                        Icon::new(IconName::Globe)
                            .size(px(14.0))
                            .color(theme.accent),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w_0()
                        .flex_1()
                        .child(title_row)
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.fg_secondary)
                                .child(prompt.message.clone()),
                        ),
                ),
        )
        .child(
            div()
                .debug_selector(move || format!("url-cancel:{url_cancel_dbg}"))
                .child(
                    IconButton::new(
                        SharedString::from(format!("url-cancel-{req_id_key}")),
                        IconName::X,
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .disabled(submitting)
                    .on_click(move |_event, window, cx| {
                        respond_cancel(req_cancel.clone(), UrlDecision::Cancelled, window, cx);
                    }),
                ),
        );

    let req_decline = prompt.elicitation_request_id.clone();
    let respond_decline = Rc::clone(&on_respond);
    let req_accept = prompt.elicitation_request_id.clone();
    let respond_accept = Rc::clone(&on_respond);
    let url_decline_dbg = prompt.elicitation_request_id.clone();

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
                    div()
                        .debug_selector(move || format!("url-decline:{url_decline_dbg}"))
                        .child(
                            Button::new(
                                SharedString::from(format!("url-decline-{req_id_key}")),
                                tr!(cx, "prompt.decline"),
                            )
                            .size(UiSize::Sm)
                            .ghost()
                            .disabled(submitting)
                            .on_click(move |_event, window, cx| {
                                respond_decline(
                                    req_decline.clone(),
                                    UrlDecision::Declined,
                                    window,
                                    cx,
                                );
                            }),
                        ),
                ),
        )
        .child(
            div().debug_selector(|| "url-accept-btn".to_string()).child(
                Button::new(
                    SharedString::from(format!("url-accept-{req_id_key}")),
                    tr!(cx, "prompt.open_and_allow"),
                )
                .trailing_icon(IconName::ExternalLink)
                .size(UiSize::Sm)
                .primary()
                .loading(submitting)
                .disabled(submitting)
                .on_click(move |_event, window, cx| {
                    respond_accept(req_accept.clone(), UrlDecision::Accepted, window, cx);
                }),
            ),
        );

    div()
        .debug_selector(|| "url-prompt-card".to_string())
        .relative()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .p(px(12.0))
        .rounded(px(14.0))
        .border_1()
        .border_color(border_color)
        .bg(surface)
        .shadow(theme.shadow_glass.clone())
        .child(SurfaceRim::specular_top(
            px(14.0),
            theme.surface_specular_top,
        ))
        .child(header)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_code)
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.5))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(prompt.display_host.clone()),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(theme.fg_muted)
                        .child(prompt.url.clone()),
                ),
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

    let surface = card_surface(theme);
    let hover_bg = theme.bg_control;

    let leading_indicator: AnyElement = if active_step.is_some() {
        render_plan_dots_indicator("composer-plan-header-dots", active, theme.fg_secondary, cx)
    } else if completed == total && total > 0 {
        Icon::new(IconName::CircleCheck)
            .size(px(PLAN_STEP_ICON_SIZE_PX))
            .color(theme.fg_muted)
            .into_any_element()
    } else {
        Icon::new(IconName::Layers)
            .size(px(PLAN_STEP_ICON_SIZE_PX))
            .color(theme.fg_muted)
            .into_any_element()
    };

    let mut header_content = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .flex_1()
        .min_w_0()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(PLAN_STEP_FONT_SIZE_PX))
                .line_height(px(PLAN_STEP_LINE_HEIGHT_PX))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(tr!(cx, "prompt.plan_title")),
        )
        .child(Badge::new(format!("{completed}/{total}")).tone(UiTone::Neutral));

    if !open && let Some(step) = active_step {
        header_content = header_content.child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(PLAN_STEP_FONT_SIZE_PX))
                .line_height(px(PLAN_STEP_LINE_HEIGHT_PX))
                .text_color(theme.fg_muted)
                .child(step.content.clone()),
        );
    }

    let header_left = div()
        .flex()
        .items_center()
        .gap(px(PLAN_STEP_ROW_GAP_PX))
        .flex_1()
        .min_w_0()
        .child(div().flex_shrink_0().child(leading_indicator))
        .child(header_content);

    let mut header = div()
        .id("composer-plan-toggle")
        .debug_selector(|| "composer-plan-toggle".to_string())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .h(px(PLAN_BAR_HEADER_HEIGHT_PX))
        .px(px(PLAN_CARD_PADDING_X_PX))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |_event: &ClickEvent, window, cx| {
            on_toggle(window, cx);
        })
        .child(header_left)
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

    let mut bar = div()
        .debug_selector(|| "composer-plan-bar".to_string())
        .flex()
        .flex_col()
        .w_full()
        .mb(px(PLAN_BAR_MARGIN_BOTTOM_PX))
        .rounded(px(PLAN_CARD_RADIUS_PX))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(surface)
        .overflow_hidden()
        .child(header);

    if mounted {
        let mut list = div()
            .id("composer-plan-steps")
            .debug_selector(|| "composer-plan-steps".to_string())
            .flex()
            .flex_col()
            .gap(px(PLAN_STEP_LIST_GAP_PX))
            .max_h(px(PLAN_BAR_STEPS_MAX_HEIGHT_PX))
            .overflow_y_scroll()
            .px(px(PLAN_CARD_PADDING_X_PX))
            .py(px(PLAN_CARD_PADDING_Y_PX))
            .border_t_1()
            .border_color(theme.border_subtle);

        for (idx, step) in steps.iter().enumerate() {
            list = list.child(render_plan_step_row(
                step,
                SharedString::from(format!("composer-plan-step-dots-{idx}")),
                active,
                Some(format!("composer-plan-step:{idx}")),
                cx,
            ));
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
    selected_file_index: usize,
    open: bool,
    handlers: TrustModalHandlers,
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

    let active_index = if pending.files.is_empty() {
        0
    } else {
        selected_file_index.min(pending.files.len() - 1)
    };

    let mut tab_strip = div()
        .id("workspace-trust-tabs")
        .flex()
        .items_center()
        .gap(px(6.0))
        .pb(px(4.0))
        .overflow_x_scroll();

    for (idx, file) in pending.files.iter().enumerate() {
        let is_selected = idx == active_index;
        let on_select = Rc::clone(&handlers.on_select_file);

        let tab_bg = if is_selected {
            theme.accent_soft
        } else {
            theme.bg_control
        };

        let tab_border = if is_selected {
            theme.accent_border
        } else {
            theme.border_subtle
        };

        let tab_fg = if is_selected {
            theme.fg_primary
        } else {
            theme.fg_secondary
        };

        let hover_bg = theme.bg_control_hover;

        let dot_color = match file.status {
            RepoScriptFileStatus::New => theme.warn,
            RepoScriptFileStatus::Modified => theme.danger,
            RepoScriptFileStatus::Unchanged => theme.fg_muted,
        };

        let short_name = file
            .display_path
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(file.display_path.as_str())
            .to_string();

        tab_strip = tab_strip.child(
            div()
                .id(SharedString::from(format!("trust-file-tab-{idx}")))
                .debug_selector(move || format!("trust-file-tab:{idx}"))
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(tab_border)
                .bg(tab_bg)
                .text_size(px(12.0))
                .font_weight(if is_selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(tab_fg)
                .cursor_pointer()
                .hover(move |style| {
                    if is_selected {
                        style
                    } else {
                        style.bg(hover_bg)
                    }
                })
                .tooltip(tooltip_text(file.display_path.clone()))
                .on_click(move |_event, window, cx| {
                    on_select(idx, window, cx);
                })
                .child(div().size(px(6.0)).rounded_full().bg(dot_color))
                .child(short_name),
        );
    }

    let mut body = div().flex().flex_col().gap(px(10.0));

    if !pending.files.is_empty() {
        body = body.child(tab_strip);
    }

    if let Some(file) = pending.files.get(active_index) {
        let (status_label, tone) = match file.status {
            RepoScriptFileStatus::New => (tr!(cx, "prompt.trust_status_new"), UiTone::Warn),
            RepoScriptFileStatus::Modified => {
                (tr!(cx, "prompt.trust_status_modified"), UiTone::Danger)
            }
            RepoScriptFileStatus::Unchanged => {
                (tr!(cx, "prompt.trust_status_unchanged"), UiTone::Neutral)
            }
        };

        let short_sha = short_digest(&file.sha256);
        let full_sha = file.sha256.clone();
        let copy_content = file.content.clone();
        let on_copy = Rc::clone(&handlers.on_copy_file);

        let meta_row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .debug_selector(|| "trust-file-path".to_string())
                            .min_w_0()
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
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("trust-file-sha256")
                            .debug_selector(|| "trust-file-sha256".to_string())
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(theme.bg_control)
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .tooltip(tooltip_text(full_sha))
                            .child(tr!(cx, "prompt.trust_sha256_label", hash = short_sha)),
                    )
                    .child(
                        div()
                            .debug_selector(|| "trust-copy-file-btn".to_string())
                            .child(
                                Button::new("trust-copy-file", tr!(cx, "common.copy"))
                                    .size(UiSize::Xs)
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .tooltip(tooltip_text(tr!(cx, "prompt.trust_copy_file")))
                                    .on_click(move |_event, window, cx| {
                                        on_copy(copy_content.clone(), window, cx);
                                    }),
                            ),
                    ),
            );

        let preview_text: SharedString = if file.content.is_empty() {
            tr!(cx, "prompt.trust_empty_file")
        } else {
            SharedString::from(file.content.clone())
        };

        let mut preview_box = div()
            .flex()
            .flex_col()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_code)
            .overflow_hidden()
            .child(
                div()
                    .id("workspace-trust-preview")
                    .debug_selector(|| "trust-file-preview".to_string())
                    .w_full()
                    .max_h(px(280.0))
                    .overflow_y_scroll()
                    .px(px(12.0))
                    .py(px(10.0))
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(11.5))
                    .line_height(px(16.5))
                    .text_color(if file.content.is_empty() {
                        theme.fg_muted
                    } else {
                        theme.fg_secondary
                    })
                    .child(preview_text),
            );

        if file.truncated {
            let size_label = format_byte_size(file.byte_size);

            preview_box = preview_box.child(
                div()
                    .debug_selector(|| "trust-file-truncated".to_string())
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(
                        cx,
                        "prompt.trust_truncated_notice",
                        size = size_label.as_str()
                    )),
            );
        }

        body = body.child(meta_row).child(preview_box);
    }

    if !pending.bundle_hash.is_empty() {
        let short_bundle = short_digest(&pending.bundle_hash);
        let full_bundle = pending.bundle_hash.clone();

        body = body.child(
            div()
                .id("trust-bundle-hash")
                .debug_selector(|| "trust-bundle-hash".to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .tooltip(tooltip_text(full_bundle))
                .child(tr!(
                    cx,
                    "prompt.trust_bundle_hash_label",
                    hash = short_bundle,
                    count = pending.files.len()
                )),
        );
    }

    let cancel_close = Rc::clone(&handlers.on_cancel);
    let cancel_btn = Rc::clone(&handlers.on_cancel);
    let continue_btn = Rc::clone(&handlers.on_continue_without);
    let approve_hash = Rc::clone(&handlers.on_approve);
    let approve_always = Rc::clone(&handlers.on_approve);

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
        .width(px(640.0))
        .priority(OVERLAY_PRIORITY_DIALOG)
        .open(open)
        .body(body)
        .footer(footer)
        .on_close(move |window, cx| {
            cancel_close(window, cx);
        })
        .into_any_element()
}

fn short_digest(hex: &str) -> &str {
    let end = hex.len().min(12);

    &hex[..end]
}

fn format_byte_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Estimates additional height needed above the composer card for active prompt cards and `PlanBar`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn estimate_prompt_stack_height(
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

fn card_surface(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        theme.bg_popover
    } else {
        theme.bg_panel
    }
}

pub(crate) fn is_safe_http_url(url: &str) -> bool {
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
