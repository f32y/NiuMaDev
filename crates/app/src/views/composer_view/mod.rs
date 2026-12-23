//! Floating composer card with frameless auto-growing IME textarea, `@` file mention and `/`
//! slash command completion popups, image/file attachments, live selectors, and queued prompts.

#[cfg(test)]
pub(crate) use nmd_chat_ui::{filter_model_options, is_queued_item_expandable};

pub(crate) use self::context_usage_popover::ContextUsagePopover;
pub(crate) use self::layout::{compute_composer_height_with_prompt_state, map_submit_shortcut};

mod attachments;
mod banners;
mod completion;
mod context_usage_popover;
mod history;
mod layout;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, AppContext, ClickEvent, Context, Entity, EventEmitter, ExternalPaths, FocusHandle,
    Focusable, Image, ImageFormat, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use nmd_base::id::{ChatId, ProviderId, SubagentId};
use nmd_chat_ui::{
    AuthRequiredCardHandlers, ClientSlashCommand, CompletionPopupState, ImageLightboxRequest,
    InputHistoryNavigator, ModelOptionsPicker, ModelOptionsPickerEvent, PromptCardsPanel,
    PromptCardsPanelEvent, PromptCardsPanelStyle, QueuedPromptsPanel, QueuedPromptsPanelEvent,
    append_quote_block, parse_client_command, render_auth_required_card, render_completion_popup,
    render_plan_bar,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    BlobRef, ChatConfigOption, ChatPhase, ChatSessionStats, ContextComposition, ContextUsage,
    FileReference, PermissionDecision, PermissionPrompt, PlanStep, QuestionDecision,
    QuestionPrompt, QueuePauseReason, QueuedPromptItem, RewoundPromptDraft, SlashCommand,
    StoredComposerDraft, UrlDecision, UrlPrompt, ViewSlots,
};
use nmd_protocol::provider::ProviderKind;
#[cfg(test)]
use nmd_storage::blob_store::{MAX_ATTACHMENTS_PER_MESSAGE, normalize_image_media_type};
use nmd_storage::preferences::BusySubmitBehavior;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Icon, IconName, OverlayMotion,
    SurfaceRim, TextAreaEvent, TextAreaKey, TextAreaSnapshot, TextAreaView, TextInputEvent, Theme,
    tooltip_text,
};

use self::attachments::image_format_from_media_type;
use self::context_usage_popover::is_context_usage_visible;
use self::layout::{composer_placeholder, partition_config_options};
use super::clipboard_media::clipboard_has_attachable_media;
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::{AppState, ComposerPrefsSlice};
use crate::shortcuts::is_escape_bound_to_stop_generation;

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
    pub provider_kind: Option<ProviderKind>,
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
        provider_kind: ProviderKind,
        is_live: bool,
        slots: &ViewSlots,
        plan_docked: bool,
    ) -> Self {
        Self {
            chat_id: None,
            workspace,
            provider_id: Some(provider_id),
            provider_kind: Some(provider_kind),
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
            || self.provider_kind != other.provider_kind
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
struct DraftAttachment {
    blob: BlobRef,
    preview: Option<Arc<Image>>,
    label: SharedString,
}

#[derive(Clone, Default)]
struct SavedComposerDraft {
    input: TextAreaSnapshot,
    attachments: Vec<DraftAttachment>,
    references: Vec<FileReference>,
}

impl SavedComposerDraft {
    fn is_empty(&self) -> bool {
        self.input.is_empty() && self.attachments.is_empty() && self.references.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveDropdown {
    Provider,
    Mode,
}

const PLAN_DISCLOSURE_KEY: &str = "composer-plan";
pub(crate) const DRAFT_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

/// Independent floating composer pane isolated from streaming text updates.
pub(crate) struct ComposerView {
    store: Entity<AppState>,
    bridge: AppRuntime,
    prefs: ComposerPrefsSlice,
    providers: Vec<ProviderConfig>,
    last_settings_revision: u64,
    session: ComposerSessionState,
    mode_option_index: Option<usize>,
    input: Entity<TextAreaView>,
    attachments: Vec<DraftAttachment>,
    references: Vec<FileReference>,
    draft_generation: u64,
    pending_image_slots: usize,
    drafts_by_chat: HashMap<ChatId, SavedComposerDraft>,
    draft_dirty: bool,
    suppress_draft_persist: bool,
    draft_save_task: Option<Task<()>>,
    editing_queued_id: Option<String>,
    stashed_draft: Option<SavedComposerDraft>,
    prompt_history: InputHistoryNavigator<TextAreaSnapshot>,
    history_by_chat: HashMap<ChatId, Vec<String>>,
    history_load_gen: u64,
    queued_panel: Entity<QueuedPromptsPanel>,
    commands_rev: u64,
    slash_index_cache: Option<completion::CachedSlashCommandIndex>,
    skill_index_cache: Option<completion::CachedSkillCommandIndex>,
    slash_popup_cache_key: Option<completion::SlashIndexCacheKey>,
    skill_popup_cache_rev: Option<u64>,
    completion: Option<CompletionPopupState>,
    completion_scroll: ScrollHandle,
    mention_search_gen: u64,
    suppress_next_completion_refresh: bool,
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
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for ComposerView {}

impl ComposerView {
    pub fn new(store: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (bridge, prefs, providers, last_settings_revision) = {
            let s = store.read(cx);

            (
                s.runtime().clone(),
                s.composer_prefs_slice(),
                s.providers().to_vec(),
                s.settings_revision(),
            )
        };

        let placeholder = composer_placeholder(prefs.send_shortcut, cx);
        let shortcut = map_submit_shortcut(prefs.send_shortcut);

        let input = cx.new(|cx| {
            TextAreaView::new(cx)
                .frameless(true)
                .min_lines(2)
                .max_lines(8)
                .submit_shortcut(shortcut)
                .intercept_paste(clipboard_has_attachable_media)
                .placeholder(placeholder)
        });

        let model_picker = cx.new(|cx| ModelOptionsPicker::new(window, cx));

        let model_picker_sub = cx.subscribe_in(
            &model_picker,
            window,
            |this, _picker, event, window, cx| match event {
                ModelOptionsPickerEvent::SetConfigOption { config_id, value } => {
                    cx.emit(ComposerEvent::SetConfigOption {
                        config_id: config_id.clone(),
                        value: value.clone(),
                    });
                }
                ModelOptionsPickerEvent::Opened => {
                    if this.dropdown.is_open() {
                        this.dropdown.close(
                            OverlayMotion::POPOVER_EXIT_DURATION,
                            |this| &mut this.dropdown,
                            cx,
                        );
                    }
                }
                ModelOptionsPickerEvent::Closed { restore_focus } => {
                    if *restore_focus {
                        window.focus(&this.input.focus_handle(cx), cx);
                    }
                }
            },
        );

        let queued_panel = cx.new(QueuedPromptsPanel::new);

        let queued_panel_sub = cx.subscribe_in(
            &queued_panel,
            window,
            |this, _panel, event, window, cx| match event {
                QueuedPromptsPanelEvent::Pause => cx.emit(ComposerEvent::PauseQueue),
                QueuedPromptsPanelEvent::Resume => cx.emit(ComposerEvent::ResumeQueue),
                QueuedPromptsPanelEvent::Clear => cx.emit(ComposerEvent::ClearQueue),
                QueuedPromptsPanelEvent::Edit(item_id) => {
                    this.begin_edit_queued_prompt(item_id.clone(), window, cx);
                }
                QueuedPromptsPanelEvent::Steer(item_id) => {
                    cx.emit(ComposerEvent::SteerQueuedPrompt(item_id.clone()));
                }
                QueuedPromptsPanelEvent::Remove(item_id) => {
                    cx.emit(ComposerEvent::RemoveQueuedPrompt(item_id.clone()));
                }
                QueuedPromptsPanelEvent::Move { item_id, delta } => {
                    cx.emit(ComposerEvent::MoveQueuedPrompt {
                        item_id: item_id.clone(),
                        delta: *delta,
                    });
                }
                QueuedPromptsPanelEvent::HeightChanged => {
                    this.report_height_if_changed(cx);
                }
            },
        );

        let prompt_cards = cx.new(|cx| {
            let mut panel = PromptCardsPanel::new(PromptCardsPanelStyle::Composer, cx);

            panel.set_image_loader(bridge.image_byte_loader(cx));

            panel
        });

        let prompt_cards_sub = cx.subscribe(&prompt_cards, |this, _panel, event, cx| match event {
            PromptCardsPanelEvent::RespondPermission {
                request_id,
                decision,
            } => cx.emit(ComposerEvent::RespondPermission {
                request_id: request_id.clone(),
                decision: decision.clone(),
            }),
            PromptCardsPanelEvent::RespondQuestion {
                request_id,
                decision,
            } => cx.emit(ComposerEvent::RespondQuestion {
                request_id: request_id.clone(),
                decision: decision.clone(),
            }),
            PromptCardsPanelEvent::RespondUrl {
                request_id,
                decision,
            } => cx.emit(ComposerEvent::RespondUrl {
                request_id: request_id.clone(),
                decision: *decision,
            }),
            PromptCardsPanelEvent::InvalidUrl { title, detail } => {
                cx.emit(ComposerEvent::AttachmentError {
                    title: title.clone(),
                    detail: Some(detail.clone()),
                });
            }
            PromptCardsPanelEvent::OpenSubagent(subagent_id) => {
                cx.emit(ComposerEvent::OpenSubagent(subagent_id.clone()));
            }
            PromptCardsPanelEvent::CopyCode(code) => {
                cx.emit(ComposerEvent::CopySnippet(code.clone()));
            }
            PromptCardsPanelEvent::HeightChanged => {
                this.report_height_if_changed(cx);
            }
        });

        let input_sub =
            cx.subscribe_in(
                &input,
                window,
                |this, _input, event, window, cx| match event {
                    TextInputEvent::Submit(text) => {
                        this.handle_submit_text_with_steer(text.as_ref(), Some(window), None, cx);
                    }
                    TextInputEvent::Changed(text) => {
                        if this.prompt_history.on_user_edit() {
                            this.sync_history_navigation_capture(cx);
                        }

                        this.refresh_completion_trigger(cx);
                        this.report_height_if_changed(cx);
                        this.schedule_draft_persist(cx);

                        let has_text = !text.trim().is_empty();

                        let is_client_command =
                            parse_client_command(text.as_ref(), this.client_command_capabilities())
                                .is_some();

                        if has_text != this.last_input_has_text
                            || is_client_command != this.last_input_is_client_command
                        {
                            this.last_input_has_text = has_text;
                            this.last_input_is_client_command = is_client_command;

                            cx.notify();
                        }
                    }
                    TextInputEvent::Escape => {
                        if !this.dismiss_transient_ui(Some(window), cx)
                            && this.is_running()
                            && is_escape_bound_to_stop_generation(cx)
                        {
                            cx.emit(ComposerEvent::CancelTurn);
                        }
                    }
                },
            );

        let area_sub = cx.subscribe_in(
            &input,
            window,
            |this, _input, event: &TextAreaEvent, window, cx| match event {
                TextAreaEvent::InterceptedKey(TextAreaKey::Up) => {
                    this.move_completion_selection(-1, cx);
                }
                TextAreaEvent::InterceptedKey(TextAreaKey::Down) => {
                    this.move_completion_selection(1, cx);
                }
                TextAreaEvent::InterceptedKey(TextAreaKey::Enter) => {
                    this.confirm_active_completion(true, window, cx);
                }
                TextAreaEvent::InterceptedKey(TextAreaKey::Tab) => {
                    this.confirm_active_completion(false, window, cx);
                }
                TextAreaEvent::CursorMoved(_) => {
                    this.refresh_completion_trigger(cx);
                }
                TextAreaEvent::PasteIntercepted(item_slot) => {
                    if let Some(item) = item_slot.borrow_mut().take() {
                        this.handle_clipboard_media(item, cx);
                    }
                }
                TextAreaEvent::SecondarySubmit(text) => {
                    this.handle_alternate_submit(text.as_ref(), window, cx);
                }
                TextAreaEvent::UpAtEmpty => {
                    if !this.edit_last_queued_prompt_if_empty(window, cx) {
                        this.navigate_history_up(window, cx);
                    }
                }
                TextAreaEvent::UpAtTop => {
                    this.navigate_history_up(window, cx);
                }
                TextAreaEvent::DownAtBottom => {
                    this.navigate_history_down(window, cx);
                }
                TextAreaEvent::HeightChanged(_) => {
                    this.report_height_if_changed(cx);
                }
            },
        );

        let store_sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            let settings_rev = s.settings_revision();

            if settings_rev == this.last_settings_revision {
                return;
            }

            this.last_settings_revision = settings_rev;

            let next = s.composer_prefs_slice();

            if this.prefs != next {
                let shortcut_changed = this.prefs.send_shortcut != next.send_shortcut;
                let providers_changed = this.prefs.providers_revision != next.providers_revision;

                let merge_skills_changed = this.prefs.merge_provider_skills_in_slash
                    != next.merge_provider_skills_in_slash;

                if providers_changed {
                    this.providers = s.providers().to_vec();
                }

                this.prefs = next;

                if shortcut_changed {
                    let mapped = map_submit_shortcut(this.prefs.send_shortcut);
                    let ph = composer_placeholder(this.prefs.send_shortcut, cx);

                    this.input.update(cx, |input, cx| {
                        input.set_submit_shortcut(mapped, cx);
                        input.set_placeholder(ph, cx);
                    });
                }

                if providers_changed {
                    this.sync_cache_expiry_timer(cx);
                    this.report_height_if_changed(cx);
                }

                if merge_skills_changed
                    && this
                        .completion
                        .as_ref()
                        .is_some_and(|popup| popup.trigger.is_slash())
                {
                    this.refresh_completion_trigger(cx);
                }

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            let ph = composer_placeholder(this.prefs.send_shortcut, cx);

            this.input.update(cx, |input, cx| {
                input.set_placeholder(ph, cx);
            });

            cx.notify();
        });

        let empty_expanded = HashSet::new();

        let initial_height = compute_composer_height_with_prompt_state(
            input.read(cx).desired_height(),
            &ComposerSessionState::default(),
            false,
            None,
            None,
            0.0,
            0,
            0,
            false,
            &empty_expanded,
            false,
            false,
        );

        let context_usage = cx.new(ContextUsagePopover::new);

        cx.on_release(|this, cx| {
            this.flush_pending_draft(cx);
        })
        .detach();

        Self {
            store,
            bridge,
            prefs,
            providers,
            last_settings_revision,
            session: ComposerSessionState::default(),
            mode_option_index: None,
            input,
            attachments: Vec::new(),
            references: Vec::new(),
            draft_generation: 0,
            pending_image_slots: 0,
            drafts_by_chat: HashMap::new(),
            draft_dirty: false,
            suppress_draft_persist: false,
            draft_save_task: None,
            editing_queued_id: None,
            stashed_draft: None,
            prompt_history: InputHistoryNavigator::default(),
            history_by_chat: HashMap::new(),
            history_load_gen: 0,
            queued_panel,
            commands_rev: 0,
            slash_index_cache: None,
            skill_index_cache: None,
            slash_popup_cache_key: None,
            skill_popup_cache_rev: None,
            completion: None,
            completion_scroll: ScrollHandle::new(),
            mention_search_gen: 0,
            suppress_next_completion_refresh: false,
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
            render_count: Cell::new(0),
            _subscriptions: vec![
                input_sub,
                area_sub,
                model_picker_sub,
                queued_panel_sub,
                prompt_cards_sub,
                store_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    pub fn desired_height(&self, cx: &App) -> Pixels {
        let (question_collapsed, question_body_height_px) = {
            let panel = self.prompt_cards.read(cx);

            (panel.question_collapsed(), panel.question_body_height_px())
        };

        let (show_all_queued, expanded_queued_ids) = {
            let panel = self.queued_panel.read(cx);

            (panel.show_all(), panel.expanded_ids())
        };

        compute_composer_height_with_prompt_state(
            self.input.read(cx).desired_height(),
            &self.session,
            question_collapsed,
            question_body_height_px,
            self.active_provider(),
            self.plan_steps_height_px,
            self.attachments.len(),
            self.references.len(),
            show_all_queued,
            expanded_queued_ids,
            self.editing_queued_id.is_some(),
            self.is_cache_expired_banner_visible(),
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

    #[cfg(test)]
    pub(crate) fn context_usage_popover_for_test(&self) -> Entity<ContextUsagePopover> {
        self.context_usage.clone()
    }

    pub fn input_focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }

    pub fn load_rewound_draft(
        &mut self,
        draft: &RewoundPromptDraft,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(item_id) = self.editing_queued_id.take() {
            self.stashed_draft = None;

            cx.emit(ComposerEvent::SetQueuedPromptEditing {
                chat_id: self.session.chat_id.clone(),
                item_id,
                editing: false,
            });
        }

        self.load_draft_content(
            &draft.text,
            &draft.attachments,
            &draft.references,
            Some(window),
            cx,
        );

        self.reload_active_chat_history(cx);
        self.persist_active_draft_now(cx);
    }

    fn load_draft_content(
        &mut self,
        text: &str,
        attachments: &[BlobRef],
        references: &[FileReference],
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        self.bump_draft_generation();

        let prev_suppress = self.suppress_draft_persist;

        self.suppress_draft_persist = true;

        self.input.update(cx, |input, cx| {
            input.set_text_and_emit(text, window, cx);
        });

        self.suppress_draft_persist = prev_suppress;

        self.references = references.to_vec();

        self.attachments.clear();

        for blob_ref in attachments {
            self.attachments.push(DraftAttachment {
                blob: blob_ref.clone(),
                preview: None,
                label: SharedString::from("image"),
            });
        }

        self.load_missing_attachment_previews(cx);
        self.sync_input_flags(cx);
        self.refresh_completion_trigger(cx);
        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn load_missing_attachment_previews(&mut self, cx: &mut Context<Self>) {
        let pending_blobs: Vec<BlobRef> = self
            .attachments
            .iter()
            .filter(|attachment| attachment.preview.is_none())
            .map(|attachment| attachment.blob.clone())
            .collect();

        if pending_blobs.is_empty() {
            return;
        }

        let generation = self.draft_generation;
        let blobs = Arc::clone(self.bridge.blob_store());

        cx.spawn(async move |this, cx| {
            let (loaded, missing) = cx
                .background_executor()
                .spawn(async move {
                    let mut loaded = Vec::new();
                    let mut missing = HashSet::new();

                    for blob_ref in pending_blobs {
                        if let Some(stored) = blobs.get(&blob_ref.blob_id) {
                            let format = image_format_from_media_type(&blob_ref.media_type)
                                .unwrap_or(ImageFormat::Png);

                            loaded.push((
                                blob_ref.blob_id,
                                Arc::new(Image::from_bytes(format, stored.bytes)),
                            ));
                        } else {
                            missing.insert(blob_ref.blob_id);
                        }
                    }

                    (loaded, missing)
                })
                .await;

            if loaded.is_empty() && missing.is_empty() {
                return;
            }

            let _ = this.update(cx, |this, cx| {
                if this.draft_generation != generation {
                    return;
                }

                let mut updated = false;

                for (blob_id, image) in loaded {
                    for attachment in &mut this.attachments {
                        if attachment.blob.blob_id == blob_id && attachment.preview.is_none() {
                            attachment.preview = Some(Arc::clone(&image));
                            updated = true;
                        }
                    }
                }

                let mut pruned = false;

                if !missing.is_empty() {
                    let before = this.attachments.len();

                    this.attachments
                        .retain(|attachment| !missing.contains(&attachment.blob.blob_id));

                    pruned = this.attachments.len() != before;
                }

                if pruned {
                    this.report_height_if_changed(cx);
                    this.persist_active_draft_now(cx);
                }

                if updated || pruned {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn capture_draft(&self, cx: &App) -> SavedComposerDraft {
        SavedComposerDraft {
            input: self.input.read(cx).snapshot(),
            attachments: self.attachments.clone(),
            references: self.references.clone(),
        }
    }

    fn capture_stored_draft(&self, cx: &App) -> StoredComposerDraft {
        StoredComposerDraft {
            text: self.input.read(cx).text().to_string(),
            attachments: self
                .attachments
                .iter()
                .map(|entry| entry.blob.clone())
                .collect(),
            references: self.references.clone(),
        }
    }

    fn sync_input_flags(&mut self, cx: &App) {
        let text = self.input.read(cx).text();

        self.last_input_has_text = !text.trim().is_empty();

        self.last_input_is_client_command =
            parse_client_command(text, self.client_command_capabilities()).is_some();
    }

    fn schedule_draft_persist(&mut self, cx: &mut Context<Self>) {
        if self.suppress_draft_persist
            || self.editing_queued_id.is_some()
            || self.session.chat_id.is_none()
        {
            return;
        }

        self.draft_dirty = true;

        if self.input.read(cx).text().is_empty()
            && self.attachments.is_empty()
            && self.references.is_empty()
        {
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

    pub(super) fn persist_active_draft_now(&mut self, cx: &mut Context<Self>) {
        if self.suppress_draft_persist
            || self.editing_queued_id.is_some()
            || self.session.chat_id.is_none()
        {
            return;
        }

        self.draft_dirty = true;

        self.flush_pending_draft(cx);
    }

    /// Immediately persists any pending debounced edits for the active chat to `AppState` and SQLite.
    pub(crate) fn flush_pending_draft(&mut self, cx: &mut App) {
        self.draft_save_task = None;

        if !self.draft_dirty || self.editing_queued_id.is_some() {
            return;
        }

        self.draft_dirty = false;

        let Some(chat_id) = self.session.chat_id.clone() else {
            return;
        };

        let stored = self.capture_stored_draft(cx);

        self.store.update(cx, |store, _| {
            store.save_chat_draft(&chat_id, stored);
        });
    }

    fn restore_persisted_draft(&mut self, draft: &StoredComposerDraft, cx: &mut Context<Self>) {
        let prev_suppress = self.suppress_draft_persist;

        self.suppress_draft_persist = true;
        self.draft_dirty = false;

        self.load_draft_content(&draft.text, &draft.attachments, &draft.references, None, cx);

        self.suppress_draft_persist = prev_suppress;
    }

    fn apply_draft(
        &mut self,
        draft: SavedComposerDraft,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        self.bump_draft_generation();

        self.suppress_next_completion_refresh = false;

        self.input.update(cx, |input, cx| {
            input.restore_snapshot(draft.input, window, cx);
        });

        self.attachments = draft.attachments;
        self.references = draft.references;

        self.load_missing_attachment_previews(cx);
        self.sync_input_flags(cx);
    }

    fn restore_stashed_draft(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        let draft = self.stashed_draft.take().unwrap_or_default();

        self.apply_draft(draft, window, cx);
        self.dismiss_completion(cx);
        self.refresh_completion_trigger(cx);
        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn begin_edit_queued_prompt(
        &mut self,
        item_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self
            .session
            .queued_prompts
            .iter()
            .find(|entry| entry.id == item_id)
            .cloned()
        else {
            return;
        };

        if self.editing_queued_id.as_deref() == Some(item_id.as_str()) {
            window.focus(&self.input.focus_handle(cx), cx);

            return;
        }

        if self.editing_queued_id.is_none() {
            // Restore any previewed history entry back to the real unsent draft before stashing
            // so quitting or cancelling queued-prompt editing never loses the user's draft.
            self.restore_history_stashed_draft(Some(window), cx);

            // Persist the real unsent draft before stashing so quitting while editing a queued
            // prompt never loses the user's draft or overwrites it with the queued item.
            self.flush_pending_draft(cx);

            self.stashed_draft = Some(self.capture_draft(cx));
        }

        let previous_id = self.editing_queued_id.replace(item_id.clone());

        self.sync_history_navigation_capture(cx);
        self.sync_queued_panel(cx);

        cx.emit(ComposerEvent::SetQueuedPromptEditing {
            chat_id: self.session.chat_id.clone(),
            item_id,
            editing: true,
        });

        if let Some(prev_id) = previous_id {
            cx.emit(ComposerEvent::SetQueuedPromptEditing {
                chat_id: self.session.chat_id.clone(),
                item_id: prev_id,
                editing: false,
            });
        }

        let refs = item.references.unwrap_or_default();

        self.load_draft_content(&item.text, &item.attachments, &refs, Some(window), cx);

        window.focus(&self.input.focus_handle(cx), cx);
    }

    fn cancel_edit_queued_prompt(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        let Some(item_id) = self.editing_queued_id.take() else {
            return;
        };

        self.sync_history_navigation_capture(cx);
        self.sync_queued_panel(cx);
        self.restore_stashed_draft(window, cx);

        cx.emit(ComposerEvent::SetQueuedPromptEditing {
            chat_id: self.session.chat_id.clone(),
            item_id,
            editing: false,
        });
    }

    fn save_edit_queued_prompt(
        &mut self,
        raw: &str,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(item_id) = self.editing_queued_id.clone() else {
            return false;
        };

        let trimmed = raw.trim();

        if trimmed.is_empty() && self.attachments.is_empty() && self.references.is_empty() {
            return false;
        }

        let attachments: Vec<BlobRef> = self
            .attachments
            .iter()
            .map(|entry| entry.blob.clone())
            .collect();

        let references = self.references.clone();

        self.editing_queued_id = None;

        self.sync_history_navigation_capture(cx);
        self.sync_queued_panel(cx);

        self.restore_stashed_draft(window, cx);

        cx.emit(ComposerEvent::UpdateQueuedPrompt {
            item_id,
            text: trimmed.to_string(),
            attachments,
            references,
        });

        true
    }

    #[cfg(test)]
    pub(crate) fn set_draft_text(&mut self, text: &str, window: &Window, cx: &mut Context<Self>) {
        self.suppress_next_completion_refresh = false;

        if self.prompt_history.on_user_edit() {
            self.sync_history_navigation_capture(cx);
        }

        self.input.update(cx, |input, cx| {
            input.set_text(text, window, cx);
        });

        self.sync_input_flags(cx);
        self.refresh_completion_trigger(cx);
        self.report_height_if_changed(cx);
        self.schedule_draft_persist(cx);

        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn draft_text(&self, cx: &App) -> String {
        self.input.read(cx).text().to_string()
    }

    #[cfg(test)]
    pub(crate) fn attachments_len(&self) -> usize {
        self.attachments.len()
    }

    #[cfg(test)]
    pub(crate) fn references(&self) -> &[FileReference] {
        &self.references
    }

    #[cfg(test)]
    pub(crate) fn completion_item_count(&self) -> usize {
        self.completion.as_ref().map_or(0, |c| c.items.len())
    }

    #[cfg(test)]
    pub(crate) fn prompt_history_len_for_test(&self) -> usize {
        self.prompt_history.entries().len()
    }

    #[cfg(test)]
    pub(crate) fn attach_image_for_test(
        &mut self,
        bytes: Vec<u8>,
        media_type: &str,
        cx: &mut Context<Self>,
    ) {
        if !self.images_supported() {
            self.emit_images_unsupported(cx);

            return;
        }

        if self.attachments.len() + self.pending_image_slots >= MAX_ATTACHMENTS_PER_MESSAGE {
            self.emit_attachment_limit(cx);

            return;
        }

        let normalized = normalize_image_media_type(media_type);

        match self.bridge.store_image_blob(&bytes, &normalized) {
            Ok(blob) => {
                self.push_stored_image_attachment(blob, bytes, "test-image.png".to_string(), cx);
            }
            Err(err) => {
                self.emit_attachment_error(err.to_string(), cx);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn attach_paths_for_test(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.attach_paths(paths, cx);
    }

    #[cfg(test)]
    pub(crate) fn confirm_completion_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_active_completion(true, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn complete_completion_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_active_completion(false, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn move_completion_for_test(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.move_completion_selection(delta, cx);
    }

    pub fn clear_draft(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.bump_draft_generation();

        self.draft_save_task = None;
        self.draft_dirty = false;

        self.suppress_next_completion_refresh = false;

        self.prompt_history.on_user_edit();

        let prev_suppress = self.suppress_draft_persist;

        self.suppress_draft_persist = true;

        self.input.update(cx, |input, cx| {
            input.clear(window, cx);
        });

        self.suppress_draft_persist = prev_suppress;

        self.sync_history_navigation_capture(cx);

        self.attachments.clear();
        self.references.clear();

        self.last_input_has_text = false;
        self.last_input_is_client_command = false;

        if self.editing_queued_id.is_none()
            && let Some(chat_id) = self.session.chat_id.clone()
        {
            self.store.update(cx, |store, _| {
                store.clear_chat_draft(&chat_id);
            });
        }

        self.dismiss_completion(cx);
        self.report_height_if_changed(cx);

        cx.notify();
    }

    /// Inserts a formatted Markdown blockquote into the draft input and focuses the composer.
    pub fn insert_quote(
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
            window.focus(&self.input.focus_handle(cx), cx);
        }

        self.report_height_if_changed(cx);

        cx.notify();

        true
    }

    /// Appends raw Markdown context (such as terminal command output from "Ask Agent")
    /// to the active composer draft without extra quote wrapping.
    pub fn append_markdown(
        &mut self,
        markdown: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        let trimmed = markdown.trim();

        if trimmed.is_empty() {
            return false;
        }

        let current = self.input.read(cx).text().to_string();

        let next = if current.trim().is_empty() {
            trimmed.to_string()
        } else if current.ends_with("\n\n") {
            format!("{current}{trimmed}")
        } else if current.ends_with('\n') {
            format!("{current}\n{trimmed}")
        } else {
            format!("{current}\n\n{trimmed}")
        };

        self.input.update(cx, |input, cx| {
            input.set_text_and_emit(next, window.as_deref(), cx);
        });

        if let Some(window) = window {
            window.focus(&self.input.focus_handle(cx), cx);
        }

        self.report_height_if_changed(cx);

        cx.notify();

        true
    }

    /// Adds a workspace `@` file reference chip, returning `false` if already present.
    pub fn add_file_reference(
        &mut self,
        file_ref: FileReference,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .references
            .iter()
            .any(|existing| existing.absolute_path == file_ref.absolute_path)
        {
            if let Some(window) = window {
                window.focus(&self.input.focus_handle(cx), cx);
            }

            return false;
        }

        self.references.push(file_ref);

        if let Some(window) = window {
            window.focus(&self.input.focus_handle(cx), cx);
        }

        self.report_height_if_changed(cx);
        self.persist_active_draft_now(cx);

        cx.notify();

        true
    }

    #[cfg(test)]
    pub(crate) fn draft_text_for_test(&self, cx: &App) -> String {
        self.input.read(cx).text().to_string()
    }

    #[cfg(test)]
    pub(crate) fn references_for_test(&self) -> &[FileReference] {
        &self.references
    }

    #[cfg(test)]
    pub(crate) fn session_config_options_for_test(&self) -> &[ChatConfigOption] {
        &self.session.config_options
    }

    #[cfg(test)]
    pub(crate) fn is_mode_dropdown_open_for_test(&self) -> bool {
        matches!(self.dropdown.current(), Some((ActiveDropdown::Mode, true)))
    }

    #[cfg(test)]
    pub(crate) fn is_model_dropdown_open_for_test(&self, cx: &App) -> bool {
        self.model_picker.read(cx).is_open()
    }

    #[cfg(test)]
    pub(crate) fn model_highlight_index_for_test(&self, cx: &App) -> usize {
        self.model_picker.read(cx).highlight_index()
    }

    #[cfg(test)]
    pub(crate) fn set_model_search_query_for_test(&mut self, query: &str, cx: &mut Context<Self>) {
        self.model_picker.update(cx, |picker, cx| {
            picker.set_search_query(query, cx);
        });
    }

    #[cfg(test)]
    pub(crate) fn handle_drop_queued_prompt_for_test(
        &mut self,
        dragged_id: &str,
        target_idx: usize,
        cx: &mut Context<Self>,
    ) {
        self.queued_panel.update(cx, |panel, cx| {
            panel.handle_drop(dragged_id, target_idx, cx);
        });
    }

    #[cfg(test)]
    pub(crate) fn is_queued_expanded_for_test(&self, item_id: &str, cx: &App) -> bool {
        self.queued_panel.read(cx).is_expanded(item_id)
    }

    #[cfg(test)]
    pub(crate) fn editing_queued_id_for_test(&self) -> Option<&str> {
        self.editing_queued_id.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn is_cache_expired_banner_visible_for_test(&self) -> bool {
        self.is_cache_expired_banner_visible()
    }

    pub fn saved_draft_count(&self) -> usize {
        self.drafts_by_chat.len()
    }

    pub fn cached_history_count(&self) -> usize {
        self.history_by_chat.len()
    }

    pub fn retain_drafts(&mut self, open_chat_ids: &HashSet<ChatId>) {
        self.drafts_by_chat
            .retain(|chat_id, _| open_chat_ids.contains(chat_id));

        self.history_by_chat
            .retain(|chat_id, _| open_chat_ids.contains(chat_id));
    }

    pub fn session_config_options(&self) -> &[ChatConfigOption] {
        &self.session.config_options
    }

    #[cfg(test)]
    pub(crate) fn is_models_refreshing_for_test(&self) -> bool {
        self.session.models_refreshing
    }

    pub fn is_live_session(&self) -> bool {
        self.session.is_live
    }

    pub fn set_models_refreshing(&mut self, refreshing: bool, cx: &mut Context<Self>) {
        if self.session.models_refreshing == refreshing {
            return;
        }

        self.session.models_refreshing = refreshing;

        self.sync_model_picker(cx);

        cx.notify();
    }

    pub fn sync_session(&mut self, next: ComposerSessionState, cx: &mut Context<Self>) {
        if self.session != next {
            let prev_usage_visible = is_context_usage_visible(self.session.usage);
            let next_usage_visible = is_context_usage_visible(next.usage);

            if !self.session.differs_outside_context_usage(&next)
                && prev_usage_visible == next_usage_visible
            {
                self.session.usage = next.usage;
                self.session.context_composition = next.context_composition;
                self.session.session_stats = next.session_stats;

                let usage = self.session.usage;
                let composition = self.session.context_composition.clone();
                let session_stats = self.session.session_stats;

                self.context_usage.update(cx, |popover, cx| {
                    popover.sync(usage, composition, session_stats, false, cx);
                });

                return;
            }

            let chat_changed = self.session.chat_id != next.chat_id;
            let previous_chat_id = self.session.chat_id.clone();
            let next_chat_id = next.chat_id.clone();
            let workspace_changed = self.session.workspace != next.workspace;
            let commands_changed = self.session.commands != next.commands;

            if commands_changed {
                self.commands_rev = self.commands_rev.wrapping_add(1);
            }

            let config_changed = self.session.config_options != next.config_options
                || self.session.models_refreshing != next.models_refreshing;

            self.session = next;

            if chat_changed {
                self.draft_save_task = None;

                self.queued_panel.update(cx, |panel, cx| {
                    panel.reset_for_chat_switch(cx);
                });

                // Restore any stashed draft before persisting the outgoing tab so editing a queued
                // prompt or browsing input history never overwrites the tab's unsent draft.
                if let Some(item_id) = self.editing_queued_id.take() {
                    let restored = self.stashed_draft.take().unwrap_or_default();

                    self.apply_draft(restored, None, cx);

                    cx.emit(ComposerEvent::SetQueuedPromptEditing {
                        chat_id: previous_chat_id.clone(),
                        item_id,
                        editing: false,
                    });
                } else {
                    self.restore_history_stashed_draft(None, cx);
                }

                if let Some(prev_id) = previous_chat_id.as_ref() {
                    if self.store.read(cx).has_open_chat(prev_id) {
                        let outgoing = self.capture_draft(cx);
                        let stored = self.capture_stored_draft(cx);

                        if outgoing.is_empty() {
                            self.drafts_by_chat.remove(prev_id);
                        } else {
                            self.drafts_by_chat.insert(prev_id.clone(), outgoing);
                        }

                        if self.draft_dirty {
                            self.store.update(cx, |store, _| {
                                store.save_chat_draft(prev_id, stored);
                            });
                        }
                    } else {
                        self.drafts_by_chat.remove(prev_id);
                    }
                }

                self.draft_dirty = false;

                if let Some(incoming) = next_chat_id
                    .as_ref()
                    .and_then(|chat_id| self.drafts_by_chat.remove(chat_id))
                {
                    self.apply_draft(incoming, None, cx);
                } else if let Some(persisted) = next_chat_id
                    .as_ref()
                    .and_then(|chat_id| self.store.read(cx).draft_for_chat(chat_id).cloned())
                {
                    self.restore_persisted_draft(&persisted, cx);
                } else {
                    self.apply_draft(SavedComposerDraft::default(), None, cx);
                }

                self.switch_chat_history(previous_chat_id.as_ref(), next_chat_id.as_ref(), cx);
                self.dismiss_completion(cx);
                self.close_dropdown(None, cx);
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

            let usage = self.session.usage;
            let composition = self.session.context_composition.clone();
            let session_stats = self.session.session_stats;

            self.context_usage.update(cx, |popover, cx| {
                popover.sync(usage, composition, session_stats, chat_changed, cx);
            });

            if self.session.plan.is_empty() || !self.session.plan_docked {
                self.plan_disclosure.clear();

                self.plan_steps_height_px = 0.0;
            }

            if workspace_changed {
                self.dismiss_completion(cx);
            } else if commands_changed
                && self
                    .completion
                    .as_ref()
                    .is_some_and(|popup| !popup.trigger.is_mention())
            {
                self.refresh_completion_trigger(cx);
            }

            self.sync_cache_expiry_timer(cx);
            self.report_height_if_changed(cx);

            cx.notify();
        }
    }

    pub fn set_plan_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
        if self.session.plan_docked != docked {
            self.session.plan_docked = docked;

            if !docked {
                self.plan_disclosure.clear();

                self.plan_steps_height_px = 0.0;
            }

            self.sync_cache_expiry_timer(cx);
            self.report_height_if_changed(cx);

            cx.notify();
        }
    }

    fn sync_prompt_cards(&self, cx: &mut Context<Self>) {
        let permissions = self.session.pending_permissions.clone();
        let questions = self.session.pending_questions.clone();
        let urls = self.session.pending_url_elicitations.clone();

        self.prompt_cards.update(cx, |panel, cx| {
            panel.sync(permissions, questions, urls, cx);
        });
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

        self.prompt_cards.update(cx, |panel, cx| {
            panel.handle_question_key_down(event, host_input_focused, window, cx)
        })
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

    pub(crate) fn activate_question(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.prompt_cards.update(cx, |panel, cx| {
            panel.activate_question(request_id, cx);
        });
    }

    pub(crate) fn clear_url_submitting(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.prompt_cards.update(cx, |panel, cx| {
            panel.clear_url_submitting(request_id, cx);
        });
    }

    fn toggle_plan_expanded(&mut self, cx: &mut Context<Self>) {
        let key = SharedString::from(PLAN_DISCLOSURE_KEY);

        self.plan_disclosure.toggle(
            key,
            |this| &mut this.plan_disclosure,
            |this, _key, cx| {
                this.plan_steps_height_px = 0.0;

                this.report_height_if_changed(cx);
            },
            cx,
        );

        if !self
            .plan_disclosure
            .is_mounted(&SharedString::from(PLAN_DISCLOSURE_KEY))
        {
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

    pub fn submit_current(&mut self, window: &Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();

        if self.editing_queued_id.is_some() {
            self.save_edit_queued_prompt(&text, Some(window), cx);

            return;
        }

        if self.handle_submit_text_with_steer(&text, Some(window), None, cx) {
            self.clear_draft(window, cx);
        }
    }

    fn handle_submit_text_with_steer(
        &mut self,
        raw: &str,
        window: Option<&Window>,
        steer_override: Option<bool>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.editing_queued_id.is_some() {
            self.save_edit_queued_prompt(raw, window, cx);

            return false;
        }

        if let Some(command) = parse_client_command(raw, self.client_command_capabilities()) {
            self.dismiss_completion(cx);

            if let Some(window) = window {
                self.clear_draft(window, cx);
            }

            cx.emit(ComposerEvent::ExecuteClientCommand(command));

            return false;
        }

        let trimmed = raw.trim();

        if trimmed.is_empty() && self.attachments.is_empty() && self.references.is_empty() {
            return false;
        }

        let steer = steer_override.unwrap_or_else(|| {
            self.is_running() && self.prefs.busy_submit_behavior == BusySubmitBehavior::Steer
        });

        let attachments: Vec<BlobRef> = self
            .attachments
            .iter()
            .map(|entry| entry.blob.clone())
            .collect();

        let references = self.references.clone();

        self.dismiss_completion(cx);

        let check_now = now_ms();

        if !self.is_running()
            && self.session.phase != ChatPhase::Cancelling
            && let Some(live_check) = self.evaluate_cache_expiry_at(check_now)
            && live_check.expired
        {
            self.cache_clock_ms = check_now;

            self.report_height_if_changed(cx);
            self.sync_cache_expiry_timer(cx);

            cx.emit(ComposerEvent::ConfirmCacheExpiredSubmit {
                text: trimmed.to_string(),
                attachments,
                references,
                steer,
                elapsed_ms: live_check.elapsed_ms,
                ttl_minutes: live_check.ttl_minutes,
            });

            cx.notify();

            return false;
        }

        self.record_submitted_prompt(None, trimmed, cx);

        cx.emit(ComposerEvent::SubmitPrompt {
            text: trimmed.to_string(),
            attachments,
            references,
            steer,
        });

        true
    }

    fn handle_alternate_submit(&mut self, raw: &str, window: &Window, cx: &mut Context<Self>) {
        if self.editing_queued_id.is_some() {
            self.save_edit_queued_prompt(raw, Some(window), cx);

            return;
        }

        if let Some(command) = parse_client_command(raw, self.client_command_capabilities()) {
            self.dismiss_completion(cx);
            self.clear_draft(window, cx);

            cx.emit(ComposerEvent::ExecuteClientCommand(command));

            return;
        }

        let has_content =
            !raw.trim().is_empty() || !self.attachments.is_empty() || !self.references.is_empty();

        if self.is_running() {
            if has_content {
                let opposite_steer = self.prefs.busy_submit_behavior != BusySubmitBehavior::Steer;

                self.handle_submit_text_with_steer(raw, Some(window), Some(opposite_steer), cx);
            } else if self.session.phase != ChatPhase::Cancelling
                && let Some(first) = self
                    .session
                    .queued_prompts
                    .first()
                    .filter(|item| item.editing != Some(true))
            {
                cx.emit(ComposerEvent::SteerQueuedPrompt(first.id.clone()));
            }

            return;
        }

        if has_content {
            self.handle_submit_text_with_steer(raw, Some(window), None, cx);
        }
    }

    fn edit_last_queued_prompt_if_empty(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.editing_queued_id.is_some()
            || self.prompt_history.is_browsing()
            || !self.attachments.is_empty()
            || !self.references.is_empty()
            || !self.input.read(cx).text().is_empty()
        {
            return false;
        }

        let Some(last_id) = self
            .session
            .queued_prompts
            .iter()
            .rev()
            .find(|item| item.editing != Some(true))
            .map(|item| item.id.clone())
        else {
            return false;
        };

        self.begin_edit_queued_prompt(last_id, window, cx);

        true
    }

    fn sync_queued_panel(&self, cx: &mut Context<Self>) {
        let items = self.session.queued_prompts.clone();
        let paused_reason = self.session.queue_paused_reason;
        let editing_id = self.editing_queued_id.clone();
        let running = self.is_running();
        let cancelling = self.session.phase == ChatPhase::Cancelling;

        self.queued_panel.update(cx, |panel, cx| {
            panel.sync(items, paused_reason, editing_id, running, cancelling, cx);
        });
    }

    fn sync_model_picker(&mut self, cx: &mut Context<Self>) {
        let partitioned = partition_config_options(&self.session.config_options);

        self.mode_option_index = partitioned.mode.and_then(|mode_opt| {
            self.session
                .config_options
                .iter()
                .position(|opt| opt.id == mode_opt.id)
        });

        let model = partitioned.model.cloned();
        let extras: Vec<ChatConfigOption> = partitioned.extras.into_iter().cloned().collect();
        let refreshing = self.session.models_refreshing;

        self.model_picker.update(cx, |picker, cx| {
            picker.sync(model, extras, refreshing, cx);
        });
    }

    fn is_running(&self) -> bool {
        matches!(
            self.session.phase,
            ChatPhase::Prompting
                | ChatPhase::AwaitingPermission
                | ChatPhase::Starting
                | ChatPhase::Replaying
        )
    }

    fn is_mode_locked(&self) -> bool {
        self.session.phase.is_working()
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
            self.model_picker.update(cx, |picker, cx| {
                picker.close(None, cx);
            });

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
        if self.completion.is_some() {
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

        if self.completion.is_some() {
            self.dismiss_completion(cx);
        }

        if self.dropdown.is_open() {
            self.dropdown.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.dropdown,
                cx,
            );
        }

        self.model_picker
            .update(cx, |picker, cx| picker.toggle_open(window, cx))
    }

    pub fn is_running_turn(&self) -> bool {
        self.is_running()
    }

    fn close_dropdown(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.dropdown.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.dropdown,
            cx,
        );

        self.model_picker.update(cx, |picker, cx| {
            picker.close(window, cx);
        });
    }
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let host_input_empty = self.input.read(cx).is_empty();
        let host_input_focus = self.input.focus_handle(cx);

        self.prompt_cards.update(cx, |panel, cx| {
            panel.apply_pending_focus(host_input_empty, Some(&host_input_focus), window, cx);
        });

        let theme = cx.theme();
        let is_focused = self.input.focus_handle(cx).is_focused(window);
        let has_text = !self.input.read(cx).text().trim().is_empty();

        self.last_input_has_text = has_text;

        let has_content = has_text || !self.attachments.is_empty() || !self.references.is_empty();
        let running = self.is_running();

        let surface = theme.elevated_surface();

        let is_editing_queued = self.editing_queued_id.is_some();
        let cache_expired_banner = self.is_cache_expired_banner_visible();

        let border_color = if is_editing_queued {
            theme.accent
        } else if cache_expired_banner {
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

        let attach_btn = div()
            .id("composer-attach-btn")
            .debug_selector(|| "composer-attach-btn".to_string())
            .flex()
            .items_center()
            .justify_center()
            .size(px(28.0))
            .rounded_full()
            .cursor_pointer()
            .hover(move |s| s.bg(attach_hover))
            .tooltip(tooltip_text(attach_tip))
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                this.open_attachment_picker(cx);
            }))
            .child(
                Icon::new(IconName::Plus)
                    .size(px(14.5))
                    .color(theme.fg_secondary),
            );

        let mut left_toolbar = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .min_w_0()
            .child(attach_btn);

        if let Some(provider_pill) = self.render_provider_selector(cx) {
            left_toolbar = left_toolbar.child(provider_pill);
        }

        if let Some(opt) = self
            .mode_option_index
            .and_then(|idx| self.session.config_options.get(idx))
            && let Some(pill) = self.render_mode_select(opt, cx)
        {
            left_toolbar = left_toolbar.child(pill);
        }

        let mut right_toolbar = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        if self.model_picker.read(cx).is_visible() {
            right_toolbar = right_toolbar.child(self.model_picker.clone());
        }

        if self.context_usage.read(cx).is_visible() {
            right_toolbar = right_toolbar.child(self.context_usage.clone());
        }

        let cancelling = self.session.phase == ChatPhase::Cancelling;

        let action_btn = if (running || cancelling) && !has_content && !is_editing_queued {
            let is_dark = theme.is_dark();
            let stop_border = theme.danger.opacity(if is_dark { 0.28 } else { 0.22 });
            let stop_hover = theme.danger.opacity(if is_dark { 0.24 } else { 0.18 });
            let stop_hover_border = theme.danger.opacity(if is_dark { 0.38 } else { 0.32 });
            let stop_active = theme.danger.opacity(if is_dark { 0.32 } else { 0.25 });

            let mut stop_btn = div()
                .id("composer-stop-btn")
                .debug_selector(|| "composer-stop-btn".to_string())
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded_full()
                .border_1()
                .border_color(stop_border)
                .bg(theme.danger_soft)
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.prevent_default();
                })
                .child(
                    Icon::new(IconName::Square)
                        .size(px(12.0))
                        .color(theme.danger),
                );

            if cancelling {
                stop_btn = stop_btn
                    .opacity(0.55)
                    .tooltip(tooltip_text(tr!(cx, "chat.stopping")));
            } else {
                stop_btn = stop_btn
                    .cursor_pointer()
                    .hover(move |s| s.bg(stop_hover).border_color(stop_hover_border))
                    .active(move |s| s.bg(stop_active))
                    .tooltip(tooltip_text(tr!(cx, "composer.stop")))
                    .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                        cx.emit(ComposerEvent::CancelTurn);
                    }));
            }

            stop_btn
        } else {
            let accent_hover = theme.accent_hover;
            let accent_active = theme.accent;

            let is_client_command = parse_client_command(
                self.input.read(cx).text(),
                self.client_command_capabilities(),
            )
            .is_some();

            self.last_input_is_client_command = is_client_command;

            let (tip, action_icon) = if is_editing_queued {
                (tr!(cx, "composer.editing_queued_save"), IconName::Check)
            } else if is_client_command {
                (tr!(cx, "composer.run_command"), IconName::ArrowUp)
            } else if running {
                if self.prefs.busy_submit_behavior == BusySubmitBehavior::Steer {
                    (tr!(cx, "composer.steer_send"), IconName::ArrowUp)
                } else {
                    (tr!(cx, "composer.queue_send"), IconName::ArrowUp)
                }
            } else if cancelling {
                (tr!(cx, "composer.queue_send"), IconName::ArrowUp)
            } else {
                (tr!(cx, "composer.send"), IconName::ArrowUp)
            };

            let mut send_btn = div()
                .id("composer-send-btn")
                .debug_selector(|| "composer-send-btn".to_string())
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded_full()
                .bg(theme.accent)
                .tooltip(tooltip_text(tip))
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.prevent_default();
                })
                .child(Icon::new(action_icon).size(px(15.0)).color(theme.accent_fg));

            if has_content {
                send_btn = send_btn
                    .shadow(theme.shadow_primary_cta.clone())
                    .child(SurfaceRim::button_bevel(
                        px(16.0),
                        theme.button_bevel_top,
                        theme.button_bevel_bottom,
                    ))
                    .cursor_pointer()
                    .hover(move |s| s.bg(accent_hover))
                    .active(move |s| s.bg(accent_active).opacity(0.85))
                    .on_click(cx.listener(|this, _event: &ClickEvent, window, cx| {
                        this.submit_current(window, cx);
                    }));
            } else {
                send_btn = send_btn.opacity(0.35);
            }

            send_btn
        };

        right_toolbar = right_toolbar.child(action_btn);

        let drop_border = theme.accent;
        let drop_bg = theme.accent_soft;

        let card_specular = if is_focused {
            theme.surface_specular_top_focus
        } else {
            theme.surface_specular_top
        };

        let mut card = div()
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(20.0))
            .border_1()
            .border_color(border_color)
            .bg(surface)
            .shadow(theme.shadow_elevated_input.clone())
            .child(SurfaceRim::specular_top(px(20.0), card_specular))
            .drag_over::<ExternalPaths>(move |style, _paths, _window, _cx| {
                style.border_color(drop_border).bg(drop_bg)
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.attach_paths(paths.0.to_vec(), cx);
            }));

        if let Some(banner) = self.render_editing_queued_banner(has_content, cx) {
            card = card.child(banner);
        } else if let Some(banner) = self.render_cache_expired_banner(cx) {
            card = card.child(banner);
        }

        if let Some(strip) = self.render_attachment_strip(cx) {
            card = card.child(strip);
        }

        card = card.child(self.input.clone()).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .min_h(px(36.0))
                .px(px(10.0))
                .pb(px(8.0))
                .child(left_toolbar)
                .child(right_toolbar),
        );

        let mut column = div().flex().flex_col().w_full().mx_auto();

        if let Some(max_w) = self.prefs.chat_width.max_width_px() {
            column = column.max_w(px(max_w as f32));
        }

        if !self.prompt_cards.read(cx).is_empty() {
            column = column.child(self.prompt_cards.clone());
        }

        let plan_key = SharedString::from(PLAN_DISCLOSURE_KEY);

        if self.session.plan_docked
            && let Some(plan_bar) = render_plan_bar(
                &self.session.plan,
                running,
                self.plan_disclosure.is_open(&plan_key),
                self.plan_disclosure.is_mounted(&plan_key),
                self.plan_disclosure.initial_open(&plan_key),
                {
                    let entity = cx.entity().clone();

                    Rc::new(move |_window, cx| {
                        entity.update(cx, |this, cx| {
                            this.toggle_plan_expanded(cx);
                        });
                    })
                },
                {
                    let weak_self = cx.weak_entity();

                    Rc::new(move |height, _window, cx| {
                        let weak = weak_self.clone();

                        cx.defer(move |cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.update_plan_steps_height(height, cx);
                            });
                        });
                    })
                },
                cx,
            )
        {
            column = column.child(plan_bar);
        }

        if self.session.phase == ChatPhase::AuthRequired {
            let active_provider = self.active_provider();

            let card_model = layout::build_auth_required_card_model(
                active_provider,
                self.session.provider_kind,
                self.session.last_error.as_deref(),
                self.session.auth_reconnecting,
                self.session.has_auth_retry_prompt,
                cx,
            );

            let entity_reconnect = cx.entity().clone();
            let entity_copy = cx.entity().clone();

            let on_open_settings = self.session.provider_id.clone().map(|provider_id| {
                let entity_settings = cx.entity().clone();

                Rc::new(move |_window: &mut Window, cx: &mut App| {
                    entity_settings.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::OpenProviderSettings(provider_id.clone()));
                    });
                }) as Rc<dyn Fn(&mut Window, &mut App)>
            });

            let handlers = AuthRequiredCardHandlers {
                on_reconnect: Rc::new(move |_window, cx| {
                    entity_reconnect.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::ReconnectAuth);
                    });
                }),
                on_open_settings,
                on_copy_command: Rc::new(move |command, _window, cx| {
                    entity_copy.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::CopyAuthCommand(command));
                    });
                }),
            };

            column = column.child(render_auth_required_card(&card_model, handlers, cx));
        }

        if !self.queued_panel.read(cx).is_empty() {
            column = column.child(self.queued_panel.clone());
        }

        if let Some(completion) = &self.completion {
            let entity_select = cx.entity().clone();
            let entity_hover = cx.entity().clone();
            let entity_dismiss = cx.entity().clone();

            column = column.child(render_completion_popup(
                completion,
                &self.completion_scroll,
                Rc::new(move |idx, window, cx| {
                    entity_select.update(cx, |this, cx| {
                        this.confirm_completion_at(idx, true, window, cx);
                    });
                }),
                Rc::new(move |idx, _window, cx| {
                    entity_hover.update(cx, |this, cx| {
                        if let Some(popup) = this.completion.as_mut()
                            && popup.selected_index != idx
                        {
                            popup.selected_index = idx;

                            cx.notify();
                        }
                    });
                }),
                Rc::new(move |_window, cx| {
                    entity_dismiss.update(cx, |this, cx| {
                        this.dismiss_completion(cx);
                    });
                }),
                cx,
            ));
        }

        div()
            .flex()
            .flex_col()
            .justify_end()
            .size_full()
            .px(px(24.0))
            .pt(px(6.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseDownEvent, window, cx| {
                    if window.default_prevented() {
                        return;
                    }

                    window.prevent_default();
                    window.focus(&this.input.focus_handle(cx), cx);
                }),
            )
            .child(column.child(card))
    }
}
