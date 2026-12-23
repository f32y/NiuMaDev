//! State machine, field validation, and answer serialization for `QuestionPrompt`.

use std::collections::{BTreeMap, HashMap, HashSet};

use gpui::{
    App, AppContext, Context, Entity, FocusHandle, Focusable, SharedString, Subscription, Task,
    Window,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{QuestionField, QuestionFieldKind, QuestionOption, QuestionPrompt};
use nmd_ui::{SubmitShortcut, TextAreaView, TextInputEvent, TextInputView};
use serde_json::{Number, Value};

use super::OTHER_OPTION_SENTINEL;
use crate::{MarkdownBlock, parse_markdown_blocks};

/// Events forwarded from embedded inputs inside `QuestionDraftState` to `ComposerView`.
#[derive(Clone, Debug)]
pub enum QuestionInputCallbackEvent {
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
pub struct QuestionFieldValidation {
    pub valid: bool,
    pub answered: bool,
    pub error: Option<SharedString>,
}

/// Mutable form draft and stepper state maintained for a pending `QuestionPrompt`.
pub struct QuestionDraftState {
    request_id: String,
    step_index: usize,
    collapsed: bool,
    submitting: bool,
    optional_snoozed: bool,
    optional_countdown_secs: Option<u64>,
    auto_advance_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    pub(super) fields: HashMap<String, QuestionFieldDraft>,
    pub(super) prompt_blocks: HashMap<String, Vec<MarkdownBlock>>,
    pub(super) expanded_code_blocks: HashSet<SharedString>,
    _subscriptions: Vec<Subscription>,
}

pub(super) enum QuestionFieldDraft {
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
    pub fn new<V, F>(prompt: &QuestionPrompt, on_input_event: F, cx: &mut Context<V>) -> Self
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
            optional_snoozed: !prompt.is_optional(),
            optional_countdown_secs: None,
            auto_advance_task: None,
            focus_handle,
            fields,
            prompt_blocks,
            expanded_code_blocks: HashSet::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn is_optional_snoozed(&self) -> bool {
        self.optional_snoozed
    }

    pub fn optional_countdown_secs(&self) -> Option<u64> {
        self.optional_countdown_secs
    }

    pub fn set_optional_countdown_secs(&mut self, secs: Option<u64>) -> bool {
        if self.optional_countdown_secs == secs {
            return false;
        }

        self.optional_countdown_secs = secs;

        true
    }

    pub fn snooze_optional_countdown(&mut self) -> bool {
        let changed = !self.optional_snoozed || self.optional_countdown_secs.is_some();

        self.optional_snoozed = true;
        self.optional_countdown_secs = None;

        changed
    }

    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    pub fn safe_step_index(&self, total: usize) -> usize {
        if total == 0 {
            0
        } else {
            self.step_index.min(total - 1)
        }
    }

    pub fn set_step_index(&mut self, index: usize, total: usize) {
        self.clear_auto_advance();

        self.step_index = if total == 0 { 0 } else { index.min(total - 1) };
    }

    pub fn is_collapsed(&self) -> bool {
        self.collapsed
    }

    pub fn set_collapsed(&mut self, collapsed: bool) {
        self.clear_auto_advance();

        self.collapsed = collapsed;
    }

    pub fn is_submitting(&self) -> bool {
        self.submitting
    }

    pub fn set_submitting(&mut self, submitting: bool) {
        if submitting {
            self.clear_auto_advance();
        }

        self.submitting = submitting;
    }

    pub fn clear_auto_advance(&mut self) {
        self.auto_advance_task = None;
    }

    pub fn set_auto_advance_task(&mut self, task: Task<()>) {
        self.auto_advance_task = Some(task);
    }

    /// Returns whether focus is currently inside any embedded text or number input of this draft.
    pub fn is_any_input_focused(&self, window: &Window, cx: &App) -> bool {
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
    pub fn active_focus_handle(&self, prompt: &QuestionPrompt, cx: &App) -> FocusHandle {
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
    pub fn other_input_focus_handle(&self, field_id: &str, cx: &App) -> Option<FocusHandle> {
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
    pub fn pick_choice(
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

    pub fn on_other_text_changed(&mut self, field_id: &str, text: &str) {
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

    pub fn validate_field(&self, field: &QuestionField, cx: &App) -> QuestionFieldValidation {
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

    pub fn summarize_validation(
        &self,
        prompt: &QuestionPrompt,
        active_index: usize,
        cx: &App,
    ) -> (QuestionFieldValidation, usize, bool) {
        let mut active_validation = QuestionFieldValidation {
            valid: true,
            answered: false,
            error: None,
        };

        let mut answered_count = 0usize;
        let mut all_valid = true;

        for (idx, field) in prompt.questions.iter().enumerate() {
            let v = self.validate_field(field, cx);

            if v.answered {
                answered_count += 1;
            }

            if !v.valid {
                all_valid = false;
            }

            if idx == active_index {
                active_validation = v;
            }
        }

        (active_validation, answered_count, all_valid)
    }

    pub fn find_first_invalid_index(&self, prompt: &QuestionPrompt, cx: &App) -> Option<usize> {
        prompt
            .questions
            .iter()
            .position(|field| !self.validate_field(field, cx).valid)
    }

    pub fn build_answers(&self, prompt: &QuestionPrompt, cx: &App) -> BTreeMap<String, Value> {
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
pub fn effective_choice_options(field: &QuestionField, cx: &App) -> Vec<QuestionOption> {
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

pub(super) fn parse_boolean_option_id(option_id: &str, option_index: usize) -> bool {
    parse_boolean_string(option_id).unwrap_or(option_index == 0)
}
