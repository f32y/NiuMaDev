//! Self-contained side-chat view hosting a live `ChatView`, interactive prompt cards,
//! compact action header (stop / promote / delete), and multi-turn composer.

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AnyView, AnyWindowHandle, App, AppContext, ClickEvent, Context, Div, Edges, Entity,
    EventEmitter, FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};
use nmd_base::id::ChatId;
use nmd_chat_ui::{
    ChatTranscriptHost, ChatView, ChatViewEvent, PromptCardsPanel, PromptCardsPanelEvent,
    PromptCardsPanelStyle,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatPhase, ViewSlots};
use nmd_protocol::state::ChatWidthPreference;
use nmd_storage::preferences::SendShortcut;
use nmd_ui::{
    ActiveTheme, Button, ButtonVariant, Disableable, DotPulseSpinner, Icon, IconButton, IconName,
    TextAreaEvent, TextAreaView, TextInputEvent, Theme, UiSize, h_between, h_flex, h_stack,
    tooltip_text, v_flex, v_stack,
};

use super::super::ShellOverlayState;
use super::super::chat_draft::{ChatDraftController, insert_quote_into_input};
use super::super::chat_stream::{
    ChatStreamAttachment, StreamAttachmentEvent, spawn_bound_chat_view,
    spawn_load_older_history_page, spawn_prompt_cards_panel,
};
use super::super::composer_view::map_submit_shortcut;
use super::super::settings_helpers::OverlayToastExt;
use super::super::workspace_view::chat_session_host::{
    PromptResponsePayload, WindowRuntimeMirror, focus_handle_deferred,
    reopen_async_question_in_runtime, require_chat_provider, starting_provider_status_label,
    sync_prompt_cards_from_slots,
};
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
    draft: ChatDraftController,
    has_draft_text: bool,
    phase: ChatPhase,
    last_title: String,
    last_error: Option<String>,
    confirming_delete: bool,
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
            chat_host,
            chat_view,
            prompt_cards,
            input,
            draft: ChatDraftController::default(),
            has_draft_text: initial_has_draft,
            phase: initial_phase,
            last_title: initial_title,
            last_error: None,
            confirming_delete: false,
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
        match event {
            ChatViewEvent::FocusComposer => {
                focus_handle_deferred(self.window_handle, self.input.focus_handle(cx), false, cx);
            }
            ChatViewEvent::ReopenAsyncQuestion {
                chat_id,
                message_id,
            } => {
                let weak_panel = self.prompt_cards.downgrade();

                reopen_async_question_in_runtime(
                    &self.store,
                    chat_id.clone(),
                    message_id,
                    cx,
                    move |res, async_cx| {
                        if let Ok(request_id) = res {
                            let _ = weak_panel
                                .update(async_cx, |p, cx| p.activate_question(&request_id, cx));
                        }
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

    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.chat_view.update(cx, |v, cx| v.open_find(window, cx));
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
        self.draft.history.entries().len()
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

        let is_running = self.phase.is_working();

        let status_label = starting_provider_status_label(
            !bridge.is_chat_live(&self.entry.chat_id),
            &provider,
            cx,
        );

        let optimistic_id = (!is_running).then(|| {
            self.chat_view.update(cx, |v, cx| {
                v.push_optimistic_user_message(text.clone(), status_label, cx)
            })
        });

        if !is_running && self.phase != ChatPhase::Prompting {
            self.phase = ChatPhase::Prompting;
            self.update_runtime_state(Some(ChatPhase::Prompting), None, None, cx);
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
                        let _ = chat_view_weak
                            .update(cx, |v, cx| v.rollback_optimistic_user_message(&opt_id, cx));
                    }

                    let _ = entity_weak.update(cx, |this, cx| this.sync_slots_from_chat_view(cx));
                    cx.update(|cx| {
                        let msg = tr!(cx, "side_chat.send_failed");
                        overlays.toast_err(msg, Some(SharedString::from(err.message)), cx);
                    });
                }
            },
        );
    }

    fn handle_prompt_cards_event(&self, event: &PromptCardsPanelEvent, cx: &mut Context<Self>) {
        if let Some((request_id, payload)) = PromptResponsePayload::from_panel_event(event) {
            let runtime = self.store.read(cx).runtime().clone();

            payload.dispatch_in_runtime(
                &runtime,
                self.entry.chat_id.clone(),
                request_id.to_string(),
                cx,
                |_, _| {},
            );

            return;
        }

        match event {
            PromptCardsPanelEvent::InvalidUrl { title, detail } => {
                self.overlays
                    .toast_err(title.clone(), Some(detail.clone()), cx);
            }
            PromptCardsPanelEvent::CopyCode(code) => {
                cx.emit(SideChatPaneEvent::ChatViewEvent(Box::new(
                    ChatViewEvent::CopyText(code.clone()),
                )));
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

        let mut actions = h_stack(4.0).flex_shrink_0();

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
                                move |_, _, _, cx| {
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
                    .on_click(cx.listener(|this, _, _, cx| {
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
                        if !this.confirming_delete {
                            this.confirming_delete = true;
                            cx.notify();
                        }
                    }),
                ));
        }

        h_between()
            .gap(px(8.0))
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

        v_flex()
            .px(px(10.0))
            .py(px(8.0))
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
                h_flex()
                    .justify_center()
                    .size(px(36.0))
                    .rounded(px(10.0))
                    .bg(theme.bg_control)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .child(
                        Icon::new(IconName::Sparkles)
                            .size(px(16.0))
                            .color(theme.fg_muted),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.5))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_muted)
                    .text_center()
                    .child(tr!(cx, "side_chat.empty_transcript_hint")),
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
