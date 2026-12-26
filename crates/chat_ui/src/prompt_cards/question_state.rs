//! State machine, field validation, and answer serialization for `QuestionPrompt`.

use std::collections::{BTreeMap, HashMap, HashSet};

use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, SharedString,
    Subscription, Task, Window,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{QuestionField, QuestionFieldType, QuestionOption, QuestionPrompt};
use nmd_ui::{SubmitShortcut, TextAreaView, TextInputEvent, TextInputView};
use serde_json::{Number, Value};

use super::OTHER_OPTION_SENTINEL;
use crate::MarkdownBlock;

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

impl QuestionFieldValidation {
    fn unanswered(required: bool) -> Self {
        Self {
            valid: !required,
            answered: false,
            error: None,
        }
    }

    fn answered_ok() -> Self {
        Self {
            valid: true,
            answered: true,
            error: None,
        }
    }

    fn answered_err(error: SharedString) -> Self {
        Self {
            valid: false,
            answered: true,
            error: Some(error),
        }
    }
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
    prompt_parse_version: u64,
    prompt_parse_scheduled: bool,
    prompt_parse_task: Option<Task<()>>,
    pub(super) markdown_view_toggles: HashSet<SharedString>,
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

impl QuestionFieldDraft {
    fn other_input(&self) -> Option<&Entity<TextInputView>> {
        match self {
            Self::SingleSelect { other_input, .. } | Self::MultiSelect { other_input, .. } => {
                other_input.as_ref()
            }
            _ => None,
        }
    }
}

impl QuestionDraftState {
    pub fn new<V, F>(prompt: &QuestionPrompt, on_input_event: F, cx: &mut Context<V>) -> Self
    where
        V: 'static,
        F: Fn(&mut V, QuestionInputCallbackEvent, &mut Context<V>) + Clone + 'static,
    {
        let mut fields = HashMap::with_capacity(prompt.questions.len());
        let mut subscriptions = Vec::new();
        let focus_handle = cx.focus_handle();

        for field in &prompt.questions {
            let draft = match field.input_type {
                QuestionFieldType::SingleSelect => QuestionFieldDraft::SingleSelect {
                    selected: field
                        .default_value
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    other_input: build_other_input(field, &on_input_event, &mut subscriptions, cx),
                },
                QuestionFieldType::MultiSelect => QuestionFieldDraft::MultiSelect {
                    selected: field
                        .default_value
                        .as_deref()
                        .map(|d| {
                            d.split(',')
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                    use_other: false,
                    other_input: build_other_input(field, &on_input_event, &mut subscriptions, cx),
                },
                QuestionFieldType::Boolean => QuestionFieldDraft::Boolean(
                    field
                        .default_value
                        .as_deref()
                        .map(str::trim)
                        .and_then(parse_boolean_string),
                ),
                QuestionFieldType::Text
                | QuestionFieldType::Number
                | QuestionFieldType::Integer => {
                    let placeholder = field
                        .other_placeholder
                        .as_deref()
                        .map(SharedString::from)
                        .unwrap_or_else(|| match field.input_type {
                            QuestionFieldType::Text => tr!(cx, "prompt.text_placeholder"),
                            QuestionFieldType::Integer => tr!(cx, "prompt.integer_placeholder"),
                            _ => tr!(cx, "prompt.number_placeholder"),
                        });

                    let default_val = field.default_value.clone().unwrap_or_default();

                    if field.input_type == QuestionFieldType::Text {
                        let input = cx.new(|cx| {
                            let v = TextAreaView::new(cx)
                                .min_lines(2)
                                .max_lines(5)
                                .submit_shortcut(SubmitShortcut::Enter)
                                .placeholder(placeholder);

                            if default_val.is_empty() {
                                v
                            } else {
                                v.value(default_val)
                            }
                        });

                        subscriptions.push(subscribe_question_input(
                            &input,
                            on_input_event.clone(),
                            |_| QuestionInputCallbackEvent::TextChanged,
                            cx,
                        ));

                        QuestionFieldDraft::TextArea(input)
                    } else {
                        let input = cx.new(|cx| {
                            let v = TextInputView::new(cx)
                                .rounded_rect()
                                .placeholder(placeholder);

                            if default_val.is_empty() {
                                v
                            } else {
                                v.value(default_val)
                            }
                        });

                        subscriptions.push(subscribe_question_input(
                            &input,
                            on_input_event.clone(),
                            |_| QuestionInputCallbackEvent::TextChanged,
                            cx,
                        ));

                        QuestionFieldDraft::NumberInput(input)
                    }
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
            prompt_blocks: HashMap::new(),
            prompt_parse_version: 0,
            prompt_parse_scheduled: false,
            prompt_parse_task: None,
            markdown_view_toggles: HashSet::new(),
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn is_prompt_markdown_scheduled(&self) -> bool {
        self.prompt_parse_scheduled
    }

    pub(super) fn begin_prompt_markdown_parse(&mut self) -> u64 {
        self.prompt_parse_version = self.prompt_parse_version.wrapping_add(1);
        self.prompt_parse_scheduled = true;
        self.prompt_parse_task = None;
        self.prompt_parse_version
    }

    pub(super) fn set_prompt_parse_task(&mut self, task: Task<()>) {
        self.prompt_parse_task = Some(task);
    }

    pub(super) fn apply_parsed_prompt_blocks(
        &mut self,
        version: u64,
        blocks: HashMap<String, Vec<MarkdownBlock>>,
    ) -> bool {
        if self.prompt_parse_version != version {
            return false;
        }
        self.prompt_parse_task = None;
        self.prompt_blocks = blocks;
        true
    }

    pub(super) fn invalidate_prompt_markdown(&mut self) {
        self.prompt_parse_version = self.prompt_parse_version.wrapping_add(1);
        self.prompt_parse_scheduled = false;
        self.prompt_parse_task = None;
        self.prompt_blocks.clear();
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
        self.step_index.min(total.saturating_sub(1))
    }

    pub fn set_step_index(&mut self, index: usize, total: usize) {
        self.clear_auto_advance();
        self.step_index = index.min(total.saturating_sub(1));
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
            QuestionFieldDraft::TextArea(input) => input.focus_handle(cx).is_focused(window),
            QuestionFieldDraft::NumberInput(input) => input.focus_handle(cx).is_focused(window),
            other => other
                .other_input()
                .is_some_and(|input| input.focus_handle(cx).is_focused(window)),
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
        self.fields
            .get(field_id)?
            .other_input()
            .map(|input| input.focus_handle(cx))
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

        match (field.input_type, draft) {
            (
                QuestionFieldType::SingleSelect,
                QuestionFieldDraft::SingleSelect { selected, .. },
            ) => {
                let is_other = option_id == OTHER_OPTION_SENTINEL;
                *selected = Some(option_id);
                !is_other
            }
            (
                QuestionFieldType::MultiSelect,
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
            (QuestionFieldType::Boolean, QuestionFieldDraft::Boolean(current)) => {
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
            return QuestionFieldValidation::unanswered(field.required);
        };

        match (field.input_type, draft) {
            (
                QuestionFieldType::SingleSelect,
                QuestionFieldDraft::SingleSelect {
                    selected,
                    other_input,
                },
            ) => match selected.as_deref() {
                None => QuestionFieldValidation::unanswered(field.required),
                Some(OTHER_OPTION_SENTINEL) => {
                    let text = other_input
                        .as_ref()
                        .map(|i| i.read(cx).text().to_string())
                        .unwrap_or_default();
                    validate_text_length(field, text.trim(), cx)
                }
                Some(_) => QuestionFieldValidation::answered_ok(),
            },
            (
                QuestionFieldType::MultiSelect,
                QuestionFieldDraft::MultiSelect {
                    selected,
                    use_other,
                    other_input,
                },
            ) => {
                let has_other = *use_other
                    && other_input
                        .as_ref()
                        .is_some_and(|i| !i.read(cx).text().trim().is_empty());
                let count = selected.len() + usize::from(has_other);

                if count == 0 {
                    QuestionFieldValidation::unanswered(field.required)
                } else if let Some(min_items) = field.min_items
                    && count < min_items as usize
                {
                    QuestionFieldValidation::answered_err(tr!(
                        cx,
                        "prompt.min_items_error",
                        count = min_items
                    ))
                } else if let Some(max_items) = field.max_items
                    && count > max_items as usize
                {
                    QuestionFieldValidation::answered_err(tr!(
                        cx,
                        "prompt.max_items_error",
                        count = max_items
                    ))
                } else {
                    QuestionFieldValidation::answered_ok()
                }
            }
            (QuestionFieldType::Boolean, QuestionFieldDraft::Boolean(val)) => {
                if val.is_some() {
                    QuestionFieldValidation::answered_ok()
                } else {
                    QuestionFieldValidation::unanswered(field.required)
                }
            }
            (QuestionFieldType::Text, QuestionFieldDraft::TextArea(input)) => {
                let raw = input.read(cx).text().to_string();

                if raw.trim().is_empty() {
                    QuestionFieldValidation::unanswered(field.required)
                } else {
                    validate_text_length(field, &raw, cx)
                }
            }
            (
                QuestionFieldType::Integer | QuestionFieldType::Number,
                QuestionFieldDraft::NumberInput(input),
            ) => {
                let raw = input.read(cx).text().to_string();
                let trimmed = raw.trim();

                if trimmed.is_empty() {
                    QuestionFieldValidation::unanswered(field.required)
                } else if !trimmed.parse::<f64>().is_ok_and(f64::is_finite) {
                    QuestionFieldValidation::answered_err(tr!(cx, "prompt.valid_number_error"))
                } else if field.input_type == QuestionFieldType::Integer
                    && trimmed.parse::<i64>().is_err()
                {
                    QuestionFieldValidation::answered_err(tr!(cx, "prompt.whole_number_error"))
                } else {
                    QuestionFieldValidation::answered_ok()
                }
            }
            _ => QuestionFieldValidation::unanswered(false),
        }
    }

    pub fn summarize_validation(
        &self,
        prompt: &QuestionPrompt,
        active_index: usize,
        cx: &App,
    ) -> (QuestionFieldValidation, usize, bool) {
        let mut active = QuestionFieldValidation::unanswered(false);
        let mut answered_count = 0usize;
        let mut all_valid = true;

        for (idx, field) in prompt.questions.iter().enumerate() {
            let v = self.validate_field(field, cx);
            answered_count += usize::from(v.answered);
            all_valid &= v.valid;
            if idx == active_index {
                active = v;
            }
        }

        (active, answered_count, all_valid)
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

            match (field.input_type, draft) {
                (
                    QuestionFieldType::SingleSelect,
                    QuestionFieldDraft::SingleSelect {
                        selected: Some(sel),
                        other_input,
                    },
                ) => {
                    if sel == OTHER_OPTION_SENTINEL {
                        if let Some(text) = trimmed_other_text(other_input, cx) {
                            let target_id =
                                field.other_field_id.as_ref().unwrap_or(&field.id).clone();
                            answers.insert(target_id, Value::String(text));
                        }
                    } else {
                        answers.insert(field.id.clone(), Value::String(sel.clone()));
                    }
                }
                (
                    QuestionFieldType::MultiSelect,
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

                    if *use_other && let Some(text) = trimmed_other_text(other_input, cx) {
                        if let Some(other_id) = &field.other_field_id {
                            answers.insert(other_id.clone(), Value::String(text));
                            separate_other_written = true;
                        } else {
                            values.push(Value::String(text));
                        }
                    }

                    if !values.is_empty() || (field.required && !separate_other_written) {
                        answers.insert(field.id.clone(), Value::Array(values));
                    }
                }
                (QuestionFieldType::Boolean, QuestionFieldDraft::Boolean(Some(val))) => {
                    answers.insert(field.id.clone(), Value::Bool(*val));
                }
                (QuestionFieldType::Text, QuestionFieldDraft::TextArea(input)) => {
                    let text = input.read(cx).text().trim().to_string();
                    if !text.is_empty() || field.required {
                        answers.insert(field.id.clone(), Value::String(text));
                    }
                }
                (QuestionFieldType::Integer, QuestionFieldDraft::NumberInput(input)) => {
                    if let Ok(parsed) = input.read(cx).text().trim().parse::<i64>() {
                        answers.insert(field.id.clone(), Value::Number(Number::from(parsed)));
                    }
                }
                (QuestionFieldType::Number, QuestionFieldDraft::NumberInput(input)) => {
                    if let Ok(parsed) = input.read(cx).text().trim().parse::<f64>()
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

fn trimmed_other_text(input: &Option<Entity<TextInputView>>, cx: &App) -> Option<String> {
    input
        .as_ref()
        .map(|i| i.read(cx).text().trim().to_string())
        .filter(|s| !s.is_empty())
}

fn validate_text_length(field: &QuestionField, text: &str, cx: &App) -> QuestionFieldValidation {
    if text.is_empty() {
        return QuestionFieldValidation::unanswered(field.required);
    }
    if let Some(min_len) = field.min_length
        && text.chars().count() < min_len as usize
    {
        return QuestionFieldValidation::answered_err(tr!(
            cx,
            "prompt.min_length_error",
            count = min_len
        ));
    }

    QuestionFieldValidation::answered_ok()
}

fn subscribe_question_input<V, I, F, C>(
    input: &Entity<I>,
    on_input_event: F,
    map_changed: C,
    cx: &mut Context<V>,
) -> Subscription
where
    V: 'static,
    I: EventEmitter<TextInputEvent> + 'static,
    F: Fn(&mut V, QuestionInputCallbackEvent, &mut Context<V>) + 'static,
    C: Fn(&SharedString) -> QuestionInputCallbackEvent + 'static,
{
    cx.subscribe(input, move |this, _, event: &TextInputEvent, cx| {
        let mapped = match event {
            TextInputEvent::Changed(text) => map_changed(text),
            TextInputEvent::Submit(_) => QuestionInputCallbackEvent::Submit,
            TextInputEvent::Escape => QuestionInputCallbackEvent::Escape,
        };

        on_input_event(this, mapped, cx);
    })
}

fn build_other_input<V, F>(
    field: &QuestionField,
    on_input_event: &F,
    subscriptions: &mut Vec<Subscription>,
    cx: &mut Context<V>,
) -> Option<Entity<TextInputView>>
where
    V: 'static,
    F: Fn(&mut V, QuestionInputCallbackEvent, &mut Context<V>) + Clone + 'static,
{
    if !field.allow_other {
        return None;
    }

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

    subscriptions.push(subscribe_question_input(
        &input,
        on_input_event.clone(),
        move |text| QuestionInputCallbackEvent::OtherChanged {
            field_id: field_id.clone(),
            text: text.clone(),
        },
        cx,
    ));

    Some(input)
}

/// Resolves display choices for a `QuestionField`, synthesizing Yes/No options for `Boolean` fields.
pub fn effective_choice_options(field: &QuestionField, cx: &App) -> Vec<QuestionOption> {
    match field.input_type {
        QuestionFieldType::SingleSelect | QuestionFieldType::MultiSelect => field.options.clone(),
        QuestionFieldType::Boolean if !field.options.is_empty() => field.options.clone(),
        QuestionFieldType::Boolean => [("true", "prompt.yes"), ("false", "prompt.no")]
            .into_iter()
            .map(|(id, key)| QuestionOption {
                id: id.to_string(),
                label: if key == "prompt.yes" {
                    tr!(cx, "prompt.yes").to_string()
                } else {
                    tr!(cx, "prompt.no").to_string()
                },
                description: None,
                recommended: None,
            })
            .collect(),
        QuestionFieldType::Text | QuestionFieldType::Number | QuestionFieldType::Integer => {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use gpui::{
        EntityInputHandler, IntoElement, Modifiers, Render, TestAppContext, VisualTestContext,
        WindowAppearance, div, point, px,
    };
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::chat::{QuestionPromptDeliveryMode, QuestionPromptSource};

    use super::*;
    use crate::image_cache::{
        ImageLoadTier, dispatch_image_requests, image_cache_stats, peek_image_dimensions,
        peek_or_queue_image,
    };
    use crate::{
        ImageSourceRef, LoadedImageBytes, PromptCardsPanel, PromptCardsPanelStyle,
        clear_image_cache, clear_mermaid_cache,
    };

    struct QuestionTestHost {
        draft: QuestionDraftState,
        events: Vec<QuestionInputCallbackEvent>,
    }

    impl Render for QuestionTestHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    fn init_env(cx: &mut TestAppContext) {
        cx.update(|cx| {
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::init(cx, ResolvedLocale::En);
        });
    }

    fn choice_field(id: &str, ty: QuestionFieldType) -> QuestionField {
        QuestionField {
            id: id.into(),
            header: None,
            prompt: "Pick".into(),
            input_type: ty,
            options: [("a", "A"), ("b", "B")]
                .into_iter()
                .map(|(oid, label)| QuestionOption {
                    id: oid.into(),
                    label: label.into(),
                    description: None,
                    recommended: None,
                })
                .collect(),
            required: true,
            allow_other: true,
            other_placeholder: None,
            other_field_id: None,
            default_value: None,
            min_items: (ty == QuestionFieldType::MultiSelect).then_some(2),
            max_items: (ty == QuestionFieldType::MultiSelect).then_some(2),
            min_length: (ty == QuestionFieldType::SingleSelect).then_some(3),
        }
    }

    fn question_with_markdown(markdown: &str) -> QuestionPrompt {
        let mut field = choice_field("f", QuestionFieldType::SingleSelect);
        field.prompt = markdown.into();

        QuestionPrompt {
            question_request_id: "q".into(),
            source: QuestionPromptSource::ElicitationForm,
            delivery_mode: QuestionPromptDeliveryMode::Blocking,
            source_message_id: None,
            tool_call_id: None,
            message: None,
            questions: vec![field],
            subagent_id: None,
            subagent_label: None,
        }
    }

    fn mount_composer_panel(
        cx: &mut TestAppContext,
        questions: Vec<QuestionPrompt>,
    ) -> (Entity<PromptCardsPanel>, &mut VisualTestContext) {
        let (panel, visual) = cx.add_window_view(move |_, cx| {
            let mut panel = PromptCardsPanel::new(PromptCardsPanelStyle::Composer, cx);
            panel.sync(Vec::new(), questions, Vec::new(), cx);
            panel
        });
        visual.run_until_parked();

        (panel, visual)
    }

    fn click_debug_center(visual: &mut VisualTestContext, selector: &'static str) {
        let bounds = visual.debug_bounds(selector).unwrap();
        visual.simulate_click(bounds.center(), Modifiers::none());
        visual.run_until_parked();
    }

    fn advance_secs(visual: &mut VisualTestContext, secs: u64) {
        visual
            .background_executor
            .advance_clock(Duration::from_secs(secs));
        visual.run_until_parked();
    }

    fn assert_bounds_presence(visual: &mut VisualTestContext, checks: &[(&'static str, bool)]) {
        for &(selector, present) in checks {
            assert_eq!(
                visual.debug_bounds(selector).is_some(),
                present,
                "{selector}"
            );
        }
    }

    #[gpui::test]
    fn returning_to_optional_batch_hides_countdown_during_new_grace_period(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);
        let optional = QuestionPrompt {
            delivery_mode: QuestionPromptDeliveryMode::Optional,
            ..question_with_markdown("Optional")
        };

        let asynchronous = QuestionPrompt {
            question_request_id: "async".into(),
            source: QuestionPromptSource::AsyncMessage,
            delivery_mode: QuestionPromptDeliveryMode::Async,
            source_message_id: Some("message".into()),
            ..question_with_markdown("Async")
        };

        let (_panel, visual) = mount_composer_panel(cx, vec![optional, asynchronous]);

        for _ in 0..25 {
            advance_secs(visual, 1);
        }

        assert!(visual.debug_bounds("question-optional-countdown").is_some());

        for (from_right, checks) in [
            (true, &[("question-async-badge", true)][..]),
            (
                false,
                &[
                    ("question-optional-badge", true),
                    ("question-optional-countdown", false),
                ][..],
            ),
        ] {
            let sw = visual.debug_bounds("question-batch-switcher").unwrap();

            let x = if from_right {
                sw.origin.x + sw.size.width - px(10.0)
            } else {
                sw.origin.x + px(10.0)
            };

            visual.simulate_click(point(x, sw.center().y), Modifiers::none());
            visual.run_until_parked();
            assert_bounds_presence(visual, checks);
        }

        for (secs, visible) in [(9, false), (1, true)] {
            advance_secs(visual, secs);
            assert_eq!(
                visual.debug_bounds("question-optional-countdown").is_some(),
                visible
            );
        }
    }

    #[gpui::test]
    fn question_loads_external_image_only_after_consent(cx: &mut TestAppContext) {
        init_env(cx);
        cx.update(clear_image_cache);

        let svg_loader = Arc::new(|_: &ImageSourceRef| {
            Ok(LoadedImageBytes {
                bytes: br#"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="8"><rect width="12" height="8"/></svg>"#.to_vec(),
                media_type: Some("image/svg+xml".into()),
                reveal_path: None,
                file_stamp: None,
            })
        });

        let source = ImageSourceRef::RemoteUrl {
            url: "https://example.invalid/diagram.svg".into(),
        };
        let cached_local = ImageSourceRef::LocalFile {
            path: "/private/cached.png".into(),
        };
        let prompt = question_with_markdown(
            "![Diagram](https://example.invalid/diagram.svg)\n\n![Local](/private/local.png)\n\n![Cached](/private/cached.png)",
        );

        let (panel, visual) = cx.add_window_view({
            let loader = Arc::clone(&svg_loader);

            move |_, cx| {
                let mut panel = PromptCardsPanel::new(PromptCardsPanelStyle::Composer, cx);
                panel.set_image_loader(loader);
                panel.sync(Vec::new(), vec![prompt], Vec::new(), cx);
                panel
            }
        });

        panel.update(visual, |_, cx| {
            let mut requests = Vec::new();
            let _ = peek_or_queue_image(&cached_local, ImageLoadTier::Inline, 0, &mut requests);
            dispatch_image_requests(requests, Some(svg_loader), cx.weak_entity(), cx);
        });

        visual.run_until_parked();

        assert!(peek_image_dimensions(&cached_local).is_some());
        assert_eq!(
            (image_cache_stats().entries, image_cache_stats().in_flight),
            (1, 0)
        );

        assert_bounds_presence(
            visual,
            &[
                ("question-md-q-f-md-img-1-inline-img-0", false),
                ("question-md-q-f-md-img-2-inline-img-0", false),
            ],
        );

        click_debug_center(visual, "question-md-q-f-ext-img-load-0");

        assert!(peek_image_dimensions(&source).is_some());

        assert_bounds_presence(
            visual,
            &[
                ("question-md-q-f-md-img-0-inline-img-0", true),
                ("question-md-q-f-md-img-1-inline-img-0", false),
                ("question-md-q-f-md-img-2-inline-img-0", false),
            ],
        );

        assert_eq!(
            (image_cache_stats().entries, image_cache_stats().in_flight),
            (2, 0)
        );
    }

    #[gpui::test]
    fn question_renders_uncached_mermaid_and_switches_to_source_and_back(cx: &mut TestAppContext) {
        init_env(cx);
        cx.update(clear_mermaid_cache);

        let prompt = question_with_markdown("~~~mermaid\nflowchart LR\nA-->B\n~~~");
        let (_panel, visual) = mount_composer_panel(cx, vec![prompt]);
        assert_bounds_presence(visual, &[("question-md-q-f-mermaid-img-0", true)]);

        click_debug_center(visual, "question-md-q-f-mermaid-code-tab-0");

        assert_bounds_presence(
            visual,
            &[
                ("question-md-q-f-mermaid-img-0", false),
                ("question-md-q-f-code-0-mermaid-code-scroll", true),
            ],
        );

        click_debug_center(visual, "question-md-q-f-mermaid-diagram-tab-0");
        assert_bounds_presence(visual, &[("question-md-q-f-mermaid-img-0", true)]);
    }

    #[gpui::test]
    fn single_and_multi_select_share_other_input_subscription_and_validation(
        cx: &mut TestAppContext,
    ) {
        init_env(cx);

        let prompt = QuestionPrompt {
            question_request_id: "q-1".into(),
            questions: vec![
                choice_field("single", QuestionFieldType::SingleSelect),
                choice_field("multi", QuestionFieldType::MultiSelect),
            ],
            ..question_with_markdown("")
        };

        let (host, visual_cx) = cx.add_window_view({
            let prompt = prompt.clone();

            move |_, cx| QuestionTestHost {
                draft: QuestionDraftState::new(
                    &prompt,
                    |this: &mut QuestionTestHost, event, _| {
                        if let QuestionInputCallbackEvent::OtherChanged { field_id, text } = &event
                        {
                            this.draft.on_other_text_changed(field_id, text.as_ref());
                        }
                        this.events.push(event);
                    },
                    cx,
                ),
                events: Vec::new(),
            }
        });

        let (single_other, multi_other) = host.read_with(visual_cx, |h, _| {
            (
                h.draft.fields["single"].other_input().unwrap().clone(),
                h.draft.fields["multi"].other_input().unwrap().clone(),
            )
        });

        let type_into =
            |visual: &mut VisualTestContext, input: &Entity<TextInputView>, text: &str| {
                visual.update(|window, cx| {
                    input.update(cx, |v, cx| {
                        EntityInputHandler::replace_text_in_range(v, None, text, window, cx);
                    });
                });
            };

        type_into(visual_cx, &single_other, "ab");
        type_into(visual_cx, &multi_other, "custom");
        visual_cx.run_until_parked();

        host.read_with(visual_cx, |h, cx| {
            assert!(!h.draft.validate_field(&prompt.questions[0], cx).valid);
            assert!(!h.draft.validate_field(&prompt.questions[1], cx).valid);

            for (expected_id, expected_text) in [("single", "ab"), ("multi", "custom")] {
                assert!(h.events.iter().any(|e| matches!(
                    e,
                    QuestionInputCallbackEvent::OtherChanged { field_id, text }
                        if field_id == expected_id && text == expected_text
                )));
            }
        });

        type_into(visual_cx, &single_other, "c");

        host.update(visual_cx, |h, _| {
            h.draft.pick_choice(&prompt.questions[1], "a".into(), 0);
        });
        visual_cx.run_until_parked();

        host.read_with(visual_cx, |h, cx| {
            assert!(h.draft.validate_field(&prompt.questions[0], cx).valid);
            assert!(h.draft.validate_field(&prompt.questions[1], cx).valid);
            let answers = h.draft.build_answers(&prompt, cx);
            assert_eq!(answers.get("single"), Some(&Value::String("abc".into())));
            assert_eq!(
                answers.get("multi"),
                Some(&Value::Array(vec![
                    Value::String("a".into()),
                    Value::String("custom".into()),
                ]))
            );
        });

        visual_cx.update(|_, cx| {
            single_other.update(cx, |_, cx| cx.emit(TextInputEvent::Submit("abc".into())));
            multi_other.update(cx, |_, cx| cx.emit(TextInputEvent::Escape));
        });
        visual_cx.run_until_parked();

        host.read_with(visual_cx, |h, _| {
            assert!(matches!(
                h.events[h.events.len() - 2],
                QuestionInputCallbackEvent::Submit
            ));
            assert!(matches!(
                h.events[h.events.len() - 1],
                QuestionInputCallbackEvent::Escape
            ));
        });
    }

    #[gpui::test]
    fn question_drafts_are_created_lazily_and_markdown_parses_off_thread(cx: &mut TestAppContext) {
        init_env(cx);
        let mk = |id: &str, text: &str| QuestionPrompt {
            question_request_id: id.into(),
            ..question_with_markdown(text)
        };

        let (q1, q2, q3) = (
            mk("q-1", "**First** question"),
            mk("q-2", "**Second** question"),
            mk("q-3", "**Third** question"),
        );

        let (panel, visual) = cx.add_window_view({
            let (q1, q2, q3) = (q1.clone(), q2.clone(), q3.clone());

            move |_, cx| {
                let mut panel = PromptCardsPanel::new(PromptCardsPanelStyle::Composer, cx);
                panel.sync(Vec::new(), vec![q1, q2, q3], Vec::new(), cx);
                assert_eq!(panel.question_draft_count(), 1);
                assert!(panel.has_question_draft("q-1"));
                assert!(!panel.has_question_draft("q-2"));
                assert!(!panel.has_question_draft("q-3"));
                assert!(!panel.has_parsed_prompt_blocks("q-1", "f"));
                assert!(panel.has_pending_auto_focus());

                panel
            }
        });
        visual.run_until_parked();

        panel.read_with(visual, |p, _| {
            assert_eq!(p.question_draft_count(), 1);
            assert!(p.has_parsed_prompt_blocks("q-1", "f"));
            assert!(!p.has_question_draft("q-2"));
            assert!(!p.has_question_draft("q-3"));
        });

        panel.update(visual, |p, cx| {
            p.activate_question("q-2", cx);
            assert_eq!(p.question_draft_count(), 2);
            assert!(p.has_question_draft("q-1") && p.has_question_draft("q-2"));
            assert!(!p.has_parsed_prompt_blocks("q-2", "f"));
        });

        visual.run_until_parked();

        panel.read_with(visual, |p, _| {
            assert!(p.has_parsed_prompt_blocks("q-2", "f"));
            assert!(!p.has_question_draft("q-3"));
        });

        panel.update(visual, |p, cx| {
            p.sync(Vec::new(), vec![q3.clone()], Vec::new(), cx);
            assert_eq!(p.question_draft_count(), 1);
            assert!(p.has_question_draft("q-3"));
            assert!(!p.has_question_draft("q-1") && !p.has_question_draft("q-2"));
            assert!(!p.has_pending_auto_focus());
        });

        visual.run_until_parked();

        panel.read_with(visual, |p, _| {
            assert!(p.has_parsed_prompt_blocks("q-3", "f"));
        });
    }
}
