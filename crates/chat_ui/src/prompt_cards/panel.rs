//! Independent GPUI sub-view that owns interactive `PermissionPrompt`, `QuestionPrompt`, and
//! `UrlPrompt` state (draft inputs, auto-advance timers, collapsible disclosure, and submission
//! tracking) for both `ComposerView` and `SubagentSheet`.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Pixels, Render, SharedString, Styled, Subscription, Task, Window,
    div, px,
};
use nmd_base::id::SubagentId;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    PermissionDecision, PermissionPrompt, QuestionDecision, QuestionField, QuestionPrompt,
    UrlDecision, UrlPrompt,
};
use nmd_ui::{ActiveTheme, AnimatedDisclosureSet, ScrollArea, Theme};

use super::permission::render_permission_card;
use super::question_card::{QuestionCardHandlers, QuestionDisclosureState, render_question_card};
use super::question_state::{
    QuestionDraftState, QuestionInputCallbackEvent, effective_choice_options,
};
use super::url_card::{is_safe_http_url, render_url_card};
use super::{OTHER_OPTION_SENTINEL, PlanHeightChangeFn, PromptSubagentContext};
use crate::image_cache::ImageByteLoader;
use crate::parse_markdown_blocks;

const COMPOSER_QUESTION_DISCLOSURE_KEY: &str = "composer-question";
const SUBAGENT_QUESTION_DISCLOSURE_KEY: &str = "subagent-sheet-question";
const OPTIONAL_HIDDEN_GRACE_SECS: u64 = 10;
const OPTIONAL_VISIBLE_COUNTDOWN_SECS: u64 = 20;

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
    pub(super) image_loader: Option<ImageByteLoader>,
    pending_permissions: Vec<PermissionPrompt>,
    pending_questions: Vec<QuestionPrompt>,
    pending_url_elicitations: Vec<UrlPrompt>,
    submitting_permissions: HashSet<String>,
    submitting_urls: HashSet<String>,
    question_drafts: HashMap<String, QuestionDraftState>,
    seen_question_ids: HashSet<String>,
    active_question_id: Option<String>,
    pending_activate_question_id: Option<String>,
    optional_countdown_for_id: Option<String>,
    optional_countdown_task: Option<Task<()>>,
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
            image_loader: None,
            pending_permissions: Vec::new(),
            pending_questions: Vec::new(),
            pending_url_elicitations: Vec::new(),
            submitting_permissions: HashSet::new(),
            submitting_urls: HashSet::new(),
            question_drafts: HashMap::new(),
            seen_question_ids: HashSet::new(),
            active_question_id: None,
            pending_activate_question_id: None,
            optional_countdown_for_id: None,
            optional_countdown_task: None,
            question_disclosure,
            question_body_height_px: None,
            pending_question_focus: None,
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    pub fn set_image_loader(&mut self, loader: ImageByteLoader) {
        self.image_loader = Some(loader);
    }

    fn active_question(&self) -> Option<&QuestionPrompt> {
        let active_id = self.active_question_id.as_deref();

        active_id
            .and_then(|id| {
                self.pending_questions
                    .iter()
                    .find(|prompt| prompt.question_request_id == id)
            })
            .or_else(|| self.pending_questions.first())
    }

    fn active_question_index(&self) -> usize {
        let Some(active_id) = self.active_question_id.as_deref() else {
            return 0;
        };

        self.pending_questions
            .iter()
            .position(|prompt| prompt.question_request_id == active_id)
            .unwrap_or(0)
    }

    fn active_draft(&self) -> Option<&QuestionDraftState> {
        let prompt = self.active_question()?;

        self.question_drafts.get(&prompt.question_request_id)
    }

    fn active_draft_mut(&mut self) -> Option<&mut QuestionDraftState> {
        let id = self.active_question()?.question_request_id.clone();

        self.question_drafts.get_mut(&id)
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

        if !self.submitting_permissions.is_empty() {
            let permission_ids: HashSet<&str> = permissions
                .iter()
                .map(|prompt| prompt.permission_request_id.as_str())
                .collect();

            self.submitting_permissions
                .retain(|id| permission_ids.contains(id.as_str()));
        }

        if !self.submitting_urls.is_empty() {
            let url_ids: HashSet<&str> = urls
                .iter()
                .map(|prompt| prompt.elicitation_request_id.as_str())
                .collect();

            self.submitting_urls
                .retain(|id| url_ids.contains(id.as_str()));
        }

        if !self.question_drafts.is_empty() && !questions.is_empty() {
            let incoming_by_id: HashMap<&str, &QuestionPrompt> = questions
                .iter()
                .map(|prompt| (prompt.question_request_id.as_str(), prompt))
                .collect();

            for prev in &self.pending_questions {
                if let Some(draft) = self.question_drafts.get_mut(&prev.question_request_id)
                    && let Some(next) = incoming_by_id.get(prev.question_request_id.as_str())
                    && !prompt_texts_equal(&prev.questions, &next.questions)
                {
                    draft.invalidate_prompt_markdown();
                }
            }
        }

        self.pending_permissions = permissions;
        self.pending_questions = questions;
        self.pending_url_elicitations = urls;

        self.sync_question_draft(cx);

        cx.notify();
    }

    /// Selects and expands a specific pending question card (e.g. when the user clicks
    /// "Answer questions" on an async question message in the transcript). If the patch
    /// containing `request_id` has not arrived yet, queues activation for the next `sync`.
    pub fn activate_question(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if !self
            .pending_questions
            .iter()
            .any(|prompt| prompt.question_request_id == request_id)
        {
            self.pending_activate_question_id = Some(request_id.to_string());

            return;
        }

        self.pending_activate_question_id = None;

        let disclosure_key = SharedString::from(self.disclosure_key());
        let switched = self.active_question_id.as_deref() != Some(request_id);

        let was_collapsed = self
            .question_drafts
            .get(request_id)
            .is_some_and(QuestionDraftState::is_collapsed)
            || !self.question_disclosure.is_open(&disclosure_key);

        self.active_question_id = Some(request_id.to_string());

        self.ensure_active_question_draft(cx);

        if was_collapsed {
            if let Some(draft) = self.question_drafts.get_mut(request_id) {
                draft.set_collapsed(false);
            }

            self.question_disclosure.open_immediately(disclosure_key);
        }

        if switched {
            self.question_body_height_px = None;
        }

        self.pending_question_focus = Some(QuestionFocusRequest::Explicit);

        self.sync_optional_countdown(cx);

        if (switched || was_collapsed) && self.style == PromptCardsPanelStyle::Composer {
            cx.emit(PromptCardsPanelEvent::HeightChanged);
        }

        cx.notify();
    }

    pub fn is_empty(&self) -> bool {
        self.pending_permissions.is_empty()
            && self.pending_questions.is_empty()
            && self.pending_url_elicitations.is_empty()
    }

    pub fn question_collapsed(&self) -> bool {
        self.active_draft()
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
        if let Some(draft) = self.question_drafts.get_mut(request_id)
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

        let Some(prompt) = self.active_question() else {
            return;
        };

        let Some(draft) = self.question_drafts.get(&prompt.question_request_id) else {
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
                if prompt.is_async() {
                    None
                } else {
                    let host_focused =
                        host_input_focus.is_some_and(|handle| handle.is_focused(window));

                    let should_auto = host_input_empty
                        && (host_focused
                            || window.focused(cx).is_none()
                            || draft.focus_handle().contains_focused(window, cx));

                    should_auto.then(|| draft.active_focus_handle(prompt, cx))
                }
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

        let Some(prompt) = self.active_question().cloned() else {
            return false;
        };

        let Some(draft) = self.question_drafts.get(&prompt.question_request_id) else {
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
                self.snooze_active_optional_countdown(cx);
                self.set_question_collapsed(true, cx);

                true
            }
            "enter" => {
                let valid = draft.validate_field(active_field, cx).valid;

                self.snooze_active_optional_countdown(cx);

                if valid {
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

    fn ensure_active_question_draft(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.active_question().cloned() else {
            return;
        };

        let request_id = prompt.question_request_id.clone();

        if !self.question_drafts.contains_key(&request_id) {
            let draft = QuestionDraftState::new(&prompt, Self::handle_question_input_event, cx);

            self.question_drafts.insert(request_id.clone(), draft);
        }

        let needs_parse = self
            .question_drafts
            .get(&request_id)
            .is_some_and(|draft| !draft.is_prompt_markdown_scheduled());

        if needs_parse {
            self.schedule_prompt_markdown(&prompt, cx);
        }
    }

    fn schedule_prompt_markdown(&mut self, prompt: &QuestionPrompt, cx: &mut Context<Self>) {
        let request_id = prompt.question_request_id.clone();

        let Some(draft) = self.question_drafts.get_mut(&request_id) else {
            return;
        };

        let version = draft.begin_prompt_markdown_parse();

        let inputs: Vec<(String, String)> = prompt
            .questions
            .iter()
            .filter(|field| !field.prompt.trim().is_empty())
            .map(|field| (field.id.clone(), field.prompt.clone()))
            .collect();

        if inputs.is_empty() {
            return;
        }

        let task = cx.spawn(async move |this, cx| {
            let parsed = cx
                .background_executor()
                .spawn(async move {
                    let mut blocks = HashMap::with_capacity(inputs.len());

                    for (field_id, text) in inputs {
                        blocks.insert(field_id, parse_markdown_blocks(&text, false));
                    }

                    blocks
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let Some(draft) = this.question_drafts.get_mut(&request_id) else {
                    return;
                };

                if draft.apply_parsed_prompt_blocks(version, parsed)
                    && this.active_question_id.as_deref() == Some(request_id.as_str())
                {
                    cx.notify();
                }
            });
        });

        if let Some(draft) = self.question_drafts.get_mut(&prompt.question_request_id) {
            draft.set_prompt_parse_task(task);
        }
    }

    fn sync_question_draft(&mut self, cx: &mut Context<Self>) {
        if self.pending_questions.is_empty() {
            self.question_drafts.clear();
            self.seen_question_ids.clear();

            self.active_question_id = None;
            self.optional_countdown_for_id = None;
            self.optional_countdown_task = None;

            self.question_disclosure.clear();

            self.question_body_height_px = None;
            self.pending_question_focus = None;

            return;
        }

        let pending_ids: HashSet<&str> = self
            .pending_questions
            .iter()
            .map(|prompt| prompt.question_request_id.as_str())
            .collect();

        self.question_drafts
            .retain(|id, _| pending_ids.contains(id.as_str()));

        self.seen_question_ids
            .retain(|id| pending_ids.contains(id.as_str()));

        let prev_active_id = self.active_question_id.clone();

        let prev_active_prompt = prev_active_id.as_deref().and_then(|id| {
            self.pending_questions
                .iter()
                .find(|prompt| prompt.question_request_id == id)
        });

        let first_blocking = self
            .pending_questions
            .iter()
            .find(|prompt| prompt.blocks_turn());

        let pending_explicit_id = self
            .pending_activate_question_id
            .as_deref()
            .and_then(|id| pending_ids.contains(id).then(|| id.to_string()));

        let explicit_activation = pending_explicit_id.is_some();

        if explicit_activation {
            self.pending_activate_question_id = None;
        }

        let next_active_id = if let Some(explicit_id) = pending_explicit_id {
            explicit_id
        } else {
            match (prev_active_prompt, first_blocking) {
                // A blocking or optional RPC question always takes priority over an async question.
                (Some(current), Some(blocking)) if current.is_async() => {
                    blocking.question_request_id.clone()
                }
                (Some(current), _) => current.question_request_id.clone(),
                (None, Some(blocking)) => blocking.question_request_id.clone(),
                (None, None) => self.pending_questions[0].question_request_id.clone(),
            }
        };

        let active_changed = prev_active_id.as_deref() != Some(next_active_id.as_str());
        let is_newly_added = !self.seen_question_ids.contains(next_active_id.as_str());

        for prompt in &self.pending_questions {
            if !self.seen_question_ids.contains(&prompt.question_request_id) {
                self.seen_question_ids
                    .insert(prompt.question_request_id.clone());
            }
        }

        self.active_question_id = Some(next_active_id.clone());

        self.ensure_active_question_draft(cx);

        if explicit_activation {
            if let Some(draft) = self.question_drafts.get_mut(&next_active_id) {
                draft.set_collapsed(false);
            }

            self.question_disclosure
                .open_immediately(SharedString::from(self.disclosure_key()));

            self.question_body_height_px = None;
            self.pending_question_focus = Some(QuestionFocusRequest::Explicit);
        } else if active_changed {
            let active_is_async = self.active_question().is_some_and(QuestionPrompt::is_async);

            let active_collapsed = self
                .question_drafts
                .get(&next_active_id)
                .is_some_and(QuestionDraftState::is_collapsed);

            match self.style {
                PromptCardsPanelStyle::Composer => {
                    self.question_disclosure.clear();

                    if active_collapsed {
                        self.question_disclosure
                            .close_immediately(&SharedString::from(self.disclosure_key()));
                    } else {
                        self.question_disclosure
                            .open_immediately(SharedString::from(self.disclosure_key()));
                    }

                    self.question_body_height_px = None;

                    // Async questions default to expanded without stealing focus from the composer.
                    self.pending_question_focus =
                        (!active_is_async && is_newly_added).then_some(QuestionFocusRequest::Auto);
                }
                PromptCardsPanelStyle::SubagentSheet => {
                    self.question_disclosure
                        .open_immediately(SharedString::from(self.disclosure_key()));
                }
            }
        }

        self.sync_optional_countdown(cx);
    }

    fn sync_optional_countdown(&mut self, cx: &mut Context<Self>) {
        let active_optional_id = self
            .active_question()
            .filter(|prompt| prompt.is_optional())
            .and_then(|prompt| {
                let draft = self.question_drafts.get(&prompt.question_request_id)?;

                (!draft.is_optional_snoozed() && !draft.is_submitting())
                    .then(|| prompt.question_request_id.clone())
            });

        let Some(target_id) = active_optional_id else {
            self.optional_countdown_for_id = None;
            self.optional_countdown_task = None;

            return;
        };

        if self.optional_countdown_for_id.as_deref() == Some(target_id.as_str())
            && self.optional_countdown_task.is_some()
        {
            return;
        }

        // Switching back starts a new grace period, but the draft survives batch changes.
        if let Some(draft) = self.question_drafts.get_mut(&target_id) {
            draft.set_optional_countdown_secs(None);
        }

        self.optional_countdown_for_id = Some(target_id.clone());

        let expected_id = target_id;

        let task = cx.spawn(async move |this, cx| {
            // Silent grace period before showing the visible countdown (zero redraws while waiting).
            cx.background_executor()
                .timer(Duration::from_secs(OPTIONAL_HIDDEN_GRACE_SECS))
                .await;

            for remaining in (1..=OPTIONAL_VISIBLE_COUNTDOWN_SECS).rev() {
                let keep_running = this
                    .update(cx, |this, cx| {
                        let Some(draft) = this.question_drafts.get_mut(&expected_id) else {
                            return false;
                        };

                        if draft.is_optional_snoozed() || draft.is_submitting() {
                            return false;
                        }

                        if draft.set_optional_countdown_secs(Some(remaining)) {
                            cx.notify();
                        }

                        true
                    })
                    .unwrap_or(false);

                if !keep_running {
                    return;
                }

                cx.background_executor().timer(Duration::from_secs(1)).await;
            }

            let _ = this.update(cx, |this, cx| {
                let should_skip = this
                    .question_drafts
                    .get(&expected_id)
                    .is_some_and(|draft| !draft.is_optional_snoozed() && !draft.is_submitting());

                if should_skip
                    && this
                        .pending_questions
                        .iter()
                        .any(|prompt| prompt.question_request_id == expected_id)
                {
                    if let Some(draft) = this.question_drafts.get_mut(&expected_id) {
                        draft.set_optional_countdown_secs(None);
                        draft.set_submitting(true);
                    }

                    this.optional_countdown_for_id = None;
                    this.optional_countdown_task = None;

                    cx.emit(PromptCardsPanelEvent::RespondQuestion {
                        request_id: expected_id,
                        decision: QuestionDecision::Declined,
                    });

                    cx.notify();
                }
            });
        });

        self.optional_countdown_task = Some(task);
    }

    fn snooze_active_optional_countdown_quiet(&mut self) -> bool {
        let Some(active_id) = self.active_question_id.as_deref() else {
            return false;
        };

        let changed = self
            .question_drafts
            .get_mut(active_id)
            .is_some_and(QuestionDraftState::snooze_optional_countdown);

        if self.optional_countdown_for_id.as_deref() == Some(active_id) {
            self.optional_countdown_for_id = None;
            self.optional_countdown_task = None;
        }

        changed
    }

    fn snooze_active_optional_countdown(&mut self, cx: &mut Context<Self>) {
        if self.snooze_active_optional_countdown_quiet() {
            cx.notify();
        }
    }

    fn switch_question_batch(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.pending_questions.len();

        if len <= 1 {
            return;
        }

        let current_idx = self.active_question_index();
        let next_idx = ((current_idx as isize + delta).rem_euclid(len as isize)) as usize;
        let next_id = self.pending_questions[next_idx].question_request_id.clone();

        if self.active_question_id.as_deref() == Some(next_id.as_str()) {
            return;
        }

        self.active_question_id = Some(next_id.clone());

        self.ensure_active_question_draft(cx);

        let collapsed = self
            .question_drafts
            .get(&next_id)
            .is_some_and(QuestionDraftState::is_collapsed);

        let key = SharedString::from(self.disclosure_key());

        if collapsed {
            self.question_disclosure.close_immediately(&key);
        } else {
            self.question_disclosure.open_immediately(key);
        }

        self.question_body_height_px = None;
        self.pending_question_focus = (!collapsed).then_some(QuestionFocusRequest::Explicit);

        self.sync_optional_countdown(cx);

        if self.style == PromptCardsPanelStyle::Composer {
            cx.emit(PromptCardsPanelEvent::HeightChanged);
        }

        cx.notify();
    }

    fn handle_question_input_event(
        &mut self,
        event: QuestionInputCallbackEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            QuestionInputCallbackEvent::OtherChanged { field_id, text } => {
                self.snooze_active_optional_countdown_quiet();

                if let Some(draft) = self.active_draft_mut() {
                    draft.on_other_text_changed(&field_id, text.as_ref());
                }

                cx.notify();
            }
            QuestionInputCallbackEvent::TextChanged => {
                self.snooze_active_optional_countdown_quiet();

                if let Some(draft) = self.active_draft_mut() {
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
        self.snooze_active_optional_countdown(cx);

        let Some(prompt) = self.active_question().cloned() else {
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

        let Some(draft) = self.question_drafts.get_mut(&prompt.question_request_id) else {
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
        let Some(prompt) = self.active_question() else {
            return;
        };

        if prompt.question_request_id != expected_req_id {
            return;
        }

        let total = prompt.questions.len();

        let Some(draft) = self.question_drafts.get_mut(expected_req_id) else {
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
        self.snooze_active_optional_countdown(cx);

        let Some(prompt) = self.active_question().cloned() else {
            return;
        };

        let total = prompt.questions.len();

        let (step, submitting, step_valid) = {
            let Some(draft) = self.question_drafts.get(&prompt.question_request_id) else {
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

        if let Some(draft) = self.question_drafts.get_mut(&prompt.question_request_id) {
            draft.clear_auto_advance();
        }

        if self.style == PromptCardsPanelStyle::Composer && !step_valid {
            cx.notify();

            return;
        }

        if step + 1 < total {
            if let Some(draft) = self.question_drafts.get_mut(&prompt.question_request_id) {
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
        let Some(prompt) = self.active_question().cloned() else {
            return;
        };

        let first_invalid = {
            let Some(draft) = self.question_drafts.get(&prompt.question_request_id) else {
                return;
            };

            if draft.is_submitting() {
                return;
            }

            draft.find_first_invalid_index(&prompt, cx)
        };

        if let Some(invalid_idx) = first_invalid {
            if let Some(draft) = self.question_drafts.get_mut(&prompt.question_request_id) {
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
            let Some(draft) = self.question_drafts.get(&prompt.question_request_id) else {
                return;
            };

            draft.build_answers(&prompt, cx)
        };

        if let Some(draft) = self.question_drafts.get_mut(&prompt.question_request_id) {
            draft.snooze_optional_countdown();
            draft.set_submitting(true);
        }

        self.sync_optional_countdown(cx);

        cx.emit(PromptCardsPanelEvent::RespondQuestion {
            request_id: prompt.question_request_id,
            decision: QuestionDecision::Accepted { answers },
        });

        cx.notify();
    }

    fn skip_optional_question(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.active_question() else {
            return;
        };

        if !prompt.is_optional() {
            return;
        }

        let request_id = prompt.question_request_id.clone();

        let Some(draft) = self.question_drafts.get_mut(&request_id) else {
            return;
        };

        if draft.is_submitting() {
            return;
        }

        draft.snooze_optional_countdown();
        draft.set_submitting(true);

        self.sync_optional_countdown(cx);

        cx.emit(PromptCardsPanelEvent::RespondQuestion {
            request_id,
            decision: QuestionDecision::Declined,
        });

        cx.notify();
    }

    fn cancel_question_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.active_question() else {
            return;
        };

        let request_id = prompt.question_request_id.clone();

        let Some(draft) = self.question_drafts.get_mut(&request_id) else {
            return;
        };

        if draft.is_submitting() {
            return;
        }

        draft.snooze_optional_countdown();
        draft.set_submitting(true);

        self.sync_optional_countdown(cx);

        cx.emit(PromptCardsPanelEvent::RespondQuestion {
            request_id,
            decision: QuestionDecision::Cancelled,
        });

        cx.notify();
    }

    fn set_question_step(&mut self, next_step: usize, cx: &mut Context<Self>) {
        self.snooze_active_optional_countdown(cx);

        let Some(prompt) = self.active_question() else {
            return;
        };

        let total = prompt.questions.len();
        let req_id = prompt.question_request_id.clone();

        let Some(draft) = self.question_drafts.get_mut(&req_id) else {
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
        self.snooze_active_optional_countdown(cx);

        let Some(draft) = self.active_draft_mut() else {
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

    pub(super) fn toggle_question_markdown(
        &mut self,
        request_id: &str,
        key: SharedString,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self
            .active_draft_mut()
            .filter(|draft| draft.request_id() == request_id)
        else {
            return;
        };

        if !draft.markdown_view_toggles.remove(&key) {
            draft.markdown_view_toggles.insert(key);
        }

        self.snooze_active_optional_countdown_quiet();

        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn question_draft_count(&self) -> usize {
        self.question_drafts.len()
    }

    #[cfg(test)]
    pub(super) fn has_question_draft(&self, request_id: &str) -> bool {
        self.question_drafts.contains_key(request_id)
    }

    #[cfg(test)]
    pub(super) fn has_parsed_prompt_blocks(&self, request_id: &str, field_id: &str) -> bool {
        self.question_drafts
            .get(request_id)
            .is_some_and(|draft| draft.prompt_blocks.contains_key(field_id))
    }

    #[cfg(test)]
    pub(super) fn has_pending_auto_focus(&self) -> bool {
        matches!(
            self.pending_question_focus,
            Some(QuestionFocusRequest::Auto)
        )
    }

    fn build_cards(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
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

        if let Some(prompt) = self.active_question()
            && let Some(draft) = self.question_drafts.get(&prompt.question_request_id)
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

            let on_switch_batch = (self.pending_questions.len() > 1).then(|| {
                let entity = entity.clone();

                Rc::new(move |delta: isize, _window: &mut Window, cx: &mut App| {
                    entity.update(cx, |this, cx| this.switch_question_batch(delta, cx));
                }) as Rc<dyn Fn(isize, &mut Window, &mut App)>
            });

            let on_skip_optional = prompt.is_optional().then(|| {
                let entity = entity.clone();

                Rc::new(move |_window: &mut Window, cx: &mut App| {
                    entity.update(cx, |this, cx| this.skip_optional_question(cx));
                }) as Rc<dyn Fn(&mut Window, &mut App)>
            });

            let on_interact = (prompt.is_optional() && !draft.is_optional_snoozed()).then(|| {
                let entity = entity.clone();

                Rc::new(move |_window: &mut Window, cx: &mut App| {
                    entity.update(cx, |this, cx| this.snooze_active_optional_countdown(cx));
                }) as Rc<dyn Fn(&mut Window, &mut App)>
            });

            let handlers = QuestionCardHandlers {
                on_pick_choice: {
                    let entity = entity.clone();

                    Rc::new(move |field_id, option_id, option_index, window, cx| {
                        let is_other = option_id == OTHER_OPTION_SENTINEL;

                        entity.update(cx, |this, cx| {
                            this.pick_question_choice(&field_id, option_id, option_index, cx);

                            if is_other
                                && let Some(handle) = this
                                    .active_draft()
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
                on_skip_optional,
                on_switch_batch,
                on_interact,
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
                self.active_question_index(),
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
                        .w_full()
                        .mb(px(8.0))
                        .child(
                            ScrollArea::keyed("prompt-cards-stack")
                                .debug_selector(|| "prompt-cards-stack".to_string())
                                .gap(px(8.0))
                                .max_h(px(360.0))
                                .children(cards),
                        )
                        .into_any_element()
                }
            }
            PromptCardsPanelStyle::SubagentSheet => {
                let theme = cx.theme();

                div()
                    .debug_selector(|| "subagent-sheet-prompts-slot".to_string())
                    .w_full()
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_canvas)
                    .child(
                        ScrollArea::keyed("subagent-sheet-prompts-scroll")
                            .gap(px(8.0))
                            .max_h(px(300.0))
                            .px(px(14.0))
                            .py(px(10.0))
                            .children(cards),
                    )
                    .into_any_element()
            }
        }
    }
}

fn prompt_texts_equal(prev: &[QuestionField], next: &[QuestionField]) -> bool {
    prev.len() == next.len()
        && prev
            .iter()
            .zip(next.iter())
            .all(|(left, right)| left.id == right.id && left.prompt == right.prompt)
}
