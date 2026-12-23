//! Self-contained side-chat view hosting a live `ChatView`, interactive prompt cards,
//! compact action header (stop / promote / delete), and multi-turn composer.

use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyWindowHandle, App, AppContext, Context, Edges, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use nmd_base::id::ChatId;
use nmd_chat_ui::{
    ChatTranscriptHost, ChatView, ChatViewEvent, InputHistoryNavigator, MAX_PROMPT_HISTORY_ENTRIES,
    PromptCardsPanel, PromptCardsPanelEvent, PromptCardsPanelStyle, append_quote_block,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatPatch, ChatPhase, StoredComposerDraft, ViewSlots};
use nmd_protocol::state::{ChatWidthPreference, FrameRateLimit};
use nmd_storage::preferences::SendShortcut;
use nmd_ui::{
    ActiveTheme, Button, ButtonVariant, Disableable, DotPulseSpinner, Icon, IconButton, IconName,
    TextAreaEvent, TextAreaSnapshot, TextAreaView, TextInputEvent, Theme, UiSize, tooltip_text,
};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

use super::super::ShellOverlayState;
use super::super::composer_view::{DRAFT_SAVE_DEBOUNCE, map_submit_shortcut};
use super::super::settings_helpers::OverlayToastExt;
use crate::app_runtime::{AppRuntime, AttachedChat, DEFAULT_HISTORY_TAIL_SIZE};
use crate::app_state::{AppState, SideChatEntry};
use crate::shortcuts::{ACTION_CHAT_FIND, FindInChat, tooltip_for_action};

#[derive(Clone, Debug)]
pub(crate) enum SideChatPaneEvent {
    ChatViewEvent(Box<ChatViewEvent>),
    PromoteRequested { side_chat_id: ChatId },
    DeleteRequested { side_chat_id: ChatId },
}

pub(crate) struct SideChatPaneInit {
    pub parent_chat_id: ChatId,
    pub entry: SideChatEntry,
    pub workspace_name: String,
    pub workspace_root: Option<SharedString>,
    pub window_handle: AnyWindowHandle,
    pub window_visible: bool,
    pub display_refresh_interval: Option<Duration>,
    pub frame_rate_limit: FrameRateLimit,
}

pub(crate) struct SideChatPane {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    parent_chat_id: ChatId,
    entry: SideChatEntry,
    chat_host: ChatTranscriptHost,
    chat_view: Entity<ChatView>,
    prompt_cards: Entity<PromptCardsPanel>,
    input: Entity<TextAreaView>,
    prompt_history: InputHistoryNavigator<TextAreaSnapshot>,
    has_draft_text: bool,
    draft_dirty: bool,
    suppress_draft_persist: bool,
    draft_save_task: Option<Task<()>>,
    phase: ChatPhase,
    last_title: String,
    last_error: Option<String>,
    attached_live: bool,
    confirming_delete: bool,
    promoting: bool,
    send_shortcut: SendShortcut,
    chat_width: ChatWidthPreference,
    last_settings_revision: u64,
    window_handle: AnyWindowHandle,
    window_visible: bool,
    attach_task: Option<Task<()>>,
    patch_task: Option<Task<()>>,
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
        let (
            bridge,
            send_shortcut,
            chat_width,
            auto_load_external_images,
            last_settings_revision,
            initial_draft,
        ) = {
            let s = store.read(cx);

            (
                s.runtime().clone(),
                s.preferences().send_shortcut,
                s.preferences().chat_width,
                s.preferences().auto_load_external_images,
                s.settings_revision(),
                s.draft_for_chat(&init.entry.chat_id)
                    .map(|draft| draft.text.clone())
                    .filter(|text| !text.is_empty()),
            )
        };

        let image_loader = bridge.image_byte_loader(cx);
        let html_loader = bridge.html_document_loader();
        let chat_id = init.entry.chat_id.clone();
        let chat_host = ChatTranscriptHost::new(cx);

        let chat_view = cx.new(|cx| {
            let mut view = ChatView::new(chat_id.clone(), init.workspace_name, chat_width, cx);

            view.set_workspace_root(init.workspace_root);
            view.set_image_loader(image_loader.clone());
            view.set_html_loader(html_loader);
            view.set_render_window(Some(init.window_handle));
            view.set_display_refresh_interval(init.display_refresh_interval);
            view.set_frame_rate_limit(init.frame_rate_limit, cx);
            view.set_auto_load_external_images(auto_load_external_images, cx);
            view.set_window_visible(init.window_visible, cx);
            view.set_suppress_empty_hint(true);

            view
        });

        chat_host.bind_chat(&chat_view, cx);

        let chat_sub = cx.subscribe(&chat_view, |this, _view, event, cx| match event {
            ChatViewEvent::FocusComposer => {
                let window_handle = this.window_handle;
                let input = this.input.clone();

                cx.defer(move |cx| {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        let handle = input.focus_handle(cx);

                        window.focus(&handle, cx);
                    });
                });
            }
            ChatViewEvent::ReopenAsyncQuestion {
                chat_id,
                message_id,
            } => {
                let target_msg = message_id.to_string();
                let request_id = nmd_chat_core::async_question_request_id(&target_msg);
                let runtime = this.store.read(cx).runtime().clone();
                let weak_panel = this.prompt_cards.downgrade();

                runtime.reopen_async_question(chat_id.clone(), target_msg, cx, move |res, cx| {
                    if res.is_ok() {
                        let _ = weak_panel.update(cx, |panel, cx| {
                            panel.activate_question(&request_id, cx);
                        });
                    }
                });
            }
            ChatViewEvent::FindQueryChanged { .. } | ChatViewEvent::LoadEarlierFindMatch { .. } => {
            }
            _ => {
                cx.emit(SideChatPaneEvent::ChatViewEvent(Box::new(event.clone())));
            }
        });

        let prompt_cards = cx.new(|cx| {
            let mut panel = PromptCardsPanel::new(PromptCardsPanelStyle::SubagentSheet, cx);

            panel.set_image_loader(image_loader);

            panel
        });

        let prompt_cards_sub = cx.subscribe(&prompt_cards, |this, _panel, event, cx| {
            this.handle_prompt_cards_event(event, cx);
        });

        let placeholder = tr!(cx, "side_chat.input_placeholder");
        let submit_shortcut = map_submit_shortcut(send_shortcut);

        let input = cx.new(|cx| {
            TextAreaView::new(cx)
                .frameless(true)
                // 4px top/bottom padding + 20px line height = 28px single-line height, matching
                // the 28px send/stop button so both center vertically on one line and keep the
                // button aligned with the last line after wrapping.
                .content_padding(Edges {
                    top: px(4.0),
                    right: px(10.0),
                    bottom: px(4.0),
                    left: px(4.0),
                })
                .min_lines(1)
                .max_lines(5)
                .submit_shortcut(submit_shortcut)
                .placeholder(placeholder)
        });

        let initial_has_draft = if let Some(ref draft_text) = initial_draft {
            input.update(cx, |input, cx| {
                input.set_text_and_emit(draft_text.as_str(), None, cx);
            });

            !draft_text.trim().is_empty()
        } else {
            false
        };

        let input_sub = cx.subscribe(&input, |this, _input, event, cx| match event {
            TextInputEvent::Submit(text) => {
                let text = text.to_string();
                let trimmed_non_empty = !text.trim().is_empty();
                let window_handle = this.window_handle;
                let input_entity = this.input.clone();

                let prev_suppress = this.suppress_draft_persist;

                this.suppress_draft_persist = true;

                let cleared = window_handle
                    .update(cx, |_, window, cx| {
                        input_entity.update(cx, |input, cx| {
                            input.clear(window, cx);
                        });
                    })
                    .is_ok();

                this.suppress_draft_persist = prev_suppress;

                if cleared {
                    this.clear_persisted_draft(cx);

                    if this.has_draft_text {
                        this.has_draft_text = false;

                        cx.notify();
                    }
                } else if trimmed_non_empty {
                    this.clear_persisted_draft(cx);
                }

                this.submit_prompt(text, None, cx);
            }
            TextInputEvent::Changed(text) => {
                if this.prompt_history.on_user_edit() {
                    this.sync_history_navigation_capture(cx);
                }

                let next_has = !text.trim().is_empty();

                if this.has_draft_text != next_has {
                    this.has_draft_text = next_has;

                    cx.notify();
                }

                this.schedule_draft_persist(cx);
            }
            TextInputEvent::Escape => {
                this.handle_escape(cx);
            }
        });

        let area_sub = cx.subscribe(
            &input,
            |this, _input, event: &TextAreaEvent, cx| match event {
                TextAreaEvent::UpAtEmpty | TextAreaEvent::UpAtTop => {
                    this.navigate_history_up(cx);
                }
                TextAreaEvent::DownAtBottom => {
                    this.navigate_history_down(cx);
                }
                _ => {}
            },
        );

        let store_sub = cx.observe(&store, |this, store, cx| {
            let (settings_rev, next_shortcut, next_chat_width, next_auto_load_external_images) = {
                let s = store.read(cx);

                (
                    s.settings_revision(),
                    s.preferences().send_shortcut,
                    s.preferences().chat_width,
                    s.preferences().auto_load_external_images,
                )
            };

            if settings_rev == this.last_settings_revision {
                return;
            }

            this.last_settings_revision = settings_rev;

            if this.send_shortcut != next_shortcut {
                this.send_shortcut = next_shortcut;

                this.input.update(cx, |input, cx| {
                    input.set_submit_shortcut(map_submit_shortcut(next_shortcut), cx);
                });
            }

            if this.chat_width != next_chat_width {
                this.chat_width = next_chat_width;

                this.chat_view.update(cx, |view, cx| {
                    view.set_chat_width(next_chat_width, cx);
                });

                cx.notify();
            }

            this.chat_view.update(cx, |view, cx| {
                view.set_auto_load_external_images(next_auto_load_external_images, cx);
            });
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let next_placeholder = tr!(cx, "side_chat.input_placeholder");

            this.input.update(cx, |input, cx| {
                input.set_placeholder(next_placeholder, cx);
            });

            cx.notify();
        });

        let initial_phase = init.entry.phase;
        let initial_title = init.entry.title.clone();

        cx.on_release(|this, cx| {
            this.flush_pending_draft(cx);
        })
        .detach();

        let mut pane = Self {
            store,
            overlays,
            parent_chat_id: init.parent_chat_id,
            entry: init.entry,
            chat_host,
            chat_view,
            prompt_cards,
            input,
            prompt_history: InputHistoryNavigator::default(),
            has_draft_text: initial_has_draft,
            draft_dirty: false,
            suppress_draft_persist: false,
            draft_save_task: None,
            phase: initial_phase,
            last_title: initial_title,
            last_error: None,
            attached_live: false,
            confirming_delete: false,
            promoting: false,
            send_shortcut,
            chat_width,
            last_settings_revision,
            window_handle: init.window_handle,
            window_visible: init.window_visible,
            attach_task: None,
            patch_task: None,
            _subscriptions: vec![
                chat_sub,
                prompt_cards_sub,
                input_sub,
                area_sub,
                store_sub,
                theme_sub,
                locale_sub,
            ],
        };

        pane.attach_stream(cx);
        pane.load_prompt_history(cx);

        pane
    }

    pub(crate) fn input_focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.input.focus_handle(cx).contains_focused(window, cx)
            || self.chat_view.focus_handle(cx).contains_focused(window, cx)
    }

    pub(crate) fn focus_input(&self, window: &mut Window, cx: &mut App) {
        let handle = self.input.focus_handle(cx);

        window.focus(&handle, cx);
    }

    /// Inserts a formatted Markdown blockquote into this side chat's draft input and optionally
    /// focuses it immediately.
    pub(crate) fn insert_quote(
        &mut self,
        raw_text: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        let current = self.input.read(cx).text().to_string();

        let Some(next) = append_quote_block(&current, raw_text) else {
            return false;
        };

        self.input.update(cx, |input, cx| {
            input.set_text_and_emit(next, window.as_deref(), cx);
        });

        if let Some(window) = window {
            self.focus_input(window, cx);
        }

        true
    }

    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |view, cx| {
            view.open_find(window, cx);
        });
    }

    #[cfg(test)]
    pub(crate) fn chat_view(&self) -> &Entity<ChatView> {
        &self.chat_view
    }

    #[cfg(test)]
    pub(crate) fn input_view(&self) -> &Entity<TextAreaView> {
        &self.input
    }

    #[cfg(test)]
    pub(crate) fn prompt_history_len_for_test(&self) -> usize {
        self.prompt_history.entries().len()
    }

    pub(crate) fn is_working(&self) -> bool {
        self.phase.is_working()
    }

    pub(crate) fn set_promoting(&mut self, promoting: bool, cx: &mut Context<Self>) {
        if self.promoting != promoting {
            self.promoting = promoting;

            cx.notify();
        }
    }

    fn sync_history_navigation_capture(&self, cx: &mut Context<Self>) {
        self.prompt_history
            .sync_text_area_capture(&self.input, true, cx);
    }

    fn load_prompt_history(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        let chat_id = self.entry.chat_id.clone();
        let load_fut = bridge.load_recent_user_prompts(&chat_id, MAX_PROMPT_HISTORY_ENTRIES, cx);

        cx.spawn(async move |this, cx| {
            let Ok(prompts) = load_fut.await else {
                return;
            };

            let _ = this.update(cx, |this, cx| {
                this.prompt_history.hydrate_loaded_entries(prompts);
                this.sync_history_navigation_capture(cx);
            });
        })
        .detach();
    }

    fn navigate_history_up(&mut self, cx: &mut Context<Self>) {
        if !self.prompt_history.is_browsing() {
            self.flush_pending_draft(cx);
        }

        if self.prompt_history.step_up_text_area(&self.input, None, cx) {
            self.finish_history_input_update(cx);
        } else {
            self.sync_history_navigation_capture(cx);
        }
    }

    fn navigate_history_down(&mut self, cx: &mut Context<Self>) {
        if self
            .prompt_history
            .step_down_text_area(&self.input, None, cx)
        {
            self.finish_history_input_update(cx);
        } else {
            self.sync_history_navigation_capture(cx);
        }
    }

    fn finish_history_input_update(&mut self, cx: &mut Context<Self>) {
        let next_has = !self.input.read(cx).text().trim().is_empty();

        self.sync_history_navigation_capture(cx);

        if self.has_draft_text != next_has {
            self.has_draft_text = next_has;

            cx.notify();
        }
    }

    fn schedule_draft_persist(&mut self, cx: &mut Context<Self>) {
        if self.suppress_draft_persist {
            return;
        }

        self.draft_dirty = true;

        if self.input.read(cx).text().is_empty() {
            self.flush_pending_draft(cx);

            return;
        }

        self.draft_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAFT_SAVE_DEBOUNCE).await;

            let _ = this.update(cx, |this, cx| {
                this.draft_save_task = None;

                this.flush_pending_draft(cx);
            });
        }));
    }

    pub(crate) fn flush_pending_draft(&mut self, cx: &mut App) {
        self.draft_save_task = None;

        if !self.draft_dirty {
            return;
        }

        self.draft_dirty = false;

        let chat_id = self.entry.chat_id.clone();

        let draft = StoredComposerDraft {
            text: self.input.read(cx).text().to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
        };

        self.store.update(cx, |store, _| {
            store.save_chat_draft(&chat_id, draft);
        });
    }

    pub(crate) fn discard_pending_draft_save(&mut self) {
        self.draft_save_task = None;
        self.draft_dirty = false;
    }

    fn clear_persisted_draft(&mut self, cx: &mut App) {
        self.draft_save_task = None;
        self.draft_dirty = false;

        let chat_id = self.entry.chat_id.clone();

        self.store.update(cx, |store, _| {
            store.clear_chat_draft(&chat_id);
        });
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

    pub(crate) fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        self.chat_view.update(cx, |view, cx| {
            view.set_window_visible(visible, cx);
        });
    }

    pub(crate) fn set_display_refresh_interval(
        &mut self,
        interval: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        self.chat_view.update(cx, |view, _cx| {
            view.set_display_refresh_interval(interval);
        });
    }

    pub(crate) fn set_frame_rate_limit(&mut self, limit: FrameRateLimit, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |view, cx| {
            view.set_frame_rate_limit(limit, cx);
        });
    }

    pub(crate) fn handle_escape(&mut self, cx: &mut Context<Self>) -> bool {
        if self.chat_view.read(cx).is_find_open() {
            self.chat_view.update(cx, |view, cx| {
                view.close_find(cx);
            });

            return true;
        }

        if self.confirming_delete {
            self.confirming_delete = false;

            cx.notify();

            return true;
        }

        if self.phase.is_working() {
            self.stop_generation(cx);

            return true;
        }

        false
    }

    pub(crate) fn stop_generation(&self, cx: &mut Context<Self>) {
        let runtime = self.store.read(cx).runtime().clone();

        runtime.cancel_turn(self.entry.chat_id.clone(), cx, |_, _| {});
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

        self.prompt_history.record_submitted(&text);
        self.sync_history_navigation_capture(cx);

        let (bridge, provider) = {
            let store = self.store.read(cx);

            let provider = store
                .provider_by_id(&self.entry.provider_id)
                .or_else(|| store.default_provider())
                .cloned();

            (store.runtime().clone(), provider)
        };

        let Some(provider) = provider else {
            self.overlays.toast_err("No provider configured", None, cx);

            return;
        };

        if !self.attached_live && bridge.chat_runtime().is_some() {
            self.attach_stream(cx);
        }

        if let Some(window) = clear_window {
            let prev_suppress = self.suppress_draft_persist;

            self.suppress_draft_persist = true;

            self.input.update(cx, |input, cx| {
                input.clear(window, cx);
            });

            self.suppress_draft_persist = prev_suppress;

            self.clear_persisted_draft(cx);

            if self.has_draft_text {
                self.has_draft_text = false;

                cx.notify();
            }
        }

        let is_live = bridge.is_chat_live(&self.entry.chat_id);
        let is_running = self.phase.is_working();

        let status_label = (!is_live).then(|| {
            tr!(
                cx,
                "chat.starting_provider",
                provider = provider.name.as_str()
            )
        });

        let optimistic_id = if !is_running {
            Some(self.chat_view.update(cx, |view, cx| {
                view.push_optimistic_user_message(text.clone(), status_label, cx)
            }))
        } else {
            None
        };

        if !is_running && self.phase != ChatPhase::Prompting {
            self.phase = ChatPhase::Prompting;

            self.store.update(cx, |store, cx| {
                store.update_side_chat_runtime_state(
                    &self.parent_chat_id,
                    &self.entry.chat_id,
                    Some(ChatPhase::Prompting),
                    None,
                    None,
                    cx,
                );
            });

            cx.notify();
        }

        let entity_weak = cx.entity().downgrade();
        let chat_view_weak = self.chat_view.downgrade();
        let overlays = self.overlays.clone();

        bridge.submit_prompt(
            self.entry.chat_id.clone(),
            self.entry.workspace_id.clone(),
            provider,
            text,
            Vec::new(),
            Vec::new(),
            false,
            cx,
            move |result, cx| {
                if let Err(err) = result {
                    if let Some(opt_id) = optimistic_id {
                        let _ = chat_view_weak.update(cx, |view, cx| {
                            view.rollback_optimistic_user_message(&opt_id, cx);
                        });
                    }

                    let _ = entity_weak.update(cx, |this, cx| {
                        this.sync_slots_from_chat_view(cx);
                    });

                    cx.update(|cx| {
                        let msg = tr!(cx, "side_chat.send_failed");

                        overlays.toast_err(msg, Some(SharedString::from(err.message)), cx);
                    });
                }
            },
        );
    }

    fn handle_prompt_cards_event(&self, event: &PromptCardsPanelEvent, cx: &mut Context<Self>) {
        let runtime = self.store.read(cx).runtime().clone();
        let chat_id = self.entry.chat_id.clone();

        match event {
            PromptCardsPanelEvent::RespondPermission {
                request_id,
                decision,
            } => {
                runtime.respond_permission(
                    chat_id,
                    request_id.clone(),
                    decision.clone(),
                    cx,
                    |_, _| {},
                );
            }
            PromptCardsPanelEvent::RespondQuestion {
                request_id,
                decision,
            } => {
                runtime.respond_question(
                    chat_id,
                    request_id.clone(),
                    decision.clone(),
                    cx,
                    |_, _| {},
                );
            }
            PromptCardsPanelEvent::RespondUrl {
                request_id,
                decision,
            } => {
                runtime.respond_url(chat_id, request_id.clone(), *decision, cx, |_, _| {});
            }
            PromptCardsPanelEvent::InvalidUrl { title, detail } => {
                self.overlays
                    .toast_err(title.clone(), Some(detail.clone()), cx);
            }
            PromptCardsPanelEvent::CopyCode(code) => {
                cx.emit(SideChatPaneEvent::ChatViewEvent(Box::new(
                    ChatViewEvent::CopyText(code.clone()),
                )));
            }
            PromptCardsPanelEvent::OpenSubagent(_) | PromptCardsPanelEvent::HeightChanged => {}
        }
    }

    fn attach_stream(&mut self, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        let chat_id = self.entry.chat_id.clone();
        let attach_fut = bridge.attach_chat(&chat_id, DEFAULT_HISTORY_TAIL_SIZE, cx);

        self.attach_task = Some(cx.spawn(async move |this, cx| {
            let attached = attach_fut.await;

            let _ = this.update(cx, |this, cx| {
                if let Ok(AttachedChat::Live {
                    snapshot,
                    patches_rx,
                    preparsed_markdown,
                }) = attached
                {
                    let existing_has_content = {
                        let view = this.chat_view.read(cx);

                        view.cursor().revision > 0 || !view.items().is_empty()
                    };

                    let incoming_is_empty =
                        snapshot.cursor.revision == 0 && snapshot.items.is_empty();

                    if !(existing_has_content && incoming_is_empty) {
                        this.chat_view.update(cx, |view, cx| {
                            view.apply_snapshot_with_preparsed(snapshot, preparsed_markdown, cx);
                        });
                    }

                    this.attached_live = true;
                    this.patch_task = Some(this.spawn_patch_pump(patches_rx, cx));

                    this.sync_slots_from_chat_view(cx);
                }
            });
        }));
    }

    fn spawn_patch_pump(
        &self,
        mut patches_rx: broadcast::Receiver<ChatPatch>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let view_weak = self.chat_view.downgrade();

        cx.spawn(async move |this, cx| {
            loop {
                match patches_rx.recv().await {
                    Ok(first) => {
                        let mut batch = vec![first];
                        let mut lagged = false;

                        loop {
                            match patches_rx.try_recv() {
                                Ok(next) => batch.push(next),
                                Err(TryRecvError::Empty) | Err(TryRecvError::Closed) => break,
                                Err(TryRecvError::Lagged(_)) => {
                                    lagged = true;

                                    break;
                                }
                            }
                        }

                        let apply_res =
                            view_weak.update(cx, |view, cx| view.apply_patches_batch(&batch, cx));

                        let Ok(summary) = apply_res else {
                            break;
                        };

                        let _ = this.update(cx, |this, cx| {
                            this.sync_slots_from_chat_view(cx);

                            if lagged || summary.revision_gap {
                                this.recover_stream(cx);
                            }
                        });
                    }
                    Err(RecvError::Lagged(_)) => {
                        let _ = this.update(cx, |this, cx| {
                            this.recover_stream(cx);
                        });
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        })
    }

    fn recover_stream(&mut self, cx: &mut Context<Self>) {
        let bridge: AppRuntime = self.store.read(cx).runtime().clone();
        let chat_id = self.entry.chat_id.clone();
        let attach_fut = bridge.attach_chat(&chat_id, DEFAULT_HISTORY_TAIL_SIZE, cx);

        self.attach_task = Some(cx.spawn(async move |this, cx| {
            let Ok(AttachedChat::Live {
                snapshot,
                patches_rx,
                preparsed_markdown,
            }) = attach_fut.await
            else {
                return;
            };

            let _ = this.update(cx, |this, cx| {
                this.chat_view.update(cx, |view, cx| {
                    view.apply_snapshot_with_preparsed(snapshot, preparsed_markdown, cx);
                });

                this.attached_live = true;
                this.patch_task = Some(this.spawn_patch_pump(patches_rx, cx));

                this.sync_slots_from_chat_view(cx);
            });
        }));
    }

    fn sync_slots_from_chat_view(&mut self, cx: &mut Context<Self>) {
        let (slots, latest_activity_at_ms): (ViewSlots, Option<u64>) = {
            let view = self.chat_view.read(cx);

            (view.slots().clone(), view.latest_activity_at_ms())
        };

        self.prompt_cards.update(cx, |panel, cx| {
            panel.sync(
                slots.pending_permissions.clone(),
                slots.pending_questions.clone().unwrap_or_default(),
                slots.pending_url_elicitations.clone().unwrap_or_default(),
                cx,
            );
        });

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
            self.store.update(cx, |store, cx| {
                store.update_side_chat_runtime_state(
                    &self.parent_chat_id,
                    &self.entry.chat_id,
                    Some(self.phase),
                    next_title,
                    latest_activity_at_ms,
                    cx,
                );
            });
        }

        if header_changed {
            cx.notify();
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme();
        let is_working = self.phase.is_working();
        let promote_disabled = is_working || self.promoting;

        let context_label = match self.entry.forked_from_turn {
            Some(turn) => tr!(cx, "side_chat.branched_from_turn", turn = turn),
            None => tr!(cx, "side_chat.branched_context"),
        };

        let left = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .overflow_hidden()
            .child(
                Icon::new(IconName::GitFork)
                    .size(px(12.0))
                    .color(theme.fg_muted),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(theme.fg_muted)
                    .truncate()
                    .child(context_label),
            )
            .when(is_working, |el| {
                el.child(
                    DotPulseSpinner::new("side-chat-working-spinner")
                        .size(px(5.0))
                        .color(theme.accent),
                )
            });

        let mut actions = div().flex().items_center().gap(px(4.0)).flex_shrink_0();

        if self.confirming_delete {
            let side_id = self.entry.chat_id.clone();

            actions = actions
                .child(
                    div()
                        .id("side-chat-delete-confirm-wrap")
                        .debug_selector(|| "side-chat-delete-confirm".to_string())
                        .child(
                            Button::new(
                                "side-chat-delete-confirm",
                                tr!(cx, "side_chat.delete_confirm"),
                            )
                            .variant(ButtonVariant::Danger)
                            .size(UiSize::Xs)
                            .on_click(cx.listener(
                                move |_this, _ev, _window, cx| {
                                    cx.emit(SideChatPaneEvent::DeleteRequested {
                                        side_chat_id: side_id.clone(),
                                    });
                                },
                            )),
                        ),
                )
                .child(
                    Button::new(
                        "side-chat-delete-cancel",
                        tr!(cx, "side_chat.delete_cancel"),
                    )
                    .variant(ButtonVariant::Ghost)
                    .size(UiSize::Xs)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        if this.confirming_delete {
                            this.confirming_delete = false;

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
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.stop_generation(cx);
                        })),
                );
            }

            let side_id_promote = self.entry.chat_id.clone();

            let promote_tip = if is_working {
                tr!(cx, "side_chat.promote_disabled_running")
            } else {
                tr!(cx, "side_chat.promote")
            };

            actions = actions
                .child(
                    div()
                        .id("side-chat-find-btn")
                        .debug_selector(|| "side-chat-find-btn".to_string())
                        .child(
                            IconButton::new("side-chat-find-icon-btn", IconName::Search)
                                .size(UiSize::Xs)
                                .ghost()
                                .tooltip(tooltip_for_action(
                                    tr!(cx, "menu.find_in_chat"),
                                    ACTION_CHAT_FIND,
                                ))
                                .on_click(cx.listener(|this, _ev, window, cx| {
                                    this.open_find(window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .id("side-chat-promote-btn")
                        .debug_selector(|| "side-chat-promote-btn".to_string())
                        .child(
                            IconButton::new("side-chat-promote-icon-btn", IconName::ExternalLink)
                                .size(UiSize::Xs)
                                .ghost()
                                .disabled(promote_disabled)
                                .tooltip(tooltip_text(promote_tip))
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    if !this.phase.is_working() && !this.promoting {
                                        cx.emit(SideChatPaneEvent::PromoteRequested {
                                            side_chat_id: side_id_promote.clone(),
                                        });
                                    }
                                })),
                        ),
                )
                .child(
                    div()
                        .id("side-chat-delete-btn")
                        .debug_selector(|| "side-chat-delete-btn".to_string())
                        .child(
                            IconButton::new("side-chat-delete-icon-btn", IconName::Trash)
                                .size(UiSize::Xs)
                                .ghost()
                                .tooltip(tooltip_text(tr!(cx, "side_chat.delete")))
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    if !this.confirming_delete {
                                        this.confirming_delete = true;

                                        cx.notify();
                                    }
                                })),
                        ),
                );
        }

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .h(px(32.0))
            .px(px(10.0))
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(left)
            .child(actions)
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme();
        let is_working = self.phase.is_working();
        let can_send = self.has_draft_text;

        let action_btn = if is_working && !can_send {
            div()
                .id("side-chat-composer-stop")
                .debug_selector(|| "side-chat-composer-stop".to_string())
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.0))
                .rounded(px(7.0))
                .cursor_pointer()
                .bg(theme.danger)
                .hover(|s| s.opacity(0.9))
                .tooltip(tooltip_text(tr!(cx, "side_chat.stop")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.stop_generation(cx);
                }))
                .child(
                    Icon::new(IconName::Square)
                        .size(px(12.0))
                        .color(theme.bg_canvas),
                )
        } else {
            let bg = if can_send {
                theme.accent
            } else {
                theme.bg_control
            };

            let fg = if can_send {
                theme.bg_canvas
            } else {
                theme.fg_muted
            };

            div()
                .id("side-chat-composer-send")
                .debug_selector(|| "side-chat-composer-send".to_string())
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.0))
                .rounded(px(7.0))
                .when(can_send, |el| el.cursor_pointer().hover(|s| s.opacity(0.9)))
                .bg(bg)
                .tooltip(tooltip_text(tr!(cx, "side_chat.send")))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _ev, window, cx| {
                    let draft = this.input.read(cx).text().to_string();

                    this.submit_prompt(draft, Some(window), cx);
                }))
                .child(Icon::new(IconName::ArrowUp).size(px(14.0)).color(fg))
        };

        let mut column = div().flex().flex_col().gap(px(6.0)).w_full().mx_auto();

        if let Some(max_w) = self.chat_width.max_width_px() {
            column = column.max_w(px(max_w as f32));
        }

        column = column
            .child(self.prompt_cards.clone())
            .when_some(self.last_error.clone(), |el, err| {
                el.child(
                    div()
                        .px(px(8.0))
                        .py(px(5.0))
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
                    .rounded(px(10.0))
                    .bg(theme.bg_panel)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .child(div().flex_1().min_w_0().child(self.input.clone()))
                    .child(action_btn),
            );

        div()
            .flex()
            .flex_col()
            .px(px(10.0))
            .py(px(8.0))
            .flex_shrink_0()
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(column)
    }
}

impl Render for SideChatPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_empty_transcript = self.chat_view.read(cx).items().is_empty() && !self.is_working();
        let stage = self.chat_host.render_stage(self.chat_view.clone(), None);
        let header = self.render_header(cx);
        let composer = self.render_composer(cx);
        let empty_hint = tr!(cx, "side_chat.empty_transcript_hint");
        let theme = cx.theme();
        let bg_canvas = theme.bg_canvas;
        let bg_control = theme.bg_control;
        let border_subtle = theme.border_subtle;
        let fg_muted = theme.fg_muted;

        div()
            .id("side-chat-pane")
            .debug_selector(|| format!("side-chat-pane-{}", self.entry.chat_id.as_str()))
            .on_action(cx.listener(|this, _: &FindInChat, window, cx| {
                this.open_find(window, cx);
            }))
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(bg_canvas)
            .child(header)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(stage)
                    .when(is_empty_transcript, |el| {
                        el.child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .gap(px(8.0))
                                .px(px(20.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(36.0))
                                        .rounded(px(10.0))
                                        .bg(bg_control)
                                        .border_1()
                                        .border_color(border_subtle)
                                        .child(
                                            Icon::new(IconName::Sparkles)
                                                .size(px(16.0))
                                                .color(fg_muted),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .line_height(px(18.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(fg_muted)
                                        .text_center()
                                        .child(empty_hint),
                                ),
                        )
                    }),
            )
            .child(composer)
    }
}
