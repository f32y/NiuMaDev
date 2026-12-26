//! Self-contained side-chat view hosting a live `ChatView`, interactive prompt cards,
//! compact action header (stop / promote / delete), and multi-turn composer.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AnyView, AnyWindowHandle, App, AppContext, ClickEvent, Context, Div, Edges, Entity,
    EventEmitter, FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, WeakEntity, Window, div, px,
};
use nmd_app_core::{
    CancelTurnTarget, ConfirmKind, ConfirmSpec, InteractionSurface, LifecycleEffect, LifecyclePlan,
    LifecycleRequest, PromptSubmitPlan, PromptSurface, ToastMessage, plan_cancel_turn_target,
    plan_lifecycle,
};
use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_chat_ui::{
    ChatTranscriptHost, ChatView, ChatViewEvent, PromptCardsPanel, PromptCardsPanelEvent,
    PromptCardsPanelStyle,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatPhase, RewoundPromptDraft, ViewSlots};
use nmd_protocol::state::ChatWidthPreference;
use nmd_protocol::trust::WorkspaceTrustPrepareResult;
use nmd_storage::preferences::SendShortcut;
use nmd_storage::provider::ProviderConfig;
use nmd_ui::{
    ActiveTheme, Button, ButtonVariant, Disableable, DotPulseSpinner, Icon, IconButton, IconName,
    StyledExt, TextAreaEvent, TextAreaView, TextInputEvent, Theme, UiSize, center_box,
    h_between_gap, h_flex, h_stack, text_el, tooltip_text, v_flex, v_stack,
};

use super::super::ShellOverlayState;
use super::super::app_actions::{
    PendingTrustCheck, PreparedPromptSubmit, PromptPayload, cancel_turn, copy_text_with_toast,
    dispatch_prompt_response, emit_ok_toast, execute_artifact_proceed,
    handle_common_chat_view_event, handle_invalid_url, iter_prompt_batch, prepare_prompt_submit,
    push_optimistic_user_message, reopen_async_question, submit_prompt_to_runtime,
};
use super::super::chat_draft::{ChatDraftController, insert_quote_into_input};
use super::super::chat_stream::{
    ChatStreamAttachment, StreamAttachmentEvent, spawn_bound_chat_view,
    spawn_load_older_history_page, spawn_prompt_cards_panel,
};
use super::super::composer_view::map_submit_shortcut;
use super::super::workspace_view::chat_session_host::{
    PromptResponsePayload, WindowRuntimeMirror, clear_panel_prompt_submitting,
    focus_handle_deferred, load_background_task_output_for_view, require_chat_provider,
    rollback_optimistic_message, starting_provider_status_label, sync_prompt_cards_from_slots,
};
use super::super::workspace_view::trust_modal_host::PendingTrustApproval;
use crate::app_state::{AppState, SideChatEntry};
use crate::shortcuts::{
    ACTION_CHAT_FIND, FindInChat, is_escape_bound_to_stop_generation, tooltip_for_action,
};

#[derive(Clone)]
pub(crate) enum SideChatPaneEvent {
    ChatViewEvent(Box<ChatViewEvent>),
    PromoteRequested { side_chat_id: ChatId },
    DeleteRequested { side_chat_id: ChatId },
    TrustApprovalNeeded(Box<PendingTrustApproval>),
}

pub(crate) struct SideChatPaneInit {
    pub parent_chat_id: ChatId,
    pub entry: SideChatEntry,
    pub workspace_name: String,
    pub workspace_root: Option<SharedString>,
    pub window_handle: AnyWindowHandle,
}

pub(crate) struct SideChatPane {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    parent_chat_id: ChatId,
    entry: SideChatEntry,
    workspace_root: Option<SharedString>,
    chat_host: ChatTranscriptHost,
    chat_view: Entity<ChatView>,
    prompt_cards: Entity<PromptCardsPanel>,
    input: Entity<TextAreaView>,
    draft: ChatDraftController,
    has_draft_text: bool,
    phase: ChatPhase,
    last_title: String,
    last_error: Option<String>,
    pending_delete: Option<ConfirmSpec<LifecycleEffect>>,
    pending_trust_check: Option<PendingTrustCheck>,
    next_trust_check_gen: u64,
    promoting: bool,
    send_shortcut: SendShortcut,
    chat_width: ChatWidthPreference,
    last_settings_revision: u64,
    window_handle: AnyWindowHandle,
    window_runtime: WindowRuntimeMirror,
    stream: ChatStreamAttachment,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SideChatPaneEvent> for SideChatPane {}

impl SideChatPane {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        init: SideChatPaneInit,
        cx: &mut Context<Self>,
    ) -> Self {
        let (bridge, prefs, last_settings_revision, initial_draft, window_runtime_entity) = {
            let s = store.read(cx);
            let p = s.preferences();

            (
                s.runtime().clone(),
                (p.send_shortcut, p.chat_width, p.auto_load_external_images),
                s.settings_revision(),
                s.draft_for_chat(&init.entry.chat_id)
                    .map(|draft| draft.text.clone())
                    .filter(|text| !text.is_empty()),
                s.window_runtime().clone(),
            )
        };

        let (send_shortcut, chat_width, auto_load_external_images) = prefs;

        let window_runtime = WindowRuntimeMirror::from_entity(&window_runtime_entity, cx);
        let image_loader = bridge.image_byte_loader(cx);

        let workspace_root = init.workspace_root.clone();

        let mut view_config = window_runtime.chat_view_config(
            init.workspace_root,
            init.window_handle,
            auto_load_external_images,
        );
        view_config.image_loader = Some(image_loader.clone());
        view_config.html_loader = Some(bridge.html_document_loader());
        view_config.suppress_empty_hint = true;

        let (chat_host, chat_view) = spawn_bound_chat_view(
            init.entry.chat_id.clone(),
            init.workspace_name,
            chat_width,
            &view_config,
            cx,
        );

        let prompt_cards =
            spawn_prompt_cards_panel(PromptCardsPanelStyle::SubagentSheet, Some(image_loader), cx);
        let placeholder = tr!(cx, "side_chat.input_placeholder");

        let input = cx.new(|cx| {
            TextAreaView::new(cx)
                .frameless(true)
                // 4px top/bottom padding + 20px line height = 28px single-line height, matching
                // the 28px send/stop button.
                .content_padding(Edges {
                    top: px(4.0),
                    right: px(10.0),
                    bottom: px(4.0),
                    left: px(4.0),
                })
                .min_lines(1)
                .max_lines(5)
                .submit_shortcut(map_submit_shortcut(send_shortcut))
                .placeholder(placeholder)
        });

        let initial_has_draft = initial_draft.as_deref().is_some_and(|draft_text| {
            input.update(cx, |i, cx| i.set_text_and_emit(draft_text, None, cx));
            !draft_text.trim().is_empty()
        });

        let _subscriptions = vec![
            cx.subscribe(&chat_view, |this, _, event, cx| {
                this.handle_chat_view_event(event, cx);
            }),
            cx.subscribe(&prompt_cards, |this, _, event, cx| {
                this.handle_prompt_cards_event(event, cx);
            }),
            cx.subscribe(&input, |this, _, event, cx| {
                this.handle_text_input_event(event, cx);
            }),
            cx.subscribe(&input, |this, _, event: &TextAreaEvent, cx| match event {
                TextAreaEvent::UpAtEmpty | TextAreaEvent::UpAtTop => this.step_history(true, cx),
                TextAreaEvent::DownAtBottom => this.step_history(false, cx),
                _ => {}
            }),
            cx.observe(&store, |this, store, cx| {
                this.handle_store_update(store, cx)
            }),
            cx.observe(&window_runtime_entity, |this, rt, cx| {
                let view = this.chat_view.clone();
                this.window_runtime.sync_views(*rt.read(cx), &[view], cx);
            }),
            cx.observe_global::<Theme>(|_, cx| cx.notify()),
            cx.observe_global::<UiLocale>(|this, cx| {
                let next_placeholder = tr!(cx, "side_chat.input_placeholder");
                this.input
                    .update(cx, |i, cx| i.set_placeholder(next_placeholder, cx));
                cx.notify();
            }),
        ];

        let (initial_phase, initial_title) = (init.entry.phase, init.entry.title.clone());
        cx.on_release(|this, cx| this.flush_pending_draft(cx))
            .detach();

        let mut pane = Self {
            store,
            overlays,
            parent_chat_id: init.parent_chat_id,
            entry: init.entry,
            workspace_root,
            chat_host,
            chat_view,
            prompt_cards,
            input,
            draft: ChatDraftController::default(),
            has_draft_text: initial_has_draft,
            phase: initial_phase,
            last_title: initial_title,
            last_error: None,
            pending_delete: None,
            pending_trust_check: None,
            next_trust_check_gen: 0,
            promoting: false,
            send_shortcut,
            chat_width,
            last_settings_revision,
            window_handle: init.window_handle,
            window_runtime,
            stream: ChatStreamAttachment::detached(),
            _subscriptions,
        };
        pane.attach_stream(cx);

        pane.draft.load_history(
            pane.entry.chat_id.clone(),
            &bridge,
            |this| &mut this.draft,
            |this, cx| this.sync_history_capture(cx),
            cx,
        );

        pane
    }

    fn sync_history_capture(&self, cx: &mut Context<Self>) {
        self.draft
            .history
            .sync_text_area_capture(&self.input, true, cx);
    }

    fn update_runtime_state(
        &self,
        phase: Option<ChatPhase>,
        title: Option<String>,
        activity_ms: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.store.update(cx, |store, cx| {
            store.update_side_chat_runtime_state(
                &self.parent_chat_id,
                &self.entry.chat_id,
                phase,
                title,
                activity_ms,
                cx,
            );
        });
    }

    fn clear_draft_input(
        &mut self,
        window: Option<&Window>,
        non_empty_text: bool,
        cx: &mut Context<Self>,
    ) {
        let cleared = if let Some(window) = window {
            self.draft.clear_input_silently(&self.input, window, cx);
            true
        } else {
            let input_entity = self.input.clone();
            let prev = self.draft.set_suppress_persist(true);

            let ok = self
                .window_handle
                .update(cx, |_, window, cx| {
                    input_entity.update(cx, |i, cx| i.clear(window, cx));
                })
                .is_ok();

            self.draft.set_suppress_persist(prev);

            ok
        };

        if cleared || non_empty_text {
            let chat_id = self.entry.chat_id.clone();
            self.draft.clear_persisted(Some(&chat_id), &self.store, cx);
        }

        if cleared && self.has_draft_text {
            self.has_draft_text = false;
            cx.notify();
        }
    }

    fn handle_chat_view_event(&mut self, event: &ChatViewEvent, cx: &mut Context<Self>) {
        if handle_common_chat_view_event(
            &self.overlays,
            event,
            Some(&self.entry.cwd),
            self.workspace_root.as_deref(),
            cx,
        ) {
            return;
        }

        match event {
            ChatViewEvent::FocusComposer => {
                focus_handle_deferred(self.window_handle, self.input.focus_handle(cx), false, cx);
            }
            ChatViewEvent::QuoteSelection(text) => {
                if self.insert_quote(text.as_ref(), None, cx) {
                    focus_handle_deferred(
                        self.window_handle,
                        self.input.focus_handle(cx),
                        true,
                        cx,
                    );

                    emit_ok_toast(&self.overlays, ToastMessage::SideChatQuotedToInput, cx);
                }
            }
            ChatViewEvent::ProceedArtifact {
                chat_id,
                artifact_id,
                title,
                ..
            } => {
                let store = self.store.clone();
                let mut pending_prompt = None;

                execute_artifact_proceed(
                    &store,
                    InteractionSurface::SideChat,
                    chat_id.clone(),
                    artifact_id.as_ref(),
                    title.as_ref(),
                    cx,
                    |_chat_id, prompt_text, _cx| {
                        pending_prompt = Some(prompt_text);
                    },
                );

                if let Some(prompt_text) = pending_prompt {
                    self.submit_prompt(prompt_text, None, cx);
                }
            }
            ChatViewEvent::LoadBackgroundTaskOutput { chat_id, task_id } => {
                let bridge = self.store.read(cx).runtime().clone();

                load_background_task_output_for_view(
                    &bridge,
                    chat_id.clone(),
                    &self.chat_view,
                    task_id.clone(),
                    cx,
                );
            }
            ChatViewEvent::ReopenAsyncQuestion {
                chat_id,
                message_id,
            } => {
                let weak_panel = self.prompt_cards.downgrade();

                reopen_async_question(
                    &self.store,
                    &self.overlays,
                    chat_id.clone(),
                    message_id,
                    cx,
                    move |request_id, async_cx| {
                        let _ = weak_panel
                            .update(async_cx, |p, cx| p.activate_question(&request_id, cx));
                    },
                );
            }
            ChatViewEvent::LoadOlderHistory {
                chat_id,
                before_index,
                request_epoch,
            } => {
                let runtime = self.store.read(cx).runtime().clone();

                spawn_load_older_history_page(
                    &runtime,
                    self.chat_view.downgrade(),
                    chat_id.clone(),
                    *before_index,
                    *request_epoch,
                    cx,
                );
            }
            ChatViewEvent::FindQueryChanged { .. } | ChatViewEvent::LoadEarlierFindMatch { .. } => {
            }
            _ => cx.emit(SideChatPaneEvent::ChatViewEvent(Box::new(event.clone()))),
        }
    }

    fn handle_text_input_event(&mut self, event: &TextInputEvent, cx: &mut Context<Self>) {
        match event {
            TextInputEvent::Submit(text) => {
                let text = text.to_string();
                self.clear_draft_input(None, !text.trim().is_empty(), cx);
                self.submit_prompt(text, None, cx);
            }
            TextInputEvent::Changed(text) => {
                if self.draft.history.on_user_edit() {
                    self.sync_history_capture(cx);
                }

                let next_has = !text.trim().is_empty();

                if self.has_draft_text != next_has {
                    self.has_draft_text = next_has;
                    cx.notify();
                }

                let chat_id = self.entry.chat_id.clone();

                self.draft.schedule_persist(
                    &chat_id,
                    &self.input,
                    &self.store,
                    |this| &mut this.draft,
                    cx,
                );
            }
            TextInputEvent::Escape => {
                self.handle_escape(cx);
            }
        }
    }

    fn handle_store_update(&mut self, store: Entity<AppState>, cx: &mut Context<Self>) {
        let (settings_rev, next_shortcut, next_chat_width, next_auto_load) = {
            let s = store.read(cx);

            (
                s.settings_revision(),
                s.preferences().send_shortcut,
                s.preferences().chat_width,
                s.preferences().auto_load_external_images,
            )
        };

        if settings_rev == self.last_settings_revision {
            return;
        }

        self.last_settings_revision = settings_rev;

        if self.send_shortcut != next_shortcut {
            self.send_shortcut = next_shortcut;
            self.input.update(cx, |i, cx| {
                i.set_submit_shortcut(map_submit_shortcut(next_shortcut), cx);
            });
        }

        if self.chat_width != next_chat_width {
            self.chat_width = next_chat_width;
            self.chat_view
                .update(cx, |v, cx| v.set_chat_width(next_chat_width, cx));
            cx.notify();
        }

        self.chat_view.update(cx, |v, cx| {
            v.set_auto_load_external_images(next_auto_load, cx)
        });
    }

    pub(crate) fn input_focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.input.focus_handle(cx).contains_focused(window, cx)
            || self.chat_view.focus_handle(cx).contains_focused(window, cx)
    }

    pub(crate) fn focus_input(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.input.focus_handle(cx), cx);
    }

    /// Inserts a formatted Markdown blockquote into this side chat's draft input and optionally
    /// focuses it immediately.
    pub(crate) fn insert_quote(
        &mut self,
        raw_text: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        insert_quote_into_input(&self.input, raw_text, window, cx)
    }

    pub(crate) fn load_rewound_draft(
        &mut self,
        draft: &RewoundPromptDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |i, cx| {
            i.set_text_and_emit(&draft.text, Some(window), cx)
        });
        let next_has = !draft.text.trim().is_empty();

        if self.has_draft_text != next_has {
            self.has_draft_text = next_has;
            cx.notify();
        }

        self.focus_input(window, cx);
    }

    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |v, cx| v.open_find(window, cx));
    }

    pub(crate) fn chat_view(&self) -> &Entity<ChatView> {
        &self.chat_view
    }

    #[cfg(test)]
    pub(crate) fn input_view(&self) -> &Entity<TextAreaView> {
        &self.input
    }

    #[cfg(test)]
    pub(crate) fn prompt_history_len_for_test(&self) -> usize {
        self.draft.history.entries().len()
    }

    pub(crate) fn is_working(&self) -> bool {
        self.phase.is_working()
    }

    pub(crate) fn can_cancel(&self) -> bool {
        self.phase.can_cancel() || self.pending_trust_check.is_some()
    }

    pub(crate) fn set_promoting(&mut self, promoting: bool, cx: &mut Context<Self>) {
        if self.promoting != promoting {
            self.promoting = promoting;
            cx.notify();
        }
    }

    fn step_history(&mut self, up: bool, cx: &mut Context<Self>) {
        let moved = if up {
            let chat_id = self.entry.chat_id.clone();
            self.draft
                .step_history_up(Some(&chat_id), &self.input, &self.store, None, cx)
        } else {
            self.draft.step_history_down(&self.input, None, cx)
        };

        self.sync_history_capture(cx);

        if moved {
            let next_has = !self.input.read(cx).text().trim().is_empty();
            if self.has_draft_text != next_has {
                self.has_draft_text = next_has;
                cx.notify();
            }
        }
    }

    pub(crate) fn flush_pending_draft(&mut self, cx: &mut App) {
        let chat_id = self.entry.chat_id.clone();
        self.draft
            .flush_now(Some(&chat_id), &self.input, &self.store, cx);
    }

    pub(crate) fn discard_pending_draft_save(&mut self) {
        self.draft.discard_pending_save();
    }

    pub(crate) fn sync_entry(&mut self, next: &SideChatEntry, cx: &mut Context<Self>) {
        if self.entry.forked_from_turn != next.forked_from_turn
            || self.entry.provider_id != next.provider_id
            || self.entry.custom_title != next.custom_title
        {
            self.entry = next.clone();
            cx.notify();
        }
    }

    pub(crate) fn handle_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.chat_view.read(cx).is_find_open() {
            self.chat_view.update(cx, |v, cx| v.close_find(cx));
            return true;
        }

        if self.pending_delete.take().is_some() {
            cx.notify();
            return true;
        }

        if !is_escape_bound_to_stop_generation(cx) {
            return false;
        }

        let target = plan_cancel_turn_target(
            true,
            false,
            true,
            Some(&self.entry.chat_id),
            self.can_cancel(),
            None,
            false,
        );

        if matches!(target, Some(CancelTurnTarget::SideChat(_))) {
            self.stop_generation(cx);
            return true;
        }

        false
    }

    pub(crate) fn stop_generation(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_trust_check.take() {
            self.cancel_trust_prompt(pending.optimistic_entry, cx);
            return;
        }
        cancel_turn(&self.store, &self.overlays, self.entry.chat_id.clone(), cx);
    }

    pub(crate) fn complete_trust_prompt(
        &mut self,
        provider: ProviderConfig,
        primary: PromptPayload,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        followups: Vec<PromptPayload>,
        cx: &mut Context<Self>,
    ) {
        for (payload, opt) in iter_prompt_batch(primary, optimistic_entry, followups) {
            self.dispatch_prompt_submission(provider.clone(), payload, opt, cx);
        }
    }

    pub(crate) fn cancel_trust_prompt(
        &mut self,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        cx: &mut Context<Self>,
    ) {
        rollback_optimistic_message(optimistic_entry.as_ref(), cx);

        if self.phase != ChatPhase::Idle {
            self.phase = ChatPhase::Idle;
            self.update_runtime_state(Some(ChatPhase::Idle), None, None, cx);
            cx.notify();
        }
    }

    /// Submits `raw_text` to this side chat's independent runtime session.
    /// Does not touch, block, or cancel the parent conversation.
    pub(crate) fn submit_prompt(
        &mut self,
        raw_text: String,
        clear_window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        let text = raw_text.trim().to_string();

        if text.is_empty() {
            return;
        }

        self.draft.history.record_submitted(&text);
        self.sync_history_capture(cx);

        let Some((bridge, provider)) =
            require_chat_provider(&self.store, &self.overlays, &self.entry.provider_id, cx)
        else {
            return;
        };

        if !self.stream.is_live() && bridge.chat_runtime().is_some() {
            self.attach_stream(cx);
        }

        if let Some(window) = clear_window {
            self.clear_draft_input(Some(window), true, cx);
        }

        if self.last_error.take().is_some() {
            cx.notify();
        }

        let payload = PromptPayload::text_only(text);

        let PreparedPromptSubmit {
            plan, trust_task, ..
        } = prepare_prompt_submit(
            &self.store,
            &bridge,
            PromptSurface::SideChat,
            &self.entry.chat_id,
            &self.entry.workspace_id,
            &provider,
            self.phase,
            self.pending_trust_check.is_some(),
            cx,
        );

        let (start_phase, push_optimistic, show_starting_label, run_workspace_trust_check) =
            match plan {
                PromptSubmitPlan::QueueBehindPendingTrustCheck => {
                    if let Some(pending) = self.pending_trust_check.as_mut() {
                        pending.followups.push(payload);
                    }
                    return;
                }
                PromptSubmitPlan::Proceed {
                    start_phase,
                    push_optimistic,
                    show_starting_label,
                    run_workspace_trust_check,
                } => (
                    start_phase,
                    push_optimistic,
                    show_starting_label,
                    run_workspace_trust_check,
                ),
            };

        let status_label = starting_provider_status_label(show_starting_label, &provider, cx);
        let optimistic_entry = push_optimistic
            .then(|| push_optimistic_user_message(&self.chat_view, &payload, status_label, cx));

        if let Some(next_start) = start_phase {
            let next_phase = next_start.to_chat_phase();

            if self.phase != next_phase {
                self.phase = next_phase;
                self.update_runtime_state(Some(next_phase), None, None, cx);
                cx.notify();
            }
        }

        if run_workspace_trust_check
            && let Some(bg_task) = trust_task
            && let Some(workspace) = self
                .store
                .read(cx)
                .workspace_by_id(&self.entry.workspace_id)
                .cloned()
        {
            self.next_trust_check_gen = self.next_trust_check_gen.wrapping_add(1);
            let generation = self.next_trust_check_gen;
            let opt_for_cancel = optimistic_entry.clone();

            let fg_task = cx.spawn(async move |this, cx| {
                let prepared = bg_task.await;

                let _ = this.update(cx, |this, cx| {
                    let is_current = this
                        .pending_trust_check
                        .as_ref()
                        .is_some_and(|pending| pending.generation == generation);

                    if !is_current {
                        return;
                    }

                    let followups = this
                        .pending_trust_check
                        .take()
                        .map_or_else(Vec::new, |pending| pending.followups);

                    if let WorkspaceTrustPrepareResult::NeedsApproval {
                        bundle_hash,
                        previously_approved,
                        files,
                        ..
                    } = prepared
                    {
                        cx.emit(SideChatPaneEvent::TrustApprovalNeeded(Box::new(
                            PendingTrustApproval {
                                surface: PromptSurface::SideChat,
                                workspace,
                                chat_id: this.entry.chat_id.clone(),
                                workspace_id: this.entry.workspace_id.clone(),
                                provider,
                                payload,
                                followups,
                                optimistic_entry,
                                bundle_hash,
                                previously_approved,
                                files,
                            },
                        )));

                        return;
                    }

                    this.complete_trust_prompt(provider, payload, optimistic_entry, followups, cx);
                });
            });

            self.pending_trust_check = Some(PendingTrustCheck {
                generation,
                optimistic_entry: opt_for_cancel,
                followups: Vec::new(),
                _task: fg_task,
            });

            return;
        }

        self.dispatch_prompt_submission(provider, payload, optimistic_entry, cx);
    }

    fn dispatch_prompt_submission(
        &mut self,
        provider: ProviderConfig,
        payload: PromptPayload,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        cx: &mut Context<Self>,
    ) {
        let entity_weak = cx.entity().downgrade();
        let had_content = !self.chat_view.read(cx).items().is_empty();

        submit_prompt_to_runtime(
            &self.store,
            &self.overlays,
            PromptSurface::SideChat,
            self.entry.chat_id.clone(),
            self.entry.workspace_id.clone(),
            provider,
            payload,
            optimistic_entry,
            had_content,
            cx,
            move |rollback, err_text, async_cx| {
                let next_phase = rollback.next_phase;

                let _ = entity_weak.update(async_cx, |this, cx| {
                    this.phase = next_phase;
                    this.last_error = Some(err_text);
                    this.update_runtime_state(Some(next_phase), None, None, cx);
                    cx.notify();
                });
            },
        );
    }

    fn handle_prompt_cards_event(&self, event: &PromptCardsPanelEvent, cx: &mut Context<Self>) {
        if let Some((request_id, payload)) = PromptResponsePayload::from_panel_event(event) {
            let kind = payload.kind();
            let req_id = request_id.to_string();
            let req_id_clear = req_id.clone();
            let panel_weak = self.prompt_cards.downgrade();

            dispatch_prompt_response(
                &self.store,
                &self.overlays,
                self.entry.chat_id.clone(),
                req_id,
                payload,
                cx,
                move |result, async_cx| {
                    if result.is_err() {
                        let _ = panel_weak.update(async_cx, |_, cx| {
                            let panel = cx.entity().clone();
                            clear_panel_prompt_submitting(kind, &panel, &req_id_clear, cx);
                        });
                    }
                },
            );

            return;
        }

        match event {
            PromptCardsPanelEvent::InvalidUrl { title, detail } => {
                handle_invalid_url(
                    &self.overlays,
                    InteractionSurface::SideChat,
                    title.as_ref(),
                    detail.as_ref(),
                    cx,
                );
            }
            PromptCardsPanelEvent::CopyCode(code) => {
                copy_text_with_toast(
                    &self.overlays,
                    code.as_ref(),
                    ToastMessage::ChatCopied,
                    None,
                    cx,
                );
            }
            _ => {}
        }
    }

    fn attach_stream(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();

        self.stream = ChatStreamAttachment::attach(
            self.entry.chat_id.clone(),
            &self.chat_view,
            bridge,
            |this, event, cx| {
                if matches!(
                    event,
                    StreamAttachmentEvent::Attached(_) | StreamAttachmentEvent::Updated
                ) {
                    this.sync_slots_from_chat_view(cx);
                }
            },
            cx,
        );
    }

    fn sync_slots_from_chat_view(&mut self, cx: &mut Context<Self>) {
        let (slots, latest_activity_at_ms): (ViewSlots, Option<u64>) = {
            let view = self.chat_view.read(cx);
            (view.slots().clone(), view.latest_activity_at_ms())
        };

        sync_prompt_cards_from_slots(&self.prompt_cards, &slots, cx);

        let mut header_changed = false;

        if self.phase != slots.phase {
            self.phase = slots.phase;
            header_changed = true;
        }
        if self.last_error != slots.last_error {
            self.last_error = slots.last_error.clone();
            header_changed = true;
        }

        let trimmed_title = slots.title.trim();
        let next_title = (!trimmed_title.is_empty() && trimmed_title != self.last_title)
            .then(|| trimmed_title.to_string());

        if let Some(ref title) = next_title {
            self.last_title = title.clone();
        }

        if header_changed || next_title.is_some() {
            self.update_runtime_state(Some(self.phase), next_title, latest_activity_at_ms, cx);
        }

        if header_changed {
            cx.notify();
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let is_working = self.phase.is_working();

        let context_label = match self.entry.forked_from_turn {
            Some(turn) => tr!(cx, "side_chat.branched_from_turn", turn = turn),
            None => tr!(cx, "side_chat.branched_context"),
        };

        let left = h_stack(6.0)
            .min_w_0()
            .overflow_hidden()
            .child(
                Icon::new(IconName::GitFork)
                    .size(px(12.0))
                    .color(theme.fg_muted),
            )
            .child(
                text_el(11.5, theme.fg_muted, context_label)
                    .line_height(px(16.0))
                    .truncate(),
            )
            .when(is_working, |el| {
                el.child(
                    DotPulseSpinner::new("side-chat-working-spinner")
                        .size(px(5.0))
                        .color(theme.accent),
                )
            });

        let mut actions = h_stack(4.0).flex_shrink_0();

        if let Some(spec) = &self.pending_delete {
            let side_id = self.entry.chat_id.clone();
            let delete_busy =
                matches!(spec.kind, ConfirmKind::DeleteSideChat { is_busy: true, .. });

            let mut confirm_wrap = div()
                .id("side-chat-delete-confirm-wrap")
                .debug_selector(|| "side-chat-delete-confirm".to_string())
                .child(
                    Button::new(
                        "side-chat-delete-confirm",
                        tr!(cx, "side_chat.delete_confirm"),
                    )
                    .variant(ButtonVariant::Danger)
                    .size(UiSize::Xs)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pending_delete = None;
                        cx.emit(SideChatPaneEvent::DeleteRequested {
                            side_chat_id: side_id.clone(),
                        });
                    })),
                );

            if delete_busy {
                confirm_wrap =
                    confirm_wrap.tooltip(tooltip_text(tr!(cx, "side_chat.delete_busy_tooltip")));
            }

            actions = actions.child(confirm_wrap).child(
                Button::new(
                    "side-chat-delete-cancel",
                    tr!(cx, "side_chat.delete_cancel"),
                )
                .variant(ButtonVariant::Ghost)
                .size(UiSize::Xs)
                .on_click(cx.listener(|this, _, _, cx| {
                    if this.pending_delete.take().is_some() {
                        cx.notify();
                    }
                })),
            );
        } else {
            if is_working {
                actions = actions.child(
                    IconButton::new("side-chat-stop-btn", IconName::Square)
                        .size(UiSize::Xs)
                        .ghost()
                        .tooltip(tooltip_text(tr!(cx, "side_chat.stop")))
                        .on_click(cx.listener(|this, _, _, cx| this.stop_generation(cx))),
                );
            }

            let side_id_promote = self.entry.chat_id.clone();

            let promote_tip = if is_working {
                tr!(cx, "side_chat.promote_disabled_running")
            } else {
                tr!(cx, "side_chat.promote")
            };

            actions = actions
                .child(header_icon_btn(
                    "side-chat-find-btn",
                    "side-chat-find-icon-btn",
                    IconName::Search,
                    false,
                    tooltip_for_action(tr!(cx, "menu.find_in_chat"), ACTION_CHAT_FIND),
                    cx.listener(|this, _, window, cx| this.open_find(window, cx)),
                ))
                .child(header_icon_btn(
                    "side-chat-promote-btn",
                    "side-chat-promote-icon-btn",
                    IconName::ExternalLink,
                    is_working || self.promoting,
                    tooltip_text(promote_tip),
                    cx.listener(move |this, _, _, cx| {
                        if !this.phase.is_working() && !this.promoting {
                            cx.emit(SideChatPaneEvent::PromoteRequested {
                                side_chat_id: side_id_promote.clone(),
                            });
                        }
                    }),
                ))
                .child(header_icon_btn(
                    "side-chat-delete-btn",
                    "side-chat-delete-icon-btn",
                    IconName::Trash,
                    false,
                    tooltip_text(tr!(cx, "side_chat.delete")),
                    cx.listener(|this, _, _, cx| {
                        if this.pending_delete.is_none() {
                            let req = LifecycleRequest::DeleteSideChat {
                                parent_chat_id: this.parent_chat_id.clone(),
                                side_chat_id: this.entry.chat_id.clone(),
                                title: this.entry.effective_title().to_string(),
                            };

                            let plan = {
                                let store = this.store.read(cx);

                                plan_lifecycle(
                                    req,
                                    store.chats(),
                                    store.terminals(),
                                    store.side_chats_for_parent(&this.parent_chat_id),
                                    !store.workspaces().is_empty(),
                                )
                            };

                            if let LifecyclePlan::Confirm(spec) = plan {
                                this.pending_delete = Some(spec);
                                cx.notify();
                            }
                        }
                    }),
                ));
        }

        h_between_gap(8.0)
            .h(px(32.0))
            .px(px(10.0))
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(left)
            .child(actions)
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let can_send = self.has_draft_text;

        let action_btn = if self.phase.is_working() && !can_send {
            composer_action_btn(
                "side-chat-composer-stop",
                theme.danger,
                true,
                Icon::new(IconName::Square)
                    .size(px(12.0))
                    .color(theme.bg_canvas),
                tr!(cx, "side_chat.stop"),
                cx.listener(|this, _, _, cx| this.stop_generation(cx)),
            )
        } else {
            let (bg, fg) = if can_send {
                (theme.accent, theme.bg_canvas)
            } else {
                (theme.bg_control, theme.fg_muted)
            };

            composer_action_btn(
                "side-chat-composer-send",
                bg,
                can_send,
                Icon::new(IconName::ArrowUp).size(px(14.0)).color(fg),
                tr!(cx, "side_chat.send"),
                cx.listener(|this, _, window, cx| {
                    let draft = this.input.read(cx).text().to_string();
                    this.submit_prompt(draft, Some(window), cx);
                }),
            )
        };

        let mut column = v_stack(6.0).w_full().mx_auto();

        if let Some(max_w) = self.chat_width.max_width_px() {
            column = column.max_w(px(max_w as f32));
        }

        column = column
            .child(self.prompt_cards.clone())
            .when_some(self.last_error.clone(), |el, err| {
                el.child(
                    div()
                        .pad_xy(8.0, 5.0)
                        .rounded(px(6.0))
                        .bg(theme.danger_soft)
                        .text_size(px(11.5))
                        .line_height(px(15.0))
                        .text_color(theme.danger)
                        .child(err),
                )
            })
            .child(
                div()
                    .debug_selector(|| "side-chat-composer-box".to_string())
                    .flex()
                    .items_end()
                    .gap(px(6.0))
                    .pl(px(8.0))
                    .pr(px(6.0))
                    .py(px(6.0))
                    .surface(10.0, theme.border_subtle, theme.bg_panel)
                    .child(div().flex_min_w_0().child(self.input.clone()))
                    .child(action_btn),
            );

        v_flex()
            .pad_xy(10.0, 8.0)
            .flex_shrink_0()
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(column)
    }

    fn render_empty_transcript(cx: &App) -> Div {
        let theme = cx.theme();

        v_stack(8.0)
            .absolute()
            .inset_0()
            .items_center()
            .justify_center()
            .px(px(20.0))
            .child(
                center_box()
                    .size(px(36.0))
                    .surface(10.0, theme.border_subtle, theme.bg_control)
                    .child(
                        Icon::new(IconName::Sparkles)
                            .size(px(16.0))
                            .color(theme.fg_muted),
                    ),
            )
            .child(
                text_el(
                    12.5,
                    theme.fg_muted,
                    tr!(cx, "side_chat.empty_transcript_hint"),
                )
                .line_height(px(18.0))
                .font_weight(FontWeight::MEDIUM)
                .text_center(),
            )
    }
}

impl Render for SideChatPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_empty_transcript = self.chat_view.read(cx).items().is_empty() && !self.is_working();
        let stage = self.chat_host.render_stage(self.chat_view.clone(), None);
        let header = self.render_header(cx);
        let composer = self.render_composer(cx);
        let empty_overlay = is_empty_transcript.then(|| Self::render_empty_transcript(cx));

        v_flex()
            .id("side-chat-pane")
            .debug_selector(|| format!("side-chat-pane-{}", self.entry.chat_id.as_str()))
            .on_action(cx.listener(|this, _: &FindInChat, window, cx| this.open_find(window, cx)))
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().bg_canvas)
            .child(header)
            .child(
                v_flex()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(stage)
                    .children(empty_overlay),
            )
            .child(composer)
    }
}

fn header_icon_btn(
    wrap_id: &'static str,
    btn_id: &'static str,
    icon: IconName,
    disabled: bool,
    tooltip: impl Fn(&mut Window, &mut App) -> AnyView + 'static,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(wrap_id)
        .debug_selector(move || wrap_id.to_string())
        .child(
            IconButton::new(btn_id, icon)
                .size(UiSize::Xs)
                .ghost()
                .disabled(disabled)
                .tooltip(tooltip)
                .on_click(on_click),
        )
        .into_any_element()
}

fn composer_action_btn(
    id: &'static str,
    bg: Hsla,
    interactive: bool,
    icon: Icon,
    tip: SharedString,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    h_flex()
        .id(id)
        .debug_selector(move || id.to_string())
        .justify_center()
        .size(px(28.0))
        .rounded(px(7.0))
        .when(interactive, |el| {
            el.cursor_pointer().hover(|s| s.opacity(0.9))
        })
        .bg(bg)
        .tooltip(tooltip_text(tip))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(icon)
        .into_any_element()
}
