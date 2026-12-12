//! Independent GPUI sub-view that owns interactive `PermissionPrompt`, `QuestionPrompt`, and
//! `UrlPrompt` state (draft inputs, auto-advance timers, collapsible disclosure, and submission
//! tracking) for both `ComposerView` and `SubagentSheet`.

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, Context, EventEmitter, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Window, div, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    PermissionDecision, PermissionPrompt, QuestionDecision, QuestionPrompt, UrlDecision, UrlPrompt,
};
use nmd_protocol::id::SubagentId;
use nmd_ui::{ActiveTheme, AnimatedDisclosureSet, Theme};

use super::permission::render_permission_card;
use super::question_card::{QuestionCardHandlers, QuestionDisclosureState, render_question_card};
use super::question_state::{
    QuestionDraftState, QuestionInputCallbackEvent, effective_choice_options,
};
use super::url_card::{is_safe_http_url, render_url_card};
use super::{OTHER_OPTION_SENTINEL, PlanHeightChangeFn, PromptSubagentContext};

const COMPOSER_QUESTION_DISCLOSURE_KEY: &str = "composer-question";
const SUBAGENT_QUESTION_DISCLOSURE_KEY: &str = "subagent-sheet-question";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptCardsPanelStyle {
    /// Rendered above `ComposerView`: shows subagent pills, auto-advances single-choice questions,
    /// tracks disclosure body height, and supports auto-focus on arrival.
    Composer,
    /// Rendered at the bottom of `SubagentSheet`: hides subagent pills and wraps cards in a
    /// bordered scroll tray.
    SubagentSheet,
}

#[derive(Clone, Debug)]
pub enum PromptCardsPanelEvent {
    RespondPermission {
        request_id: String,
        decision: PermissionDecision,
    },
    RespondQuestion {
        request_id: String,
        decision: QuestionDecision,
    },
    RespondUrl {
        request_id: String,
        decision: UrlDecision,
    },
    InvalidUrl {
        title: SharedString,
        detail: SharedString,
    },
    OpenSubagent(SubagentId),
    CopyCode(SharedString),
    HeightChanged,
}

enum QuestionFocusRequest {
    Auto,
    Explicit,
    OtherInput(String),
}

pub struct PromptCardsPanel {
    style: PromptCardsPanelStyle,
    pending_permissions: Vec<PermissionPrompt>,
    pending_questions: Vec<QuestionPrompt>,
    pending_url_elicitations: Vec<UrlPrompt>,
    submitting_permissions: HashSet<String>,
    submitting_urls: HashSet<String>,
    question_draft: Option<QuestionDraftState>,
    question_disclosure: AnimatedDisclosureSet,
    question_body_height_px: Option<f32>,
    pending_question_focus: Option<QuestionFocusRequest>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PromptCardsPanelEvent> for PromptCardsPanel {}

impl PromptCardsPanel {
    pub fn new(style: PromptCardsPanelStyle, cx: &mut Context<Self>) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        let question_disclosure = match style {
            PromptCardsPanelStyle::Composer => AnimatedDisclosureSet::default_open(),
            PromptCardsPanelStyle::SubagentSheet => AnimatedDisclosureSet::new(),
        };

        Self {
            style,
            pending_permissions: Vec::new(),
            pending_questions: Vec::new(),
            pending_url_elicitations: Vec::new(),
            submitting_permissions: HashSet::new(),
            submitting_urls: HashSet::new(),
            question_draft: None,
            question_disclosure,
            question_body_height_px: None,
            pending_question_focus: None,
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    fn disclosure_key(&self) -> &'static str {
        match self.style {
            PromptCardsPanelStyle::Composer => COMPOSER_QUESTION_DISCLOSURE_KEY,
            PromptCardsPanelStyle::SubagentSheet => SUBAGENT_QUESTION_DISCLOSURE_KEY,
        }
    }

    pub fn sync(
        &mut self,
        permissions: Vec<PermissionPrompt>,
        questions: Vec<QuestionPrompt>,
        urls: Vec<UrlPrompt>,
        cx: &mut Context<Self>,
    ) {
        if self.pending_permissions == permissions
            && self.pending_questions == questions
            && self.pending_url_elicitations == urls
        {
            return;
        }

        self.submitting_permissions.retain(|id| {
            permissions
                .iter()
                .any(|prompt| &prompt.permission_request_id == id)
        });

        self.submitting_urls.retain(|id| {
            urls.iter()
                .any(|prompt| &prompt.elicitation_request_id == id)
        });

        self.pending_permissions = permissions;
        self.pending_questions = questions;
        self.pending_url_elicitations = urls;

        self.sync_question_draft(cx);

        cx.notify();
    }

    pub fn is_empty(&self) -> bool {
        self.pending_permissions.is_empty()
            && self.pending_questions.is_empty()
            && self.pending_url_elicitations.is_empty()
    }

    pub fn question_collapsed(&self) -> bool {
        self.question_draft
            .as_ref()
            .is_some_and(QuestionDraftState::is_collapsed)
    }

    pub fn question_body_height_px(&self) -> Option<f32> {
        self.question_body_height_px
    }

    pub fn submitting_permissions(&self) -> &HashSet<String> {
        &self.submitting_permissions
    }

    pub fn submit_permission(
        &mut self,
        request_id: String,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        if !self.submitting_permissions.insert(request_id.clone()) {
            return;
        }

        cx.emit(PromptCardsPanelEvent::RespondPermission {
            request_id,
            decision,
        });

        cx.notify();
    }

    pub fn clear_permission_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if self.submitting_permissions.remove(request_id) {
            cx.notify();
        }
    }

    pub fn clear_question_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if let Some(draft) = self.question_draft.as_mut()
            && draft.request_id() == request_id
            && draft.is_submitting()
        {
            draft.set_submitting(false);

            cx.notify();
        }
    }

    pub fn clear_url_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if self.submitting_urls.remove(request_id) {
            cx.notify();
        }
    }

    /// Applies any pending focus request onto the active `QuestionPrompt` card (used by
    /// `ComposerView` during render so auto-focus respects composer input state).
    pub fn apply_pending_focus(
        &mut self,
        host_input_empty: bool,
        host_input_focus: Option<&FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(focus_request) = self.pending_question_focus.take() else {
            return;
        };

        let Some(prompt) = self.pending_questions.first() else {
            return;
        };

        let Some(draft) = &self.question_draft else {
            return;
        };

        if draft.is_collapsed() {
            return;
        }

        let target_handle = match focus_request {
            QuestionFocusRequest::Explicit => Some(draft.active_focus_handle(prompt, cx)),
            QuestionFocusRequest::OtherInput(field_id) => {
                draft.other_input_focus_handle(&field_id, cx)
            }
            QuestionFocusRequest::Auto => {
                let host_focused = host_input_focus.is_some_and(|handle| handle.is_focused(window));

                let should_auto = host_input_empty
                    && (host_focused
                        || window.focused(cx).is_none()
                        || draft.focus_handle().contains_focused(window, cx));

                should_auto.then(|| draft.active_focus_handle(prompt, cx))
            }
        };

        if let Some(handle) = target_handle {
            window.focus(&handle, cx);
        }
    }

    /// Handles window-level shortcuts (`1-9`, `Enter`, `Esc`) for the expanded `QuestionCard`
    /// whenever focus is outside editable text inputs.
    pub fn handle_question_key_down(
        &mut self,
        event: &KeyDownEvent,
        host_input_focused: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if event.is_held {
            return false;
        }

        let mods = &event.keystroke.modifiers;

        if mods.control || mods.alt || mods.platform || mods.function || mods.shift {
            return false;
        }

        let Some(prompt) = self.pending_questions.first().cloned() else {
            return false;
        };

        let Some(draft) = self.question_draft.as_ref() else {
            return false;
        };

        if draft.is_collapsed() || draft.is_submitting() {
            return false;
        }

        if host_input_focused || draft.is_any_input_focused(window, cx) {
            return false;
        }

        let total = prompt.questions.len();
        let step = draft.safe_step_index(total);

        let Some(active_field) = prompt.questions.get(step) else {
            return false;
        };

        match event.keystroke.key.as_str() {
            "escape" => {
                self.set_question_collapsed(true, cx);

                true
            }
            "enter" => {
                if draft.validate_field(active_field, cx).valid {
                    self.confirm_question_step(cx);

                    true
                } else {
                    false
                }
            }
            key if key.len() == 1 => {
                let Some(digit) = key.chars().next().and_then(|ch| ch.to_digit(10)) else {
                    return false;
                };

                if !(1..=9).contains(&digit) {
                    return false;
                }

                let idx = (digit - 1) as usize;
                let options = effective_choice_options(active_field, cx);

                if let Some(option) = options.get(idx) {
                    self.pick_question_choice(&active_field.id, option.id.clone(), idx, cx);

                    true
                } else if active_field.allow_other && idx == options.len() {
                    self.pick_question_choice(
                        &active_field.id,
                        OTHER_OPTION_SENTINEL.to_string(),
                        idx,
                        cx,
                    );

                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn sync_question_draft(&mut self, cx: &mut Context<Self>) {
        match self.pending_questions.first() {
            Some(prompt) => {
                let needs_init = self
                    .question_draft
                    .as_ref()
                    .is_none_or(|draft| draft.request_id() != prompt.question_request_id);

                if needs_init {
                    self.question_draft = Some(QuestionDraftState::new(
                        prompt,
                        Self::handle_question_input_event,
                        cx,
                    ));

                    match self.style {
                        PromptCardsPanelStyle::Composer => {
                            self.question_disclosure.clear();

                            self.question_body_height_px = None;
                            self.pending_question_focus = Some(QuestionFocusRequest::Auto);
                        }
                        PromptCardsPanelStyle::SubagentSheet => {
                            self.question_disclosure
                                .open_immediately(SharedString::from(self.disclosure_key()));
                        }
                    }
                }
            }
            None => {
                self.question_draft = None;

                self.question_disclosure.clear();

                self.question_body_height_px = None;
                self.pending_question_focus = None;
            }
        }
    }

    fn handle_question_input_event(
        &mut self,
        event: QuestionInputCallbackEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            QuestionInputCallbackEvent::OtherChanged { field_id, text } => {
                if let Some(draft) = self.question_draft.as_mut() {
                    draft.on_other_text_changed(&field_id, text.as_ref());
                }

                cx.notify();
            }
            QuestionInputCallbackEvent::TextChanged => {
                if let Some(draft) = self.question_draft.as_mut() {
                    draft.clear_auto_advance();
                }

                cx.notify();
            }
            QuestionInputCallbackEvent::Submit => {
                self.confirm_question_step(cx);
            }
            QuestionInputCallbackEvent::Escape => {
                self.set_question_collapsed(true, cx);
            }
        }
    }

    fn pick_question_choice(
        &mut self,
        field_id: &str,
        option_id: String,
        option_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.pending_questions.first().cloned() else {
            return;
        };

        let Some(field) = prompt
            .questions
            .iter()
            .find(|entry| entry.id == field_id)
            .cloned()
        else {
            return;
        };

        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };

        if draft.is_submitting() {
            return;
        }

        let is_other = option_id == OTHER_OPTION_SENTINEL;
        let should_auto_advance = draft.pick_choice(&field, option_id, option_index);

        if self.style == PromptCardsPanelStyle::Composer {
            if should_auto_advance {
                let total = prompt.questions.len();

                let delay_ms = if total <= 1 { 140 } else { 180 };

                let expected_req_id = prompt.question_request_id.clone();
                let expected_step = draft.safe_step_index(total);

                let task = cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(delay_ms))
                        .await;

                    let _ = this.update(cx, |this, cx| {
                        this.complete_question_auto_advance(&expected_req_id, expected_step, cx);
                    });
                });

                draft.set_auto_advance_task(task);
            }

            if is_other {
                self.pending_question_focus = Some(QuestionFocusRequest::OtherInput(field.id));
            } else {
                self.pending_question_focus = Some(QuestionFocusRequest::Explicit);
            }
        }

        cx.notify();
    }

    fn complete_question_auto_advance(
        &mut self,
        expected_req_id: &str,
        expected_step: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.pending_questions.first() else {
            return;
        };

        if prompt.question_request_id != expected_req_id {
            return;
        }

        let total = prompt.questions.len();

        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };

        if draft.is_collapsed()
            || draft.is_submitting()
            || draft.safe_step_index(total) != expected_step
        {
            return;
        }

        draft.clear_auto_advance();

        if expected_step + 1 < total {
            draft.set_step_index(expected_step + 1, total);

            self.pending_question_focus = Some(QuestionFocusRequest::Explicit);

            cx.emit(PromptCardsPanelEvent::HeightChanged);
            cx.notify();
        } else {
            self.submit_or_jump_invalid_question(cx);
        }
    }

    fn confirm_question_step(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.pending_questions.first().cloned() else {
            return;
        };

        let total = prompt.questions.len();

        let (step, submitting, step_valid) = {
            let Some(draft) = self.question_draft.as_ref() else {
                return;
            };

            let step = draft.safe_step_index(total);

            let Some(field) = prompt.questions.get(step) else {
                return;
            };

            (
                step,
                draft.is_submitting(),
                draft.validate_field(field, cx).valid,
            )
        };

        if submitting {
            return;
        }

        if let Some(draft) = self.question_draft.as_mut() {
            draft.clear_auto_advance();
        }

        if self.style == PromptCardsPanelStyle::Composer && !step_valid {
            cx.notify();

            return;
        }

        if step + 1 < total {
            if let Some(draft) = self.question_draft.as_mut() {
                draft.set_step_index(step + 1, total);
            }

            if self.style == PromptCardsPanelStyle::Composer {
                self.pending_question_focus = Some(QuestionFocusRequest::Explicit);

                cx.emit(PromptCardsPanelEvent::HeightChanged);
            }

            cx.notify();
        } else {
            self.submit_or_jump_invalid_question(cx);
        }
    }

    fn submit_or_jump_invalid_question(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.pending_questions.first().cloned() else {
            return;
        };

        let first_invalid = {
            let Some(draft) = self.question_draft.as_ref() else {
                return;
            };

            if draft.is_submitting() {
                return;
            }

            draft.find_first_invalid_index(&prompt, cx)
        };

        if let Some(invalid_idx) = first_invalid {
            if let Some(draft) = self.question_draft.as_mut() {
                draft.set_step_index(invalid_idx, prompt.questions.len());
            }

            if self.style == PromptCardsPanelStyle::Composer {
                self.pending_question_focus = Some(QuestionFocusRequest::Explicit);

                cx.emit(PromptCardsPanelEvent::HeightChanged);
            }

            cx.notify();

            return;
        }

        let answers = {
            let Some(draft) = self.question_draft.as_ref() else {
                return;
            };

            draft.build_answers(&prompt, cx)
        };

        if let Some(draft) = self.question_draft.as_mut() {
            draft.set_submitting(true);
        }

        cx.emit(PromptCardsPanelEvent::RespondQuestion {
            request_id: prompt.question_request_id,
            decision: QuestionDecision::Accepted { answers },
        });

        cx.notify();
    }

    fn cancel_question_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.pending_questions.first() else {
            return;
        };

        let request_id = prompt.question_request_id.clone();

        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };

        if draft.is_submitting() {
            return;
        }

        draft.set_submitting(true);

        cx.emit(PromptCardsPanelEvent::RespondQuestion {
            request_id,
            decision: QuestionDecision::Cancelled,
        });

        cx.notify();
    }

    fn set_question_step(&mut self, next_step: usize, cx: &mut Context<Self>) {
        let Some(prompt) = self.pending_questions.first() else {
            return;
        };

        let total = prompt.questions.len();

        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };

        if draft.is_submitting() {
            return;
        }

        draft.set_step_index(next_step, total);

        if self.style == PromptCardsPanelStyle::Composer {
            self.pending_question_focus = Some(QuestionFocusRequest::Explicit);

            cx.emit(PromptCardsPanelEvent::HeightChanged);
        }

        cx.notify();
    }

    fn set_question_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };

        if draft.is_collapsed() == collapsed {
            return;
        }

        draft.set_collapsed(collapsed);

        let key = SharedString::from(self.disclosure_key());
        let track_height = self.style == PromptCardsPanelStyle::Composer;

        self.question_disclosure.set_open(
            key.clone(),
            !collapsed,
            |this| &mut this.question_disclosure,
            |this, _key, cx| {
                if this.style == PromptCardsPanelStyle::Composer {
                    this.question_body_height_px = Some(0.0);

                    cx.emit(PromptCardsPanelEvent::HeightChanged);
                } else {
                    cx.notify();
                }
            },
            cx,
        );

        if track_height {
            if !self.question_disclosure.is_mounted(&key) {
                self.question_body_height_px = Some(0.0);
            }

            if !collapsed {
                self.pending_question_focus = Some(QuestionFocusRequest::Explicit);
            }

            cx.emit(PromptCardsPanelEvent::HeightChanged);
        }

        cx.notify();
    }

    fn update_question_body_height(&mut self, height: Pixels, cx: &mut Context<Self>) {
        let next = f32::from(height).max(0.0);

        if self
            .question_body_height_px
            .is_none_or(|prev| (prev - next).abs() > 0.5)
        {
            self.question_body_height_px = Some(next);

            cx.emit(PromptCardsPanelEvent::HeightChanged);
        }
    }

    fn submit_url(&mut self, request_id: String, decision: UrlDecision, cx: &mut Context<Self>) {
        if self.submitting_urls.contains(&request_id) {
            return;
        }

        if decision == UrlDecision::Accepted {
            let Some(prompt) = self
                .pending_url_elicitations
                .iter()
                .find(|entry| entry.elicitation_request_id == request_id)
                .cloned()
            else {
                return;
            };

            if !is_safe_http_url(&prompt.url) {
                if self.style == PromptCardsPanelStyle::Composer {
                    cx.emit(PromptCardsPanelEvent::InvalidUrl {
                        title: tr!(cx, "prompt.unable_to_open_link"),
                        detail: SharedString::from(prompt.url),
                    });
                }

                return;
            }

            cx.open_url(&prompt.url);
        }

        self.submitting_urls.insert(request_id.clone());

        cx.emit(PromptCardsPanelEvent::RespondUrl {
            request_id,
            decision,
        });

        cx.notify();
    }

    fn build_cards(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let mut cards = Vec::new();

        let entity = cx.entity().clone();
        let track_height = self.style == PromptCardsPanelStyle::Composer;

        let subagent_ctx = match self.style {
            PromptCardsPanelStyle::Composer => {
                let entity_open = entity.clone();

                PromptSubagentContext {
                    hide_pill: false,
                    on_open_subagent: Some(Rc::new(move |subagent_id, _window, cx| {
                        entity_open.update(cx, |_this, cx| {
                            cx.emit(PromptCardsPanelEvent::OpenSubagent(subagent_id));
                        });
                    })),
                }
            }
            PromptCardsPanelStyle::SubagentSheet => PromptSubagentContext {
                hide_pill: true,
                on_open_subagent: None,
            },
        };

        for prompt in &self.pending_permissions {
            let entity = entity.clone();

            let submitting = self
                .submitting_permissions
                .contains(&prompt.permission_request_id);

            cards.push(render_permission_card(
                prompt,
                submitting,
                Rc::new(move |request_id, decision, _window, cx| {
                    entity.update(cx, |this, cx| {
                        this.submit_permission(request_id, decision, cx);
                    });
                }),
                &subagent_ctx,
                cx,
            ));
        }

        if let Some(prompt) = self.pending_questions.first()
            && let Some(draft) = self.question_draft.as_ref()
        {
            let key = SharedString::from(self.disclosure_key());

            let disclosure = QuestionDisclosureState {
                open: self.question_disclosure.is_open(&key),
                mounted: self.question_disclosure.is_mounted(&key),
                initial_open: self.question_disclosure.initial_open(&key),
            };

            let on_height_change: PlanHeightChangeFn = if track_height {
                let weak = cx.weak_entity();

                Rc::new(move |height, _window, cx| {
                    let weak = weak.clone();

                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.update_question_body_height(height, cx);
                        });
                    });
                })
            } else {
                Rc::new(|_height, _window, _cx| {})
            };

            let handlers = QuestionCardHandlers {
                on_pick_choice: {
                    let entity = entity.clone();

                    Rc::new(move |field_id, option_id, option_index, window, cx| {
                        let is_other = option_id == OTHER_OPTION_SENTINEL;

                        entity.update(cx, |this, cx| {
                            this.pick_question_choice(&field_id, option_id, option_index, cx);

                            if is_other
                                && let Some(handle) = this
                                    .question_draft
                                    .as_ref()
                                    .and_then(|draft| draft.other_input_focus_handle(&field_id, cx))
                            {
                                window.focus(&handle, cx);
                            }
                        });
                    })
                },
                on_set_step: {
                    let entity = entity.clone();

                    Rc::new(move |next_step, _window, cx| {
                        entity.update(cx, |this, cx| this.set_question_step(next_step, cx));
                    })
                },
                on_set_collapsed: {
                    let entity = entity.clone();

                    Rc::new(move |collapsed, _window, cx| {
                        entity.update(cx, |this, cx| this.set_question_collapsed(collapsed, cx));
                    })
                },
                on_height_change,
                on_confirm_step: {
                    let entity = entity.clone();

                    Rc::new(move |_window, cx| {
                        entity.update(cx, |this, cx| this.confirm_question_step(cx));
                    })
                },
                on_cancel: {
                    let entity = entity.clone();

                    Rc::new(move |_window, cx| {
                        entity.update(cx, |this, cx| this.cancel_question_prompt(cx));
                    })
                },
                on_copy_code: {
                    let entity = entity.clone();

                    Rc::new(move |code, _window, cx| {
                        entity.update(cx, |_this, cx| {
                            cx.emit(PromptCardsPanelEvent::CopyCode(code));
                        });
                    })
                },
            };

            cards.push(render_question_card(
                prompt,
                self.pending_questions.len(),
                draft,
                disclosure,
                handlers,
                &subagent_ctx,
                cx,
            ));
        }

        for prompt in &self.pending_url_elicitations {
            let entity = entity.clone();

            let submitting = self
                .submitting_urls
                .contains(&prompt.elicitation_request_id);

            cards.push(render_url_card(
                prompt,
                submitting,
                Rc::new(move |request_id, decision, _window, cx| {
                    entity.update(cx, |this, cx| {
                        this.submit_url(request_id, decision, cx);
                    });
                }),
                &subagent_ctx,
                cx,
            ));
        }

        cards
    }
}

impl Render for PromptCardsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Explicit / OtherInput focus requests triggered inside PromptCardsPanel (e.g., clicking
        // a step tab or clicking "Other") can be applied directly here without needing a parent
        // render pass; Auto focus is handled by the host via `apply_pending_focus`.
        if matches!(
            self.pending_question_focus,
            Some(QuestionFocusRequest::Explicit | QuestionFocusRequest::OtherInput(_))
        ) {
            self.apply_pending_focus(false, None, window, cx);
        }

        let cards = self.build_cards(cx);

        if cards.is_empty() {
            return div().into_any_element();
        }

        match self.style {
            PromptCardsPanelStyle::Composer => {
                if cards.len() == 1 {
                    div()
                        .w_full()
                        .mb(px(8.0))
                        .children(cards)
                        .into_any_element()
                } else {
                    div()
                        .id("prompt-cards-stack")
                        .debug_selector(|| "prompt-cards-stack".to_string())
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .w_full()
                        .mb(px(8.0))
                        .max_h(px(360.0))
                        .overflow_y_scroll()
                        .children(cards)
                        .into_any_element()
                }
            }
            PromptCardsPanelStyle::SubagentSheet => {
                let theme = cx.theme();

                div()
                    .debug_selector(|| "subagent-sheet-prompts-slot".to_string())
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .w_full()
                    .max_h(px(300.0))
                    .id("subagent-sheet-prompts-scroll")
                    .overflow_y_scroll()
                    .px(px(14.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_canvas)
                    .children(cards)
                    .into_any_element()
            }
        }
    }
}
