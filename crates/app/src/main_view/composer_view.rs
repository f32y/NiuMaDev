//! Floating composer card with frameless auto-growing IME textarea, `@` file mention and `/`
//! slash command completion popups, image/file attachments, live selectors, and queued prompts.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Anchor, AnyElement, App, AppContext, ClickEvent, ClipboardItem, Context, CursorStyle,
    ElementId, Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable, FontWeight, Hsla,
    Image, ImageFormat, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ObjectFit,
    ParentElement, PathPromptOptions, Pixels, Render, SharedString, StatefulInteractiveElement,
    Styled, StyledImage, Subscription, Task, Window, anchored, deferred, div, img, point, px,
};
use nmd_chat_ui::{
    ContextUsageRing, ImageGalleryItem, ImageLightboxRequest, ImageSourceRef, ProviderIcon,
    ProviderLogo, format_quote_block,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    BlobRef, ChatConfigOption, ChatConfigOptionType, ChatPhase, ConfigSelectOption, ContextUsage,
    FileReference, FileReferenceKind, PermissionDecision, PermissionPrompt, PlanStep,
    QuestionDecision, QuestionPrompt, QueuePauseReason, QueuedPromptItem, RewoundPromptDraft,
    SlashCommand, SlashCommandKind, UrlDecision, UrlPrompt, ViewSlots,
};
use nmd_protocol::id::{ChatId, ProviderId, SubagentId};
use nmd_protocol::provider::{PromptCacheTtl, ProviderConfig, ProviderKind};
use nmd_protocol::state::{
    BusySubmitBehavior, CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference,
    SendShortcut,
};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_storage::blob_store::{
    MAX_ATTACHMENTS_PER_MESSAGE, MAX_IMAGE_BLOB_BYTES, normalize_image_media_type,
};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Badge, Disableable, Icon, IconName,
    OVERLAY_PRIORITY_SELECT, OverlayMotion, SegmentOption, SegmentedControl, Select, SelectAlign,
    SelectOption, Spinner, SubmitShortcut, SurfaceRim, TextAreaEvent, TextAreaKey,
    TextAreaSnapshot, TextAreaView, TextInputEvent, TextInputView, Theme, ToggleSwitch, UiTone,
    overlay_surface_transition, tooltip_text,
};

use super::cache_expiry::{
    CacheExpiryEvaluation, evaluate_cache_expiry, format_cache_minutes_label,
    format_elapsed_cache_duration, next_cache_timer_delay_ms,
};
use super::client_commands::{
    ClientCommandCapabilities, ClientCommandDescriptions, ClientSlashCommand, MergedSlashCommand,
    is_immediate_builtin_command, merge_slash_commands, parse_client_command,
};
use super::clipboard_media::{
    ClipboardMediaAction, ExternalPathOutcome, PrepareImageError, classify_clipboard_item,
    clipboard_has_attachable_media, fallback_file_reference, inspect_external_path,
    prepare_image_bytes_for_attachment,
};
use super::completion_popup::{
    CompletionItem, CompletionPopupState, CompletionTrigger, MAX_COMPLETION_ITEMS,
    detect_completion_trigger, filter_merged_slash_commands, filter_skill_commands,
    format_mention_replacement, format_skill_replacement, render_completion_popup,
};
use super::prompt_cards::{
    AuthRequiredCardHandlers, OTHER_OPTION_SENTINEL, PromptSubagentContext, QuestionCardHandlers,
    QuestionDisclosureState, QuestionDraftState, QuestionInputCallbackEvent,
    effective_choice_options, estimate_auth_required_card_height, estimate_prompt_stack_height,
    is_safe_http_url, render_auth_required_card, render_permission_card, render_plan_bar,
    render_question_card, render_url_card, resolve_auth_required_guidance,
};
use crate::app_store::{AppStore, ComposerPrefsSlice};
use crate::runtime_bridge::{RuntimeBridge, now_ms};
use crate::shortcuts::send_shortcut_label;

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

const VISIBLE_QUEUE_ROWS: usize = 4;

const EXPANDABLE_QUEUE_TEXT_CHARS: usize = 96;

const MODEL_SEARCH_THRESHOLD: usize = 5;

#[derive(Clone)]
struct DraggedQueuedPrompt {
    item_id: String,
    preview: SharedString,
    index: usize,
}

struct DraggedQueuedPreview {
    preview: SharedString,
    index: usize,
}

impl Render for DraggedQueuedPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .max_w(px(320.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.accent)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.accent)
                    .child(format!("#{}", self.index + 1)),
            )
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.0))
                    .text_color(theme.fg_primary)
                    .child(self.preview.clone()),
            )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveDropdown {
    Provider,
    Model,
    Mode,
}

enum QuestionFocusRequest {
    Auto,
    Explicit,
    OtherInput(String),
}

const PLAN_DISCLOSURE_KEY: &str = "composer-plan";
const QUESTION_DISCLOSURE_KEY: &str = "composer-question";

/// Independent floating composer pane isolated from streaming text updates.
pub(crate) struct ComposerView {
    bridge: RuntimeBridge,
    prefs: ComposerPrefsSlice,
    session: ComposerSessionState,
    input: Entity<TextAreaView>,
    attachments: Vec<DraftAttachment>,
    references: Vec<FileReference>,
    draft_generation: u64,
    pending_image_slots: usize,
    drafts_by_chat: HashMap<ChatId, SavedComposerDraft>,
    editing_queued_id: Option<String>,
    stashed_draft: Option<SavedComposerDraft>,
    show_all_queued: bool,
    expanded_queued_ids: HashSet<String>,
    completion: Option<CompletionPopupState>,
    mention_search_gen: u64,
    suppress_next_completion_refresh: bool,
    dropdown: AnimatedPresence<ActiveDropdown>,
    model_search_input: Entity<TextInputView>,
    model_search_query: String,
    model_highlight_index: usize,
    model_popover_focus: FocusHandle,
    question_draft: Option<QuestionDraftState>,
    question_disclosure: AnimatedDisclosureSet,
    question_body_height_px: Option<f32>,
    pending_question_focus: Option<QuestionFocusRequest>,
    submitting_permissions: HashSet<String>,
    submitting_urls: HashSet<String>,
    plan_disclosure: AnimatedDisclosureSet,
    plan_steps_height_px: f32,
    cache_clock_ms: u64,
    cache_expiry_task: Option<Task<()>>,
    window_visible: bool,
    last_reported_height: Pixels,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for ComposerView {}

impl ComposerView {
    pub fn new(store: Entity<AppStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let bridge = store.read(cx).bridge().clone();
        let prefs = store.read(cx).composer_prefs_slice();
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

        let model_search_placeholder = tr!(cx, "composer.model_search_placeholder");

        let model_search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .height(px(28.0))
                .placeholder(model_search_placeholder)
        });

        let model_search_sub = cx.subscribe_in(
            &model_search_input,
            window,
            |this, _input, event, window, cx| match event {
                TextInputEvent::Changed(text) => {
                    let next_query = text.to_string();

                    if this.model_search_query != next_query {
                        this.model_search_query = next_query;
                        this.model_highlight_index = 0;

                        cx.notify();
                    }
                }
                TextInputEvent::Submit(_) => {
                    this.confirm_highlighted_model(Some(window), cx);
                }
                TextInputEvent::Escape => {
                    this.set_dropdown_open(ActiveDropdown::Model, false, Some(window), cx);
                }
            },
        );

        let input_sub =
            cx.subscribe_in(
                &input,
                window,
                |this, _input, event, window, cx| match event {
                    TextInputEvent::Submit(text) => {
                        this.handle_submit_text(text.as_ref(), Some(window), cx);
                    }
                    TextInputEvent::Changed(_) => {
                        this.refresh_completion_trigger(cx);
                        this.report_height_if_changed(cx);

                        cx.notify();
                    }
                    TextInputEvent::Escape => {
                        if this.completion.is_some() {
                            this.dismiss_completion(cx);
                        } else if this.dropdown.is_open() {
                            this.close_dropdown(Some(window), cx);
                        } else if this.editing_queued_id.is_some() {
                            this.cancel_edit_queued_prompt(Some(window), cx);
                        } else if this.is_running() {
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
                TextAreaEvent::PasteIntercepted(item) => {
                    this.handle_clipboard_media(item, cx);
                }
                TextAreaEvent::SecondarySubmit(text) => {
                    this.handle_alternate_submit(text.as_ref(), window, cx);
                }
                TextAreaEvent::UpAtEmpty => {
                    this.edit_last_queued_prompt_if_empty(window, cx);
                }
                TextAreaEvent::HeightChanged(_) => {
                    this.report_height_if_changed(cx);
                }
            },
        );

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).composer_prefs_slice();

            if this.prefs != next {
                let shortcut_changed = this.prefs.send_shortcut != next.send_shortcut;
                let providers_changed = this.prefs.providers != next.providers;

                let merge_skills_changed =
                    this.prefs.codex_merge_skills_in_slash != next.codex_merge_skills_in_slash;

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
            let search_ph = tr!(cx, "composer.model_search_placeholder");

            this.input.update(cx, |input, cx| {
                input.set_placeholder(ph, cx);
            });

            this.model_search_input.update(cx, |input, cx| {
                input.set_placeholder(search_ph, cx);
            });

            cx.notify();
        });

        let empty_expanded = HashSet::new();

        let initial_height = compute_composer_height(
            input.read(cx).desired_height(),
            &ComposerSessionState::default(),
            None,
            0.0,
            0,
            0,
            false,
            &empty_expanded,
            false,
            false,
        );

        Self {
            bridge,
            prefs,
            session: ComposerSessionState::default(),
            input,
            attachments: Vec::new(),
            references: Vec::new(),
            draft_generation: 0,
            pending_image_slots: 0,
            drafts_by_chat: HashMap::new(),
            editing_queued_id: None,
            stashed_draft: None,
            show_all_queued: false,
            expanded_queued_ids: HashSet::new(),
            completion: None,
            mention_search_gen: 0,
            suppress_next_completion_refresh: false,
            dropdown: AnimatedPresence::closed(),
            model_search_input,
            model_search_query: String::new(),
            model_highlight_index: 0,
            model_popover_focus: cx.focus_handle(),
            question_draft: None,
            question_disclosure: AnimatedDisclosureSet::default_open(),
            question_body_height_px: None,
            pending_question_focus: None,
            submitting_permissions: HashSet::new(),
            submitting_urls: HashSet::new(),
            plan_disclosure: AnimatedDisclosureSet::new(),
            plan_steps_height_px: 0.0,
            cache_clock_ms: now_ms(),
            cache_expiry_task: None,
            window_visible: window.is_visible(),
            last_reported_height: initial_height,
            render_count: Cell::new(0),
            _subscriptions: vec![
                input_sub,
                area_sub,
                model_search_sub,
                store_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    fn active_provider(&self) -> Option<&ProviderConfig> {
        let provider_id = self.session.provider_id.as_ref()?;

        self.prefs
            .providers
            .iter()
            .find(|provider| &provider.id == provider_id)
    }

    fn active_cache_ttl_minutes(&self) -> Option<u32> {
        self.active_provider()?
            .prompt_cache_ttl
            .and_then(PromptCacheTtl::minutes)
    }

    fn is_cache_expiry_watch_active(&self) -> bool {
        self.session.phase != ChatPhase::Closed
            && !self.is_running()
            && self.session.phase != ChatPhase::Cancelling
            && self.active_cache_ttl_minutes().is_some()
            && self.session.last_model_activity_at_ms.is_some()
    }

    fn evaluate_cache_expiry_at(&self, clock_ms: u64) -> Option<CacheExpiryEvaluation> {
        if !self.is_cache_expiry_watch_active() {
            return None;
        }

        evaluate_cache_expiry(
            self.session.last_model_activity_at_ms,
            self.active_cache_ttl_minutes(),
            clock_ms,
        )
    }

    fn active_cache_expiry(&self) -> Option<CacheExpiryEvaluation> {
        self.evaluate_cache_expiry_at(self.cache_clock_ms)
    }

    fn is_cache_expired_banner_visible(&self) -> bool {
        self.editing_queued_id.is_none()
            && self.active_cache_expiry().is_some_and(|eval| eval.expired)
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if visible {
            let prev_banner = self.is_cache_expired_banner_visible();

            self.sync_cache_expiry_timer(cx);

            let next_banner = self.is_cache_expired_banner_visible();

            if prev_banner != next_banner || next_banner {
                self.report_height_if_changed(cx);

                cx.notify();
            }
        } else {
            self.cache_expiry_task = None;
        }
    }

    fn sync_cache_expiry_timer(&mut self, cx: &mut Context<Self>) {
        self.cache_expiry_task = None;

        if !self.window_visible || !self.is_cache_expiry_watch_active() {
            return;
        }

        let now = now_ms();
        let prev_expired = self.active_cache_expiry().is_some_and(|eval| eval.expired);

        self.cache_clock_ms = now;

        let Some(eval) = self.evaluate_cache_expiry_at(now) else {
            return;
        };

        if prev_expired != eval.expired {
            self.report_height_if_changed(cx);
        }

        let delay_ms = next_cache_timer_delay_ms(eval);

        self.cache_expiry_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;

            let _ = this.update(cx, |this, cx| {
                this.on_cache_expiry_tick(cx);
            });
        }));
    }

    fn on_cache_expiry_tick(&mut self, cx: &mut Context<Self>) {
        self.cache_expiry_task = None;

        if !self.window_visible || !self.is_cache_expiry_watch_active() {
            return;
        }

        let prev_banner = self.is_cache_expired_banner_visible();

        self.cache_clock_ms = now_ms();

        let next_banner = self.is_cache_expired_banner_visible();

        if prev_banner != next_banner {
            self.report_height_if_changed(cx);
        }

        self.sync_cache_expiry_timer(cx);

        cx.notify();
    }

    pub fn desired_height(&self, cx: &App) -> Pixels {
        let question_collapsed = self
            .question_draft
            .as_ref()
            .is_some_and(QuestionDraftState::is_collapsed);

        compute_composer_height_with_prompt_state(
            self.input.read(cx).desired_height(),
            &self.session,
            question_collapsed,
            self.question_body_height_px,
            self.active_provider(),
            self.plan_steps_height_px,
            self.attachments.len(),
            self.references.len(),
            self.show_all_queued,
            &self.expanded_queued_ids,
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

        self.input.update(cx, |input, cx| {
            input.set_text_and_emit(text, window, cx);
        });

        self.references = references.to_vec();

        self.attachments.clear();

        let blobs = self.bridge.blob_store();

        for blob_ref in attachments {
            let preview = blobs.get(&blob_ref.blob_id).map(|stored| {
                let format =
                    image_format_from_media_type(&blob_ref.media_type).unwrap_or(ImageFormat::Png);

                Arc::new(Image::from_bytes(format, stored.bytes))
            });

            self.attachments.push(DraftAttachment {
                blob: blob_ref.clone(),
                preview,
                label: SharedString::from("image"),
            });
        }

        self.refresh_completion_trigger(cx);
        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn capture_draft(&self, cx: &App) -> SavedComposerDraft {
        SavedComposerDraft {
            input: self.input.read(cx).snapshot(),
            attachments: self.attachments.clone(),
            references: self.references.clone(),
        }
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
            self.stashed_draft = Some(self.capture_draft(cx));
        }

        let previous_id = self.editing_queued_id.replace(item_id.clone());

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

        self.input.update(cx, |input, cx| {
            input.set_text(text, window, cx);
        });

        self.refresh_completion_trigger(cx);
        self.report_height_if_changed(cx);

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

        self.suppress_next_completion_refresh = false;

        self.input.update(cx, |input, cx| {
            input.clear(window, cx);
        });

        self.attachments.clear();
        self.references.clear();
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
        let formatted = format_quote_block(raw_text);

        if formatted.is_empty() {
            return false;
        }

        let current = self.input.read(cx).text().to_string();

        let next = if current.trim().is_empty() {
            formatted
        } else if current.ends_with("\n\n") {
            format!("{current}{formatted}")
        } else if current.ends_with('\n') {
            format!("{current}\n{formatted}")
        } else {
            format!("{current}\n\n{formatted}")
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
    pub(crate) fn is_model_dropdown_open_for_test(&self) -> bool {
        matches!(self.dropdown.current(), Some((ActiveDropdown::Model, true)))
    }

    #[cfg(test)]
    pub(crate) fn model_highlight_index_for_test(&self) -> usize {
        self.model_highlight_index
    }

    #[cfg(test)]
    pub(crate) fn set_model_search_query_for_test(&mut self, query: &str, cx: &mut Context<Self>) {
        self.model_search_query = query.to_string();
        self.model_highlight_index = 0;

        self.model_search_input.update(cx, |input, cx| {
            input.set_value(query, cx);
        });

        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn handle_drop_queued_prompt_for_test(
        &mut self,
        dragged_id: &str,
        target_idx: usize,
        cx: &mut Context<Self>,
    ) {
        self.handle_drop_queued_prompt(dragged_id, target_idx, cx);
    }

    #[cfg(test)]
    pub(crate) fn is_queued_expanded_for_test(&self, item_id: &str) -> bool {
        self.expanded_queued_ids.contains(item_id)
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

    pub fn retain_drafts(&mut self, open_chat_ids: &HashSet<ChatId>) {
        self.drafts_by_chat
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

    pub fn sync_session(&mut self, next: ComposerSessionState, cx: &mut Context<Self>) {
        if self.session != next {
            let chat_changed = self.session.chat_id != next.chat_id;
            let previous_chat_id = self.session.chat_id.clone();
            let next_chat_id = next.chat_id.clone();
            let workspace_changed = self.session.workspace != next.workspace;
            let commands_changed = self.session.commands != next.commands;

            self.session = next;

            if chat_changed {
                self.show_all_queued = false;

                self.expanded_queued_ids.clear();

                // Restore any stashed draft before persisting the outgoing tab so editing a queued
                // prompt never overwrites the tab's unsent draft.
                if let Some(item_id) = self.editing_queued_id.take() {
                    let restored = self.stashed_draft.take().unwrap_or_default();

                    self.apply_draft(restored, None, cx);

                    cx.emit(ComposerEvent::SetQueuedPromptEditing {
                        chat_id: previous_chat_id.clone(),
                        item_id,
                        editing: false,
                    });
                }

                if let Some(prev_id) = previous_chat_id {
                    let outgoing = self.capture_draft(cx);

                    if outgoing.is_empty() {
                        self.drafts_by_chat.remove(&prev_id);
                    } else {
                        self.drafts_by_chat.insert(prev_id, outgoing);
                    }
                }

                let incoming = next_chat_id
                    .as_ref()
                    .and_then(|chat_id| self.drafts_by_chat.remove(chat_id))
                    .unwrap_or_default();

                self.apply_draft(incoming, None, cx);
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
            }

            self.expanded_queued_ids.retain(|id| {
                self.session
                    .queued_prompts
                    .iter()
                    .any(|item| item.id == *id)
            });

            if self.session.queued_prompts.len() <= VISIBLE_QUEUE_ROWS {
                self.show_all_queued = false;
            }

            if self.is_mode_locked()
                && self
                    .dropdown
                    .current()
                    .is_some_and(|(active, _)| *active == ActiveDropdown::Mode)
            {
                self.close_dropdown(None, cx);
            }

            self.sync_question_draft(cx);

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

    fn set_input_completion_active(&self, active: bool, cx: &mut Context<Self>) {
        self.input.update(cx, |input, _| {
            input.set_capture_navigation_keys(active);
        });
    }

    fn dismiss_completion(&mut self, cx: &mut Context<Self>) {
        self.mention_search_gen = self.mention_search_gen.wrapping_add(1);

        self.set_input_completion_active(false, cx);

        if self.completion.take().is_some() {
            cx.notify();
        }
    }

    fn client_command_capabilities(&self) -> ClientCommandCapabilities {
        if self.editing_queued_id.is_some() || self.session.chat_id.is_none() {
            return ClientCommandCapabilities::default();
        }

        ClientCommandCapabilities {
            allow_reset: true,
            allow_fork: true,
            allow_resume: self.session.workspace.is_some(),
            allow_import: self.session.workspace.is_some(),
            allow_side: false,
        }
    }

    fn available_slash_commands(&self, cx: &App) -> Vec<MergedSlashCommand> {
        let caps = self.client_command_capabilities();
        let descriptions = ClientCommandDescriptions::localized(cx);

        let hide_codex_skills = self.session.provider_kind == Some(ProviderKind::Codex)
            && !self.prefs.codex_merge_skills_in_slash;

        if hide_codex_skills {
            let filtered: Vec<SlashCommand> = self
                .session
                .commands
                .iter()
                .filter(|cmd| cmd.kind != SlashCommandKind::Skill)
                .cloned()
                .collect();

            merge_slash_commands(&filtered, caps, &descriptions)
        } else {
            merge_slash_commands(&self.session.commands, caps, &descriptions)
        }
    }

    fn available_skill_commands(&self) -> Vec<SlashCommand> {
        self.session
            .commands
            .iter()
            .filter(|cmd| cmd.kind == SlashCommandKind::Skill)
            .cloned()
            .collect()
    }

    fn refresh_completion_trigger(&mut self, cx: &mut Context<Self>) {
        if self.suppress_next_completion_refresh {
            self.suppress_next_completion_refresh = false;

            return;
        }

        let (text, cursor) = {
            let input = self.input.read(cx);

            (input.text().to_string(), input.cursor_offset())
        };

        let Some(trigger) = detect_completion_trigger(&text, cursor) else {
            self.dismiss_completion(cx);

            return;
        };

        match trigger {
            CompletionTrigger::Slash { ref query, .. } => {
                let available = self.available_slash_commands(cx);

                if available.is_empty() {
                    self.dismiss_completion(cx);

                    return;
                }

                let matches: Vec<CompletionItem> =
                    filter_merged_slash_commands(&available, query, MAX_COMPLETION_ITEMS)
                        .into_iter()
                        .map(|entry| CompletionItem::Command {
                            command: entry.command,
                            is_builtin: entry.is_builtin,
                        })
                        .collect();

                let prev_selected = self
                    .completion
                    .as_ref()
                    .filter(|c| c.trigger.is_slash())
                    .map_or(0, |c| c.selected_index);

                let mut popup = CompletionPopupState::new(trigger, matches, false);

                popup.selected_index = prev_selected;

                popup.clamp_selection();

                self.completion = Some(popup);

                self.set_input_completion_active(true, cx);

                cx.notify();
            }
            CompletionTrigger::Skill { ref query, .. } => {
                let skills = self.available_skill_commands();

                if skills.is_empty() {
                    self.dismiss_completion(cx);

                    return;
                }

                let matches: Vec<CompletionItem> =
                    filter_skill_commands(&skills, query, MAX_COMPLETION_ITEMS)
                        .into_iter()
                        .map(|command| CompletionItem::Command {
                            command,
                            is_builtin: false,
                        })
                        .collect();

                if matches.is_empty() && !query.is_empty() {
                    self.dismiss_completion(cx);

                    return;
                }

                let prev_selected = self
                    .completion
                    .as_ref()
                    .filter(|c| c.trigger.is_skill())
                    .map_or(0, |c| c.selected_index);

                let mut popup = CompletionPopupState::new(trigger, matches, false);

                popup.selected_index = prev_selected;

                popup.clamp_selection();

                self.completion = Some(popup);

                self.set_input_completion_active(true, cx);

                cx.notify();
            }
            CompletionTrigger::Mention { ref query, .. } => {
                let Some(workspace) = self.session.workspace.clone() else {
                    self.dismiss_completion(cx);

                    return;
                };

                let query_owned = query.clone();

                let prev_items = self
                    .completion
                    .as_ref()
                    .filter(|c| c.trigger.is_mention())
                    .map(|c| c.items.clone())
                    .unwrap_or_default();

                self.mention_search_gen = self.mention_search_gen.wrapping_add(1);

                let expected_gen = self.mention_search_gen;

                self.completion = Some(CompletionPopupState::new(trigger, prev_items, true));

                self.set_input_completion_active(true, cx);

                cx.notify();

                let weak_self = cx.weak_entity();

                self.bridge.search_workspace_files(
                    workspace,
                    query_owned,
                    MAX_COMPLETION_ITEMS,
                    cx,
                    move |result, async_cx| {
                        let _ = weak_self.update(async_cx, |this, cx| {
                            if this.mention_search_gen != expected_gen {
                                return;
                            }

                            if let Some(popup) = this.completion.as_mut()
                                && popup.trigger.is_mention()
                            {
                                popup.items =
                                    result.files.into_iter().map(CompletionItem::File).collect();

                                popup.loading = false;

                                popup.clamp_selection();

                                cx.notify();
                            }
                        });
                    },
                );
            }
        }
    }

    fn move_completion_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(popup) = self.completion.as_mut() else {
            return;
        };

        if delta < 0 {
            popup.select_prev();
        } else {
            popup.select_next();
        }

        cx.notify();
    }

    fn confirm_active_completion(
        &mut self,
        execute: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.completion.as_ref().map(|c| c.selected_index) else {
            return;
        };

        self.confirm_completion_at(idx, execute, window, cx);
    }

    fn confirm_completion_at(
        &mut self,
        index: usize,
        execute: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = self.completion.take() else {
            return;
        };

        self.mention_search_gen = self.mention_search_gen.wrapping_add(1);

        self.set_input_completion_active(false, cx);

        let Some(item) = popup.items.get(index).cloned() else {
            cx.notify();

            return;
        };

        let range = popup.trigger.range();

        match item {
            CompletionItem::File(file_ref) => {
                let current_text = self.input.read(cx).text().to_string();

                let (replace_range, replacement) =
                    format_mention_replacement(&current_text, range, &file_ref.relative_path);

                self.suppress_next_completion_refresh = true;

                self.input.update(cx, |input, cx| {
                    input.replace_byte_range(replace_range, &replacement, window, cx);
                });

                self.push_file_reference(file_ref, cx);
            }
            CompletionItem::Command {
                command,
                is_builtin,
            } => {
                let trimmed_name = command.name.trim_start_matches(['/', '$']);

                let use_dollar_skill = popup.trigger.is_skill()
                    || (!is_builtin
                        && command.kind == SlashCommandKind::Skill
                        && self.session.provider_kind == Some(ProviderKind::Codex));

                if use_dollar_skill {
                    let current_text = self.input.read(cx).text().to_string();

                    let (replace_range, replacement) =
                        format_skill_replacement(&current_text, range, trimmed_name);

                    self.suppress_next_completion_refresh = true;

                    self.input.update(cx, |input, cx| {
                        input.replace_byte_range(replace_range, &replacement, window, cx);
                    });
                } else if is_builtin && is_immediate_builtin_command(trimmed_name) {
                    if execute {
                        let candidate = format!("/{trimmed_name}");

                        if let Some(parsed) =
                            parse_client_command(&candidate, self.client_command_capabilities())
                        {
                            self.clear_draft(window, cx);

                            cx.emit(ComposerEvent::ExecuteClientCommand(parsed));
                        }
                    } else {
                        let replacement = format!("/{trimmed_name}");

                        self.suppress_next_completion_refresh = true;

                        self.input.update(cx, |input, cx| {
                            input.replace_byte_range(range, &replacement, window, cx);
                        });
                    }
                } else {
                    let replacement = format!("/{trimmed_name} ");

                    self.suppress_next_completion_refresh = true;

                    self.input.update(cx, |input, cx| {
                        input.replace_byte_range(range, &replacement, window, cx);
                    });
                }
            }
        }

        window.focus(&self.input.focus_handle(cx), cx);

        cx.notify();
    }

    fn push_file_reference(&mut self, file_ref: FileReference, cx: &mut Context<Self>) {
        if self
            .references
            .iter()
            .any(|existing| existing.absolute_path == file_ref.absolute_path)
        {
            return;
        }

        self.references.push(file_ref);
        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn remove_file_reference(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.references.len() {
            self.references.remove(index);
            self.sync_cache_expiry_timer(cx);
            self.report_height_if_changed(cx);

            cx.notify();
        }
    }

    fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.attachments.len() {
            self.attachments.remove(index);
            self.sync_cache_expiry_timer(cx);
            self.report_height_if_changed(cx);

            cx.notify();
        }
    }

    fn open_attachment_lightbox(&self, index: usize, cx: &mut Context<Self>) {
        if index >= self.attachments.len() {
            return;
        }

        let images = self
            .attachments
            .iter()
            .map(|attachment| {
                let alt = (!attachment.label.trim().is_empty()).then(|| attachment.label.clone());

                ImageGalleryItem::from_source(ImageSourceRef::from_blob_ref(&attachment.blob), alt)
            })
            .collect();

        cx.emit(ComposerEvent::OpenImageLightbox(ImageLightboxRequest {
            images,
            initial_index: index,
        }));
    }

    fn images_supported(&self) -> bool {
        self.session.supports_images != Some(false)
    }

    fn emit_images_unsupported(&self, cx: &mut Context<Self>) {
        cx.emit(ComposerEvent::AttachmentError {
            title: tr!(cx, "composer.images_unsupported_title"),
            detail: Some(tr!(cx, "composer.images_unsupported_detail")),
        });
    }

    fn open_attachment_picker(&mut self, cx: &mut Context<Self>) {
        let prompt = if self.images_supported() {
            tr!(cx, "composer.attach")
        } else {
            tr!(cx, "composer.attach_files_only")
        };

        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(prompt),
            file_types: Vec::new(),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };

            let _ = this.update(cx, |this, cx| {
                this.attach_paths(paths, cx);
            });
        })
        .detach();
    }

    fn bump_draft_generation(&mut self) {
        self.draft_generation = self.draft_generation.wrapping_add(1);
        self.pending_image_slots = 0;
    }

    fn matches_draft_target(&self, target_chat_id: Option<&ChatId>, target_gen: u64) -> bool {
        self.draft_generation == target_gen && self.session.chat_id.as_ref() == target_chat_id
    }

    fn try_reserve_image_slot(&mut self) -> bool {
        if self.attachments.len() + self.pending_image_slots >= MAX_ATTACHMENTS_PER_MESSAGE {
            return false;
        }

        self.pending_image_slots += 1;

        true
    }

    fn release_image_slot(&mut self, target_chat_id: Option<&ChatId>, target_gen: u64) {
        if self.matches_draft_target(target_chat_id, target_gen) {
            self.pending_image_slots = self.pending_image_slots.saturating_sub(1);
        }
    }

    fn emit_attachment_limit(&self, cx: &mut Context<Self>) {
        cx.emit(ComposerEvent::AttachmentError {
            title: tr!(
                cx,
                "composer.attachment_limit",
                max = MAX_ATTACHMENTS_PER_MESSAGE
            ),
            detail: None,
        });
    }

    fn emit_attachment_error(&self, detail: impl Into<SharedString>, cx: &mut Context<Self>) {
        cx.emit(ComposerEvent::AttachmentError {
            title: tr!(cx, "composer.attachment_error"),
            detail: Some(detail.into()),
        });
    }

    fn push_stored_image_attachment(
        &mut self,
        blob: BlobRef,
        bytes: Vec<u8>,
        label: String,
        cx: &mut Context<Self>,
    ) {
        if self
            .attachments
            .iter()
            .any(|existing| existing.blob.blob_id == blob.blob_id)
        {
            return;
        }

        let format = image_format_from_media_type(&blob.media_type).unwrap_or(ImageFormat::Png);
        let preview = Arc::new(Image::from_bytes(format, bytes));

        self.attachments.push(DraftAttachment {
            blob,
            preview: Some(preview),
            label: SharedString::from(label),
        });

        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn handle_clipboard_media(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) {
        match classify_clipboard_item(item) {
            ClipboardMediaAction::Paths(paths) => self.attach_paths(paths, cx),
            ClipboardMediaAction::Image(clipboard_img) => {
                self.attach_clipboard_image(clipboard_img, cx);
            }
            ClipboardMediaAction::None => {}
        }
    }

    fn attach_clipboard_image(&mut self, clipboard_img: Image, cx: &mut Context<Self>) {
        if !self.images_supported() {
            self.emit_images_unsupported(cx);

            return;
        }

        if !self.try_reserve_image_slot() {
            self.emit_attachment_limit(cx);

            return;
        }

        let target_chat_id = self.session.chat_id.clone();
        let target_gen = self.draft_generation;
        let bridge = self.bridge.clone();
        let declared_media_type = clipboard_img.format.mime_type();
        let raw_bytes = clipboard_img.bytes;

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let prepared = prepare_image_bytes_for_attachment(
                        raw_bytes,
                        Some(declared_media_type),
                        "clipboard-image".to_string(),
                    )?;

                    let blob = bridge
                        .store_image_blob(&prepared.bytes, prepared.media_type)
                        .map_err(|err| PrepareImageError::Invalid(err.to_string()))?;

                    Ok::<_, PrepareImageError>((blob, prepared.bytes, prepared.label))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                    return;
                }

                this.release_image_slot(target_chat_id.as_ref(), target_gen);

                match outcome {
                    Ok((blob, bytes, label)) => {
                        this.push_stored_image_attachment(blob, bytes, label, cx);
                    }
                    Err(PrepareImageError::TooLarge { label }) => {
                        this.emit_attachment_error(format_image_too_large_detail(&label), cx);
                    }
                    Err(
                        PrepareImageError::Unsupported(detail) | PrepareImageError::Invalid(detail),
                    ) => {
                        this.emit_attachment_error(detail, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }

        let target_chat_id = self.session.chat_id.clone();
        let target_gen = self.draft_generation;
        let workspace = self.session.workspace.clone();
        let bridge = self.bridge.clone();

        cx.spawn(async move |this, cx| {
            let mut reported_images_unsupported = false;
            let mut reported_limit_reached = false;

            for path in paths {
                let still_active = this
                    .read_with(cx, |this, _| {
                        this.matches_draft_target(target_chat_id.as_ref(), target_gen)
                    })
                    .unwrap_or(false);

                if !still_active {
                    break;
                }

                let probe_path = path.clone();

                let probe = cx
                    .background_executor()
                    .spawn(async move { inspect_external_path(&probe_path) })
                    .await;

                match probe {
                    ExternalPathOutcome::Image(prepared) => {
                        let reserved = this
                            .update(cx, |this, cx| {
                                if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                    return SlotReservation::Stale;
                                }

                                if !this.images_supported() {
                                    if !reported_images_unsupported {
                                        reported_images_unsupported = true;

                                        this.emit_images_unsupported(cx);
                                    }

                                    return SlotReservation::Skip;
                                }

                                if !this.try_reserve_image_slot() {
                                    if !reported_limit_reached {
                                        reported_limit_reached = true;

                                        this.emit_attachment_limit(cx);
                                    }

                                    return SlotReservation::Skip;
                                }

                                SlotReservation::Reserved
                            })
                            .unwrap_or(SlotReservation::Stale);

                        match reserved {
                            SlotReservation::Stale => break,
                            SlotReservation::Skip => continue,
                            SlotReservation::Reserved => {}
                        }

                        let store_bridge = bridge.clone();

                        let store_result = cx
                            .background_executor()
                            .spawn(async move {
                                let blob = store_bridge
                                    .store_image_blob(&prepared.bytes, prepared.media_type)
                                    .map_err(|err| err.to_string())?;

                                Ok::<_, String>((blob, prepared.bytes, prepared.label))
                            })
                            .await;

                        let _ = this.update(cx, |this, cx| {
                            if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                return;
                            }

                            this.release_image_slot(target_chat_id.as_ref(), target_gen);

                            match store_result {
                                Ok((blob, bytes, label)) => {
                                    this.push_stored_image_attachment(blob, bytes, label, cx);
                                }
                                Err(detail) => {
                                    this.emit_attachment_error(detail, cx);
                                }
                            }
                        });
                    }
                    ExternalPathOutcome::TooLarge { label } => {
                        let _ = this.update(cx, |this, cx| {
                            if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                return;
                            }

                            if !this.images_supported() {
                                if !reported_images_unsupported {
                                    reported_images_unsupported = true;

                                    this.emit_images_unsupported(cx);
                                }

                                return;
                            }

                            this.emit_attachment_error(format_image_too_large_detail(&label), cx);
                        });
                    }
                    ExternalPathOutcome::UnsupportedImage(detail) => {
                        let _ = this.update(cx, |this, cx| {
                            if !this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                return;
                            }

                            if !this.images_supported() {
                                if !reported_images_unsupported {
                                    reported_images_unsupported = true;

                                    this.emit_images_unsupported(cx);
                                }

                                return;
                            }

                            this.emit_attachment_error(detail, cx);
                        });
                    }
                    ExternalPathOutcome::FileOrDir { is_dir } => {
                        if let Some(ws) = workspace.clone() {
                            let raw_path = path.to_string_lossy().to_string();
                            let weak_target = this.clone();
                            let cb_chat_id = target_chat_id.clone();

                            cx.update(|cx| {
                                bridge.resolve_workspace_file_ref(
                                    ws,
                                    raw_path,
                                    cx,
                                    move |resolved, async_cx| {
                                        if let Some(file_ref) = resolved {
                                            let _ = weak_target.update(async_cx, |this, cx| {
                                                if this.matches_draft_target(
                                                    cb_chat_id.as_ref(),
                                                    target_gen,
                                                ) {
                                                    this.push_file_reference(file_ref, cx);
                                                }
                                            });
                                        }
                                    },
                                );
                            });
                        } else {
                            let fallback_ref = fallback_file_reference(&path, is_dir);

                            let _ = this.update(cx, |this, cx| {
                                if this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                    this.push_file_reference(fallback_ref, cx);
                                }
                            });
                        }
                    }
                    ExternalPathOutcome::Error(err) => {
                        let _ = this.update(cx, |this, cx| {
                            if this.matches_draft_target(target_chat_id.as_ref(), target_gen) {
                                this.emit_attachment_error(err, cx);
                            }
                        });
                    }
                }
            }
        })
        .detach();
    }

    fn render_attachment_strip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() && self.references.is_empty() {
            return None;
        }

        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;
        let hover_border = theme.border_strong;

        let mut strip = div()
            .debug_selector(|| "composer-attachment-strip".to_string())
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .px(px(14.0))
            .pt(px(12.0))
            .pb(px(2.0));

        for (idx, attachment) in self.attachments.iter().enumerate() {
            let thumb_label = attachment.label.clone();

            strip = strip.child(
                div()
                    .id(SharedString::from(format!("composer-att-thumb-{idx}")))
                    .relative()
                    .debug_selector(move || format!("composer-att-thumb:{idx}"))
                    .size(px(48.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .overflow_hidden()
                    .cursor_pointer()
                    .hover(move |s| s.border_color(hover_border))
                    .tooltip(tooltip_text(thumb_label))
                    .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                        cx.stop_propagation();

                        this.open_attachment_lightbox(idx, cx);
                    }))
                    .child(if let Some(preview) = attachment.preview.as_ref() {
                        img(Arc::clone(preview))
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size_full()
                            .child(
                                Icon::new(IconName::Image)
                                    .size(px(18.0))
                                    .color(theme.fg_muted),
                            )
                            .into_any_element()
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("composer-remove-att-{idx}")))
                            .debug_selector(move || format!("composer-remove-att:{idx}"))
                            .absolute()
                            .top(px(2.0))
                            .right(px(2.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(16.0))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_popover.opacity(0.9))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                                cx.stop_propagation();

                                this.remove_attachment(idx, cx);
                            }))
                            .child(
                                Icon::new(IconName::X)
                                    .size(px(10.0))
                                    .color(theme.fg_primary),
                            ),
                    ),
            );
        }

        for (idx, file_ref) in self.references.iter().enumerate() {
            let icon = match file_ref.kind {
                FileReferenceKind::Directory => IconName::Folder,
                FileReferenceKind::File => IconName::FileCode,
            };

            let full_path_tooltip = SharedString::from(file_ref.absolute_path.clone());

            strip = strip.child(
                div()
                    .id(SharedString::from(format!("composer-ref-chip-{idx}")))
                    .debug_selector(move || format!("composer-ref-chip:{idx}"))
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .max_w(px(240.0))
                    .h(px(26.0))
                    .pl(px(8.0))
                    .pr(px(5.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .tooltip(tooltip_text(full_path_tooltip))
                    .child(Icon::new(icon).size(px(12.0)).color(theme.fg_muted))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_secondary)
                            .child(format!("@{}", file_ref.relative_path)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("composer-remove-ref-{idx}")))
                            .debug_selector(move || format!("composer-remove-ref:{idx}"))
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(16.0))
                            .rounded_full()
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                                cx.stop_propagation();

                                this.remove_file_reference(idx, cx);
                            }))
                            .child(Icon::new(IconName::X).size(px(10.5)).color(theme.fg_muted)),
                    ),
            );
        }

        Some(strip.into_any_element())
    }

    fn sync_question_draft(&mut self, cx: &mut Context<Self>) {
        self.submitting_permissions.retain(|id| {
            self.session
                .pending_permissions
                .iter()
                .any(|prompt| &prompt.permission_request_id == id)
        });

        self.submitting_urls.retain(|id| {
            self.session
                .pending_url_elicitations
                .iter()
                .any(|prompt| &prompt.elicitation_request_id == id)
        });

        match self.session.pending_questions.first() {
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

                    self.question_disclosure.clear();

                    self.question_body_height_px = None;
                    self.pending_question_focus = Some(QuestionFocusRequest::Auto);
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
        let Some(prompt) = self.session.pending_questions.first().cloned() else {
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

        cx.notify();
    }

    fn complete_question_auto_advance(
        &mut self,
        expected_req_id: &str,
        expected_step: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.session.pending_questions.first() else {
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

            self.report_height_if_changed(cx);

            cx.notify();
        } else {
            self.submit_or_jump_invalid_question(cx);
        }
    }

    fn confirm_question_step(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.session.pending_questions.first().cloned() else {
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

        if !step_valid {
            cx.notify();

            return;
        }

        if step + 1 < total {
            if let Some(draft) = self.question_draft.as_mut() {
                draft.set_step_index(step + 1, total);
            }

            self.pending_question_focus = Some(QuestionFocusRequest::Explicit);

            self.report_height_if_changed(cx);

            cx.notify();
        } else {
            self.submit_or_jump_invalid_question(cx);
        }
    }

    fn submit_or_jump_invalid_question(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.session.pending_questions.first().cloned() else {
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

            self.pending_question_focus = Some(QuestionFocusRequest::Explicit);

            self.report_height_if_changed(cx);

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

        cx.emit(ComposerEvent::RespondQuestion {
            request_id: prompt.question_request_id,
            decision: QuestionDecision::Accepted { answers },
        });

        cx.notify();
    }

    fn cancel_question_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.session.pending_questions.first() else {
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

        cx.emit(ComposerEvent::RespondQuestion {
            request_id,
            decision: QuestionDecision::Cancelled,
        });

        cx.notify();
    }

    fn set_question_step(&mut self, next_step: usize, cx: &mut Context<Self>) {
        let Some(prompt) = self.session.pending_questions.first() else {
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

        self.pending_question_focus = Some(QuestionFocusRequest::Explicit);

        self.report_height_if_changed(cx);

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

        let key = SharedString::from(QUESTION_DISCLOSURE_KEY);

        self.question_disclosure.set_open(
            key.clone(),
            !collapsed,
            |this| &mut this.question_disclosure,
            |this, _key, cx| {
                this.question_body_height_px = Some(0.0);

                this.report_height_if_changed(cx);
            },
            cx,
        );

        if !self.question_disclosure.is_mounted(&key) {
            self.question_body_height_px = Some(0.0);
        }

        if !collapsed {
            self.pending_question_focus = Some(QuestionFocusRequest::Explicit);
        }

        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn update_question_body_height(&mut self, height: Pixels, cx: &mut Context<Self>) {
        let next = f32::from(height).max(0.0);

        if self
            .question_body_height_px
            .is_none_or(|prev| (prev - next).abs() > 0.5)
        {
            self.question_body_height_px = Some(next);

            self.report_height_if_changed(cx);
        }
    }

    /// Handles window-level shortcuts (`1-9`, `Enter`, `Esc`) for the expanded `QuestionCard`
    /// whenever focus is outside editable text inputs.
    pub(crate) fn handle_question_key_down(
        &mut self,
        event: &KeyDownEvent,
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

        let Some(prompt) = self.session.pending_questions.first().cloned() else {
            return false;
        };

        let Some(draft) = self.question_draft.as_ref() else {
            return false;
        };

        if draft.is_collapsed() || draft.is_submitting() {
            return false;
        }

        if self.input.focus_handle(cx).is_focused(window) || draft.is_any_input_focused(window, cx)
        {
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

    fn submit_permission_decision(
        &mut self,
        request_id: String,
        decision: PermissionDecision,
        cx: &mut Context<Self>,
    ) {
        if !self.submitting_permissions.insert(request_id.clone()) {
            return;
        }

        cx.emit(ComposerEvent::RespondPermission {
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
                .session
                .pending_url_elicitations
                .iter()
                .find(|entry| entry.elicitation_request_id == request_id)
                .cloned()
            else {
                return;
            };

            if !is_safe_http_url(&prompt.url) {
                cx.emit(ComposerEvent::AttachmentError {
                    title: tr!(cx, "prompt.unable_to_open_link"),
                    detail: Some(SharedString::from(prompt.url)),
                });

                return;
            }

            cx.open_url(&prompt.url);
        }

        self.submitting_urls.insert(request_id.clone());

        cx.emit(ComposerEvent::RespondUrl {
            request_id,
            decision,
        });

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
            && draft.is_submitting()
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

    fn render_prompt_cards_stack(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let mut cards = Vec::new();

        let entity_open_subagent = cx.entity().clone();

        let subagent_ctx = PromptSubagentContext {
            hide_pill: false,
            on_open_subagent: Some(Rc::new(move |subagent_id, _window, cx| {
                entity_open_subagent.update(cx, |_this, cx| {
                    cx.emit(ComposerEvent::OpenSubagent(subagent_id));
                });
            })),
        };

        for prompt in &self.session.pending_permissions {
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
                &subagent_ctx,
                cx,
            ));
        }

        if let Some(prompt) = self.session.pending_questions.first()
            && let Some(draft) = &self.question_draft
        {
            let entity_pick = cx.entity().clone();
            let entity_step = cx.entity().clone();
            let entity_collapse = cx.entity().clone();
            let entity_confirm = cx.entity().clone();
            let entity_cancel = cx.entity().clone();
            let entity_copy = cx.entity().clone();
            let weak_height = cx.weak_entity();
            let disclosure_key = SharedString::from(QUESTION_DISCLOSURE_KEY);

            let disclosure = QuestionDisclosureState {
                open: self.question_disclosure.is_open(&disclosure_key),
                mounted: self.question_disclosure.is_mounted(&disclosure_key),
                initial_open: self.question_disclosure.initial_open(&disclosure_key),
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
                on_height_change: Rc::new(move |height, _window, cx| {
                    let weak = weak_height.clone();

                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.update_question_body_height(height, cx);
                        });
                    });
                }),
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
                        cx.emit(ComposerEvent::CopySnippet(code));
                    });
                }),
            };

            cards.push(render_question_card(
                prompt,
                self.session.pending_questions.len(),
                draft,
                disclosure,
                handlers,
                &subagent_ctx,
                cx,
            ));
        }

        for prompt in &self.session.pending_url_elicitations {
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
                &subagent_ctx,
                cx,
            ));
        }

        if cards.is_empty() {
            return None;
        }

        if cards.len() == 1 {
            return Some(
                div()
                    .w_full()
                    .mb(px(8.0))
                    .children(cards)
                    .into_any_element(),
            );
        }

        Some(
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
                .into_any_element(),
        )
    }

    pub fn submit_current(&mut self, window: &Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();

        if self.editing_queued_id.is_some() {
            self.save_edit_queued_prompt(&text, Some(window), cx);

            return;
        }

        if self.handle_submit_text(&text, Some(window), cx) {
            self.clear_draft(window, cx);
        }
    }

    fn handle_submit_text(
        &mut self,
        raw: &str,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.handle_submit_text_with_steer(raw, window, None, cx)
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

    fn edit_last_queued_prompt_if_empty(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_queued_id.is_some()
            || !self.attachments.is_empty()
            || !self.references.is_empty()
            || !self.input.read(cx).text().is_empty()
        {
            return;
        }

        let Some(last_id) = self
            .session
            .queued_prompts
            .iter()
            .rev()
            .find(|item| item.editing != Some(true))
            .map(|item| item.id.clone())
        else {
            return;
        };

        self.begin_edit_queued_prompt(last_id, window, cx);
    }

    fn toggle_queued_expanded(&mut self, item_id: String, cx: &mut Context<Self>) {
        if !self.expanded_queued_ids.remove(&item_id) {
            self.expanded_queued_ids.insert(item_id);
        }

        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn handle_drop_queued_prompt(
        &mut self,
        dragged_id: &str,
        target_idx: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(current_from) = self
            .session
            .queued_prompts
            .iter()
            .position(|entry| entry.id == dragged_id)
        else {
            return;
        };

        if current_from == target_idx || target_idx >= self.session.queued_prompts.len() {
            return;
        }

        let delta = target_idx as isize - current_from as isize;

        cx.emit(ComposerEvent::MoveQueuedPrompt {
            item_id: dragged_id.to_string(),
            delta,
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
            self.dropdown.open(target, cx);

            if target == ActiveDropdown::Model {
                self.reset_model_picker_state(window, cx);
            }
        } else if self
            .dropdown
            .current()
            .is_some_and(|(active, _)| *active == target)
        {
            self.close_dropdown(window, cx);
        }
    }

    fn close_dropdown(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let was_model = self
            .dropdown
            .current()
            .is_some_and(|(active, _)| *active == ActiveDropdown::Model);

        self.dropdown.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.dropdown,
            cx,
        );

        if was_model {
            self.model_search_query.clear();

            self.model_highlight_index = 0;

            self.model_search_input.update(cx, |input, cx| {
                input.set_value("", cx);
            });

            if let Some(window) = window {
                window.focus(&self.input.focus_handle(cx), cx);
            }
        }
    }

    fn reset_model_picker_state(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.model_search_query.clear();

        self.model_search_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        let partitioned = partition_config_options(&self.session.config_options);
        let model_opt = partitioned.model.filter(|opt| !opt.options.is_empty());

        self.model_highlight_index = model_opt
            .and_then(|model| {
                model
                    .options
                    .iter()
                    .position(|entry| entry.value == model.current_value)
            })
            .unwrap_or(0);

        if let Some(window) = window {
            let show_search = model_opt.is_some_and(|m| m.options.len() > MODEL_SEARCH_THRESHOLD);

            if show_search {
                window.focus(&self.model_search_input.focus_handle(cx), cx);
            } else {
                window.focus(&self.model_popover_focus, cx);
            }
        }
    }

    fn handle_model_popover_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search_focused = self.model_search_input.focus_handle(cx).is_focused(window);

        match event.keystroke.key.as_str() {
            "down" => {
                cx.stop_propagation();

                self.move_model_highlight(1, cx);
            }
            "up" => {
                cx.stop_propagation();

                self.move_model_highlight(-1, cx);
            }
            "home" if !search_focused => {
                cx.stop_propagation();

                if self.model_highlight_index != 0 {
                    self.model_highlight_index = 0;

                    cx.notify();
                }
            }
            "end" if !search_focused => {
                cx.stop_propagation();

                let count = self.filtered_model_count();

                if count > 0 {
                    let last = count - 1;

                    if self.model_highlight_index != last {
                        self.model_highlight_index = last;

                        cx.notify();
                    }
                }
            }
            "enter" if !search_focused => {
                cx.stop_propagation();

                self.confirm_highlighted_model(Some(window), cx);
            }
            "escape" if !search_focused => {
                cx.stop_propagation();

                self.set_dropdown_open(ActiveDropdown::Model, false, Some(window), cx);
            }
            _ => {}
        }
    }

    fn filtered_model_count(&self) -> usize {
        let partitioned = partition_config_options(&self.session.config_options);

        partitioned
            .model
            .filter(|opt| !opt.options.is_empty())
            .map_or(0, |model| {
                filter_model_options(&model.options, &self.model_search_query).len()
            })
    }

    fn move_model_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.filtered_model_count();

        if count == 0 {
            self.model_highlight_index = 0;

            return;
        }

        let current = self.model_highlight_index.min(count - 1);

        let next = if delta < 0 {
            if current == 0 { count - 1 } else { current - 1 }
        } else {
            (current + 1) % count
        };

        if self.model_highlight_index != next {
            self.model_highlight_index = next;

            cx.notify();
        }
    }

    fn confirm_highlighted_model(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let partitioned = partition_config_options(&self.session.config_options);

        let Some(model) = partitioned.model.filter(|opt| !opt.options.is_empty()) else {
            return;
        };

        let filtered = filter_model_options(&model.options, &self.model_search_query);

        if filtered.is_empty() {
            return;
        }

        let idx = self.model_highlight_index.min(filtered.len() - 1);
        let choice = filtered[idx];
        let config_id = model.id.clone();
        let next_value = choice.value.clone();
        let is_selected = choice.value == model.current_value;
        let has_extras = !partitioned.extras.is_empty();

        if !is_selected {
            cx.emit(ComposerEvent::SetConfigOption {
                config_id,
                value: next_value,
            });
        }

        if !has_extras {
            self.set_dropdown_open(ActiveDropdown::Model, false, window, cx);
        }
    }

    fn render_queued_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.session.queued_prompts.is_empty() {
            return None;
        }

        let theme = cx.theme();
        let count = self.session.queued_prompts.len();
        let paused_reason = self.session.queue_paused_reason;
        let running = self.is_running();
        let cancelling = self.session.phase == ChatPhase::Cancelling;
        let hover_bg = theme.bg_control_hover;

        let paused_badge = paused_reason.map(|reason| {
            let (label, tone) = match reason {
                QueuePauseReason::Cancelled => {
                    (tr!(cx, "composer.queue_paused_cancelled"), UiTone::Warn)
                }
                QueuePauseReason::Error => (tr!(cx, "composer.queue_paused_error"), UiTone::Danger),
                QueuePauseReason::Manual => {
                    (tr!(cx, "composer.queue_paused_manual"), UiTone::Neutral)
                }
            };

            Badge::new(label).tone(tone)
        });

        let mut header_actions = div().flex().items_center().gap(px(4.0)).flex_shrink_0();

        if paused_reason.is_some() {
            header_actions = header_actions.child(
                div()
                    .id("composer-resume-queue")
                    .debug_selector(|| "queued-resume".to_string())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(22.0))
                    .px(px(8.0))
                    .rounded_full()
                    .bg(theme.accent_soft)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.accent)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                        cx.emit(ComposerEvent::ResumeQueue);
                    }))
                    .child(Icon::new(IconName::Play).size(px(11.0)).color(theme.accent))
                    .child(tr!(cx, "composer.resume_queue")),
            );
        } else {
            header_actions = header_actions.child(
                div()
                    .id("composer-pause-queue")
                    .debug_selector(|| "queued-pause".to_string())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(22.0))
                    .px(px(8.0))
                    .rounded_full()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                        cx.emit(ComposerEvent::PauseQueue);
                    }))
                    .child(tr!(cx, "composer.pause_queue")),
            );
        }

        header_actions = header_actions.child(
            div()
                .id("composer-clear-queue")
                .debug_selector(|| "queued-clear".to_string())
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(8.0))
                .rounded_full()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                    cx.emit(ComposerEvent::ClearQueue);
                }))
                .child(tr!(cx, "composer.clear_queue")),
        );

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_secondary)
                            .child(tr!(cx, "composer.queued_heading", count = count)),
                    )
                    .children(paused_badge),
            )
            .child(header_actions);

        let visible_count = if self.show_all_queued {
            count
        } else {
            count.min(VISIBLE_QUEUE_ROWS)
        };

        let mut list = div().flex().flex_col().gap(px(4.0)).w_full();

        let move_up_tip = tr!(cx, "composer.move_queued_up");
        let move_down_tip = tr!(cx, "composer.move_queued_down");
        let edit_tip = tr!(cx, "composer.edit_queued");
        let remove_tip = tr!(cx, "composer.remove_queued");
        let drag_tip = tr!(cx, "composer.drag_to_reorder");
        let expand_tip = tr!(cx, "composer.expand_queued");
        let collapse_tip = tr!(cx, "composer.collapse_queued");
        let drop_accent = theme.accent;

        let steer_tip = if running {
            tr!(cx, "composer.steer_queued_interrupt")
        } else {
            tr!(cx, "composer.steer_queued")
        };

        let first_steer_tip = if running {
            tr!(
                cx,
                "composer.steer_queued_interrupt_shortcut",
                shortcut = alternate_submit_chord_label()
            )
        } else {
            steer_tip.clone()
        };

        for (idx, item) in self
            .session
            .queued_prompts
            .iter()
            .take(visible_count)
            .enumerate()
        {
            let is_editing = self.editing_queued_id.as_deref() == Some(item.id.as_str())
                || item.editing == Some(true);

            let expandable = is_queued_item_expandable(&item.text);
            let is_expanded = expandable && self.expanded_queued_ids.contains(&item.id);

            let att_count = item.attachments.len();
            let ref_count = item.references.as_ref().map_or(0, Vec::len);

            let preview_text = {
                let single_line = item.text.replace('\n', " ");

                if single_line.trim().is_empty() {
                    if att_count > 0 && ref_count > 0 {
                        format!("{att_count} images, {ref_count} files")
                    } else if att_count > 0 {
                        format!("{att_count} images")
                    } else {
                        format!("{ref_count} files")
                    }
                } else {
                    single_line
                }
            };

            let mut row_left = div().flex().items_center().gap(px(6.0)).min_w_0().flex_1();

            if count > 1 {
                let mut grip = div()
                    .id(SharedString::from(format!("queued-grip-{}", item.id)))
                    .debug_selector(move || format!("queued-drag-handle:{idx}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .size(px(14.0))
                    .child(render_drag_grip(theme.fg_muted));

                if is_editing {
                    grip = grip.opacity(0.3);
                } else {
                    grip = grip.opacity(0.65).tooltip(tooltip_text(drag_tip.clone()));
                }

                row_left = row_left.child(grip);
            }

            row_left = row_left
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(format!("#{}", idx + 1)),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.5))
                        .text_color(theme.fg_primary)
                        .child(preview_text.clone()),
                );

            if is_editing {
                row_left = row_left
                    .child(Badge::new(tr!(cx, "composer.editing_badge")).tone(UiTone::Accent));
            }

            if att_count > 0 {
                row_left = row_left.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .flex_shrink_0()
                        .px(px(5.0))
                        .h(px(18.0))
                        .rounded(px(5.0))
                        .bg(theme.bg_panel)
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(
                            Icon::new(IconName::Image)
                                .size(px(10.5))
                                .color(theme.fg_muted),
                        )
                        .child(att_count.to_string()),
                );
            }

            if ref_count > 0 {
                row_left = row_left.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .flex_shrink_0()
                        .px(px(5.0))
                        .h(px(18.0))
                        .rounded(px(5.0))
                        .bg(theme.bg_panel)
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(
                            Icon::new(IconName::FileText)
                                .size(px(10.5))
                                .color(theme.fg_muted),
                        )
                        .child(ref_count.to_string()),
                );
            }

            let mut actions = div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .flex_shrink_0()
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                });

            if expandable {
                let expand_id = item.id.clone();

                let (expand_icon, tip) = if is_expanded {
                    (IconName::ChevronUp, collapse_tip.clone())
                } else {
                    (IconName::ChevronDown, expand_tip.clone())
                };

                actions = actions.child(
                    div()
                        .id(SharedString::from(format!("queued-expand-{}", item.id)))
                        .debug_selector(move || format!("queued-expand:{idx}"))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .tooltip(tooltip_text(tip))
                        .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                            this.toggle_queued_expanded(expand_id.clone(), cx);
                        }))
                        .child(Icon::new(expand_icon).size(px(12.0)).color(if is_expanded {
                            theme.accent
                        } else {
                            theme.fg_muted
                        })),
                );
            }

            if count > 1 {
                let can_move_up = idx > 0 && !is_editing;
                let up_id = item.id.clone();

                let mut up_btn = div()
                    .id(SharedString::from(format!("queued-up-{}", item.id)))
                    .debug_selector(move || format!("queued-up:{idx}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(px(5.0))
                    .tooltip(tooltip_text(move_up_tip.clone()))
                    .child(
                        Icon::new(IconName::ChevronUp)
                            .size(px(12.0))
                            .color(theme.fg_muted),
                    );

                if can_move_up {
                    up_btn = up_btn
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                            cx.emit(ComposerEvent::MoveQueuedPrompt {
                                item_id: up_id.clone(),
                                delta: -1,
                            });
                        }));
                } else {
                    up_btn = up_btn.opacity(0.3);
                }

                let can_move_down = idx + 1 < count && !is_editing;
                let down_id = item.id.clone();

                let mut down_btn = div()
                    .id(SharedString::from(format!("queued-down-{}", item.id)))
                    .debug_selector(move || format!("queued-down:{idx}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(px(5.0))
                    .tooltip(tooltip_text(move_down_tip.clone()))
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .size(px(12.0))
                            .color(theme.fg_muted),
                    );

                if can_move_down {
                    down_btn = down_btn
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                            cx.emit(ComposerEvent::MoveQueuedPrompt {
                                item_id: down_id.clone(),
                                delta: 1,
                            });
                        }));
                } else {
                    down_btn = down_btn.opacity(0.3);
                }

                actions = actions.child(up_btn).child(down_btn);
            }

            let edit_id = item.id.clone();

            let edit_icon_color = if is_editing {
                theme.accent
            } else {
                theme.fg_muted
            };

            let edit_btn = div()
                .id(SharedString::from(format!("queued-edit-{}", item.id)))
                .debug_selector(move || format!("queued-edit:{idx}"))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip(tooltip_text(edit_tip.clone()))
                .on_click(cx.listener(move |this, _event: &ClickEvent, window, cx| {
                    this.begin_edit_queued_prompt(edit_id.clone(), window, cx);
                }))
                .child(
                    Icon::new(IconName::Pencil)
                        .size(px(11.5))
                        .color(edit_icon_color),
                );

            let can_steer = !is_editing && !cancelling;
            let steer_id = item.id.clone();

            let row_steer_tip = if idx == 0 {
                first_steer_tip.clone()
            } else {
                steer_tip.clone()
            };

            let mut steer_btn = div()
                .id(SharedString::from(format!("queued-steer-{}", item.id)))
                .debug_selector(move || format!("queued-steer:{idx}"))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(px(5.0))
                .tooltip(tooltip_text(row_steer_tip))
                .child(
                    Icon::new(IconName::ArrowUp)
                        .size(px(12.0))
                        .color(if can_steer {
                            theme.accent
                        } else {
                            theme.fg_muted
                        }),
                );

            if can_steer {
                steer_btn = steer_btn
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                        cx.emit(ComposerEvent::SteerQueuedPrompt(steer_id.clone()));
                    }));
            } else {
                steer_btn = steer_btn.opacity(0.3);
            }

            let remove_id = item.id.clone();

            let remove_btn = div()
                .id(SharedString::from(format!("queued-remove-{}", item.id)))
                .debug_selector(move || format!("queued-remove:{idx}"))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip(tooltip_text(remove_tip.clone()))
                .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                    cx.emit(ComposerEvent::RemoveQueuedPrompt(remove_id.clone()));
                }))
                .child(Icon::new(IconName::X).size(px(12.0)).color(theme.fg_muted));

            actions = actions.child(edit_btn).child(steer_btn).child(remove_btn);

            let row_bg = if is_editing {
                theme.accent_soft
            } else {
                theme.bg_control
            };

            let row_border = if is_editing {
                theme.accent
            } else {
                theme.border_subtle.opacity(0.6)
            };

            let top_line = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .w_full()
                .child(row_left)
                .child(actions);

            let mut row = div()
                .id(SharedString::from(format!("queued-row-{}", item.id)))
                .debug_selector(move || format!("queued-row:{idx}"))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(row_border)
                .bg(row_bg)
                .child(top_line);

            if is_expanded {
                row = row.child(
                    div()
                        .id(SharedString::from(format!("queued-expanded-{}", item.id)))
                        .debug_selector(move || format!("queued-expanded-body:{idx}"))
                        .w_full()
                        .max_h(px(140.0))
                        .overflow_y_scroll()
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_panel)
                        .text_size(px(12.0))
                        .line_height(px(17.0))
                        .text_color(theme.fg_primary)
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .child(item.text.clone()),
                );
            }

            if count > 1 {
                if !is_editing {
                    let drag_payload = DraggedQueuedPrompt {
                        item_id: item.id.clone(),
                        preview: SharedString::from(preview_text),
                        index: idx,
                    };

                    row = row
                        .cursor_grab()
                        .on_drag(drag_payload, |dragged, _pos, _window, cx| {
                            cx.new(|_| DraggedQueuedPreview {
                                preview: dragged.preview.clone(),
                                index: dragged.index,
                            })
                        });
                }

                row = row
                    .can_drop(|value, _window, _cx| value.is::<DraggedQueuedPrompt>())
                    .drag_over::<DraggedQueuedPrompt>(move |style, dragged, _window, _cx| {
                        if dragged.index > idx {
                            style.border_t_2().border_color(drop_accent)
                        } else if dragged.index < idx {
                            style.border_b_2().border_color(drop_accent)
                        } else {
                            style
                        }
                    })
                    .on_drop(cx.listener(
                        move |this, dragged: &DraggedQueuedPrompt, _window, cx| {
                            this.handle_drop_queued_prompt(&dragged.item_id, idx, cx);
                        },
                    ));
            }

            list = list.child(row);
        }

        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .w_full()
            .mb(px(8.0))
            .px(px(12.0))
            .py(px(9.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(header)
            .child(list);

        if count > VISIBLE_QUEUE_ROWS {
            let hidden = count.saturating_sub(VISIBLE_QUEUE_ROWS);

            let (toggle_icon, toggle_label) = if self.show_all_queued {
                (IconName::ChevronUp, tr!(cx, "composer.queued_show_fewer"))
            } else {
                (
                    IconName::ChevronDown,
                    tr!(cx, "composer.queued_show_more", count = hidden),
                )
            };

            panel = panel.child(
                div()
                    .id("composer-queued-toggle-all")
                    .debug_selector(|| "queued-show-more".to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .h(px(22.0))
                    .rounded(px(6.0))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                        this.show_all_queued = !this.show_all_queued;

                        this.report_height_if_changed(cx);

                        cx.notify();
                    }))
                    .child(Icon::new(toggle_icon).size(px(12.0)).color(theme.fg_muted))
                    .child(toggle_label),
            );
        }

        Some(panel.into_any_element())
    }

    fn render_cache_expired_banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.editing_queued_id.is_some() {
            return None;
        }

        let expiry = self.active_cache_expiry().filter(|eval| eval.expired)?;
        let theme = cx.theme();
        let elapsed = format_elapsed_cache_duration(expiry.elapsed_ms, cx);
        let ttl = format_cache_minutes_label(expiry.ttl_minutes, cx);

        Some(
            div()
                .debug_selector(|| "composer-cache-expired-banner".to_string())
                .flex()
                .items_start()
                .gap(px(7.0))
                .w_full()
                .px(px(12.0))
                .py(px(7.0))
                .rounded_t(px(19.0))
                .border_b_1()
                .border_color(theme.warn.opacity(0.25))
                .bg(theme.warn_soft)
                .child(
                    div().mt(px(1.5)).flex_shrink_0().child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(13.0))
                            .color(theme.warn),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_baseline()
                        .gap_x(px(6.0))
                        .gap_y(px(2.0))
                        .min_w_0()
                        .flex_1()
                        .text_size(px(12.0))
                        .line_height(px(16.0))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.warn)
                                .child(tr!(cx, "composer.cache_expired_title")),
                        )
                        .child(div().text_color(theme.fg_secondary).child(tr!(
                            cx,
                            "composer.cache_expired_detail",
                            elapsed = elapsed,
                            ttl = ttl
                        ))),
                )
                .into_any_element(),
        )
    }

    fn render_editing_queued_banner(
        &self,
        has_content: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        self.editing_queued_id.as_ref()?;

        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;
        let accent_hover = theme.accent_hover;

        let mut save_btn = div()
            .id("composer-editing-save")
            .debug_selector(|| "queued-editing-save".to_string())
            .flex()
            .items_center()
            .gap(px(4.0))
            .h(px(22.0))
            .px(px(9.0))
            .rounded_full()
            .bg(theme.accent)
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.accent_fg)
            .child(
                Icon::new(IconName::Check)
                    .size(px(11.0))
                    .color(theme.accent_fg),
            )
            .child(tr!(cx, "composer.editing_queued_save"));

        if has_content {
            save_btn = save_btn
                .cursor_pointer()
                .hover(move |s| s.bg(accent_hover))
                .on_click(cx.listener(|this, _event: &ClickEvent, window, cx| {
                    this.submit_current(window, cx);
                }));
        } else {
            save_btn = save_btn.opacity(0.35);
        }

        let cancel_btn = div()
            .id("composer-editing-cancel")
            .debug_selector(|| "queued-editing-cancel".to_string())
            .flex()
            .items_center()
            .h(px(22.0))
            .px(px(8.0))
            .rounded_full()
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _event: &ClickEvent, window, cx| {
                this.cancel_edit_queued_prompt(Some(window), cx);
            }))
            .child(tr!(cx, "composer.editing_queued_cancel"));

        Some(
            div()
                .debug_selector(|| "queued-editing-banner".to_string())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(12.0))
                .py(px(6.0))
                .rounded_t(px(19.0))
                .border_b_1()
                .border_color(theme.border_subtle)
                .bg(theme.accent_soft)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .child(
                            Icon::new(IconName::Pencil)
                                .size(px(12.0))
                                .color(theme.accent),
                        )
                        .child(tr!(cx, "composer.editing_queued_banner")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(cancel_btn)
                        .child(save_btn),
                )
                .into_any_element(),
        )
    }

    fn render_provider_selector(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let enabled_providers: Vec<&ProviderConfig> =
            self.prefs.providers.iter().filter(|p| p.enabled).collect();

        if enabled_providers.is_empty() {
            return None;
        }

        let current_idx = self
            .session
            .provider_id
            .as_ref()
            .and_then(|id| enabled_providers.iter().position(|p| &p.id == id))
            .unwrap_or(0);

        let current = enabled_providers[current_idx];

        if self.session.is_live {
            let logo = resolve_provider_logo(current);

            return Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded_full()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().fg_secondary)
                    .child(ProviderIcon::new(logo).size(px(14.0)))
                    .child(current.name.clone())
                    .into_any_element(),
            );
        }

        let options: Vec<SelectOption> = enabled_providers
            .iter()
            .map(|provider| {
                SelectOption::new(provider.name.clone()).leading_svg_path(
                    ProviderLogo::asset_path_or_fallback(resolve_provider_logo(provider)),
                )
            })
            .collect();

        let ids: Vec<ProviderId> = enabled_providers.iter().map(|p| p.id.clone()).collect();

        let (mounted, open) = dropdown_state(&self.dropdown, ActiveDropdown::Provider);
        let this_select = cx.entity().clone();
        let this_open = cx.entity().clone();

        Some(
            Select::new("composer-provider-select", options, current_idx, open)
                .mounted(mounted)
                .compact(true)
                .open_upward(true)
                .align(SelectAlign::Left)
                .priority(OVERLAY_PRIORITY_SELECT)
                .on_select(move |idx, _window, cx| {
                    if let Some(provider_id) = ids.get(*idx).cloned() {
                        this_select.update(cx, |_this, cx| {
                            cx.emit(ComposerEvent::SelectProvider(provider_id));
                        });
                    }
                })
                .on_open_change(move |next_open, window, cx| {
                    this_open.update(cx, |this, cx| {
                        this.set_dropdown_open(
                            ActiveDropdown::Provider,
                            *next_open,
                            Some(window),
                            cx,
                        );
                    });
                })
                .into_any_element(),
        )
    }

    fn render_mode_select(
        &self,
        option: &ChatConfigOption,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if option.options.is_empty() {
            return None;
        }

        let current_idx = option
            .options
            .iter()
            .position(|entry| entry.value == option.current_value)
            .unwrap_or(0);

        let select_options: Vec<SelectOption> = option
            .options
            .iter()
            .map(|entry| {
                let opt = if let Some(desc) = &entry.description {
                    SelectOption::with_description(entry.name.clone(), desc.clone())
                } else {
                    SelectOption::new(entry.name.clone())
                };

                opt.warn_highlight(is_full_access_mode(&entry.value, Some(&entry.name)))
            })
            .collect();

        let values: Vec<String> = option.options.iter().map(|e| e.value.clone()).collect();
        let locked = self.is_mode_locked();

        let (mounted, open) = if locked {
            (false, false)
        } else {
            dropdown_state(&self.dropdown, ActiveDropdown::Mode)
        };

        let this_select = cx.entity().clone();
        let this_open = cx.entity().clone();

        let selected_name = option
            .options
            .get(current_idx)
            .map(|entry| entry.name.as_str());

        let is_full_access = is_full_access_mode(&option.current_value, selected_name);

        let mut select = Select::new("composer-cfg-mode", select_options, current_idx, open)
            .mounted(mounted)
            .disabled(locked)
            .compact(true)
            .open_upward(true)
            .align(SelectAlign::Left)
            .leading_icon(IconName::Shield)
            .warn_highlight(is_full_access)
            .priority(OVERLAY_PRIORITY_SELECT)
            .on_select(move |idx, _window, cx| {
                if let Some(value) = values.get(*idx).cloned() {
                    this_select.update(cx, |this, cx| {
                        if !this.is_mode_locked() {
                            cx.emit(ComposerEvent::SetMode(value));
                        }
                    });
                }
            })
            .on_open_change(move |next_open, window, cx| {
                this_open.update(cx, |this, cx| {
                    this.set_dropdown_open(ActiveDropdown::Mode, *next_open, Some(window), cx);
                });
            });

        if locked {
            select = select.tooltip(tooltip_text(tr!(cx, "composer.mode_locked_working")));
        }

        Some(select.into_any_element())
    }

    fn render_model_and_options_picker(
        &self,
        raw_model_opt: Option<&ChatConfigOption>,
        extra_options: &[&ChatConfigOption],
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let model_opt = raw_model_opt.filter(|opt| !opt.options.is_empty());

        if model_opt.is_none() && extra_options.is_empty() {
            let placeholder = raw_model_opt?;
            let theme = cx.theme();
            let is_refreshing = self.session.models_refreshing;

            let label = if is_refreshing {
                tr!(cx, "composer.model_refreshing")
            } else if placeholder.current_value.trim().is_empty() {
                tr!(cx, "composer.model")
            } else {
                SharedString::from(placeholder.current_value.clone())
            };

            let hint = if is_refreshing {
                tr!(cx, "composer.model_refreshing_hint")
            } else {
                tr!(cx, "composer.model_loading_hint")
            };

            let mut pill = div()
                .id("composer-model-select")
                .debug_selector(|| "composer-model-select".to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .h(px(28.0))
                .max_w(px(288.0))
                .px(px(9.0))
                .rounded_full()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .opacity(if is_refreshing { 0.8 } else { 0.55 })
                .cursor(if is_refreshing {
                    CursorStyle::Arrow
                } else {
                    CursorStyle::OperationNotAllowed
                })
                .tooltip(tooltip_text(hint));

            if is_refreshing {
                pill = pill.child(Spinner::new().size(px(12.0)));
            }

            pill = pill.child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label),
            );

            if !is_refreshing {
                pill = pill.child(
                    Icon::new(IconName::ChevronDown)
                        .size(px(12.0))
                        .color(theme.fg_muted),
                );
            }

            return Some(pill.into_any_element());
        }

        let theme = cx.theme();
        let (mounted, open) = dropdown_state(&self.dropdown, ActiveDropdown::Model);

        let primary_label = if let Some(model) = model_opt {
            SharedString::from(selected_option_label(model))
        } else if let Some(first_extra) = extra_options.first() {
            let label = selected_option_label(first_extra);

            if label.is_empty() {
                tr!(cx, "composer.options")
            } else {
                SharedString::from(label)
            }
        } else {
            tr!(cx, "composer.options")
        };

        let secondary_parts: Vec<String> = extra_options
            .iter()
            .filter_map(|opt| summarize_extra_option(opt))
            .collect();

        let secondary_summary = (!secondary_parts.is_empty()).then(|| secondary_parts.join(" · "));

        let hover_bg = theme.bg_control;

        let trigger_bg = if open {
            theme.bg_control
        } else {
            Hsla::transparent_black()
        };

        let mut trigger = div()
            .id("composer-model-select")
            .debug_selector(|| "composer-model-select".to_string())
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(28.0))
            .max_w(px(288.0))
            .px(px(9.0))
            .rounded_full()
            .bg(trigger_bg)
            .text_size(px(12.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg));

        if model_opt.is_none() {
            trigger = trigger.child(
                Icon::new(IconName::SlidersHorizontal)
                    .size(px(13.0))
                    .color(theme.fg_muted),
            );
        }

        trigger = trigger.child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(primary_label),
        );

        if model_opt.is_some()
            && let Some(summary) = secondary_summary
        {
            trigger = trigger.child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.fg_muted)
                    .child(summary),
            );
        }

        trigger = trigger.child(
            Icon::new(IconName::ChevronDown)
                .size(px(12.0))
                .color(theme.fg_muted),
        );

        if !open {
            let this_open = cx.entity().clone();

            trigger = trigger.on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                cx.stop_propagation();

                this_open.update(cx, |this, cx| {
                    this.set_dropdown_open(ActiveDropdown::Model, true, Some(window), cx);
                });
            });
        }

        let mut root = div().flex().flex_col().items_end().child(trigger);

        if mounted {
            let mut menu = div()
                .debug_selector(|| "composer-model-popover".to_string())
                .track_focus(&self.model_popover_focus)
                .flex()
                .flex_col()
                .w(px(344.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.bg_popover)
                .shadow(theme.shadow_popover.clone())
                .overflow_hidden();

            if open {
                let this_dismiss = cx.entity().clone();

                menu = menu
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down_out(move |_event, _window, cx| {
                        this_dismiss.update(cx, |this, cx| {
                            this.set_dropdown_open(ActiveDropdown::Model, false, None, cx);
                        });
                    })
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.handle_model_popover_key_down(event, window, cx);
                    }));
            }

            if let Some(model) = model_opt {
                let header_label = if model.name.trim().is_empty() {
                    tr!(cx, "composer.model").to_uppercase()
                } else {
                    model.name.to_uppercase()
                };

                menu = menu.child(
                    div()
                        .px(px(12.0))
                        .pt(px(9.0))
                        .pb(px(4.0))
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_muted)
                        .child(header_label),
                );

                let show_search = model.options.len() > MODEL_SEARCH_THRESHOLD;

                if show_search {
                    menu = menu.child(
                        div()
                            .debug_selector(|| "composer-model-search".to_string())
                            .px(px(8.0))
                            .pb(px(6.0))
                            .child(self.model_search_input.clone()),
                    );
                }

                let is_searching = show_search && !self.model_search_query.trim().is_empty();

                let filtered = if show_search {
                    filter_model_options(&model.options, &self.model_search_query)
                } else {
                    model.options.iter().collect()
                };

                let clamped_highlight = if filtered.is_empty() {
                    0
                } else {
                    self.model_highlight_index.min(filtered.len() - 1)
                };

                let has_favorites =
                    !is_searching && filtered.iter().any(|entry| entry.is_favorite == Some(true));

                let mut seen_non_favorite = false;

                let row_hover_bg = theme.bg_control_hover;
                let has_extras = !extra_options.is_empty();

                let mut list = div()
                    .id("composer-model-list")
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .max_h(px(240.0))
                    .overflow_y_scroll()
                    .p(px(4.0));

                if filtered.is_empty() {
                    list = list.child(
                        div()
                            .debug_selector(|| "composer-model-search-empty".to_string())
                            .px(px(10.0))
                            .py(px(14.0))
                            .text_center()
                            .text_size(px(12.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "composer.model_search_empty")),
                    );
                } else {
                    if has_favorites {
                        list = list.child(
                            div()
                                .px(px(10.0))
                                .pt(px(4.0))
                                .pb(px(2.0))
                                .text_size(px(10.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.fg_muted)
                                .child(tr!(cx, "composer.favorites_group").to_uppercase()),
                        );
                    }

                    for (idx, choice) in filtered.iter().enumerate() {
                        let is_favorite = choice.is_favorite == Some(true);

                        if has_favorites && !is_favorite && !seen_non_favorite {
                            seen_non_favorite = true;

                            list = list.child(
                                div()
                                    .px(px(10.0))
                                    .pt(px(8.0))
                                    .pb(px(2.0))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_muted)
                                    .child(tr!(cx, "composer.all_models_group").to_uppercase()),
                            );
                        }

                        let is_selected = choice.value == model.current_value;
                        let is_highlighted = idx == clamped_highlight;

                        let mut title_row =
                            div().flex().items_center().gap(px(6.0)).min_w_0().child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(12.5))
                                    .font_weight(if is_selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if is_selected {
                                        theme.accent
                                    } else {
                                        theme.fg_primary
                                    })
                                    .child(choice.name.clone()),
                            );

                        if choice.is_custom == Some(true) {
                            title_row = title_row.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(4.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(theme.accent_soft)
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.accent)
                                    .child(tr!(cx, "composer.custom_badge")),
                            );
                        }

                        let mut content_col = div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .min_w_0()
                            .flex_1()
                            .child(title_row);

                        if let Some(desc) = choice
                            .description
                            .as_deref()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                        {
                            let desc_val = choice.value.clone();

                            content_col = content_col.child(
                                div()
                                    .debug_selector(move || {
                                        format!("composer-model-desc:{desc_val}")
                                    })
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(11.0))
                                    .text_color(theme.fg_muted)
                                    .child(desc.to_string()),
                            );
                        }

                        let debug_val = choice.value.clone();

                        let mut item = div()
                            .id(("composer-model-opt", idx))
                            .debug_selector(move || format!("composer-model-opt:{debug_val}"))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .w_full()
                            .px(px(10.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .cursor_pointer()
                            .child(content_col);

                        if is_highlighted {
                            item = item.bg(theme.bg_control_hover);
                        } else if is_selected {
                            item = item.bg(theme.bg_control);
                        } else {
                            item = item.hover(move |s| s.bg(row_hover_bg));
                        }

                        if is_selected {
                            item = item.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(16.0))
                                    .flex_shrink_0()
                                    .child(
                                        Icon::new(IconName::Check)
                                            .size(px(14.0))
                                            .color(theme.accent),
                                    ),
                            );
                        }

                        if open {
                            let this_hover = cx.entity().clone();
                            let this_select = cx.entity().clone();
                            let config_id = model.id.clone();
                            let next_value = choice.value.clone();

                            item = item
                                .on_hover(move |hovered, _window, cx| {
                                    if *hovered {
                                        this_hover.update(cx, |this, cx| {
                                            if this.model_highlight_index != idx {
                                                this.model_highlight_index = idx;

                                                cx.notify();
                                            }
                                        });
                                    }
                                })
                                .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                                    cx.stop_propagation();

                                    this_select.update(cx, |this, cx| {
                                        if !is_selected {
                                            cx.emit(ComposerEvent::SetConfigOption {
                                                config_id: config_id.clone(),
                                                value: next_value.clone(),
                                            });
                                        }

                                        if !has_extras {
                                            this.set_dropdown_open(
                                                ActiveDropdown::Model,
                                                false,
                                                Some(window),
                                                cx,
                                            );
                                        }
                                    });
                                });
                        }

                        list = list.child(item);
                    }
                }

                menu = menu.child(list);
            }

            if !extra_options.is_empty() {
                let mut footer = div()
                    .debug_selector(|| "composer-model-options-footer".to_string())
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(10.0));

                if model_opt.is_some() {
                    footer = footer
                        .border_t_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_frame.opacity(0.55));
                }

                for extra in extra_options {
                    match extra.option_type {
                        ChatConfigOptionType::Boolean => {
                            let is_on = extra.current_value.eq_ignore_ascii_case("true");
                            let this_toggle = cx.entity().clone();
                            let config_id = extra.id.clone();

                            let toggle_row = div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_muted)
                                        .child(extra.name.clone()),
                                )
                                .child(
                                    ToggleSwitch::new(
                                        SharedString::from(format!(
                                            "composer-extra-bool-{}",
                                            extra.id
                                        )),
                                        is_on,
                                    )
                                    .on_toggle(
                                        move |next, _window, cx| {
                                            let value = if *next { "true" } else { "false" };

                                            this_toggle.update(cx, |_this, cx| {
                                                cx.emit(ComposerEvent::SetConfigOption {
                                                    config_id: config_id.clone(),
                                                    value: value.to_string(),
                                                });
                                            });
                                        },
                                    ),
                                );

                            footer = footer.child(toggle_row);
                        }
                        ChatConfigOptionType::Select => {
                            if extra.options.is_empty() {
                                continue;
                            }

                            let selected_idx = extra
                                .options
                                .iter()
                                .position(|entry| entry.value == extra.current_value)
                                .unwrap_or(0);

                            let segments: Vec<SegmentOption> = extra
                                .options
                                .iter()
                                .map(|choice| {
                                    let mut seg = SegmentOption::text(choice.name.clone());

                                    if let Some(desc) = &choice.description
                                        && !desc.trim().is_empty()
                                    {
                                        seg = seg.tooltip(desc.clone());
                                    }

                                    seg
                                })
                                .collect();

                            let values: Vec<String> =
                                extra.options.iter().map(|c| c.value.clone()).collect();

                            let mut segmented = SegmentedControl::new(
                                SharedString::from(format!("composer-extra-{}", extra.id)),
                                segments,
                                selected_idx,
                            )
                            .compact(true);

                            if open {
                                let this_select = cx.entity().clone();
                                let config_id = extra.id.clone();

                                segmented = segmented.on_select(move |idx, _window, cx| {
                                    if *idx != selected_idx
                                        && let Some(next_value) = values.get(*idx).cloned()
                                    {
                                        this_select.update(cx, |_this, cx| {
                                            cx.emit(ComposerEvent::SetConfigOption {
                                                config_id: config_id.clone(),
                                                value: next_value,
                                            });
                                        });
                                    }
                                });
                            }

                            let group_id_for_debug = extra.id.clone();

                            let row = div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_muted)
                                        .child(extra.name.clone()),
                                )
                                .child(
                                    div()
                                        .debug_selector(move || {
                                            format!("composer-effort-group:{group_id_for_debug}")
                                        })
                                        .child(segmented),
                                );

                            footer = footer.child(row);
                        }
                    }
                }

                menu = menu.child(footer);
            }

            let animated_menu = overlay_surface_transition(
                ElementId::from("composer-model-sheet"),
                open,
                OverlayMotion::popover(point(1.0, 1.0), px(4.0)),
                menu,
            );

            root = root.child(
                div().relative().size_0().child(
                    deferred(
                        anchored()
                            .anchor(Anchor::BottomRight)
                            .offset(point(px(0.0), px(-34.0)))
                            .snap_to_window_with_margin(px(8.0))
                            .child(animated_menu),
                    )
                    .with_priority(OVERLAY_PRIORITY_SELECT),
                ),
            );
        }

        Some(root.into_any_element())
    }
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        if let Some(focus_request) = self.pending_question_focus.take()
            && let Some(prompt) = self.session.pending_questions.first()
            && let Some(draft) = &self.question_draft
            && !draft.is_collapsed()
        {
            let target_handle = match focus_request {
                QuestionFocusRequest::Explicit => Some(draft.active_focus_handle(prompt, cx)),
                QuestionFocusRequest::OtherInput(field_id) => {
                    draft.other_input_focus_handle(&field_id, cx)
                }
                QuestionFocusRequest::Auto => {
                    let should_auto = self.input.read(cx).is_empty()
                        && (self.input.focus_handle(cx).is_focused(window)
                            || window.focused(cx).is_none()
                            || draft.focus_handle().contains_focused(window, cx));

                    should_auto.then(|| draft.active_focus_handle(prompt, cx))
                }
            };

            if let Some(handle) = target_handle {
                window.focus(&handle, cx);
            }
        }

        let theme = cx.theme();
        let is_focused = self.input.focus_handle(cx).is_focused(window);
        let has_text = !self.input.read(cx).text().trim().is_empty();
        let has_content = has_text || !self.attachments.is_empty() || !self.references.is_empty();
        let running = self.is_running();

        let surface = if theme.is_dark() {
            theme.bg_popover
        } else {
            theme.bg_panel
        };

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

        let partitioned = partition_config_options(&self.session.config_options);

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

        if let Some(opt) = partitioned.mode
            && let Some(pill) = self.render_mode_select(opt, cx)
        {
            left_toolbar = left_toolbar.child(pill);
        }

        let mut right_toolbar = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        if let Some(model_picker) =
            self.render_model_and_options_picker(partitioned.model, &partitioned.extras, cx)
        {
            right_toolbar = right_toolbar.child(model_picker);
        }

        if let Some(usage) = self.session.usage
            && usage.window_tokens > 0
        {
            let ratio = (usage.used_tokens as f32 / usage.window_tokens as f32).clamp(0.0, 1.0);
            let percent = (ratio * 100.0).round() as u32;

            let tip = tr!(
                cx,
                "composer.context_usage",
                used = format_token_count(usage.used_tokens),
                window = format_token_count(usage.window_tokens),
                percent = percent
            );

            right_toolbar = right_toolbar.child(
                div()
                    .id("composer-context-usage")
                    .debug_selector(|| "composer-context-usage".to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.0))
                    .tooltip(tooltip_text(tip))
                    .child(ContextUsageRing::new(ratio).size(18.0)),
            );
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
                    .shadow(theme.shadow_send_button.clone())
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
            .shadow(theme.shadow_composer_card.clone())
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

        match self.prefs.chat_width {
            ChatWidthPreference::Comfortable => {
                column = column.max_w(px(CHAT_WIDTH_COMFORTABLE_PX as f32));
            }
            ChatWidthPreference::Wide => {
                column = column.max_w(px(CHAT_WIDTH_WIDE_PX as f32));
            }
            ChatWidthPreference::Full => {}
        }

        if let Some(prompt_stack) = self.render_prompt_cards_stack(cx) {
            column = column.child(prompt_stack);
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

            let guidance =
                resolve_auth_required_guidance(active_provider, self.session.provider_kind);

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

            column = column.child(render_auth_required_card(
                &guidance,
                active_provider
                    .map(ProviderConfig::kind)
                    .or(self.session.provider_kind),
                self.session.last_error.as_deref(),
                self.session.auth_reconnecting,
                self.session.has_auth_retry_prompt,
                handlers,
                cx,
            ));
        }

        if let Some(queued_panel) = self.render_queued_panel(cx) {
            column = column.child(queued_panel);
        }

        if let Some(completion) = &self.completion {
            let entity_select = cx.entity().clone();
            let entity_hover = cx.entity().clone();
            let entity_dismiss = cx.entity().clone();

            column = column.child(render_completion_popup(
                completion,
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
            .child(column.child(card))
    }
}

fn map_submit_shortcut(shortcut: SendShortcut) -> SubmitShortcut {
    match shortcut {
        SendShortcut::Enter => SubmitShortcut::Enter,
        SendShortcut::ModEnter => SubmitShortcut::CmdEnter,
    }
}

fn composer_placeholder(shortcut: SendShortcut, cx: &App) -> SharedString {
    match shortcut {
        SendShortcut::Enter => tr!(cx, "composer.placeholder_enter"),
        SendShortcut::ModEnter => {
            let label = send_shortcut_label(SendShortcut::ModEnter, cx);

            tr!(cx, "composer.placeholder_cmd_enter", shortcut = label)
        }
    }
}

fn dropdown_state(
    presence: &AnimatedPresence<ActiveDropdown>,
    target: ActiveDropdown,
) -> (bool, bool) {
    match presence.current() {
        Some((active, open)) if *active == target => (true, open),
        _ => (false, false),
    }
}

struct PartitionedConfigOptions<'a> {
    mode: Option<&'a ChatConfigOption>,
    model: Option<&'a ChatConfigOption>,
    extras: Vec<&'a ChatConfigOption>,
}

fn is_mode_option(opt: &ChatConfigOption) -> bool {
    opt.id.eq_ignore_ascii_case("mode")
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
}

fn is_model_option(opt: &ChatConfigOption) -> bool {
    opt.id.eq_ignore_ascii_case("model")
        || opt
            .category
            .as_deref()
            .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
}

fn resolve_provider_logo(provider: &ProviderConfig) -> Option<ProviderLogo> {
    ProviderLogo::resolve(Some(provider.kind()), Some(&provider.icon))
        .or_else(|| ProviderLogo::resolve(Some(provider.kind()), Some(&provider.name)))
}

pub(crate) fn is_full_access_mode(value: &str, name: Option<&str>) -> bool {
    let lower_val = value.to_ascii_lowercase();

    if matches!(
        lower_val.as_str(),
        "full-access" | "full_access" | "danger-full-access" | "bypasspermissions"
    ) {
        return true;
    }

    name.is_some_and(|label| label.trim().eq_ignore_ascii_case("full access"))
}

fn partition_config_options(options: &[ChatConfigOption]) -> PartitionedConfigOptions<'_> {
    let mut mode = None;
    let mut model = None;
    let mut extras = Vec::new();

    for opt in options {
        if mode.is_none() && is_mode_option(opt) {
            mode = Some(opt);
        } else if model.is_none() && is_model_option(opt) {
            model = Some(opt);
        } else if opt.option_type == ChatConfigOptionType::Boolean || !opt.options.is_empty() {
            extras.push(opt);
        }
    }

    PartitionedConfigOptions {
        mode,
        model,
        extras,
    }
}

fn selected_option_label(opt: &ChatConfigOption) -> String {
    opt.options
        .iter()
        .find(|entry| entry.value == opt.current_value)
        .map(|entry| entry.name.clone())
        .unwrap_or_else(|| opt.current_value.clone())
}

fn summarize_extra_option(opt: &ChatConfigOption) -> Option<String> {
    match opt.option_type {
        ChatConfigOptionType::Boolean => {
            if opt.id.eq_ignore_ascii_case("thinking") {
                return None;
            }

            if opt.current_value.eq_ignore_ascii_case("true") {
                Some(opt.name.clone())
            } else {
                None
            }
        }
        ChatConfigOptionType::Select => {
            let is_service_tier = opt.id.eq_ignore_ascii_case("service_tier")
                || opt.id.eq_ignore_ascii_case("servicetier");

            if is_service_tier && opt.current_value.eq_ignore_ascii_case("default") {
                return None;
            }

            let label = selected_option_label(opt);

            (!label.trim().is_empty()).then_some(label)
        }
    }
}

fn alternate_submit_chord_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘⇧Enter"
    } else {
        "Ctrl+Shift+Enter"
    }
}

pub(crate) fn is_queued_item_expandable(text: &str) -> bool {
    text.contains('\n') || text.chars().count() > EXPANDABLE_QUEUE_TEXT_CHARS
}

fn estimate_expanded_queued_row_height(text: &str) -> f32 {
    let explicit_lines = text.lines().count().max(1);
    let wrapped_lines = text.chars().count().div_ceil(68).max(1);
    let estimated_lines = explicit_lines.max(wrapped_lines).min(8) as f32;

    (estimated_lines * 17.0 + 18.0).min(152.0)
}

pub(crate) fn filter_model_options<'a>(
    options: &'a [ConfigSelectOption],
    query: &str,
) -> Vec<&'a ConfigSelectOption> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();

    if terms.is_empty() {
        return options.iter().collect();
    }

    options
        .iter()
        .filter(|choice| {
            let name = choice.name.to_ascii_lowercase();
            let value = choice.value.to_ascii_lowercase();

            let desc = choice
                .description
                .as_deref()
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();

            terms
                .iter()
                .all(|term| name.contains(term) || value.contains(term) || desc.contains(term))
        })
        .collect()
}

fn render_drag_grip(color: Hsla) -> AnyElement {
    let dot = || div().size(px(2.0)).rounded_full().bg(color);

    div()
        .flex()
        .gap(px(2.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(dot())
                .child(dot())
                .child(dot()),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(dot())
                .child(dot())
                .child(dot()),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_composer_height(
    textarea_height: Pixels,
    session: &ComposerSessionState,
    active_provider: Option<&ProviderConfig>,
    plan_steps_height_px: f32,
    attachment_count: usize,
    reference_count: usize,
    show_all_queued: bool,
    expanded_queued_ids: &HashSet<String>,
    is_editing_queued: bool,
    cache_expired_banner: bool,
) -> Pixels {
    compute_composer_height_with_prompt_state(
        textarea_height,
        session,
        false,
        None,
        active_provider,
        plan_steps_height_px,
        attachment_count,
        reference_count,
        show_all_queued,
        expanded_queued_ids,
        is_editing_queued,
        cache_expired_banner,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_composer_height_with_prompt_state(
    textarea_height: Pixels,
    session: &ComposerSessionState,
    question_collapsed: bool,
    question_body_height_px: Option<f32>,
    active_provider: Option<&ProviderConfig>,
    plan_steps_height_px: f32,
    attachment_count: usize,
    reference_count: usize,
    show_all_queued: bool,
    expanded_queued_ids: &HashSet<String>,
    is_editing_queued: bool,
    cache_expired_banner: bool,
) -> Pixels {
    // 6px top padding + 2px card borders + 44px bottom toolbar (36px min-h + 8px bottom pad).
    let mut height = 52.0 + f32::from(textarea_height);

    if is_editing_queued {
        height += 34.0;
    } else if cache_expired_banner {
        height += 36.0;
    }

    if attachment_count > 0 {
        height += 62.0;
    } else if reference_count > 0 {
        height += 40.0;
    }

    height += estimate_prompt_stack_height(
        &session.pending_permissions,
        &session.pending_questions,
        question_collapsed,
        question_body_height_px,
        &session.pending_url_elicitations,
        &session.plan,
        session.plan_docked,
        plan_steps_height_px,
    );

    if session.phase == ChatPhase::AuthRequired {
        let has_error_detail = session
            .last_error
            .as_deref()
            .is_some_and(|msg| !msg.trim().is_empty());

        let guidance = resolve_auth_required_guidance(active_provider, session.provider_kind);

        height +=
            estimate_auth_required_card_height(guidance.login_command.is_some(), has_error_detail);
    }

    if !session.queued_prompts.is_empty() {
        let total = session.queued_prompts.len();

        let visible_count = if show_all_queued {
            total
        } else {
            total.min(VISIBLE_QUEUE_ROWS)
        };

        let expanded_extra: f32 = session
            .queued_prompts
            .iter()
            .take(visible_count)
            .filter(|item| {
                is_queued_item_expandable(&item.text) && expanded_queued_ids.contains(&item.id)
            })
            .map(|item| estimate_expanded_queued_row_height(&item.text))
            .sum();

        let overflow_bar = if total > VISIBLE_QUEUE_ROWS {
            26.0
        } else {
            0.0
        };

        height += 52.0 + visible_count as f32 * 34.0 + expanded_extra + overflow_bar;
    }

    px(height.ceil())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotReservation {
    Reserved,
    Skip,
    Stale,
}

fn format_image_too_large_detail(label: &str) -> String {
    format!(
        "{label} exceeds the {} MB limit",
        MAX_IMAGE_BLOB_BYTES / (1024 * 1024)
    )
}

fn image_format_from_media_type(media_type: &str) -> Option<ImageFormat> {
    match normalize_image_media_type(media_type).as_str() {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::Webp),
        "image/gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}
