//! Bottom sheet drawer for inspecting a subagent's live or persisted transcript,
//! navigating nested subagent trees, and answering subagent-scoped approvals.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
    relative,
};
use nmd_chat_ui::{
    ChatView, ChatViewEvent, ImageByteLoader, ImageLightboxRequest, MermaidLightboxRequest,
    format_compact_tokens, format_subagent_elapsed, subagent_status_colors,
    subagent_status_icon_for, subagent_status_label,
};
use nmd_protocol::chat::{
    PermissionOptionKind, PermissionPrompt, QuestionPrompt, SubagentStatus, SubagentStreamEvent,
    SubagentSummary, TranscriptItem, UrlPrompt, is_client_mcp_approval_option_id,
};
use nmd_protocol::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_runtime::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use nmd_runtime::subagent_coordinator::SubagentStreamHandle;
use nmd_ui::{
    ActiveTheme, AgentDotSpinner, AnimatedDisclosureSet, Badge, Button, Disableable, Icon,
    IconName, Theme, UiLocale, UiSize, UiTone, blend_hsla, tooltip_text, tr,
};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use super::prompt_cards::{
    OTHER_OPTION_SENTINEL, PromptSubagentContext, QuestionCardHandlers, QuestionDisclosureState,
    QuestionDraftState, QuestionInputCallbackEvent, is_safe_http_url, render_permission_card,
    render_question_card, render_url_card,
};
use crate::runtime_bridge::{
    DEFAULT_HISTORY_TAIL_SIZE, HISTORY_PAGE_SIZE, OpenedSubagent, RuntimeBridge,
};

const MAX_SWITCHER_DEPTH: usize = 8;
const TREE_SECTION_VISIBLE_LIMIT: usize = 8;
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
    CopyText(SharedString),
    QuoteSelection(SharedString),
    SendToTerminal(SharedString),
    AddFileReference(SharedString),
    OpenUrl(SharedString),
    OpenFile(SharedString),
    RevealFile(SharedString),
    OpenImageLightbox(ImageLightboxRequest),
    OpenMermaidLightbox(MermaidLightboxRequest),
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
    stream_handle: Option<SubagentStreamHandle>,
    stream_task: Option<Task<()>>,
    open_generation: u64,
    loading: bool,
    stopping: bool,
    switcher_open: bool,
    expanded_tree_sections: HashSet<SubagentTreeGroup>,
    window_visible: bool,
    elapsed_ticker: Option<Task<()>>,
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
            stream_handle: None,
            stream_task: None,
            open_generation: 0,
            loading: true,
            stopping: false,
            switcher_open: false,
            expanded_tree_sections: HashSet::new(),
            window_visible,
            elapsed_ticker: None,
            focus_handle,
            _subscriptions: vec![chat_sub, theme_sub, locale_sub],
        };

        sheet.sync_question_draft(cx);
        sheet.sync_elapsed_ticker(cx);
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

        self.sync_elapsed_ticker(cx);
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
        self.sync_elapsed_ticker(cx);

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
        self.sync_elapsed_ticker(cx);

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
        self.sync_elapsed_ticker(cx);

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
            self.sync_elapsed_ticker(cx);

            cx.notify();
        }
    }

    fn handle_chat_view_event(&mut self, event: &ChatViewEvent, cx: &mut Context<Self>) {
        match event {
            ChatViewEvent::CopyText(text) => cx.emit(SubagentSheetEvent::CopyText(text.clone())),
            ChatViewEvent::QuoteSelection(text) => {
                cx.emit(SubagentSheetEvent::QuoteSelection(text.clone()))
            }
            ChatViewEvent::SendToTerminal(command) => {
                cx.emit(SubagentSheetEvent::SendToTerminal(command.clone()))
            }
            ChatViewEvent::AddFileReference(path) => {
                cx.emit(SubagentSheetEvent::AddFileReference(path.clone()))
            }
            ChatViewEvent::OpenUrl(url) => cx.emit(SubagentSheetEvent::OpenUrl(url.clone())),
            ChatViewEvent::OpenFile(path) => cx.emit(SubagentSheetEvent::OpenFile(path.clone())),
            ChatViewEvent::RevealFile(path) => {
                cx.emit(SubagentSheetEvent::RevealFile(path.clone()))
            }
            ChatViewEvent::OpenImageLightbox(req) => {
                cx.emit(SubagentSheetEvent::OpenImageLightbox(req.clone()))
            }
            ChatViewEvent::OpenMermaidLightbox(req) => {
                cx.emit(SubagentSheetEvent::OpenMermaidLightbox(req.clone()))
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

    fn should_tick_elapsed(&self) -> bool {
        self.window_visible && self.summary.status.is_active()
    }

    fn sync_elapsed_ticker(&mut self, cx: &mut Context<Self>) {
        if !self.should_tick_elapsed() {
            self.elapsed_ticker = None;

            return;
        }

        if self.elapsed_ticker.is_some() {
            return;
        }

        self.elapsed_ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;

                let keep_running = this
                    .update(cx, |this, cx| {
                        if !this.should_tick_elapsed() {
                            this.elapsed_ticker = None;

                            return false;
                        }

                        cx.notify();

                        true
                    })
                    .unwrap_or(false);

                if !keep_running {
                    break;
                }
            }
        }));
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
        for perm in &self.pending_permissions {
            if perm.subagent_id.as_ref() != Some(&self.active_subagent_id) {
                return Some(self.build_needs_you_alert(
                    perm.subagent_id.as_ref(),
                    perm.subagent_label.as_deref(),
                    cx,
                ));
            }
        }

        for question in &self.pending_questions {
            if question.subagent_id.as_ref() != Some(&self.active_subagent_id) {
                return Some(self.build_needs_you_alert(
                    question.subagent_id.as_ref(),
                    question.subagent_label.as_deref(),
                    cx,
                ));
            }
        }

        for url in &self.pending_url_elicitations {
            if url.subagent_id.as_ref() != Some(&self.active_subagent_id) {
                return Some(self.build_needs_you_alert(
                    url.subagent_id.as_ref(),
                    url.subagent_label.as_deref(),
                    cx,
                ));
            }
        }

        None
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
                    .map(|item| display_summary_label(item, cx))
            })
            .unwrap_or_else(|| tr!(cx, "subagent.default_label"));

        NeedsYouAlert {
            target: NeedsYouTarget::Subagent(other_id.clone()),
            label: resolved,
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let current_label = display_summary_label(&self.summary, cx);

        let mut left = div().flex().items_center().gap(px(6.0)).min_w_0().flex_1();

        if let Some(parent_id) = self.summary.parent_subagent_id.clone() {
            let parent_label = self
                .all_subagents
                .iter()
                .find(|item| item.subagent_id == parent_id)
                .map(|item| display_summary_label(item, cx))
                .unwrap_or_else(|| tr!(cx, "subagent.default_label"));

            let hover_bg = theme.bg_control_hover;
            let parent_selector = parent_id.clone();

            left = left.child(
                div()
                    .id("subagent-sheet-parent-breadcrumb")
                    .debug_selector(move || {
                        format!("subagent-sheet-parent:{}", parent_selector.as_str())
                    })
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_shrink_0()
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .text_size(px(12.0))
                    .text_color(theme.fg_secondary)
                    .tooltip(tooltip_text(tr!(
                        cx,
                        "subagent.back_to_parent",
                        parent = parent_label.clone()
                    )))
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                        this.switch_subagent(parent_id.clone(), cx);
                    }))
                    .child(
                        Icon::new(IconName::ChevronLeft)
                            .size(px(13.0))
                            .color(theme.fg_muted),
                    )
                    .child(
                        div()
                            .max_w(px(140.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(parent_label),
                    ),
            );
        }

        let switcher_hover_bg = theme.bg_control_hover;

        left = left.child(
            div()
                .id("subagent-sheet-switcher-trigger")
                .debug_selector(|| "subagent-sheet-switcher-trigger".to_string())
                .flex()
                .items_center()
                .gap(px(7.0))
                .min_w_0()
                .h(px(30.0))
                .px(px(10.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(if self.switcher_open {
                    theme.accent_border
                } else {
                    theme.border_subtle
                })
                .bg(if self.switcher_open {
                    theme.bg_control_hover
                } else {
                    theme.bg_control
                })
                .cursor_pointer()
                .hover(move |s| s.bg(switcher_hover_bg))
                .tooltip(tooltip_text(tr!(cx, "subagent.switch_agent")))
                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                    this.switcher_open = !this.switcher_open;

                    cx.notify();
                }))
                .child(subagent_status_icon_for(
                    SharedString::from(format!(
                        "subagent-sheet-hdr-status-{}",
                        self.active_subagent_id.as_str()
                    )),
                    self.summary.status,
                    self.has_attention_for(&self.active_subagent_id),
                    false,
                    px(13.5),
                    theme,
                ))
                .child(
                    div()
                        .min_w_0()
                        .max_w(px(280.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(current_label),
                )
                .child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(13.0))
                        .color(theme.fg_muted),
                ),
        );

        let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        if self.summary.status.is_active() && self.summary.can_stop {
            let stop_id = self.active_subagent_id.clone();

            right = right.child(
                div()
                    .debug_selector(|| "subagent-sheet-stop-btn".to_string())
                    .child(
                        Button::new(
                            "subagent-sheet-stop",
                            if self.stopping {
                                tr!(cx, "subagent.stopping")
                            } else {
                                tr!(cx, "subagent.stop")
                            },
                        )
                        .size(UiSize::Xs)
                        .danger()
                        .icon(IconName::Square)
                        .disabled(self.stopping)
                        .on_click(cx.listener(
                            move |this, _ev, _window, cx| {
                                if !this.stopping {
                                    this.stopping = true;

                                    cx.emit(SubagentSheetEvent::StopSubagent(stop_id.clone()));
                                    cx.notify();
                                }
                            },
                        )),
                    ),
            );
        }

        let close_hover_bg = theme.bg_control_hover;

        right = right.child(
            div()
                .id("subagent-sheet-close-btn")
                .debug_selector(|| "subagent-sheet-close-btn".to_string())
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.0))
                .rounded(px(7.0))
                .cursor_pointer()
                .hover(move |s| s.bg(close_hover_bg))
                .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                    cx.emit(SubagentSheetEvent::Close);
                }))
                .child(
                    Icon::new(IconName::X)
                        .size(px(14.5))
                        .color(theme.fg_secondary),
                ),
        );

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(left)
            .child(right)
            .into_any_element()
    }

    fn render_metadata_bar(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (status_fg, status_bg) = subagent_status_colors(self.summary.status, theme);

        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .px(px(14.0))
            .py(px(7.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control.opacity(0.45))
            .child(
                div()
                    .px(px(7.0))
                    .py(px(1.5))
                    .rounded_full()
                    .bg(status_bg)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(status_fg)
                    .child(subagent_status_label(self.summary.status, cx)),
            );

        if let Some(elapsed) = format_subagent_elapsed(&self.summary, now_ms()) {
            row = row.child(render_meta_chip(elapsed, false, theme));
        }

        if let Some(agent_type) = self
            .summary
            .agent_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            row = row.child(render_meta_chip(
                SharedString::from(agent_type.to_string()),
                false,
                theme,
            ));
        }

        if let Some(model) = self
            .summary
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            row = row.child(render_meta_chip(
                SharedString::from(model.to_string()),
                true,
                theme,
            ));
        }

        if let Some(effort) = self
            .summary
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            row = row.child(render_meta_chip(
                SharedString::from(effort.to_string()),
                false,
                theme,
            ));
        }

        if let Some(tools) = self.summary.tool_count.filter(|&count| count > 0) {
            let label = if tools == 1 {
                tr!(cx, "subagent.tools_one")
            } else {
                tr!(cx, "subagent.tools_many", count = tools)
            };

            row = row.child(render_meta_chip(label, false, theme));
        }

        if let Some(tokens) = self.summary.tokens.filter(|&count| count > 0) {
            row = row.child(render_meta_chip(
                tr!(
                    cx,
                    "subagent.tokens_compact",
                    tokens = format_compact_tokens(tokens)
                ),
                false,
                theme,
            ));
        }

        row.into_any_element()
    }

    fn render_needs_you_banner(&self, alert: NeedsYouAlert, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let target = alert.target;

        div()
            .debug_selector(|| "subagent-sheet-needs-you-banner".to_string())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .w_full()
            .px(px(14.0))
            .py(px(7.0))
            .border_b_1()
            .border_color(blend_hsla(theme.border_subtle, theme.warn, 0.45))
            .bg(theme.warn_soft)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .min_w_0()
                    .flex_1()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(13.5))
                            .color(theme.warn),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "subagent.needs_you", label = alert.label)),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "subagent-sheet-needs-you-jump".to_string())
                    .flex_shrink_0()
                    .child(
                        Button::new(
                            "subagent-needs-you-jump",
                            tr!(cx, "subagent.needs_you_jump"),
                        )
                        .size(UiSize::Xs)
                        .primary()
                        .on_click(cx.listener(
                            move |this, _ev, _window, cx| match &target {
                                NeedsYouTarget::Main => cx.emit(SubagentSheetEvent::Close),
                                NeedsYouTarget::Subagent(other_id) => {
                                    this.switch_subagent(other_id.clone(), cx);
                                }
                            },
                        )),
                    ),
            )
            .into_any_element()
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
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let attention_ids: HashSet<&SubagentId> = self
            .pending_permissions
            .iter()
            .filter_map(|p| p.subagent_id.as_ref())
            .chain(
                self.pending_questions
                    .iter()
                    .filter_map(|q| q.subagent_id.as_ref()),
            )
            .chain(
                self.pending_url_elicitations
                    .iter()
                    .filter_map(|u| u.subagent_id.as_ref()),
            )
            .collect();

        let grouped_sections = group_subagent_tree(&self.all_subagents, &attention_ids);

        let mut menu = div()
            .id("subagent-sheet-switcher-menu")
            .debug_selector(|| "subagent-sheet-switcher-menu".to_string())
            .occlude()
            .flex()
            .flex_col()
            .w(px(340.0))
            .max_h(px(420.0))
            .overflow_y_scroll()
            .p(px(6.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_glass.clone())
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                div()
                    .id("subagent-switcher-main")
                    .debug_selector(|| "subagent-switcher-main".to_string())
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.emit(SubagentSheetEvent::Close);
                    }))
                    .child(
                        Icon::new(IconName::Bot)
                            .size(px(13.0))
                            .color(theme.fg_secondary),
                    )
                    .child(tr!(cx, "subagent.main_agent")),
            );

        for (group_kind, entries) in grouped_sections {
            if entries.is_empty() {
                continue;
            }

            let (section_label, section_tone) = match group_kind {
                SubagentTreeGroup::NeedsAttention => {
                    (tr!(cx, "subagent.tree_needs_attention"), UiTone::Warn)
                }
                SubagentTreeGroup::Working => (tr!(cx, "subagent.tree_working"), UiTone::Accent),
                SubagentTreeGroup::Completed => (tr!(cx, "subagent.tree_completed"), UiTone::Ok),
                SubagentTreeGroup::Cancelled => {
                    (tr!(cx, "subagent.tree_cancelled"), UiTone::Neutral)
                }
            };

            menu = menu
                .child(
                    div()
                        .w_full()
                        .h(px(1.0))
                        .my(px(4.0))
                        .bg(theme.border_subtle),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(px(8.0))
                        .py(px(3.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_muted)
                                .child(section_label),
                        )
                        .child(Badge::new(entries.len().to_string()).tone(section_tone)),
                );

            let expanded = self.expanded_tree_sections.contains(&group_kind);

            let visible_count = if expanded {
                entries.len()
            } else {
                entries.len().min(TREE_SECTION_VISIBLE_LIMIT)
            };

            for (item, depth) in entries.iter().take(visible_count) {
                let target_id = item.subagent_id.clone();
                let selector_id = item.subagent_id.clone();
                let is_current = item.subagent_id == self.active_subagent_id;
                let needs_attention = attention_ids.contains(&item.subagent_id);
                let row_hover_bg = theme.bg_control_hover;

                let mut row = div()
                    .id(SharedString::from(format!(
                        "subagent-switcher-item-{}",
                        item.subagent_id.as_str()
                    )))
                    .debug_selector(move || {
                        format!("subagent-switcher-item:{}", selector_id.as_str())
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .bg(if is_current {
                        theme.accent_soft
                    } else if needs_attention {
                        theme.warn_soft.opacity(0.40)
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(move |s| s.bg(row_hover_bg))
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                        this.switch_subagent(target_id.clone(), cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .flex_1()
                            .child(subagent_status_icon_for(
                                SharedString::from(format!(
                                    "subagent-tree-icon-{}",
                                    item.subagent_id.as_str()
                                )),
                                item.status,
                                needs_attention,
                                false,
                                px(12.0),
                                theme,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(12.5))
                                    .font_weight(if is_current {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(theme.fg_primary)
                                    .child(display_summary_label(item, cx)),
                            ),
                    );

                if is_current {
                    row = row.child(
                        Icon::new(IconName::Check)
                            .size(px(12.5))
                            .color(theme.accent),
                    );
                }

                let mut node_block = div().flex().flex_col().gap(px(3.0)).w_full().child(row);

                // Inline amber attention approval box directly inside the tree!
                if let Some(perm) = self
                    .pending_permissions
                    .iter()
                    .find(|p| p.subagent_id.as_ref() == Some(&item.subagent_id))
                {
                    let req_id_approve = perm.permission_request_id.clone();
                    let req_id_deny = perm.permission_request_id.clone();

                    let submitting = self
                        .submitting_permissions
                        .contains(&perm.permission_request_id);

                    let approve_option = perm
                        .options
                        .iter()
                        .find(|o| {
                            o.kind == PermissionOptionKind::AllowOnce
                                && !is_client_mcp_approval_option_id(&o.option_id)
                        })
                        .or_else(|| {
                            perm.options.iter().find(|o| {
                                o.kind == PermissionOptionKind::AllowAlways
                                    && !is_client_mcp_approval_option_id(&o.option_id)
                            })
                        })
                        .map(|o| o.option_id.clone());

                    let deny_option = perm
                        .options
                        .iter()
                        .find(|o| {
                            matches!(
                                o.kind,
                                PermissionOptionKind::RejectOnce
                                    | PermissionOptionKind::RejectAlways
                            )
                        })
                        .map(|o| o.option_id.clone());

                    let mut actions = div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

                    if let Some(opt_id) = approve_option {
                        let req_id = req_id_approve.clone();

                        actions = actions.child(
                            div()
                                .debug_selector({
                                    let id = item.subagent_id.clone();

                                    move || format!("subagent-tree-approve:{}", id.as_str())
                                })
                                .child(
                                    Button::new(
                                        SharedString::from(format!(
                                            "tree-approve-{}",
                                            perm.permission_request_id
                                        )),
                                        tr!(cx, "subagent.tree_approve"),
                                    )
                                    .primary()
                                    .size(UiSize::Xs)
                                    .disabled(submitting)
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();

                                            this.submit_permission_decision(
                                                req_id.clone(),
                                                PermissionDecision::Selected {
                                                    option_id: opt_id.clone(),
                                                },
                                                cx,
                                            );
                                        },
                                    )),
                                ),
                        );
                    }

                    actions = actions.child(
                        div()
                            .debug_selector({
                                let id = item.subagent_id.clone();

                                move || format!("subagent-tree-deny:{}", id.as_str())
                            })
                            .child(
                                Button::new(
                                    SharedString::from(format!(
                                        "tree-deny-{}",
                                        perm.permission_request_id
                                    )),
                                    tr!(cx, "subagent.tree_deny"),
                                )
                                .danger()
                                .size(UiSize::Xs)
                                .disabled(submitting)
                                .on_click(cx.listener(
                                    move |this, _ev: &ClickEvent, _window, cx| {
                                        cx.stop_propagation();

                                        let decision = match &deny_option {
                                            Some(opt_id) => PermissionDecision::Selected {
                                                option_id: opt_id.clone(),
                                            },
                                            None => PermissionDecision::Cancelled,
                                        };

                                        this.submit_permission_decision(
                                            req_id_deny.clone(),
                                            decision,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    );

                    node_block = node_block.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .mx(px(4.0))
                            .mb(px(3.0))
                            .px(px(8.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.warn.opacity(0.42))
                            .bg(theme.warn_soft)
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(perm.title.clone()),
                            )
                            .child(actions),
                    );
                }

                // Vertical guide-line indentation for nested child subagents (`depth > 0`).
                let wrapped: AnyElement = if *depth > 0 {
                    let indent_px = (*depth as f32) * 14.0;

                    div()
                        .pl(px(indent_px))
                        .w_full()
                        .child(
                            div()
                                .pl(px(8.0))
                                .border_l_1()
                                .border_color(theme.border_subtle)
                                .w_full()
                                .child(node_block),
                        )
                        .into_any_element()
                } else {
                    node_block.into_any_element()
                };

                menu = menu.child(wrapped);
            }

            if !expanded && entries.len() > TREE_SECTION_VISIBLE_LIMIT {
                let remaining = entries.len() - TREE_SECTION_VISIBLE_LIMIT;

                menu = menu.child(
                    div()
                        .id(SharedString::from(format!("tree-show-more-{group_kind:?}")))
                        .px(px(8.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                            this.expanded_tree_sections.insert(group_kind);

                            cx.notify();
                        }))
                        .child(tr!(cx, "subagent.tree_show_more", count = remaining)),
                );
            }
        }

        div()
            .absolute()
            .top(px(46.0))
            .left(px(14.0))
            .child(menu)
            .into_any_element()
    }

    fn render_scoped_prompts(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mut cards = Vec::new();

        let hidden_pill_ctx = PromptSubagentContext {
            hide_pill: true,
            on_open_subagent: None,
        };

        for prompt in self
            .pending_permissions
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
        {
            let entity = cx.entity().clone();

            let submitting = self
                .submitting_permissions
                .contains(&prompt.permission_request_id);

            cards.push(render_permission_card(
                prompt,
                submitting,
                Rc::new(move |request_id, decision, _window, cx| {
                    entity.update(cx, |this, cx| {
                        this.submit_permission_decision(request_id, decision, cx);
                    });
                }),
                &hidden_pill_ctx,
                cx,
            ));
        }

        let scoped_questions_count = self
            .pending_questions
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
            .count();

        if let Some(prompt) = self.scoped_question()
            && let Some(draft) = &self.question_draft
        {
            let entity_pick = cx.entity().clone();
            let entity_step = cx.entity().clone();
            let entity_collapse = cx.entity().clone();
            let entity_confirm = cx.entity().clone();
            let entity_cancel = cx.entity().clone();
            let entity_copy = cx.entity().clone();
            let key = SharedString::from(QUESTION_DISCLOSURE_KEY);

            let disclosure = QuestionDisclosureState {
                open: self.question_disclosure.is_open(&key),
                mounted: self.question_disclosure.is_mounted(&key),
                initial_open: self.question_disclosure.initial_open(&key),
            };

            let handlers = QuestionCardHandlers {
                on_pick_choice: Rc::new(move |field_id, option_id, option_index, window, cx| {
                    let is_other = option_id == OTHER_OPTION_SENTINEL;

                    entity_pick.update(cx, |this, cx| {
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
                }),
                on_set_step: Rc::new(move |next_step, _window, cx| {
                    entity_step.update(cx, |this, cx| {
                        this.set_question_step(next_step, cx);
                    });
                }),
                on_set_collapsed: Rc::new(move |collapsed, _window, cx| {
                    entity_collapse.update(cx, |this, cx| {
                        this.set_question_collapsed(collapsed, cx);
                    });
                }),
                on_height_change: Rc::new(|_height, _window, _cx| {}),
                on_confirm_step: Rc::new(move |_window, cx| {
                    entity_confirm.update(cx, |this, cx| {
                        this.confirm_question_step(cx);
                    });
                }),
                on_cancel: Rc::new(move |_window, cx| {
                    entity_cancel.update(cx, |this, cx| {
                        this.cancel_question_prompt(cx);
                    });
                }),
                on_copy_code: Rc::new(move |code, _window, cx| {
                    entity_copy.update(cx, |_this, cx| {
                        cx.emit(SubagentSheetEvent::CopyText(code));
                    });
                }),
            };

            cards.push(render_question_card(
                prompt,
                scoped_questions_count,
                draft,
                disclosure,
                handlers,
                &hidden_pill_ctx,
                cx,
            ));
        }

        for prompt in self
            .pending_url_elicitations
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
        {
            let entity = cx.entity().clone();

            let submitting = self
                .submitting_urls
                .contains(&prompt.elicitation_request_id);

            cards.push(render_url_card(
                prompt,
                submitting,
                Rc::new(move |request_id, decision, _window, cx| {
                    entity.update(cx, |this, cx| {
                        this.submit_url_decision(request_id, decision, cx);
                    });
                }),
                &hidden_pill_ctx,
                cx,
            ));
        }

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

impl Render for SubagentSheet {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fg_muted = cx.theme().fg_muted;
        let accent = cx.theme().accent;
        let border_strong = cx.theme().border_strong;
        let bg_canvas = cx.theme().bg_canvas;
        let shadow_dialog = cx.theme().shadow_dialog.clone();
        let backdrop_dialog = cx.theme().backdrop_dialog;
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
                    AgentDotSpinner::new("subagent-sheet-loading-dots")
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
        let metadata_bar = self.render_metadata_bar(cx);

        let needs_you = self
            .cross_agent_needs_you(cx)
            .map(|alert| self.render_needs_you_banner(alert, cx));

        let scoped_prompts = self.render_scoped_prompts(cx);

        let switcher_dropdown = self
            .switcher_open
            .then(|| self.render_switcher_dropdown(cx));

        let mut drawer = div()
            .id("subagent-sheet-drawer")
            .debug_selector(|| "subagent-sheet-drawer".to_string())
            .occlude()
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .h(relative(0.84))
            .min_h(px(280.0))
            .rounded_t(px(14.0))
            .border_t_1()
            .border_x_1()
            .border_color(border_strong)
            .bg(bg_canvas)
            .shadow(shadow_dialog)
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();

                if this.switcher_open {
                    this.switcher_open = false;

                    cx.notify();
                }
            }))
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

        div()
            .id("subagent-sheet-backdrop")
            .debug_selector(|| "subagent-sheet-backdrop".to_string())
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .justify_end()
            .px(px(12.0))
            .pt(px(12.0))
            .bg(backdrop_dialog)
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(SubagentSheetEvent::Close);
            }))
            .child(drawer)
    }
}

fn display_summary_label(summary: &SubagentSummary, cx: &App) -> SharedString {
    if summary.label.trim().is_empty() {
        tr!(cx, "subagent.default_label")
    } else {
        SharedString::from(summary.label.clone())
    }
}

fn render_meta_chip(label: SharedString, mono: bool, theme: &Theme) -> AnyElement {
    let mut chip = div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .text_size(px(11.0))
        .text_color(theme.fg_secondary);

    if mono {
        chip = chip.font_family(theme.mono_font_family.clone());
    }

    chip.child(label).into_any_element()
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SubagentTreeGroup {
    NeedsAttention,
    Working,
    Completed,
    Cancelled,
}

/// Groups a flattened subagent tree into ordered status buckets:
/// `NeedsAttention -> Working -> Completed -> Cancelled`.
pub(crate) fn group_subagent_tree<'a>(
    all_subagents: &'a [SubagentSummary],
    attention_ids: &HashSet<&SubagentId>,
) -> Vec<(SubagentTreeGroup, Vec<(&'a SubagentSummary, usize)>)> {
    let flat = flatten_subagent_tree(all_subagents);

    let mut needs_attention = Vec::new();
    let mut working = Vec::new();
    let mut completed = Vec::new();
    let mut cancelled = Vec::new();

    for (summary, depth) in flat {
        let bucket = if attention_ids.contains(&summary.subagent_id) {
            SubagentTreeGroup::NeedsAttention
        } else if summary.status.is_active() {
            SubagentTreeGroup::Working
        } else if matches!(
            summary.status,
            SubagentStatus::Stopped | SubagentStatus::Failed
        ) {
            SubagentTreeGroup::Cancelled
        } else {
            SubagentTreeGroup::Completed
        };

        match bucket {
            SubagentTreeGroup::NeedsAttention => needs_attention.push((summary, depth)),
            SubagentTreeGroup::Working => working.push((summary, depth)),
            SubagentTreeGroup::Completed => completed.push((summary, depth)),
            SubagentTreeGroup::Cancelled => cancelled.push((summary, depth)),
        }
    }

    vec![
        (SubagentTreeGroup::NeedsAttention, needs_attention),
        (SubagentTreeGroup::Working, working),
        (SubagentTreeGroup::Completed, completed),
        (SubagentTreeGroup::Cancelled, cancelled),
    ]
}

/// Flattens a flat list of `SubagentSummary` into depth-indented preorder tree entries,
/// guarding against cycles and capping depth at `MAX_SWITCHER_DEPTH`.
pub(crate) fn flatten_subagent_tree(
    all_subagents: &[SubagentSummary],
) -> Vec<(&SubagentSummary, usize)> {
    let known_ids: HashSet<&SubagentId> = all_subagents.iter().map(|s| &s.subagent_id).collect();

    let mut children_by_parent: HashMap<&SubagentId, Vec<&SubagentSummary>> = HashMap::new();
    let mut roots = Vec::new();

    for summary in all_subagents {
        match summary.parent_subagent_id.as_ref() {
            Some(parent_id)
                if known_ids.contains(parent_id) && parent_id != &summary.subagent_id =>
            {
                children_by_parent
                    .entry(parent_id)
                    .or_default()
                    .push(summary);
            }
            _ => roots.push(summary),
        }
    }

    let mut out = Vec::with_capacity(all_subagents.len());
    let mut visited = HashSet::with_capacity(all_subagents.len());

    for root in roots {
        visit_subagent_tree(root, 0, &children_by_parent, &mut visited, &mut out);
    }

    // Include any disconnected cycle entries so no subagent is hidden from the switcher.
    for summary in all_subagents {
        if !visited.contains(&summary.subagent_id) {
            visit_subagent_tree(summary, 0, &children_by_parent, &mut visited, &mut out);
        }
    }

    out
}

fn visit_subagent_tree<'a>(
    node: &'a SubagentSummary,
    depth: usize,
    children_by_parent: &HashMap<&'a SubagentId, Vec<&'a SubagentSummary>>,
    visited: &mut HashSet<&'a SubagentId>,
    out: &mut Vec<(&'a SubagentSummary, usize)>,
) {
    if !visited.insert(&node.subagent_id) {
        return;
    }

    out.push((node, depth.min(MAX_SWITCHER_DEPTH)));

    if depth >= MAX_SWITCHER_DEPTH {
        return;
    }

    if let Some(children) = children_by_parent.get(&node.subagent_id) {
        for child in children {
            visit_subagent_tree(child, depth + 1, children_by_parent, visited, out);
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_summary(id: &str, parent: Option<&str>, label: &str) -> SubagentSummary {
        let mut s = placeholder_summary(SubagentId::from(id));

        s.parent_subagent_id = parent.map(SubagentId::from);
        s.label = label.to_string();

        s
    }

    #[test]
    fn flatten_subagent_tree_orders_nested_hierarchy_and_guards_cycles() {
        let items = vec![
            mk_summary("root-1", None, "Root 1"),
            mk_summary("child-1", Some("root-1"), "Child 1"),
            mk_summary("grand-1", Some("child-1"), "Grand 1"),
            mk_summary("root-2", None, "Root 2"),
            mk_summary("cyc-a", Some("cyc-b"), "Cycle A"),
            mk_summary("cyc-b", Some("cyc-a"), "Cycle B"),
        ];

        let flat: Vec<(&str, usize)> = flatten_subagent_tree(&items)
            .into_iter()
            .map(|(s, depth)| (s.subagent_id.as_str(), depth))
            .collect();

        assert_eq!(
            flat,
            vec![
                ("root-1", 0),
                ("child-1", 1),
                ("grand-1", 2),
                ("root-2", 0),
                ("cyc-a", 0),
                ("cyc-b", 1),
            ]
        );
    }

    #[test]
    fn group_subagent_tree_partitions_attention_working_completed_and_cancelled() {
        let mut att = mk_summary("sa-att", None, "Needs approval");

        att.status = SubagentStatus::Running;

        let mut work = mk_summary("sa-work", None, "Working");

        work.status = SubagentStatus::Running;

        let mut done = mk_summary("sa-done", None, "Completed");

        done.status = SubagentStatus::Completed;

        let mut stopped = mk_summary("sa-stop", None, "Stopped");

        stopped.status = SubagentStatus::Stopped;

        let items = vec![done, stopped, work, att];
        let att_id = SubagentId::from("sa-att");
        let attention: HashSet<&SubagentId> = HashSet::from([&att_id]);

        let grouped = group_subagent_tree(&items, &attention);

        assert_eq!(grouped.len(), 4);
        assert_eq!(grouped[0].0, SubagentTreeGroup::NeedsAttention);
        assert_eq!(grouped[0].1.len(), 1);
        assert_eq!(grouped[0].1[0].0.subagent_id.as_str(), "sa-att");

        assert_eq!(grouped[1].0, SubagentTreeGroup::Working);
        assert_eq!(grouped[1].1.len(), 1);
        assert_eq!(grouped[1].1[0].0.subagent_id.as_str(), "sa-work");

        assert_eq!(grouped[2].0, SubagentTreeGroup::Completed);
        assert_eq!(grouped[2].1.len(), 1);
        assert_eq!(grouped[2].1[0].0.subagent_id.as_str(), "sa-done");

        assert_eq!(grouped[3].0, SubagentTreeGroup::Cancelled);
        assert_eq!(grouped[3].1.len(), 1);
        assert_eq!(grouped[3].1[0].0.subagent_id.as_str(), "sa-stop");
    }
}
