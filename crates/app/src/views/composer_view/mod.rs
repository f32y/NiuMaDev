//! Floating composer card with frameless auto-growing IME textarea, `@` file mention and `/`
//! slash command completion popups, image/file attachments, live selectors, and queued prompts.

pub(crate) use self::context_usage_popover::ContextUsagePopover;
pub(crate) use self::layout::{compute_composer_height_with_prompt_state, map_submit_shortcut};

mod attachments;
mod banners;
mod completion;
mod context_usage_popover;
mod draft_manager;
mod history;
mod layout;
mod submit_pipeline;
mod toolbar_selectors;
mod workspace_picker;

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Entity, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, px,
};
use nmd_base::id::{BlobId, ChatId, ProviderId, SubagentId, WorkspaceId};
use nmd_chat_core::ComposerDraftState;
use nmd_chat_ui::{
    AuthRequiredCardHandlers, ClientSlashCommand, ComposerCardShell, ImageLightboxRequest,
    ModelOptionsPicker, ModelOptionsPickerEvent, PromptCardsPanel, PromptCardsPanelEvent,
    PromptCardsPanelStyle, QueuedPromptsPanel, QueuedPromptsPanelEvent, parse_client_command,
    render_auth_required_card, render_completion_popup, render_plan_bar,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    BlobRef, ChatConfigOption, ChatPhase, ChatSessionStats, ContextComposition, ContextUsage,
    FileReference, PermissionDecision, PermissionPrompt, PlanStep, QuestionDecision,
    QuestionPrompt, QueuePauseReason, QueuedPromptItem, SlashCommand, UrlDecision, UrlPrompt,
    ViewSlots,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::WorkspaceGitBranch;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Icon, IconName, OverlayMotion,
    RenderCounter, TextAreaEvent, TextAreaKey, TextAreaSnapshot, TextAreaView, TextInputEvent,
    Theme, TransientOverlayKind, h_between_gap, h_flex, h_stack, register_entity_overlay,
    tooltip_text, unregister_transient_overlay, v_flex,
};

use self::completion::CompletionState;
use self::context_usage_popover::is_context_usage_visible;
use self::layout::{build_auth_required_card_model, composer_placeholder};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::{AppState, ComposerPrefsSlice};
use crate::shortcuts::is_escape_bound_to_stop_generation;
use crate::views::chat_draft::ChatDraftController;
use crate::views::chat_stream::spawn_prompt_cards_panel;
use crate::views::clipboard_media::clipboard_has_attachable_media;

#[derive(Clone, Debug)]
pub enum ComposerEvent {
    SubmitPrompt {
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
    },
    ConfirmCacheExpiredSubmit {
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        elapsed_ms: u64,
        ttl_minutes: u32,
    },
    ExecuteClientCommand(ClientSlashCommand),
    AttachmentError {
        title: SharedString,
        detail: Option<SharedString>,
    },
    CancelTurn,
    SelectWorkspace(WorkspaceId),
    AddWorkspace,
    SelectProvider(ProviderId),
    SetConfigOption {
        config_id: String,
        value: String,
    },
    SetMode(String),
    RemoveQueuedPrompt(String),
    PauseQueue,
    ResumeQueue,
    ClearQueue,
    SetQueuedPromptEditing {
        chat_id: Option<ChatId>,
        item_id: String,
        editing: bool,
    },
    UpdateQueuedPrompt {
        item_id: String,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    },
    MoveQueuedPrompt {
        item_id: String,
        delta: isize,
    },
    SteerQueuedPrompt(String),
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
    ReconnectAuth,
    OpenProviderSettings(ProviderId),
    CopyAuthCommand(String),
    CopySnippet(SharedString),
    OpenImageLightbox(ImageLightboxRequest),
    OpenSubagent(SubagentId),
    HeightChanged(Pixels),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerSessionState {
    pub chat_id: Option<ChatId>,
    pub workspace: Option<WorkspaceConfig>,
    pub provider_id: Option<ProviderId>,
    pub provider_type: Option<ProviderType>,
    pub is_live: bool,
    pub phase: ChatPhase,
    pub config_options: Vec<ChatConfigOption>,
    pub commands: Vec<SlashCommand>,
    pub supports_images: Option<bool>,
    pub usage: Option<ContextUsage>,
    pub context_composition: Option<ContextComposition>,
    pub session_stats: Option<ChatSessionStats>,
    pub queued_prompts: Vec<QueuedPromptItem>,
    pub queue_paused_reason: Option<QueuePauseReason>,
    pub pending_permissions: Vec<PermissionPrompt>,
    pub pending_questions: Vec<QuestionPrompt>,
    pub pending_url_elicitations: Vec<UrlPrompt>,
    pub plan: Vec<PlanStep>,
    pub plan_docked: bool,
    pub last_error: Option<String>,
    pub last_model_activity_at_ms: Option<u64>,
    pub auth_reconnecting: bool,
    pub has_auth_retry_prompt: bool,
    pub models_refreshing: bool,
}

impl ComposerSessionState {
    pub fn from_slots(
        workspace: Option<WorkspaceConfig>,
        provider_id: ProviderId,
        provider_kind: ProviderType,
        is_live: bool,
        slots: &ViewSlots,
        plan_docked: bool,
    ) -> Self {
        Self {
            chat_id: None,
            workspace,
            provider_id: Some(provider_id),
            provider_type: Some(provider_kind),
            is_live,
            phase: slots.phase,
            config_options: slots.config_options.clone(),
            commands: slots.commands.clone(),
            supports_images: slots.supports_images,
            usage: slots.usage,
            context_composition: slots.context_composition.clone(),
            session_stats: slots.session_stats,
            queued_prompts: slots.queued_prompts.clone().unwrap_or_default(),
            queue_paused_reason: slots.queue_paused_reason,
            pending_permissions: slots.pending_permissions.clone(),
            pending_questions: slots.pending_questions.clone().unwrap_or_default(),
            pending_url_elicitations: slots.pending_url_elicitations.clone().unwrap_or_default(),
            plan: slots.plan.clone(),
            plan_docked,
            last_error: slots.last_error.clone(),
            last_model_activity_at_ms: slots.last_model_activity_at_ms,
            auth_reconnecting: false,
            has_auth_retry_prompt: false,
            models_refreshing: false,
        }
    }

    pub fn with_chat_id(mut self, chat_id: ChatId) -> Self {
        self.chat_id = Some(chat_id);
        self
    }

    fn differs_outside_context_usage(&self, other: &Self) -> bool {
        self.chat_id != other.chat_id
            || self.workspace != other.workspace
            || self.provider_id != other.provider_id
            || self.provider_type != other.provider_type
            || self.is_live != other.is_live
            || self.phase != other.phase
            || self.config_options != other.config_options
            || self.commands != other.commands
            || self.supports_images != other.supports_images
            || self.queued_prompts != other.queued_prompts
            || self.queue_paused_reason != other.queue_paused_reason
            || self.pending_permissions != other.pending_permissions
            || self.pending_questions != other.pending_questions
            || self.pending_url_elicitations != other.pending_url_elicitations
            || self.plan != other.plan
            || self.plan_docked != other.plan_docked
            || self.last_error != other.last_error
            || self.last_model_activity_at_ms != other.last_model_activity_at_ms
            || self.auth_reconnecting != other.auth_reconnecting
            || self.has_auth_retry_prompt != other.has_auth_retry_prompt
            || self.models_refreshing != other.models_refreshing
    }
}

#[derive(Clone)]
struct AttachmentPreview {
    preview: Option<Arc<RenderImage>>,
    label: SharedString,
}

impl AttachmentPreview {
    fn placeholder() -> Self {
        Self {
            preview: None,
            label: SharedString::from("image"),
        }
    }
}

#[derive(Clone, Default)]
struct SavedComposerDraft {
    input: TextAreaSnapshot,
    state: ComposerDraftState,
    previews: HashMap<BlobId, AttachmentPreview>,
}

impl SavedComposerDraft {
    fn is_empty(&self) -> bool {
        self.input.is_empty() && self.state.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveDropdown {
    Workspace,
    Provider,
    Mode,
}

const PLAN_DISCLOSURE_KEY: &str = "composer-plan";

/// Independent floating composer pane isolated from streaming text updates.
pub(crate) struct ComposerView {
    store: Entity<AppState>,
    bridge: AppRuntime,
    prefs: ComposerPrefsSlice,
    providers: Vec<ProviderConfig>,
    last_settings_revision: u64,
    session: ComposerSessionState,
    workspace_picker_enabled: bool,
    workspace_picker_workspaces: Vec<WorkspaceConfig>,
    workspace_picker_git_branch: Option<WorkspaceGitBranch>,
    mode_option_index: Option<usize>,
    input: Entity<TextAreaView>,
    draft: ChatDraftController,
    attachment_previews: HashMap<BlobId, AttachmentPreview>,
    draft_generation: u64,
    pending_image_slots: usize,
    drafts_by_chat: HashMap<ChatId, SavedComposerDraft>,
    editing_queued_id: Option<String>,
    stashed_draft: Option<SavedComposerDraft>,
    history_by_chat: HashMap<ChatId, Vec<String>>,
    queued_panel: Entity<QueuedPromptsPanel>,
    completion: CompletionState,
    dropdown: AnimatedPresence<ActiveDropdown>,
    model_picker: Entity<ModelOptionsPicker>,
    context_usage: Entity<ContextUsagePopover>,
    prompt_cards: Entity<PromptCardsPanel>,
    plan_disclosure: AnimatedDisclosureSet,
    plan_steps_height_px: f32,
    cache_clock_ms: u64,
    cache_expiry_task: Option<Task<()>>,
    window_visible: bool,
    last_reported_height: Pixels,
    last_input_has_text: bool,
    last_input_is_client_command: bool,
    render_count: RenderCounter,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for ComposerView {}

impl ComposerView {
    pub fn new(store: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (bridge, prefs, providers, last_settings_revision, window_runtime) = {
            let s = store.read(cx);

            (
                s.runtime().clone(),
                s.composer_prefs_slice(),
                s.providers().to_vec(),
                s.settings_revision(),
                s.window_runtime().clone(),
            )
        };

        let placeholder = composer_placeholder(prefs.send_shortcut, cx);

        let input = cx.new(|cx| {
            TextAreaView::new(cx)
                .frameless(true)
                .min_lines(2)
                .max_lines(8)
                .submit_shortcut(map_submit_shortcut(prefs.send_shortcut))
                .intercept_paste(clipboard_has_attachable_media)
                .placeholder(placeholder)
        });

        let model_picker = cx.new(|cx| ModelOptionsPicker::new(window, cx));
        let queued_panel = cx.new(QueuedPromptsPanel::new);

        let prompt_cards = spawn_prompt_cards_panel(
            PromptCardsPanelStyle::Composer,
            Some(bridge.image_byte_loader(cx)),
            cx,
        );

        let context_usage = cx.new(ContextUsagePopover::new);

        let _subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, ev, w, cx| {
                this.handle_text_input_event(ev, w, cx);
            }),
            cx.subscribe_in(&input, window, |this, _, ev, w, cx| {
                this.handle_text_area_event(ev, w, cx);
            }),
            cx.subscribe_in(&model_picker, window, |this, _, ev, w, cx| match ev {
                ModelOptionsPickerEvent::SetConfigOption { config_id, value } => {
                    cx.emit(ComposerEvent::SetConfigOption {
                        config_id: config_id.clone(),
                        value: value.clone(),
                    });
                }
                ModelOptionsPickerEvent::Opened => {
                    if this.dropdown.is_open() {
                        this.close_dropdown_presence(cx);
                    }
                }
                ModelOptionsPickerEvent::Closed { restore_focus } => {
                    if *restore_focus {
                        this.focus_input(w, cx);
                    }
                }
            }),
            cx.subscribe_in(&queued_panel, window, |this, _, ev, w, cx| {
                this.handle_queued_panel_event(ev, w, cx);
            }),
            cx.subscribe(&prompt_cards, |this, _, ev, cx| {
                if let Some(out) = map_prompt_cards_event(ev) {
                    cx.emit(out);
                } else {
                    this.report_height_if_changed(cx);
                }
            }),
            cx.observe(&store, |this, store, cx| {
                this.handle_store_update(store, cx)
            }),
            cx.observe(&window_runtime, |this, rt, cx| {
                this.sync_window_visible(rt.read(cx).window_visible(), cx);
            }),
            cx.observe_global::<Theme>(|_, cx| cx.notify()),
            cx.observe_global::<UiLocale>(|this, cx| {
                let ph = composer_placeholder(this.prefs.send_shortcut, cx);
                this.input.update(cx, |i, cx| i.set_placeholder(ph, cx));
                cx.notify();
            }),
        ];

        let initial_height = px((52.0 + f32::from(input.read(cx).desired_height())).ceil());

        cx.on_release(|this, cx| {
            this.flush_pending_draft(cx);
            this.release_all_attachment_previews(cx);
        })
        .detach();

        Self {
            store,
            bridge,
            prefs,
            providers,
            last_settings_revision,
            session: ComposerSessionState::default(),
            workspace_picker_enabled: false,
            workspace_picker_workspaces: Vec::new(),
            workspace_picker_git_branch: None,
            mode_option_index: None,
            input,
            draft: ChatDraftController::default(),
            attachment_previews: HashMap::new(),
            draft_generation: 0,
            pending_image_slots: 0,
            drafts_by_chat: HashMap::new(),
            editing_queued_id: None,
            stashed_draft: None,
            history_by_chat: HashMap::new(),
            queued_panel,
            completion: CompletionState::default(),
            dropdown: AnimatedPresence::closed(),
            model_picker,
            context_usage,
            prompt_cards,
            plan_disclosure: AnimatedDisclosureSet::new(),
            plan_steps_height_px: 0.0,
            cache_clock_ms: now_ms(),
            cache_expiry_task: None,
            window_visible: window.is_visible(),
            last_reported_height: initial_height,
            last_input_has_text: false,
            last_input_is_client_command: false,
            render_count: RenderCounter::new(),
            _subscriptions,
        }
    }

    fn handle_queued_panel_event(
        &mut self,
        ev: &QueuedPromptsPanelEvent,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            QueuedPromptsPanelEvent::Pause => cx.emit(ComposerEvent::PauseQueue),
            QueuedPromptsPanelEvent::Resume => cx.emit(ComposerEvent::ResumeQueue),
            QueuedPromptsPanelEvent::Clear => cx.emit(ComposerEvent::ClearQueue),
            QueuedPromptsPanelEvent::Edit(id) => self.begin_edit_queued_prompt(id.clone(), w, cx),
            QueuedPromptsPanelEvent::Steer(id) => {
                cx.emit(ComposerEvent::SteerQueuedPrompt(id.clone()))
            }
            QueuedPromptsPanelEvent::Remove(id) => {
                cx.emit(ComposerEvent::RemoveQueuedPrompt(id.clone()))
            }
            QueuedPromptsPanelEvent::Move { item_id, delta } => {
                cx.emit(ComposerEvent::MoveQueuedPrompt {
                    item_id: item_id.clone(),
                    delta: *delta,
                });
            }
            QueuedPromptsPanelEvent::HeightChanged => self.report_height_if_changed(cx),
        }
    }

    fn handle_text_input_event(
        &mut self,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Submit(text) => {
                self.handle_submit_text_with_steer(text.as_ref(), Some(window), None, cx);
            }
            TextInputEvent::Changed(text) => {
                if self.draft.history.on_user_edit() {
                    self.sync_history_navigation_capture(cx);
                }

                self.refresh_completion_trigger(cx);
                self.report_height_if_changed(cx);
                self.schedule_draft_persist(cx);

                let has_text = !text.trim().is_empty();
                let is_cmd =
                    parse_client_command(text.as_ref(), self.client_command_capabilities())
                        .is_some();

                if has_text != self.last_input_has_text
                    || is_cmd != self.last_input_is_client_command
                {
                    self.last_input_has_text = has_text;
                    self.last_input_is_client_command = is_cmd;
                    cx.notify();
                }
            }
            TextInputEvent::Escape => {
                if !self.dismiss_transient_ui(Some(window), cx)
                    && self.is_running()
                    && is_escape_bound_to_stop_generation(cx)
                {
                    cx.emit(ComposerEvent::CancelTurn);
                }
            }
        }
    }

    fn handle_text_area_event(
        &mut self,
        event: &TextAreaEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextAreaEvent::InterceptedKey(TextAreaKey::Up) => {
                self.move_completion_selection(-1, cx)
            }
            TextAreaEvent::InterceptedKey(TextAreaKey::Down) => {
                self.move_completion_selection(1, cx);
            }
            TextAreaEvent::InterceptedKey(TextAreaKey::Enter) => {
                self.confirm_active_completion(true, window, cx);
            }
            TextAreaEvent::InterceptedKey(TextAreaKey::Tab) => {
                self.confirm_active_completion(false, window, cx);
            }
            TextAreaEvent::CursorMoved(_) => self.refresh_completion_trigger(cx),
            TextAreaEvent::PasteIntercepted(slot) => {
                if let Some(item) = slot.borrow_mut().take() {
                    self.handle_clipboard_media(item, cx);
                }
            }
            TextAreaEvent::SecondarySubmit(text) => {
                self.handle_alternate_submit(text.as_ref(), window, cx);
            }
            TextAreaEvent::UpAtEmpty => {
                if !self.edit_last_queued_prompt_if_empty(window, cx) {
                    self.step_history(true, window, cx);
                }
            }
            TextAreaEvent::UpAtTop => self.step_history(true, window, cx),
            TextAreaEvent::DownAtBottom => self.step_history(false, window, cx),
            TextAreaEvent::HeightChanged(_) => self.report_height_if_changed(cx),
        }
    }

    fn handle_store_update(&mut self, store: Entity<AppState>, cx: &mut Context<Self>) {
        let s = store.read(cx);
        let settings_rev = s.settings_revision();

        if settings_rev == self.last_settings_revision {
            return;
        }

        self.last_settings_revision = settings_rev;

        let next = s.composer_prefs_slice();

        if self.prefs == next {
            return;
        }

        let shortcut_changed = self.prefs.send_shortcut != next.send_shortcut;
        let providers_changed = self.prefs.providers_revision != next.providers_revision;
        let merge_changed =
            self.prefs.merge_provider_skills_in_slash != next.merge_provider_skills_in_slash;

        if providers_changed {
            self.providers = s.providers().to_vec();
        }

        self.prefs = next;

        if shortcut_changed {
            let mapped = map_submit_shortcut(self.prefs.send_shortcut);
            let ph = composer_placeholder(self.prefs.send_shortcut, cx);
            self.input.update(cx, |i, cx| {
                i.set_submit_shortcut(mapped, cx);
                i.set_placeholder(ph, cx);
            });
        }

        if providers_changed {
            self.sync_cache_expiry_timer(cx);
            self.report_height_if_changed(cx);
        }

        if merge_changed
            && self
                .completion
                .popup
                .as_ref()
                .is_some_and(|p| p.trigger.is_slash())
        {
            self.refresh_completion_trigger(cx);
        }

        cx.notify();
    }

    pub fn desired_height(&self, cx: &App) -> Pixels {
        let (question_collapsed, question_body_h) = {
            let p = self.prompt_cards.read(cx);
            (p.question_collapsed(), p.question_body_height_px())
        };

        let (show_all_queued, expanded_queued_ids) = {
            let p = self.queued_panel.read(cx);
            (p.show_all(), p.expanded_ids())
        };

        compute_composer_height_with_prompt_state(
            self.bridge.harnesses(),
            self.input.read(cx).desired_height(),
            &self.session,
            question_collapsed,
            question_body_h,
            self.active_provider(),
            self.plan_steps_height_px,
            self.draft.state.attachments.len(),
            self.draft.state.references.len(),
            show_all_queued,
            expanded_queued_ids,
            self.editing_queued_id.is_some(),
            self.is_cache_expired_banner_visible(),
            self.workspace_picker_enabled,
        )
    }

    fn report_height_if_changed(&mut self, cx: &mut Context<Self>) {
        let next = self.desired_height(cx);
        if (f32::from(self.last_reported_height) - f32::from(next)).abs() > 0.5 {
            self.last_reported_height = next;
            cx.emit(ComposerEvent::HeightChanged(next));
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    pub fn input_focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    pub(super) fn focus_input(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.input.focus_handle(cx), cx);
    }

    fn emit_queued_prompt_editing(
        &self,
        chat_id: Option<ChatId>,
        item_id: String,
        editing: bool,
        cx: &mut Context<Self>,
    ) {
        cx.emit(ComposerEvent::SetQueuedPromptEditing {
            chat_id,
            item_id,
            editing,
        });
    }

    #[cfg(test)]
    pub(crate) fn is_mode_dropdown_open_for_test(&self) -> bool {
        matches!(self.dropdown.current(), Some((ActiveDropdown::Mode, true)))
    }

    #[cfg(test)]
    pub(crate) fn is_provider_dropdown_open_for_test(&self) -> bool {
        matches!(
            self.dropdown.current(),
            Some((ActiveDropdown::Provider, true))
        )
    }

    #[cfg(test)]
    pub(crate) fn open_provider_dropdown_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_dropdown_open(ActiveDropdown::Provider, true, Some(window), cx);
    }

    #[cfg(test)]
    pub(crate) fn model_picker(&self) -> &Entity<ModelOptionsPicker> {
        &self.model_picker
    }

    pub fn session_config_options(&self) -> &[ChatConfigOption] {
        &self.session.config_options
    }

    pub fn is_live_session(&self) -> bool {
        self.session.is_live
    }

    pub fn set_models_refreshing(&mut self, refreshing: bool, cx: &mut Context<Self>) {
        if self.session.models_refreshing != refreshing {
            self.session.models_refreshing = refreshing;
            self.sync_model_picker(cx);
            cx.notify();
        }
    }

    fn sync_context_usage(&self, reset_popover: bool, cx: &mut Context<Self>) {
        let (usage, comp, stats) = (
            self.session.usage,
            self.session.context_composition.clone(),
            self.session.session_stats,
        );
        self.context_usage
            .update(cx, |p, cx| p.sync(usage, comp, stats, reset_popover, cx));
    }

    fn reset_plan_disclosure(&mut self) {
        self.plan_disclosure.clear();
        self.plan_steps_height_px = 0.0;
    }

    pub fn sync_session(&mut self, next: ComposerSessionState, cx: &mut Context<Self>) {
        if self.session == next {
            return;
        }

        if !self.session.differs_outside_context_usage(&next)
            && is_context_usage_visible(self.session.usage) == is_context_usage_visible(next.usage)
        {
            self.session.usage = next.usage;
            self.session.context_composition = next.context_composition;
            self.session.session_stats = next.session_stats;
            self.sync_context_usage(false, cx);
            return;
        }

        let chat_changed = self.session.chat_id != next.chat_id;
        let (prev_chat, next_chat) = (self.session.chat_id.clone(), next.chat_id.clone());
        let workspace_changed = self.session.workspace != next.workspace;
        let commands_changed = self.session.commands != next.commands;

        if commands_changed {
            self.completion.commands_rev = self.completion.commands_rev.wrapping_add(1);
        }

        let config_changed = self.session.config_options != next.config_options
            || self.session.models_refreshing != next.models_refreshing;
        self.session = next;

        if chat_changed {
            self.handle_chat_switch(prev_chat.as_ref(), next_chat.as_ref(), cx);
        } else if let Some(editing_id) = self.editing_queued_id.as_deref()
            && !self
                .session
                .queued_prompts
                .iter()
                .any(|item| item.id == editing_id)
        {
            self.editing_queued_id = None;
            self.restore_stashed_draft(None, cx);
            self.sync_history_navigation_capture(cx);
        }

        self.sync_queued_panel(cx);
        self.sync_input_flags(cx);

        if config_changed {
            self.sync_model_picker(cx);
        }

        if self.is_mode_locked()
            && self
                .dropdown
                .current()
                .is_some_and(|(active, _)| *active == ActiveDropdown::Mode)
        {
            self.close_dropdown(None, cx);
        }

        self.sync_prompt_cards(cx);
        self.sync_context_usage(chat_changed, cx);

        if self.session.plan.is_empty() || !self.session.plan_docked {
            self.reset_plan_disclosure();
        }

        if workspace_changed {
            self.dismiss_completion(cx);
        } else if commands_changed
            && self
                .completion
                .popup
                .as_ref()
                .is_some_and(|p| !p.trigger.is_mention())
        {
            self.refresh_completion_trigger(cx);
        }

        self.sync_cache_expiry_timer(cx);
        self.report_height_if_changed(cx);
        cx.notify();
    }

    pub fn set_plan_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
        if self.session.plan_docked != docked {
            self.session.plan_docked = docked;

            if !docked {
                self.reset_plan_disclosure();
            }

            self.sync_cache_expiry_timer(cx);
            self.report_height_if_changed(cx);
            cx.notify();
        }
    }

    fn sync_prompt_cards(&self, cx: &mut Context<Self>) {
        let (perms, questions, urls) = (
            self.session.pending_permissions.clone(),
            self.session.pending_questions.clone(),
            self.session.pending_url_elicitations.clone(),
        );
        self.prompt_cards
            .update(cx, |p, cx| p.sync(perms, questions, urls, cx));
    }

    /// Handles window-level shortcuts (`1-9`, `Enter`, `Esc`) for the expanded `QuestionCard`
    /// whenever focus is outside editable text inputs.
    pub(crate) fn handle_question_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let host_input_focused = self.input.focus_handle(cx).is_focused(window);
        self.prompt_cards.update(cx, |p, cx| {
            p.handle_question_key_down(event, host_input_focused, window, cx)
        })
    }

    pub(crate) fn prompt_cards(&self) -> &Entity<PromptCardsPanel> {
        &self.prompt_cards
    }

    fn toggle_plan_expanded(&mut self, cx: &mut Context<Self>) {
        let key = SharedString::from(PLAN_DISCLOSURE_KEY);

        self.plan_disclosure.toggle(
            key.clone(),
            |this| &mut this.plan_disclosure,
            |this, _, cx| {
                this.plan_steps_height_px = 0.0;
                this.report_height_if_changed(cx);
            },
            cx,
        );

        if !self.plan_disclosure.is_mounted(&key) {
            self.plan_steps_height_px = 0.0;
        }

        self.report_height_if_changed(cx);
        cx.notify();
    }

    fn update_plan_steps_height(&mut self, height: Pixels, cx: &mut Context<Self>) {
        let next = f32::from(height).max(0.0);
        if (self.plan_steps_height_px - next).abs() > 0.5 {
            self.plan_steps_height_px = next;
            self.report_height_if_changed(cx);
        }
    }

    pub fn is_running(&self) -> bool {
        self.session.phase.can_cancel()
    }

    fn is_mode_locked(&self) -> bool {
        self.session.phase.is_working()
    }

    fn close_dropdown_presence(&mut self, cx: &mut Context<Self>) {
        unregister_transient_overlay(cx.entity().entity_id(), TransientOverlayKind::Dropdown, cx);
        self.dropdown.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.dropdown,
            cx,
        );
    }

    fn set_dropdown_open(
        &mut self,
        target: ActiveDropdown,
        open: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if open && target == ActiveDropdown::Mode && self.is_mode_locked() {
            return;
        }

        if open {
            self.model_picker.update(cx, |p, cx| p.close(None, cx));
            let entity = cx.entity();

            let overlay_id = match target {
                ActiveDropdown::Workspace => {
                    SharedString::new_static("composer-workspace-dropdown")
                }
                ActiveDropdown::Provider => SharedString::new_static("composer-provider-dropdown"),
                ActiveDropdown::Mode => SharedString::new_static("composer-mode-dropdown"),
            };

            register_entity_overlay(
                TransientOverlayKind::Dropdown,
                overlay_id,
                &entity,
                |this: &mut Self, cx| {
                    let was = this.dropdown.is_open();
                    this.close_dropdown_presence(cx);
                    was
                },
                cx,
            );

            self.dropdown.open(target, cx);
        } else if self
            .dropdown
            .current()
            .is_some_and(|(active, _)| *active == target)
        {
            self.close_dropdown(window, cx);
        }
    }

    pub fn dismiss_transient_ui(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.completion.popup.is_some() {
            self.dismiss_completion(cx);
            return true;
        }
        if self.dropdown.is_open() || self.model_picker.read(cx).is_open() {
            self.close_dropdown(window, cx);
            return true;
        }
        if self.editing_queued_id.is_some() {
            self.cancel_edit_queued_prompt(window.as_deref(), cx);
            return true;
        }

        false
    }

    pub fn toggle_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.model_picker.read(cx).is_visible() {
            return false;
        }
        if self.completion.popup.is_some() {
            self.dismiss_completion(cx);
        }
        if self.dropdown.is_open() {
            self.close_dropdown_presence(cx);
        }

        self.model_picker
            .update(cx, |p, cx| p.toggle_open(window, cx))
    }

    fn close_dropdown(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.close_dropdown_presence(cx);
        self.model_picker.update(cx, |p, cx| p.close(window, cx));
    }

    fn render_plan_section(&self, running: bool, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.session.plan_docked {
            return None;
        }

        let key = SharedString::from(PLAN_DISCLOSURE_KEY);
        let (entity, weak) = (cx.entity(), cx.weak_entity());

        render_plan_bar(
            &self.session.plan,
            running,
            self.plan_disclosure.is_open(&key),
            self.plan_disclosure.is_mounted(&key),
            self.plan_disclosure.initial_open(&key),
            Rc::new(move |_, cx| entity.update(cx, |this, cx| this.toggle_plan_expanded(cx))),
            Rc::new(move |height, _, cx| {
                let weak = weak.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |this, cx| this.update_plan_steps_height(height, cx));
                });
            }),
            cx,
        )
    }

    fn render_auth_required_section(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.session.phase != ChatPhase::AuthRequired {
            return None;
        }

        let model = build_auth_required_card_model(
            self.bridge.harnesses(),
            self.active_provider(),
            self.session.provider_type,
            self.session.last_error.as_deref(),
            self.session.auth_reconnecting,
            self.session.has_auth_retry_prompt,
            cx,
        );

        let entity = cx.entity();

        let on_open_settings = self.session.provider_id.clone().map(|id| {
            let entity = entity.clone();
            Rc::new(move |_: &mut Window, cx: &mut App| {
                entity.update(cx, |_, cx| {
                    cx.emit(ComposerEvent::OpenProviderSettings(id.clone()))
                });
            }) as Rc<dyn Fn(&mut Window, &mut App)>
        });

        let entity_copy = entity.clone();

        Some(render_auth_required_card(
            &model,
            AuthRequiredCardHandlers {
                on_reconnect: Rc::new(move |_, cx| {
                    entity.update(cx, |_, cx| cx.emit(ComposerEvent::ReconnectAuth));
                }),
                on_open_settings,
                on_copy_command: Rc::new(move |cmd, _, cx| {
                    entity_copy.update(cx, |_, cx| cx.emit(ComposerEvent::CopyAuthCommand(cmd)));
                }),
            },
            cx,
        ))
    }

    fn render_completion_section(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let popup = self.completion.popup.as_ref()?;
        let entity = cx.entity();
        let (entity_hover, entity_dismiss) = (entity.clone(), entity.clone());

        Some(render_completion_popup(
            popup,
            &self.completion.scroll,
            Rc::new(move |idx, window, cx| {
                entity.update(cx, |this, cx| {
                    this.confirm_completion_at(idx, true, window, cx)
                });
            }),
            Rc::new(move |idx, _, cx| {
                entity_hover.update(cx, |this, cx| {
                    if let Some(p) = this.completion.popup.as_mut()
                        && p.selected_index != idx
                    {
                        p.selected_index = idx;
                        cx.notify();
                    }
                });
            }),
            Rc::new(move |_, cx| {
                entity_dismiss.update(cx, |this, cx| this.dismiss_completion(cx));
            }),
            cx,
        ))
    }
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.record();
        let host_input_empty = self.input.read(cx).is_empty();
        let host_input_focus = self.input.focus_handle(cx);
        self.prompt_cards.update(cx, |panel, cx| {
            panel.apply_pending_focus(host_input_empty, Some(&host_input_focus), window, cx);
        });

        let theme = cx.theme();
        let is_focused = host_input_focus.is_focused(window);
        let has_text = self.last_input_has_text;
        let has_content = has_text || !self.draft.state.is_empty();
        let running = self.is_running();
        let is_editing_queued = self.editing_queued_id.is_some();

        let border_color = if is_editing_queued {
            theme.accent
        } else if self.is_cache_expired_banner_visible() {
            theme.warn.opacity(if is_focused { 0.70 } else { 0.45 })
        } else if is_focused {
            theme.border_strong
        } else {
            theme.border_subtle
        };

        let attach_hover = theme.bg_control;

        let attach_tip = if self.images_supported() {
            tr!(cx, "composer.attach")
        } else {
            tr!(cx, "composer.attach_files_only")
        };

        let attach_btn = h_flex()
            .id("composer-attach-btn")
            .debug_selector(|| "composer-attach-btn".to_string())
            .justify_center()
            .size(px(28.0))
            .rounded_full()
            .on_mouse_down(MouseButton::Left, |_, w, _| w.prevent_default())
            .cursor_pointer()
            .hover(move |s| s.bg(attach_hover))
            .tooltip(tooltip_text(attach_tip))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.open_attachment_picker(cx);
            }))
            .child(
                Icon::new(IconName::Plus)
                    .size(px(14.5))
                    .color(theme.fg_secondary),
            );

        let mut left_toolbar = h_stack(4.0).min_w_0().child(attach_btn);

        if let Some(pill) = self.render_provider_selector(cx) {
            left_toolbar = left_toolbar.child(pill);
        }

        if let Some(opt) = self
            .mode_option_index
            .and_then(|idx| self.session.config_options.get(idx))
            && let Some(pill) = self.render_mode_select(opt, cx)
        {
            left_toolbar = left_toolbar.child(pill);
        }

        let mut right_toolbar = h_stack(6.0).flex_shrink_0();

        if self.model_picker.read(cx).is_visible() {
            right_toolbar = right_toolbar.child(self.model_picker.clone());
        }
        if self.context_usage.read(cx).is_visible() {
            right_toolbar = right_toolbar.child(self.context_usage.clone());
        }

        let action_btn = self.render_action_button(running, has_content, is_editing_queued, cx);
        right_toolbar = right_toolbar.child(action_btn);

        let top_banner = self
            .render_editing_queued_banner(has_content, cx)
            .or_else(|| self.render_cache_expired_banner(cx));

        let mut card = ComposerCardShell::new()
            .focused(is_focused)
            .border_color(border_color)
            .top_banner(top_banner)
            .on_external_paths_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.attach_paths(paths.0.to_vec(), cx);
            }));

        if let Some(strip) = self.render_attachment_strip(cx) {
            card = card.child(strip);
        }

        card = card.child(self.input.clone()).child(
            h_between_gap(8.0)
                .min_h(px(36.0))
                .px(px(10.0))
                .pb(px(8.0))
                .child(left_toolbar)
                .child(right_toolbar),
        );

        let mut column = v_flex().w_full().mx_auto();

        if let Some(max_w) = self.prefs.chat_width.max_width_px() {
            column = column.max_w(px(max_w as f32));
        }
        if !self.prompt_cards.read(cx).is_empty() {
            column = column.child(self.prompt_cards.clone());
        }
        if let Some(plan_bar) = self.render_plan_section(running, cx) {
            column = column.child(plan_bar);
        }
        if let Some(auth_card) = self.render_auth_required_section(cx) {
            column = column.child(auth_card);
        }
        if !self.queued_panel.read(cx).is_empty() {
            column = column.child(self.queued_panel.clone());
        }
        if let Some(popup) = self.render_completion_section(cx) {
            column = column.child(popup);
        }

        let card_container = if self.workspace_picker_enabled {
            self.render_workspace_tray(card, window, cx)
        } else {
            card.into_any_element()
        };

        v_flex()
            .justify_end()
            .size_full()
            .px(px(24.0))
            .pt(px(6.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    if !window.default_prevented() {
                        window.prevent_default();
                        this.focus_input(window, cx);
                    }
                }),
            )
            .child(column.child(card_container))
    }
}

fn map_prompt_cards_event(ev: &PromptCardsPanelEvent) -> Option<ComposerEvent> {
    Some(match ev {
        PromptCardsPanelEvent::RespondPermission {
            request_id,
            decision,
        } => ComposerEvent::RespondPermission {
            request_id: request_id.clone(),
            decision: decision.clone(),
        },
        PromptCardsPanelEvent::RespondQuestion {
            request_id,
            decision,
        } => ComposerEvent::RespondQuestion {
            request_id: request_id.clone(),
            decision: decision.clone(),
        },
        PromptCardsPanelEvent::RespondUrl {
            request_id,
            decision,
        } => ComposerEvent::RespondUrl {
            request_id: request_id.clone(),
            decision: *decision,
        },
        PromptCardsPanelEvent::InvalidUrl { title, detail } => ComposerEvent::AttachmentError {
            title: title.clone(),
            detail: Some(detail.clone()),
        },
        PromptCardsPanelEvent::OpenSubagent(id) => ComposerEvent::OpenSubagent(id.clone()),
        PromptCardsPanelEvent::CopyCode(code) => ComposerEvent::CopySnippet(code.clone()),
        PromptCardsPanelEvent::HeightChanged => return None,
    })
}
