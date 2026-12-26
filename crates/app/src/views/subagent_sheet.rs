//! Bottom sheet drawer for inspecting a subagent's live or persisted transcript,
//! navigating nested subagent trees, and answering subagent-scoped approvals.

use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, SharedString, Styled,
    Subscription, Task, Window, div, px,
};
use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_chat::SubagentStreamHandle;
use nmd_chat_core::TranscriptStreamKey;
use nmd_chat_ui::{
    ChatTranscriptHost, ChatView, ChatViewEvent, HtmlDocumentLoader, ImageByteLoader,
    PromptCardsPanel, PromptCardsPanelEvent, PromptCardsPanelStyle, SubagentHeaderHandlers,
    SubagentHeaderProps, SubagentMetadataBar, SubagentSwitcherHandlers, SubagentSwitcherProps,
    SubagentTreeGroupSet, display_subagent_label, render_cross_agent_needs_you_banner,
    render_subagent_sheet_header, render_subagent_tree_switcher,
};
use nmd_i18n::tr;
use nmd_protocol::chat::{
    PermissionDecision, PermissionPrompt, QuestionDecision, QuestionPrompt, SubagentStatus,
    SubagentStreamEvent, SubagentSummary, TranscriptItem, UrlDecision, UrlPrompt,
};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_ui::{ActiveTheme, BottomSheet, DotPulseSpinner};
use tokio::sync::broadcast;

use super::chat_stream::{
    ChatViewHostConfig, prepend_history_page, spawn_bound_chat_view, spawn_prompt_cards_panel,
};
use super::settings_helpers::observe_theme_locale;
use crate::app_runtime::{
    AppRuntime, DEFAULT_HISTORY_TAIL_SIZE, HISTORY_PAGE_SIZE, OpenedSubagent,
};
use crate::app_state::WindowRuntimeState;
use crate::shortcuts::FindInChat;
use crate::utils::{BroadcastBatch, fetch_background_task_output_into_pane, recv_broadcast_batch};

#[derive(Clone, Debug)]
pub(crate) enum SubagentSheetEvent {
    Close,
    FocusSheet,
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
    InvalidUrl {
        title: SharedString,
        detail: SharedString,
    },
}

pub(crate) struct SubagentSheetInit {
    pub bridge: AppRuntime,
    pub chat_id: ChatId,
    pub subagent_id: SubagentId,
    pub workspace_name: SharedString,
    pub workspace_root: Option<SharedString>,
    pub image_loader: Option<ImageByteLoader>,
    pub html_loader: Option<HtmlDocumentLoader>,
    pub chat_width: ChatWidthPreference,
    pub auto_load_external_images: bool,
    pub window_runtime: Entity<WindowRuntimeState>,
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
    bridge: AppRuntime,
    chat_id: ChatId,
    active_subagent_id: SubagentId,
    summary: SubagentSummary,
    all_subagents: Vec<SubagentSummary>,
    pending_permissions: Vec<PermissionPrompt>,
    pending_questions: Vec<QuestionPrompt>,
    pending_url_elicitations: Vec<UrlPrompt>,
    prompt_cards: Entity<PromptCardsPanel>,
    chat_view: Entity<ChatView>,
    chat_host: ChatTranscriptHost,
    metadata_bar: Entity<SubagentMetadataBar>,
    stream_handle: Option<SubagentStreamHandle>,
    stream_task: Option<Task<()>>,
    open_generation: u64,
    loading: bool,
    stopping: bool,
    switcher_open: bool,
    expanded_tree_sections: SubagentTreeGroupSet,
    window_visible: bool,
    frame_rate_limit: FrameRateLimit,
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

        let (window_visible, frame_rate_limit) = {
            let rt = init.window_runtime.read(cx);
            (rt.window_visible(), rt.frame_rate_limit())
        };

        let view_config = ChatViewHostConfig {
            workspace_root: init.workspace_root,
            image_loader: init.image_loader.clone(),
            html_loader: init.html_loader,
            render_window: None,
            display_refresh_interval: None,
            frame_rate_limit,
            auto_load_external_images: init.auto_load_external_images,
            window_visible,
            side_chat_action_enabled: true,
            compact_subagent_mode: true,
            suppress_empty_hint: false,
        };

        let (chat_host, chat_view) = spawn_bound_chat_view(
            init.chat_id.clone(),
            init.workspace_name,
            init.chat_width,
            &view_config,
            cx,
        );

        chat_view.update(cx, |view, cx| {
            view.set_subagent_stream(init.subagent_id.clone(), cx);
        });

        let chat_sub = cx.subscribe(&chat_view, |this, _view, event, cx| {
            this.handle_chat_view_event(event, cx);
        });
        let metadata_bar =
            cx.new(|cx| SubagentMetadataBar::new(initial_summary.clone(), window_visible, cx));

        let prompt_cards =
            spawn_prompt_cards_panel(PromptCardsPanelStyle::SubagentSheet, init.image_loader, cx);

        let prompt_cards_sub =
            cx.subscribe(&prompt_cards, |_this, _panel, event, cx| match event {
                PromptCardsPanelEvent::RespondPermission {
                    request_id,
                    decision,
                } => cx.emit(SubagentSheetEvent::RespondPermission {
                    request_id: request_id.clone(),
                    decision: decision.clone(),
                }),
                PromptCardsPanelEvent::RespondQuestion {
                    request_id,
                    decision,
                } => cx.emit(SubagentSheetEvent::RespondQuestion {
                    request_id: request_id.clone(),
                    decision: decision.clone(),
                }),
                PromptCardsPanelEvent::RespondUrl {
                    request_id,
                    decision,
                } => cx.emit(SubagentSheetEvent::RespondUrl {
                    request_id: request_id.clone(),
                    decision: *decision,
                }),
                PromptCardsPanelEvent::CopyCode(code) => {
                    cx.emit(SubagentSheetEvent::ChatEvent(Box::new(
                        ChatViewEvent::CopyText(code.clone()),
                    )));
                }
                PromptCardsPanelEvent::InvalidUrl { title, detail } => {
                    cx.emit(SubagentSheetEvent::InvalidUrl {
                        title: title.clone(),
                        detail: detail.clone(),
                    });
                }
                PromptCardsPanelEvent::OpenSubagent(_) | PromptCardsPanelEvent::HeightChanged => {}
            });

        let window_runtime_sub = cx.observe(&init.window_runtime, |this, rt, cx| {
            let rt = *rt.read(cx);

            if this.window_visible != rt.window_visible() {
                this.window_visible = rt.window_visible();
                this.chat_view.update(cx, |view, cx| {
                    view.set_window_visible(this.window_visible, cx);
                });
                this.sync_metadata_bar(cx);
            }

            if this.frame_rate_limit != rt.frame_rate_limit() {
                this.frame_rate_limit = rt.frame_rate_limit();
                this.chat_view.update(cx, |view, cx| {
                    view.set_frame_rate_limit(this.frame_rate_limit, cx);
                });
            }
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);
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
            prompt_cards,
            chat_view,
            chat_host,
            metadata_bar,
            stream_handle: None,
            stream_task: None,
            open_generation: 0,
            loading: true,
            stopping: false,
            switcher_open: false,
            expanded_tree_sections: SubagentTreeGroupSet::default(),
            window_visible,
            frame_rate_limit,
            focus_handle,
            _subscriptions: vec![
                chat_sub,
                prompt_cards_sub,
                window_runtime_sub,
                theme_sub,
                locale_sub,
            ],
        };
        sheet.sync_prompt_cards(cx);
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

    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.chat_view.read(cx).row_count() == 0 {
            return;
        }
        self.chat_view.update(cx, |view, cx| {
            view.open_find(window, cx);
        });
    }

    pub(crate) fn close_find_if_open(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.chat_view.read(cx).is_find_open() {
            return false;
        }

        self.chat_view.update(cx, |view, cx| {
            view.close_find(cx);
        });

        true
    }

    pub(crate) fn set_chat_width(&mut self, width: ChatWidthPreference, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |view, cx| {
            view.set_chat_width(width, cx);
        });
    }

    pub(crate) fn set_auto_load_external_images(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |view, cx| {
            view.set_auto_load_external_images(enabled, cx);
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
        self.pending_permissions = pending_permissions;
        self.pending_questions = pending_questions;
        self.pending_url_elicitations = pending_url_elicitations;
        self.sync_prompt_cards(cx);
        self.sync_metadata_bar(cx);
        cx.notify();
    }

    pub(crate) fn clear_permission_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.prompt_cards.update(cx, |panel, cx| {
            panel.clear_permission_submitting(request_id, cx);
        });
    }

    pub(crate) fn clear_question_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.prompt_cards.update(cx, |panel, cx| {
            panel.clear_question_submitting(request_id, cx);
        });
    }

    pub(crate) fn clear_url_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.prompt_cards.update(cx, |panel, cx| {
            panel.clear_url_submitting(request_id, cx);
        });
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
        self.chat_view.update(cx, |view, cx| {
            view.set_subagent_stream(subagent_id.clone(), cx);
        });

        if let Some(found) = self
            .all_subagents
            .iter()
            .find(|item| item.subagent_id == subagent_id)
        {
            self.summary = found.clone();
        } else {
            self.summary = placeholder_summary(subagent_id.clone());
        }

        self.sync_prompt_cards(cx);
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

        self.summary = opened.summary;
        self.active_subagent_id = opened.subagent_id;

        if !self.summary.status.is_active() {
            self.stopping = false;
        }

        let prepared_view = opened.prepared_view;
        let active_subagent = self.active_subagent_id.clone();
        self.chat_view.update(cx, |view, cx| {
            view.set_subagent_stream(active_subagent, cx);
            view.apply_preparsed_snapshot(prepared_view, cx);
        });
        let receiver = opened.handle.take_receiver();
        self.stream_handle = Some(opened.handle);
        self.stream_task = receiver.map(|rx| self.spawn_stream_pump(generation, rx, cx));
        self.sync_prompt_cards(cx);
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
                match recv_broadcast_batch(&mut rx, Some(64)).await {
                    BroadcastBatch::Items { items, lagged } => {
                        let keep_going = this
                            .update(cx, |this, cx| {
                                if this.open_generation != generation {
                                    return false;
                                }

                                this.apply_stream_events(items, cx);

                                if lagged {
                                    let target = this.active_subagent_id.clone();
                                    this.open_target(target, false, cx);
                                    return false;
                                }

                                true
                            })
                            .unwrap_or(false);

                        if !keep_going {
                            break;
                        }
                    }
                    BroadcastBatch::Lagged => {
                        let _ = this.update(cx, |this, cx| {
                            if this.open_generation == generation {
                                let target = this.active_subagent_id.clone();
                                this.open_target(target, false, cx);
                            }
                        });

                        break;
                    }
                    BroadcastBatch::Closed => break,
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

                        self.chat_view.update(cx, |view, cx| {
                            view.set_subagent_stream(to_subagent_id.clone(), cx);
                        });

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
            self.sync_prompt_cards(cx);
            self.sync_metadata_bar(cx);
            cx.notify();
        }
    }

    fn handle_chat_view_event(&mut self, event: &ChatViewEvent, cx: &mut Context<Self>) {
        match event {
            ChatViewEvent::CopyText(_)
            | ChatViewEvent::QuoteSelection(_)
            | ChatViewEvent::AskInSideChat(_)
            | ChatViewEvent::SendToTerminal(_)
            | ChatViewEvent::AddFileReference(_)
            | ChatViewEvent::OpenUrl(_)
            | ChatViewEvent::OpenFile(_)
            | ChatViewEvent::RevealFile(_)
            | ChatViewEvent::OpenImageLightbox(_)
            | ChatViewEvent::OpenMermaidLightbox(_)
            | ChatViewEvent::ImageActionNotice(_) => {
                cx.emit(SubagentSheetEvent::ChatEvent(Box::new(event.clone())));
            }
            ChatViewEvent::OpenSubagent { subagent_id, .. } => {
                self.switch_subagent(subagent_id.clone(), cx);
            }
            ChatViewEvent::StopSubagent { subagent_id, .. } => {
                cx.emit(SubagentSheetEvent::StopSubagent(subagent_id.clone()));
            }
            ChatViewEvent::LoadOlderHistory {
                before_index,
                request_epoch,
                ..
            } => {
                self.load_older_subagent_page(*before_index, *request_epoch, cx);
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
                    fetch_background_task_output_into_pane(
                        &self.bridge,
                        self.chat_id.clone(),
                        task,
                        pane_weak,
                        target_id,
                        cx,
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
            ChatViewEvent::FocusComposer => {
                cx.emit(SubagentSheetEvent::FocusSheet);
            }
            ChatViewEvent::OpenParentChat(_)
            | ChatViewEvent::ProceedArtifact { .. }
            | ChatViewEvent::OpenArtifact { .. }
            | ChatViewEvent::ReopenAsyncQuestion { .. }
            | ChatViewEvent::ForkTurn { .. }
            | ChatViewEvent::RewindTurn { .. }
            | ChatViewEvent::SlotsChanged { .. }
            | ChatViewEvent::MetricsChanged { .. }
            | ChatViewEvent::PlanDockedChanged { .. }
            | ChatViewEvent::SubagentsDockedChanged { .. }
            | ChatViewEvent::MinimapChanged { .. }
            | ChatViewEvent::FindQueryChanged { .. }
            | ChatViewEvent::LoadEarlierFindMatch { .. } => {}
        }
    }

    fn load_older_subagent_page(
        &self,
        before_index: usize,
        request_epoch: u64,
        cx: &mut Context<Self>,
    ) {
        let chat_view_weak = self.chat_view.downgrade();
        let chat_id = self.chat_id.clone();
        let subagent_id = self.active_subagent_id.clone();
        let stream = TranscriptStreamKey::Subagent {
            chat_id: chat_id.clone(),
            subagent_id: subagent_id.clone(),
        };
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
                    let _ = chat_view_weak.update(async_cx, |view, cx| {
                        view.finish_older_history_load(request_epoch, cx);
                    });
                    return;
                }

                match page_snapshot {
                    Some(prepared) => {
                        let _ = chat_view_weak.update(async_cx, |view, cx| {
                            let _ = prepend_history_page(
                                view,
                                stream,
                                request_epoch,
                                before_index,
                                prepared,
                                cx,
                            );
                        });
                    }
                    None => {
                        let _ = chat_view_weak.update(async_cx, |view, cx| {
                            view.finish_older_history_load(request_epoch, cx);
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

    fn sync_prompt_cards(&self, cx: &mut Context<Self>) {
        let permissions: Vec<PermissionPrompt> = self
            .pending_permissions
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
            .cloned()
            .collect();

        let questions: Vec<QuestionPrompt> = self
            .pending_questions
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
            .cloned()
            .collect();

        let urls: Vec<UrlPrompt> = self
            .pending_url_elicitations
            .iter()
            .filter(|item| item.subagent_id.as_ref() == Some(&self.active_subagent_id))
            .cloned()
            .collect();

        self.prompt_cards.update(cx, |panel, cx| {
            panel.sync(permissions, questions, urls, cx);
        });
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key == "escape" {
            cx.stop_propagation();

            if self.close_find_if_open(cx) {
                window.focus(&self.focus_handle, cx);
                return;
            }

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
                    .filter(|q| q.blocks_turn())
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
                .filter(|q| q.blocks_turn())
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
                submitting_permissions: self.prompt_cards.read(cx).submitting_permissions(),
                expanded_tree_sections: self.expanded_tree_sections,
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
                        this.prompt_cards.update(cx, |panel, cx| {
                            panel.submit_permission(req_id, decision, cx);
                        });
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
            self.chat_host
                .render_stage(self.chat_view.clone(), None)
                .into_any_element()
        };

        let header = self.render_header(cx);
        let metadata_bar = self.metadata_bar.clone();
        let needs_you = self
            .cross_agent_needs_you(cx)
            .map(|alert| self.render_needs_you_banner(alert, cx));
        let has_scoped_prompts = !self.prompt_cards.read(cx).is_empty();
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

        if has_scoped_prompts {
            drawer = drawer.child(self.prompt_cards.clone());
        }
        if let Some(dropdown) = switcher_dropdown {
            drawer = drawer.child(dropdown);
        }

        div()
            .absolute()
            .inset_0()
            .on_action(cx.listener(|this, _: &FindInChat, window, cx| {
                this.open_find(window, cx);
            }))
            .child(drawer)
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

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, WindowAppearance};
    use nmd_i18n::{ResolvedLocale, UiLocale};
    use nmd_protocol::chat::{QuestionPromptDeliveryMode, QuestionPromptSource};
    use tempfile::TempDir;

    use super::*;

    #[gpui::test]
    async fn subagent_sheet_ignores_async_questions_for_needs_you_banner(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_tokio::init(cx);
            nmd_ui::init(cx, WindowAppearance::Light);
            UiLocale::init(cx, ResolvedLocale::En);
        });

        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let subagent_id = SubagentId::from("sa-1");

        let summary = SubagentSummary {
            subagent_id: subagent_id.clone(),
            label: "Worker".into(),
            status: SubagentStatus::Running,
            ..placeholder_summary(subagent_id.clone())
        };

        let async_main = QuestionPrompt {
            question_request_id: "async-main".into(),
            source: QuestionPromptSource::AsyncMessage,
            delivery_mode: QuestionPromptDeliveryMode::Async,
            source_message_id: Some("msg-1".into()),
            tool_call_id: None,
            message: None,
            questions: Vec::new(),
            subagent_id: None,
            subagent_label: None,
        };

        let async_subagent = QuestionPrompt {
            question_request_id: "async-sa".into(),
            subagent_id: Some(subagent_id.clone()),
            subagent_label: Some("Worker".into()),
            ..async_main.clone()
        };

        let blocking_main = QuestionPrompt {
            question_request_id: "rpc-main".into(),
            source: QuestionPromptSource::ElicitationForm,
            delivery_mode: QuestionPromptDeliveryMode::Optional,
            source_message_id: None,
            ..async_main.clone()
        };

        let (sheet, visual) = cx.add_window_view({
            let subagent_id = subagent_id.clone();
            let summary = summary.clone();
            let async_main = async_main.clone();
            let async_subagent = async_subagent.clone();

            move |_window, cx| {
                let window_runtime = cx.new(|_| WindowRuntimeState::new(FrameRateLimit::default()));

                SubagentSheet::new(
                    SubagentSheetInit {
                        bridge: runtime,
                        chat_id: ChatId::from("chat-1"),
                        subagent_id,
                        workspace_name: "NiuMaDev".into(),
                        workspace_root: None,
                        image_loader: None,
                        html_loader: None,
                        chat_width: ChatWidthPreference::default(),
                        auto_load_external_images: false,
                        window_runtime,
                        all_subagents: vec![summary],
                        pending_permissions: Vec::new(),
                        pending_questions: vec![async_main, async_subagent],
                        pending_url_elicitations: Vec::new(),
                    },
                    cx,
                )
            }
        });
        visual.run_until_parked();

        assert!(
            visual
                .debug_bounds("subagent-sheet-needs-you-banner")
                .is_none()
        );
        assert!(!sheet.read_with(visual, |s, _| s.has_attention_for(&subagent_id)));

        sheet.update(visual, |sheet, cx| {
            sheet.sync_parent_slots(
                vec![summary],
                Vec::new(),
                vec![async_main, blocking_main],
                Vec::new(),
                cx,
            );
        });

        visual.run_until_parked();

        assert!(
            visual
                .debug_bounds("subagent-sheet-needs-you-banner")
                .is_some()
        );
    }
}
