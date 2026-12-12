//! Bottom sheet drawer for inspecting a subagent's live or persisted transcript,
//! navigating nested subagent trees, and answering subagent-scoped approvals.

use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use nmd_chat_ui::{
    ChatView, ChatViewEvent, ImageByteLoader, PromptSubagentContext, QuestionDraftState,
    QuestionInputCallbackEvent, SubagentHeaderHandlers, SubagentHeaderProps, SubagentMetadataBar,
    SubagentSwitcherHandlers, SubagentSwitcherProps, SubagentTreeGroup, display_subagent_label,
    is_safe_http_url, render_cross_agent_needs_you_banner, render_subagent_sheet_header,
    render_subagent_tree_switcher,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    PermissionDecision, PermissionPrompt, QuestionDecision, QuestionPrompt, SubagentStatus,
    SubagentStreamEvent, SubagentSummary, TranscriptItem, UrlDecision, UrlPrompt,
};
use nmd_protocol::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_runtime::SubagentStreamHandle;
use nmd_ui::{ActiveTheme, AnimatedDisclosureSet, BottomSheet, DotPulseSpinner, Theme};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use super::settings_helpers::{PromptCardHost, build_prompt_cards};
use crate::runtime_bridge::{
    DEFAULT_HISTORY_TAIL_SIZE, HISTORY_PAGE_SIZE, OpenedSubagent, RuntimeBridge,
};

const QUESTION_DISCLOSURE_KEY: &str = "subagent-sheet-question";

#[derive(Clone, Debug)]
pub(crate) enum SubagentSheetEvent {
    Close,
    SubagentChanged(SubagentId),
    SubagentRebound {
        from_subagent_id: SubagentId,
        to_subagent_id: SubagentId,
    },
    StopSubagent(SubagentId),
    OpenBackgroundTask(BackgroundTaskId),
    StopBackgroundTask(BackgroundTaskId),
    ChatEvent(Box<ChatViewEvent>),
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
}

pub(crate) struct SubagentSheetInit {
    pub bridge: RuntimeBridge,
    pub chat_id: ChatId,
    pub subagent_id: SubagentId,
    pub workspace_name: SharedString,
    pub workspace_root: Option<SharedString>,
    pub image_loader: Option<ImageByteLoader>,
    pub chat_width: ChatWidthPreference,
    pub frame_rate_limit: FrameRateLimit,
    pub window_visible: bool,
    pub all_subagents: Vec<SubagentSummary>,
    pub pending_permissions: Vec<PermissionPrompt>,
    pub pending_questions: Vec<QuestionPrompt>,
    pub pending_url_elicitations: Vec<UrlPrompt>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NeedsYouTarget {
    Main,
    Subagent(SubagentId),
}

struct NeedsYouAlert {
    target: NeedsYouTarget,
    label: SharedString,
}

pub(crate) struct SubagentSheet {
    bridge: RuntimeBridge,
    chat_id: ChatId,
    active_subagent_id: SubagentId,
    summary: SubagentSummary,
    all_subagents: Vec<SubagentSummary>,
    pending_permissions: Vec<PermissionPrompt>,
    pending_questions: Vec<QuestionPrompt>,
    pending_url_elicitations: Vec<UrlPrompt>,
    submitting_permissions: HashSet<String>,
    submitting_urls: HashSet<String>,
    question_draft: Option<QuestionDraftState>,
    question_disclosure: AnimatedDisclosureSet,
    chat_view: Entity<ChatView>,
    metadata_bar: Entity<SubagentMetadataBar>,
    stream_handle: Option<SubagentStreamHandle>,
    stream_task: Option<Task<()>>,
    open_generation: u64,
    loading: bool,
    stopping: bool,
    switcher_open: bool,
    expanded_tree_sections: HashSet<SubagentTreeGroup>,
    window_visible: bool,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SubagentSheetEvent> for SubagentSheet {}

impl Focusable for SubagentSheet {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SubagentSheet {
    pub(crate) fn new(init: SubagentSheetInit, cx: &mut Context<Self>) -> Self {
        let initial_summary = init
            .all_subagents
            .iter()
            .find(|item| item.subagent_id == init.subagent_id)
            .cloned()
            .unwrap_or_else(|| placeholder_summary(init.subagent_id.clone()));

        let chat_id = init.chat_id.clone();
        let workspace_name = init.workspace_name.clone();
        let workspace_root = init.workspace_root.clone();
        let image_loader = init.image_loader.clone();
        let chat_width = init.chat_width;
        let frame_rate_limit = init.frame_rate_limit;
        let window_visible = init.window_visible;

        let chat_view = cx.new(|cx| {
            let mut view = ChatView::new(chat_id.clone(), workspace_name, chat_width, cx);

            view.set_compact_subagent_mode(true, cx);
            view.set_workspace_root(workspace_root);

            if let Some(loader) = image_loader {
                view.set_image_loader(loader);
            }

            view.set_frame_rate_limit(frame_rate_limit, cx);
            view.set_window_visible(window_visible, cx);

            view
        });

        let chat_sub = cx.subscribe(&chat_view, |this, _view, event, cx| {
            this.handle_chat_view_event(event, cx);
        });

        let metadata_bar =
            cx.new(|cx| SubagentMetadataBar::new(initial_summary.clone(), window_visible, cx));

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());
        let focus_handle = cx.focus_handle();

        let mut sheet = Self {
            bridge: init.bridge,
            chat_id: init.chat_id,
            active_subagent_id: init.subagent_id.clone(),
            summary: initial_summary,
            all_subagents: init.all_subagents,
            pending_permissions: init.pending_permissions,
            pending_questions: init.pending_questions,
            pending_url_elicitations: init.pending_url_elicitations,
            submitting_permissions: HashSet::new(),
            submitting_urls: HashSet::new(),
            question_draft: None,
            question_disclosure: AnimatedDisclosureSet::new(),
            chat_view,
            metadata_bar,
            stream_handle: None,
            stream_task: None,
            open_generation: 0,
            loading: true,
            stopping: false,
            switcher_open: false,
            expanded_tree_sections: HashSet::new(),
            window_visible,
            focus_handle,
            _subscriptions: vec![chat_sub, theme_sub, locale_sub],
        };

        sheet.sync_question_draft(cx);
        sheet.open_target(init.subagent_id, false, cx);

        sheet
    }

    #[cfg(test)]
    pub(crate) fn active_subagent_id(&self) -> &SubagentId {
        &self.active_subagent_id
    }

    pub(crate) fn chat_view(&self) -> &Entity<ChatView> {
        &self.chat_view
    }

    pub(crate) fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        self.chat_view.update(cx, |view, cx| {
            view.set_window_visible(visible, cx);
        });

        self.sync_metadata_bar(cx);
    }

    pub(crate) fn set_chat_width(&mut self, width: ChatWidthPreference, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |view, cx| {
            view.set_chat_width(width, cx);
        });
    }

    pub(crate) fn set_frame_rate_limit(&mut self, limit: FrameRateLimit, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |view, cx| {
            view.set_frame_rate_limit(limit, cx);
        });
    }

    /// Switches the open drawer to another subagent (drops the previous RAII handle first).
    pub(crate) fn switch_subagent(&mut self, subagent_id: SubagentId, cx: &mut Context<Self>) {
        if self.active_subagent_id == subagent_id && !self.loading {
            self.switcher_open = false;

            cx.notify();

            return;
        }

        self.open_target(subagent_id, true, cx);
    }

    /// Refreshes the subagent roster and pending interaction slots from the parent chat.
    pub(crate) fn sync_parent_slots(
        &mut self,
        all_subagents: Vec<SubagentSummary>,
        pending_permissions: Vec<PermissionPrompt>,
        pending_questions: Vec<QuestionPrompt>,
        pending_url_elicitations: Vec<UrlPrompt>,
        cx: &mut Context<Self>,
    ) {
        if let Some(updated) = all_subagents
            .iter()
            .find(|item| item.subagent_id == self.active_subagent_id)
        {
            self.summary = updated.clone();

            if !self.summary.status.is_active() {
                self.stopping = false;
            }
        }

        self.all_subagents = all_subagents;

        self.submitting_permissions.retain(|req_id| {
            pending_permissions
                .iter()
                .any(|item| &item.permission_request_id == req_id)
        });

        self.submitting_urls.retain(|req_id| {
            pending_url_elicitations
                .iter()
                .any(|item| &item.elicitation_request_id == req_id)
        });

        self.pending_permissions = pending_permissions;
        self.pending_questions = pending_questions;
        self.pending_url_elicitations = pending_url_elicitations;

        self.sync_question_draft(cx);
        self.sync_metadata_bar(cx);

        cx.notify();
    }

    pub(crate) fn clear_permission_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if self.submitting_permissions.remove(request_id) {
            cx.notify();
        }
    }

    pub(crate) fn clear_question_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if let Some(draft) = self.question_draft.as_mut()
            && draft.request_id() == request_id
        {
            draft.set_submitting(false);

            cx.notify();
        }
    }

    pub(crate) fn clear_url_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if self.submitting_urls.remove(request_id) {
            cx.notify();
        }
    }

    pub(crate) fn mark_stop_finished(&mut self, cx: &mut Context<Self>) {
        if self.stopping {
            self.stopping = false;

            cx.notify();
        }
    }

    fn open_target(&mut self, subagent_id: SubagentId, emit_changed: bool, cx: &mut Context<Self>) {
        self.open_generation = self.open_generation.wrapping_add(1);

        let generation = self.open_generation;

        self.active_subagent_id = subagent_id.clone();
        self.switcher_open = false;
        self.stopping = false;
        self.loading = true;
        self.stream_task = None;
        self.stream_handle = None;

        if let Some(found) = self
            .all_subagents
            .iter()
            .find(|item| item.subagent_id == subagent_id)
        {
            self.summary = found.clone();
        } else {
            self.summary = placeholder_summary(subagent_id.clone());
        }

        self.sync_question_draft(cx);
        self.sync_metadata_bar(cx);

        if emit_changed {
            cx.emit(SubagentSheetEvent::SubagentChanged(subagent_id.clone()));
        }

        let weak = cx.weak_entity();
        let chat_id = self.chat_id.clone();

        self.bridge.open_subagent(
            chat_id,
            subagent_id,
            Some(DEFAULT_HISTORY_TAIL_SIZE),
            cx,
            move |opened, async_cx| {
                let _ = weak.update(async_cx, |this, cx| {
                    this.finish_open_target(generation, opened, cx);
                });
            },
        );

        cx.notify();
    }

    fn finish_open_target(
        &mut self,
        generation: u64,
        opened: Option<OpenedSubagent>,
        cx: &mut Context<Self>,
    ) {
        if self.open_generation != generation {
            return;
        }

        self.loading = false;

        let Some(mut opened) = opened else {
            cx.notify();

            return;
        };

        self.summary = opened.snapshot.summary.clone();
        self.active_subagent_id = opened.snapshot.subagent_id.clone();

        if !self.summary.status.is_active() {
            self.stopping = false;
        }

        let view_snapshot = opened.snapshot.view;

        self.chat_view.update(cx, |view, cx| {
            view.apply_snapshot(view_snapshot, cx);
        });

        let receiver = opened.handle.take_receiver();

        self.stream_handle = Some(opened.handle);
        self.stream_task = receiver.map(|rx| self.spawn_stream_pump(generation, rx, cx));

        self.sync_question_draft(cx);
        self.sync_metadata_bar(cx);

        cx.notify();
    }

    fn spawn_stream_pump(
        &self,
        generation: u64,
        mut rx: broadcast::Receiver<SubagentStreamEvent>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                match rx.recv().await {
                    Ok(first) => {
                        let mut batch = vec![first];

                        while let Ok(next) = rx.try_recv() {
                            batch.push(next);

                            if batch.len() >= 64 {
                                break;
                            }
                        }

                        let keep_going = this
                            .update(cx, |this, cx| {
                                if this.open_generation != generation {
                                    return false;
                                }

                                this.apply_stream_events(batch, cx);

                                true
                            })
                            .unwrap_or(false);

                        if !keep_going {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        let _ = this.update(cx, |this, cx| {
                            if this.open_generation == generation {
                                let target = this.active_subagent_id.clone();

                                this.open_target(target, false, cx);
                            }
                        });

                        break;
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        })
    }

    fn apply_stream_events(&mut self, events: Vec<SubagentStreamEvent>, cx: &mut Context<Self>) {
        let mut patches = Vec::new();
        let mut summary_changed = false;

        for event in events {
            match event {
                SubagentStreamEvent::Rebound {
                    from_subagent_id,
                    to_subagent_id,
                } => {
                    if self.active_subagent_id == from_subagent_id {
                        self.active_subagent_id = to_subagent_id.clone();
                        self.summary.subagent_id = to_subagent_id.clone();

                        if let Some(handle) = self.stream_handle.as_mut() {
                            handle.update_subagent_id(to_subagent_id.clone());
                        }

                        summary_changed = true;

                        cx.emit(SubagentSheetEvent::SubagentRebound {
                            from_subagent_id,
                            to_subagent_id,
                        });
                    }
                }
                SubagentStreamEvent::SummaryUpdated(summary) => {
                    if summary.subagent_id == self.active_subagent_id {
                        self.summary = *summary;

                        if !self.summary.status.is_active() {
                            self.stopping = false;
                        }

                        summary_changed = true;
                    }
                }
                SubagentStreamEvent::Patch { subagent_id, patch } => {
                    if subagent_id == self.active_subagent_id {
                        patches.push(patch);
                    }
                }
            }
        }

        if !patches.is_empty() {
            let apply_summary = self
                .chat_view
                .update(cx, |view, cx| view.apply_patches_batch(&patches, cx));

            if apply_summary.revision_gap {
                let target = self.active_subagent_id.clone();

                self.open_target(target, false, cx);

                return;
            }
        }

        if summary_changed {
            self.sync_question_draft(cx);
            self.sync_metadata_bar(cx);

            cx.notify();
        }
    }

    fn handle_chat_view_event(&mut self, event: &ChatViewEvent, cx: &mut Context<Self>) {
        match event {
            ChatViewEvent::CopyText(_)
            | ChatViewEvent::QuoteSelection(_)
            | ChatViewEvent::SendToTerminal(_)
            | ChatViewEvent::AddFileReference(_)
            | ChatViewEvent::OpenUrl(_)
            | ChatViewEvent::OpenFile(_)
            | ChatViewEvent::RevealFile(_)
            | ChatViewEvent::OpenImageLightbox(_)
            | ChatViewEvent::OpenMermaidLightbox(_) => {
                cx.emit(SubagentSheetEvent::ChatEvent(Box::new(event.clone())));
            }
            ChatViewEvent::OpenSubagent { subagent_id, .. } => {
                self.switch_subagent(subagent_id.clone(), cx);
            }
            ChatViewEvent::StopSubagent { subagent_id, .. } => {
                cx.emit(SubagentSheetEvent::StopSubagent(subagent_id.clone()));
            }
            ChatViewEvent::LoadOlderHistory { before_index, .. } => {
                self.load_older_subagent_page(*before_index, cx);
            }
            ChatViewEvent::OpenBackgroundTask { task_id, .. } => {
                cx.emit(SubagentSheetEvent::OpenBackgroundTask(task_id.clone()));
            }
            ChatViewEvent::LoadBackgroundTaskOutput { task_id, .. } => {
                let maybe_task = self
                    .chat_view
                    .read(cx)
                    .items()
                    .iter()
                    .rev()
                    .find_map(|item| match item {
                        TranscriptItem::BackgroundTask(bt) if bt.task_id == *task_id => {
                            Some(bt.to_background_task())
                        }
                        _ => None,
                    });

                let pane_weak = self.chat_view.downgrade();
                let target_id = task_id.clone();

                if let Some(task) = maybe_task {
                    self.bridge.read_background_task_output(
                        self.chat_id.clone(),
                        task,
                        cx,
                        move |snapshot, async_cx| {
                            let combined: String = snapshot
                                .chunks
                                .iter()
                                .map(|c| c.text.as_str())
                                .collect::<Vec<_>>()
                                .join("\n");

                            let output =
                                (!combined.trim().is_empty()).then(|| SharedString::from(combined));

                            let _ = pane_weak.update(async_cx, |pane, cx| {
                                pane.set_background_task_output(target_id, output, cx);
                            });
                        },
                    );
                } else {
                    self.chat_view.update(cx, |pane, cx| {
                        pane.set_background_task_output(target_id, None, cx);
                    });
                }
            }
            ChatViewEvent::StopBackgroundTask { task_id, .. } => {
                cx.emit(SubagentSheetEvent::StopBackgroundTask(task_id.clone()));
            }
            ChatViewEvent::OpenParentChat(_)
            | ChatViewEvent::ProceedArtifact { .. }
            | ChatViewEvent::OpenArtifact { .. }
            | ChatViewEvent::ForkTurn { .. }
            | ChatViewEvent::RewindTurn { .. }
            | ChatViewEvent::SlotsChanged { .. }
            | ChatViewEvent::MetricsChanged { .. }
            | ChatViewEvent::PlanDockedChanged { .. }
            | ChatViewEvent::SubagentsDockedChanged { .. }
            | ChatViewEvent::MinimapChanged { .. }
            | ChatViewEvent::FocusComposer => {}
        }
    }

    fn load_older_subagent_page(&self, before_index: usize, cx: &mut Context<Self>) {
        let chat_view_weak = self.chat_view.downgrade();
        let chat_id = self.chat_id.clone();
        let subagent_id = self.active_subagent_id.clone();
        let generation = self.open_generation;
        let weak_self = cx.weak_entity();

        self.bridge.load_subagent_page(
            chat_id,
            subagent_id,
            before_index,
            HISTORY_PAGE_SIZE,
            cx,
            move |page_snapshot, async_cx| {
                let still_matching = weak_self
                    .read_with(async_cx, |this, _| this.open_generation == generation)
                    .unwrap_or(false);

                if !still_matching {
                    return;
                }

                match page_snapshot {
                    Some(snapshot) => {
                        let _ = chat_view_weak.update(async_cx, |view, cx| {
                            view.prepend_history_page(
                                snapshot.items,
                                snapshot.cursor.start_index,
                                snapshot.cursor.total_items,
                                cx,
                            );
                        });
                    }
                    None => {
                        let _ = chat_view_weak.update(async_cx, |view, cx| {
                            view.mark_history_load_failed(cx);
                        });
                    }
                }
            },
        );
    }

    fn sync_metadata_bar(&self, cx: &mut Context<Self>) {
        let summary = self.summary.clone();
        let visible = self.window_visible;
        self.metadata_bar.update(cx, |bar, cx| {
            bar.set_state(summary, visible, cx);
        });
    }

    fn scoped_question(&self) -> Option<&QuestionPrompt> {
        self.pending_questions
            .iter()
            .find(|prompt| prompt.subagent_id.as_ref() == Some(&self.active_subagent_id))
    }

    fn sync_question_draft(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.scoped_question().cloned() else {
            self.question_draft = None;

            return;
        };

        let same_request = self
            .question_draft
            .as_ref()
            .is_some_and(|draft| draft.request_id() == prompt.question_request_id);

        if same_request {
            return;
        }

        let draft = QuestionDraftState::new(&prompt, Self::handle_question_input_event, cx);

        self.question_draft = Some(draft);

        self.question_disclosure
            .open_immediately(SharedString::from(QUESTION_DISCLOSURE_KEY));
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
            QuestionInputCallbackEvent::TextChanged => cx.notify(),
            QuestionInputCallbackEvent::Submit => self.confirm_question_step(cx),
            QuestionInputCallbackEvent::Escape => self.set_question_collapsed(true, cx),
        }
    }

    fn pick_question_choice(
        &mut self,
        field_id: &str,
        option_id: String,
        option_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.scoped_question().cloned() else {
            return;
        };

        let Some(field) = prompt.questions.iter().find(|f| f.id == field_id) else {
            return;
        };

        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };

        if draft.is_submitting() {
            return;
        }

        let _ = draft.pick_choice(field, option_id, option_index);

        cx.notify();
    }

    fn set_question_step(&mut self, next_step: usize, cx: &mut Context<Self>) {
        let Some(prompt) = self.scoped_question() else {
            return;
        };

        let total = prompt.questions.len();

        if let Some(draft) = self.question_draft.as_mut()
            && !draft.is_submitting()
        {
            draft.set_step_index(next_step, total);

            cx.notify();
        }
    }

    fn set_question_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };

        if draft.is_collapsed() == collapsed {
            return;
        }

        draft.set_collapsed(collapsed);

        let key = SharedString::from(QUESTION_DISCLOSURE_KEY);

        self.question_disclosure.set_open(
            key,
            !collapsed,
            |this| &mut this.question_disclosure,
            |_this, _key, cx| cx.notify(),
            cx,
        );

        cx.notify();
    }

    fn confirm_question_step(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.scoped_question().cloned() else {
            return;
        };

        let total = prompt.questions.len();

        let Some(draft) = self.question_draft.as_ref() else {
            return;
        };

        if draft.is_submitting() {
            return;
        }

        let current_step = draft.safe_step_index(total);

        if current_step + 1 < total {
            self.set_question_step(current_step + 1, cx);

            return;
        }

        if !draft.can_submit(&prompt, cx) {
            if let Some(invalid_idx) = draft.find_first_invalid_index(&prompt, cx) {
                self.set_question_step(invalid_idx, cx);
            }

            return;
        }

        let answers = draft.build_answers(&prompt, cx);
        let request_id = prompt.question_request_id;

        if let Some(draft_mut) = self.question_draft.as_mut() {
            draft_mut.set_submitting(true);
        }

        cx.emit(SubagentSheetEvent::RespondQuestion {
            request_id,
            decision: QuestionDecision::Accepted { answers },
        });

        cx.notify();
    }

    fn cancel_question_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.scoped_question().cloned() else {
            return;
        };

        let Some(draft) = self.question_draft.as_mut() else {
            return;
        };

        if draft.is_submitting() {
            return;
        }

        draft.set_submitting(true);

        cx.emit(SubagentSheetEvent::RespondQuestion {
            request_id: prompt.question_request_id,
            decision: QuestionDecision::Cancelled,
        });

        cx.notify();
    }

    fn submit_permission_decision(
        &mut self,
        request_id: String,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        if !self.submitting_permissions.insert(request_id.clone()) {
            return;
        }

        cx.emit(SubagentSheetEvent::RespondPermission {
            request_id,
            decision,
        });

        cx.notify();
    }

    fn submit_url_decision(
        &mut self,
        request_id: String,
        decision: UrlDecision,
        cx: &mut Context<Self>,
    ) {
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
                return;
            }

            cx.open_url(&prompt.url);
        }

        self.submitting_urls.insert(request_id.clone());

        cx.emit(SubagentSheetEvent::RespondUrl {
            request_id,
            decision,
        });

        cx.notify();
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "escape" {
            cx.stop_propagation();

            if self.switcher_open {
                self.switcher_open = false;

                cx.notify();
            } else {
                cx.emit(SubagentSheetEvent::Close);
            }
        }
    }

    fn cross_agent_needs_you(&self, cx: &App) -> Option<NeedsYouAlert> {
        let targets = self
            .pending_permissions
            .iter()
            .map(|p| (p.subagent_id.as_ref(), p.subagent_label.as_deref()))
            .chain(
                self.pending_questions
                    .iter()
                    .map(|q| (q.subagent_id.as_ref(), q.subagent_label.as_deref())),
            )
            .chain(
                self.pending_url_elicitations
                    .iter()
                    .map(|u| (u.subagent_id.as_ref(), u.subagent_label.as_deref())),
            );

        targets
            .into_iter()
            .find(|(id, _)| *id != Some(&self.active_subagent_id))
            .map(|(id, label)| self.build_needs_you_alert(id, label, cx))
    }

    fn build_needs_you_alert(
        &self,
        subagent_id: Option<&SubagentId>,
        subagent_label: Option<&str>,
        cx: &App,
    ) -> NeedsYouAlert {
        let Some(other_id) = subagent_id else {
            return NeedsYouAlert {
                target: NeedsYouTarget::Main,
                label: tr!(cx, "subagent.main_agent"),
            };
        };

        let resolved = subagent_label
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| SharedString::from(s.to_string()))
            .or_else(|| {
                self.all_subagents
                    .iter()
                    .find(|item| &item.subagent_id == other_id)
                    .map(|item| display_subagent_label(item, cx))
            })
            .unwrap_or_else(|| tr!(cx, "subagent.default_label"));

        NeedsYouAlert {
            target: NeedsYouTarget::Subagent(other_id.clone()),
            label: resolved,
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let weak_parent = cx.weak_entity();
        let weak_toggle = cx.weak_entity();
        let weak_stop = cx.weak_entity();
        let weak_close = cx.weak_entity();

        render_subagent_sheet_header(
            &SubagentHeaderProps {
                active_subagent_id: &self.active_subagent_id,
                summary: &self.summary,
                all_subagents: &self.all_subagents,
                active_has_attention: self.has_attention_for(&self.active_subagent_id),
                switcher_open: self.switcher_open,
                stopping: self.stopping,
            },
            SubagentHeaderHandlers {
                on_select_parent: Rc::new(move |parent_id, _window, cx| {
                    let _ = weak_parent.update(cx, |this, cx| {
                        this.switch_subagent(parent_id, cx);
                    });
                }),
                on_toggle_switcher: Rc::new(move |_window, cx| {
                    let _ = weak_toggle.update(cx, |this, cx| {
                        this.switcher_open = !this.switcher_open;
                        cx.notify();
                    });
                }),
                on_stop: Rc::new(move |stop_id, _window, cx| {
                    let _ = weak_stop.update(cx, |this, cx| {
                        if !this.stopping {
                            this.stopping = true;
                            cx.emit(SubagentSheetEvent::StopSubagent(stop_id));
                            cx.notify();
                        }
                    });
                }),
                on_close: Rc::new(move |_window, cx| {
                    let _ = weak_close.update(cx, |_this, cx| {
                        cx.emit(SubagentSheetEvent::Close);
                    });
                }),
            },
            cx,
        )
    }

    fn render_needs_you_banner(&self, alert: NeedsYouAlert, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.weak_entity();
        let target = alert.target;

        render_cross_agent_needs_you_banner(
            alert.label,
            Rc::new(move |_window, cx| {
                let target = target.clone();
                let _ = weak.update(cx, |this, cx| match target {
                    NeedsYouTarget::Main => cx.emit(SubagentSheetEvent::Close),
                    NeedsYouTarget::Subagent(other_id) => {
                        this.switch_subagent(other_id, cx);
                    }
                });
            }),
            cx,
        )
    }

    fn has_attention_for(&self, subagent_id: &SubagentId) -> bool {
        self.pending_permissions
            .iter()
            .any(|p| p.subagent_id.as_ref() == Some(subagent_id))
            || self
                .pending_questions
                .iter()
                .any(|q| q.subagent_id.as_ref() == Some(subagent_id))
            || self
                .pending_url_elicitations
                .iter()
                .any(|u| u.subagent_id.as_ref() == Some(subagent_id))
    }

    fn render_switcher_dropdown(&self, cx: &mut Context<Self>) -> AnyElement {
        let weak_main = cx.weak_entity();
        let weak_select = cx.weak_entity();
        let weak_perm = cx.weak_entity();
        let weak_expand = cx.weak_entity();

        render_subagent_tree_switcher(
            &SubagentSwitcherProps {
                active_subagent_id: &self.active_subagent_id,
                all_subagents: &self.all_subagents,
                pending_permissions: &self.pending_permissions,
                pending_questions: &self.pending_questions,
                pending_url_elicitations: &self.pending_url_elicitations,
                submitting_permissions: &self.submitting_permissions,
                expanded_tree_sections: &self.expanded_tree_sections,
            },
            SubagentSwitcherHandlers {
                on_select_main: Rc::new(move |_window, cx| {
                    let _ = weak_main.update(cx, |_this, cx| {
                        cx.emit(SubagentSheetEvent::Close);
                    });
                }),
                on_select_subagent: Rc::new(move |target_id, _window, cx| {
                    let _ = weak_select.update(cx, |this, cx| {
                        this.switch_subagent(target_id, cx);
                    });
                }),
                on_permission_decision: Rc::new(move |req_id, decision, _window, cx| {
                    let _ = weak_perm.update(cx, |this, cx| {
                        this.submit_permission_decision(req_id, decision, cx);
                    });
                }),
                on_expand_section: Rc::new(move |group_kind, _window, cx| {
                    let _ = weak_expand.update(cx, |this, cx| {
                        this.expanded_tree_sections.insert(group_kind);
                        cx.notify();
                    });
                }),
            },
            cx,
        )
    }

    fn render_scoped_prompts(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let hidden_pill_ctx = PromptSubagentContext {
            hide_pill: true,
            on_open_subagent: None,
        };
        let scoped_questions_count = self
            .pending_questions
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
            .count();

        let cards = build_prompt_cards(
            self,
            self.pending_permissions
                .iter()
                .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id)),
            self.scoped_question(),
            scoped_questions_count,
            self.pending_url_elicitations
                .iter()
                .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id)),
            QUESTION_DISCLOSURE_KEY,
            &hidden_pill_ctx,
            false,
            cx,
        );

        if cards.is_empty() {
            return None;
        }

        let theme = cx.theme();

        Some(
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
                .into_any_element(),
        )
    }
}

impl PromptCardHost for SubagentSheet {
    fn question_draft(&self) -> Option<&QuestionDraftState> {
        self.question_draft.as_ref()
    }

    fn question_disclosure(&self) -> &AnimatedDisclosureSet {
        &self.question_disclosure
    }

    fn is_permission_submitting(&self, request_id: &str) -> bool {
        self.submitting_permissions.contains(request_id)
    }

    fn is_url_submitting(&self, request_id: &str) -> bool {
        self.submitting_urls.contains(request_id)
    }

    fn submit_permission(
        &mut self,
        request_id: String,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        self.submit_permission_decision(request_id, decision, cx);
    }

    fn submit_url(&mut self, request_id: String, decision: UrlDecision, cx: &mut Context<Self>) {
        self.submit_url_decision(request_id, decision, cx);
    }

    fn pick_question_choice(
        &mut self,
        field_id: &str,
        option_id: String,
        option_index: usize,
        cx: &mut Context<Self>,
    ) {
        SubagentSheet::pick_question_choice(self, field_id, option_id, option_index, cx);
    }

    fn set_question_step(&mut self, next_step: usize, cx: &mut Context<Self>) {
        SubagentSheet::set_question_step(self, next_step, cx);
    }

    fn set_question_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        SubagentSheet::set_question_collapsed(self, collapsed, cx);
    }

    fn confirm_question_step(&mut self, cx: &mut Context<Self>) {
        SubagentSheet::confirm_question_step(self, cx);
    }

    fn cancel_question_prompt(&mut self, cx: &mut Context<Self>) {
        SubagentSheet::cancel_question_prompt(self, cx);
    }

    fn copy_question_code(&mut self, code: SharedString, cx: &mut Context<Self>) {
        cx.emit(SubagentSheetEvent::ChatEvent(Box::new(
            ChatViewEvent::CopyText(code),
        )));
    }
}

impl Render for SubagentSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fg_muted = cx.theme().fg_muted;
        let accent = cx.theme().accent;
        let has_rows = self.chat_view.read(cx).row_count() > 0;

        let body: AnyElement = if self.loading && !has_rows {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .text_size(px(13.0))
                .text_color(fg_muted)
                .child(
                    DotPulseSpinner::new("subagent-sheet-loading-dots")
                        .size(px(15.0))
                        .color(accent),
                )
                .child(tr!(cx, "subagent.loading"))
                .into_any_element()
        } else if !has_rows {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .text_size(px(13.0))
                .text_color(fg_muted)
                .child(tr!(cx, "subagent.empty"))
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(self.chat_view.clone())
                .into_any_element()
        };

        let header = self.render_header(cx);
        let metadata_bar = self.metadata_bar.clone();

        let needs_you = self
            .cross_agent_needs_you(cx)
            .map(|alert| self.render_needs_you_banner(alert, cx));

        let scoped_prompts = self.render_scoped_prompts(cx);

        let switcher_dropdown = self
            .switcher_open
            .then(|| self.render_switcher_dropdown(cx));

        let weak_close = cx.weak_entity();

        let mut drawer = BottomSheet::new("subagent-sheet")
            .min_height(px(280.0))
            .backdrop_px(px(12.0))
            .backdrop_pt(px(12.0))
            .specular_top(false)
            .focus_handle(self.focus_handle.clone())
            .panel_debug_selector(|| "subagent-sheet-drawer".to_string())
            .backdrop_debug_selector(|| "subagent-sheet-backdrop".to_string())
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_panel_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                if this.switcher_open {
                    this.switcher_open = false;

                    cx.notify();
                }
            }))
            .on_close(move |_window, cx| {
                let _ = weak_close.update(cx, |_this, cx| {
                    cx.emit(SubagentSheetEvent::Close);
                });
            })
            .child(header)
            .child(metadata_bar);

        if let Some(banner) = needs_you {
            drawer = drawer.child(banner);
        }

        drawer = drawer.child(body);

        if let Some(prompts) = scoped_prompts {
            drawer = drawer.child(prompts);
        }

        if let Some(dropdown) = switcher_dropdown {
            drawer = drawer.child(dropdown);
        }

        drawer
    }
}

fn placeholder_summary(subagent_id: SubagentId) -> SubagentSummary {
    SubagentSummary {
        subagent_id,
        parent_subagent_id: None,
        turn: 0,
        label: String::new(),
        agent_type: None,
        model: None,
        effort: None,
        status: SubagentStatus::Unknown,
        started_at_ms: 0,
        settled_at_ms: None,
        tokens: None,
        tool_count: None,
        current_operation: None,
        last_message: None,
        error: None,
        is_background: false,
        can_stop: false,
        has_transcript: true,
    }
}
