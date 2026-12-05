//! Floating composer card with frameless auto-growing IME textarea, `@` file mention and `/`
//! slash command completion popups, image/file attachments, live selectors, and queued prompts.

use std::cell::Cell;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, ClipboardEntry, ClipboardItem, Context, Entity,
    EventEmitter, ExternalPaths, FocusHandle, Focusable, FontWeight, Image, ImageFormat,
    InteractiveElement, IntoElement, ObjectFit, ParentElement, PathPromptOptions, Pixels, Render,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Subscription, Window, div, img,
    px,
};
use nmt_protocol::chat::{
    BlobRef, ChatConfigOption, ChatPhase, ContextUsage, FileReference, FileReferenceKind,
    PermissionPrompt, PlanStep, QuestionPrompt, QueuePauseReason, QueuedPromptItem, SlashCommand,
    UrlPrompt, ViewSlots,
};
use nmt_protocol::id::ProviderId;
use nmt_protocol::provider::{ProviderConfig, ProviderKind};
use nmt_protocol::state::{
    BusySubmitBehavior, CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference,
    SendShortcut,
};
use nmt_protocol::workspace::WorkspaceConfig;
use nmt_runtime::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use nmt_storage::blob_store::{
    MAX_ATTACHMENTS_PER_MESSAGE, MAX_IMAGE_BLOB_BYTES, normalize_image_media_type,
    sniff_image_media_type,
};
use nmt_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Badge, Button, ContextUsageRing, Icon,
    IconName, OVERLAY_PRIORITY_SELECT, OverlayMotion, ProviderIcon, ProviderLogo, Select,
    SelectAlign, SelectOption, SubmitShortcut, TextAreaEvent, TextAreaView, TextInputEvent, Theme,
    UiLocale, UiSize, UiTone, tooltip_text, tr,
};

use super::completion_popup::{
    CompletionItem, CompletionPopupState, CompletionTrigger, MAX_COMPLETION_ITEMS,
    detect_completion_trigger, filter_slash_commands, render_completion_popup,
};
use super::prompt_cards::{
    QuestionCardHandlers, QuestionDraftState, estimate_prompt_stack_height, render_permission_card,
    render_plan_bar, render_question_card, render_url_card,
};
use crate::app_store::{AppStore, ComposerPrefsSlice};
use crate::runtime_bridge::RuntimeBridge;
use crate::shortcuts::send_shortcut_label;

#[derive(Clone, Debug)]
pub enum ComposerEvent {
    SubmitPrompt {
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
    },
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
    ResumeQueue,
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
    HeightChanged(Pixels),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerSessionState {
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
        }
    }
}

#[derive(Clone)]
struct DraftAttachment {
    blob: BlobRef,
    preview: Arc<Image>,
    label: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActiveDropdown {
    Provider,
    Model,
    Effort,
    Mode,
}

const PLAN_DISCLOSURE_KEY: &str = "composer-plan";

/// Independent floating composer pane isolated from streaming text updates.
pub(crate) struct ComposerView {
    bridge: RuntimeBridge,
    prefs: ComposerPrefsSlice,
    session: ComposerSessionState,
    input: Entity<TextAreaView>,
    attachments: Vec<DraftAttachment>,
    references: Vec<FileReference>,
    completion: Option<CompletionPopupState>,
    mention_search_gen: u64,
    dropdown: AnimatedPresence<ActiveDropdown>,
    question_draft: Option<QuestionDraftState>,
    plan_disclosure: AnimatedDisclosureSet,
    plan_steps_height_px: f32,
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
                .intercept_clipboard_media(true)
                .placeholder(placeholder)
        });

        let input_sub =
            cx.subscribe_in(
                &input,
                window,
                |this, _input, event, _window, cx| match event {
                    TextInputEvent::Submit(text) => {
                        this.handle_submit_text(text.as_ref(), cx);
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
                            this.close_dropdown(cx);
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
                TextAreaEvent::CompletionUp => {
                    this.move_completion_selection(-1, cx);
                }
                TextAreaEvent::CompletionDown => {
                    this.move_completion_selection(1, cx);
                }
                TextAreaEvent::CompletionConfirm => {
                    this.confirm_active_completion(window, cx);
                }
                TextAreaEvent::CursorMoved(_) => {
                    this.refresh_completion_trigger(cx);
                }
                TextAreaEvent::PasteClipboard(item) => {
                    this.handle_clipboard_media(item, cx);
                }
            },
        );

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).composer_prefs_slice();

            if this.prefs != next {
                let shortcut_changed = this.prefs.send_shortcut != next.send_shortcut;

                this.prefs = next;

                if shortcut_changed {
                    let mapped = map_submit_shortcut(this.prefs.send_shortcut);
                    let ph = composer_placeholder(this.prefs.send_shortcut, cx);

                    this.input.update(cx, |input, cx| {
                        input.set_submit_shortcut(mapped, cx);
                        input.set_placeholder(ph, cx);
                    });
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

        let initial_height = compute_composer_height(
            input.read(cx).desired_height(),
            &ComposerSessionState::default(),
            0.0,
            0,
            0,
        );

        Self {
            bridge,
            prefs,
            session: ComposerSessionState::default(),
            input,
            attachments: Vec::new(),
            references: Vec::new(),
            completion: None,
            mention_search_gen: 0,
            dropdown: AnimatedPresence::closed(),
            question_draft: None,
            plan_disclosure: AnimatedDisclosureSet::new(),
            plan_steps_height_px: 0.0,
            last_reported_height: initial_height,
            render_count: Cell::new(0),
            _subscriptions: vec![input_sub, area_sub, store_sub, theme_sub, locale_sub],
        }
    }

    pub fn desired_height(&self, cx: &App) -> Pixels {
        compute_composer_height(
            self.input.read(cx).desired_height(),
            &self.session,
            self.plan_steps_height_px,
            self.attachments.len(),
            self.references.len(),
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

    #[cfg(test)]
    pub(crate) fn set_draft_text(&mut self, text: &str, window: &Window, cx: &mut Context<Self>) {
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
        self.attach_image_bytes(bytes, media_type, "test-image.png", cx);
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
        self.confirm_active_completion(window, cx);
    }

    #[cfg(test)]
    pub(crate) fn move_completion_for_test(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.move_completion_selection(delta, cx);
    }

    pub fn clear_draft(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.clear(window, cx);
        });

        self.attachments.clear();
        self.references.clear();
        self.dismiss_completion(cx);
        self.report_height_if_changed(cx);

        cx.notify();
    }

    pub fn sync_session(&mut self, next: ComposerSessionState, cx: &mut Context<Self>) {
        if self.session != next {
            let workspace_changed = self.session.workspace != next.workspace;
            let commands_changed = self.session.commands != next.commands;

            self.session = next;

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

            self.report_height_if_changed(cx);

            cx.notify();
        }
    }

    fn set_input_completion_active(&self, active: bool, cx: &mut Context<Self>) {
        self.input.update(cx, |input, _| {
            input.set_completion_active(active);
        });
    }

    fn dismiss_completion(&mut self, cx: &mut Context<Self>) {
        self.mention_search_gen = self.mention_search_gen.wrapping_add(1);

        self.set_input_completion_active(false, cx);

        if self.completion.take().is_some() {
            cx.notify();
        }
    }

    fn refresh_completion_trigger(&mut self, cx: &mut Context<Self>) {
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
                if self.session.commands.is_empty() {
                    self.dismiss_completion(cx);

                    return;
                }

                let matches: Vec<CompletionItem> =
                    filter_slash_commands(&self.session.commands, query, MAX_COMPLETION_ITEMS)
                        .into_iter()
                        .map(CompletionItem::Command)
                        .collect();

                let prev_selected = self
                    .completion
                    .as_ref()
                    .filter(|c| !c.trigger.is_mention())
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

    fn confirm_active_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.completion.as_ref().map(|c| c.selected_index) else {
            return;
        };

        self.confirm_completion_at(idx, window, cx);
    }

    fn confirm_completion_at(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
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
                self.input.update(cx, |input, cx| {
                    input.replace_byte_range(range, "", window, cx);
                });

                self.push_file_reference(file_ref, cx);
            }
            CompletionItem::Command(cmd) => {
                let replacement = format!("/{} ", cmd.name.trim_start_matches('/'));

                self.input.update(cx, |input, cx| {
                    input.replace_byte_range(range, &replacement, window, cx);
                });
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
            self.report_height_if_changed(cx);

            cx.notify();
        }
    }

    fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.attachments.len() {
            self.attachments.remove(index);
            self.report_height_if_changed(cx);

            cx.notify();
        }
    }

    fn open_attachment_picker(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(tr!(cx, "composer.attach")),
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

    fn handle_clipboard_media(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) {
        for entry in &item.entries {
            match entry {
                ClipboardEntry::Image(clipboard_img) => {
                    let media_type = sniff_image_media_type(&clipboard_img.bytes)
                        .unwrap_or_else(|| clipboard_img.format.mime_type());

                    self.attach_image_bytes(
                        clipboard_img.bytes.clone(),
                        media_type,
                        "clipboard-image",
                        cx,
                    );
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    self.attach_paths(paths.0.to_vec(), cx);
                }
                ClipboardEntry::String(_) => {}
            }
        }
    }

    fn attach_image_bytes(
        &mut self,
        bytes: Vec<u8>,
        media_type: &str,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        if self.attachments.len() >= MAX_ATTACHMENTS_PER_MESSAGE {
            cx.emit(ComposerEvent::AttachmentError {
                title: tr!(
                    cx,
                    "composer.attachment_limit",
                    max = MAX_ATTACHMENTS_PER_MESSAGE
                ),
                detail: None,
            });

            return;
        }

        let normalized = normalize_image_media_type(media_type);

        let blob = match self.bridge.store_image_blob(&bytes, &normalized) {
            Ok(blob) => blob,
            Err(err) => {
                cx.emit(ComposerEvent::AttachmentError {
                    title: tr!(cx, "composer.attachment_error"),
                    detail: Some(SharedString::from(err.to_string())),
                });

                return;
            }
        };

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
            preview,
            label: SharedString::from(label.to_string()),
        });

        self.report_height_if_changed(cx);

        cx.notify();
    }

    fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }

        let workspace = self.session.workspace.clone();
        let bridge = self.bridge.clone();

        cx.spawn(async move |this, cx| {
            for path in paths {
                let probe_path = path.clone();

                let probe = cx
                    .background_executor()
                    .spawn(async move { inspect_dropped_path(&probe_path) })
                    .await;

                match probe {
                    DroppedPathOutcome::Image {
                        bytes,
                        media_type,
                        label,
                    } => {
                        let _ = this.update(cx, |this, cx| {
                            this.attach_image_bytes(bytes, media_type, &label, cx);
                        });
                    }
                    DroppedPathOutcome::TooLarge { label } => {
                        let _ = this.update(cx, |_this, cx| {
                            cx.emit(ComposerEvent::AttachmentError {
                                title: tr!(cx, "composer.attachment_error"),
                                detail: Some(SharedString::from(format!(
                                    "{label} exceeds the {} MB limit",
                                    MAX_IMAGE_BLOB_BYTES / (1024 * 1024)
                                ))),
                            });
                        });
                    }
                    DroppedPathOutcome::FileOrDir { is_dir } => {
                        let raw_path = path.to_string_lossy().to_string();

                        if let Some(ws) = workspace.clone() {
                            let weak_target = this.clone();

                            cx.update(|cx| {
                                bridge.resolve_workspace_file_ref(
                                    ws,
                                    raw_path,
                                    cx,
                                    move |resolved, async_cx| {
                                        if let Some(file_ref) = resolved {
                                            let _ = weak_target.update(async_cx, |this, cx| {
                                                this.push_file_reference(file_ref, cx);
                                            });
                                        }
                                    },
                                );
                            });
                        } else {
                            let fallback_ref = FileReference {
                                relative_path: path
                                    .file_name()
                                    .and_then(|name| name.to_str())
                                    .unwrap_or(&raw_path)
                                    .to_string(),
                                absolute_path: raw_path,
                                kind: if is_dir {
                                    FileReferenceKind::Directory
                                } else {
                                    FileReferenceKind::File
                                },
                            };

                            let _ = this.update(cx, |this, cx| {
                                this.push_file_reference(fallback_ref, cx);
                            });
                        }
                    }
                    DroppedPathOutcome::Error(err) => {
                        let _ = this.update(cx, |_this, cx| {
                            cx.emit(ComposerEvent::AttachmentError {
                                title: tr!(cx, "composer.attachment_error"),
                                detail: Some(SharedString::from(err)),
                            });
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
        let remove_att_tip = tr!(cx, "composer.remove_attachment");
        let remove_ref_tip = tr!(cx, "composer.remove_reference");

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
            let tip = remove_att_tip.clone();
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
                    .tooltip(tooltip_text(thumb_label))
                    .child(
                        img(Arc::clone(&attachment.preview))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    )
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
                            .tooltip(tooltip_text(tip))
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

            let tip = remove_ref_tip.clone();

            strip = strip.child(
                div()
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
                            .tooltip(tooltip_text(tip))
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
        match self.session.pending_questions.first() {
            Some(prompt) => {
                let needs_init = self
                    .question_draft
                    .as_ref()
                    .is_none_or(|draft| draft.request_id() != prompt.question_request_id);

                if needs_init {
                    self.question_draft = Some(QuestionDraftState::new(prompt, cx));
                }
            }
            None => {
                self.question_draft = None;
            }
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

    fn render_active_prompt_card(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if let Some(prompt) = self.session.pending_permissions.first() {
            let entity = cx.entity().clone();

            return Some(render_permission_card(
                prompt,
                self.session.pending_permissions.len(),
                Rc::new(move |request_id, decision, _window, cx| {
                    entity.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::RespondPermission {
                            request_id,
                            decision,
                        });
                    });
                }),
                cx,
            ));
        }

        if let Some(prompt) = self.session.pending_questions.first()
            && let Some(draft) = &self.question_draft
        {
            let entity_single = cx.entity().clone();
            let entity_multi = cx.entity().clone();
            let entity_bool = cx.entity().clone();
            let entity_resp = cx.entity().clone();

            let handlers = QuestionCardHandlers {
                on_select_single: Rc::new(move |field_id, option_id, _window, cx| {
                    entity_single.update(cx, |this, cx| {
                        if let Some(draft) = this.question_draft.as_mut() {
                            draft.select_single(&field_id, option_id);
                        }

                        cx.notify();
                    });
                }),
                on_toggle_multi: Rc::new(move |field_id, option_id, max_items, _window, cx| {
                    entity_multi.update(cx, |this, cx| {
                        if let Some(draft) = this.question_draft.as_mut() {
                            draft.toggle_multi(&field_id, &option_id, max_items);
                        }

                        cx.notify();
                    });
                }),
                on_set_boolean: Rc::new(move |field_id, val, _window, cx| {
                    entity_bool.update(cx, |this, cx| {
                        if let Some(draft) = this.question_draft.as_mut() {
                            draft.set_boolean(&field_id, val);
                        }

                        cx.notify();
                    });
                }),
                on_respond: Rc::new(move |request_id, decision, _window, cx| {
                    entity_resp.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::RespondQuestion {
                            request_id,
                            decision,
                        });
                    });
                }),
            };

            return Some(render_question_card(
                prompt,
                self.session.pending_questions.len(),
                draft,
                handlers,
                cx,
            ));
        }

        if let Some(prompt) = self.session.pending_url_elicitations.first() {
            let entity = cx.entity().clone();

            return Some(render_url_card(
                prompt,
                self.session.pending_url_elicitations.len(),
                Rc::new(move |request_id, decision, _window, cx| {
                    entity.update(cx, |_this, cx| {
                        cx.emit(ComposerEvent::RespondUrl {
                            request_id,
                            decision,
                        });
                    });
                }),
                cx,
            ));
        }

        None
    }

    pub fn submit_current(&mut self, window: &Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();

        if self.handle_submit_text(&text, cx) {
            self.clear_draft(window, cx);
        }
    }

    fn handle_submit_text(&mut self, raw: &str, cx: &mut Context<Self>) -> bool {
        let trimmed = raw.trim();

        if trimmed.is_empty() && self.attachments.is_empty() && self.references.is_empty() {
            return false;
        }

        let steer =
            self.is_running() && self.prefs.busy_submit_behavior == BusySubmitBehavior::Steer;

        let attachments: Vec<BlobRef> = self
            .attachments
            .iter()
            .map(|entry| entry.blob.clone())
            .collect();

        let references = self.references.clone();

        self.dismiss_completion(cx);

        cx.emit(ComposerEvent::SubmitPrompt {
            text: trimmed.to_string(),
            attachments,
            references,
            steer,
        });

        true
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

    fn set_dropdown_open(&mut self, target: ActiveDropdown, open: bool, cx: &mut Context<Self>) {
        if open {
            self.dropdown.open(target, cx);
        } else if self
            .dropdown
            .current()
            .is_some_and(|(active, _)| *active == target)
        {
            self.close_dropdown(cx);
        }
    }

    fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.dropdown,
            cx,
        );
    }

    fn render_queued_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.session.queued_prompts.is_empty() {
            return None;
        }

        let theme = cx.theme();
        let count = self.session.queued_prompts.len();
        let paused = self.session.queue_paused_reason.is_some();

        let mut header =
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_secondary)
                                .child(tr!(cx, "composer.queued_heading", count = count)),
                        )
                        .children(paused.then(|| {
                            Badge::new(tr!(cx, "composer.queue_paused")).tone(UiTone::Warn)
                        })),
                );

        if paused {
            header = header.child(
                Button::new("composer-resume-queue", tr!(cx, "composer.resume_queue"))
                    .size(UiSize::Sm)
                    .ghost()
                    .icon(IconName::Play)
                    .on_click(cx.listener(|_this, _event, _window, cx| {
                        cx.emit(ComposerEvent::ResumeQueue);
                    })),
            );
        }

        let hover_bg = theme.bg_control_hover;

        let mut list = div().flex().flex_col().gap(px(4.0)).w_full();

        for item in &self.session.queued_prompts {
            let remove_id = item.id.clone();

            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(8.0))
                    .bg(theme.bg_control)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.5))
                            .text_color(theme.fg_primary)
                            .child(item.text.clone()),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("queued-remove-{}", item.id)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(20.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_click(cx.listener(
                                move |_this, _event: &ClickEvent, _window, cx| {
                                    cx.emit(ComposerEvent::RemoveQueuedPrompt(remove_id.clone()));
                                },
                            ))
                            .child(Icon::new(IconName::X).size(px(12.0)).color(theme.fg_muted)),
                    ),
            );
        }

        Some(
            div()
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
                .child(list)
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
            let logo = ProviderLogo::resolve(Some(current.kind()), Some(&current.name));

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
                SelectOption::with_description(provider.name.clone(), provider.kind().as_str())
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
                .leading_icon(IconName::Bot)
                .priority(OVERLAY_PRIORITY_SELECT)
                .on_select(move |idx, _window, cx| {
                    if let Some(provider_id) = ids.get(*idx).cloned() {
                        this_select.update(cx, |_this, cx| {
                            cx.emit(ComposerEvent::SelectProvider(provider_id));
                        });
                    }
                })
                .on_open_change(move |next_open, _window, cx| {
                    this_open.update(cx, |this, cx| {
                        this.set_dropdown_open(ActiveDropdown::Provider, *next_open, cx);
                    });
                })
                .into_any_element(),
        )
    }

    fn render_config_select(
        &self,
        option: &ChatConfigOption,
        dropdown: ActiveDropdown,
        align: SelectAlign,
        leading_icon: Option<IconName>,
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
                if let Some(desc) = &entry.description {
                    SelectOption::with_description(entry.name.clone(), desc.clone())
                } else {
                    SelectOption::new(entry.name.clone())
                }
            })
            .collect();

        let values: Vec<String> = option.options.iter().map(|e| e.value.clone()).collect();
        let config_id = option.id.clone();
        let is_mode = dropdown == ActiveDropdown::Mode;
        let (mounted, open) = dropdown_state(&self.dropdown, dropdown);
        let this_select = cx.entity().clone();
        let this_open = cx.entity().clone();

        let mut select = Select::new(
            SharedString::from(format!("composer-cfg-{}", option.id)),
            select_options,
            current_idx,
            open,
        )
        .mounted(mounted)
        .compact(true)
        .open_upward(true)
        .align(align)
        .priority(OVERLAY_PRIORITY_SELECT)
        .on_select(move |idx, _window, cx| {
            if let Some(value) = values.get(*idx).cloned() {
                this_select.update(cx, |_this, cx| {
                    if is_mode {
                        cx.emit(ComposerEvent::SetMode(value));
                    } else {
                        cx.emit(ComposerEvent::SetConfigOption {
                            config_id: config_id.clone(),
                            value,
                        });
                    }
                });
            }
        })
        .on_open_change(move |next_open, _window, cx| {
            this_open.update(cx, |this, cx| {
                this.set_dropdown_open(dropdown, *next_open, cx);
            });
        });

        if let Some(icon) = leading_icon {
            select = select.leading_icon(icon);
        }

        Some(select.into_any_element())
    }
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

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

        let border_color = if is_focused {
            theme.border_strong
        } else {
            theme.border_subtle
        };

        let model_opt = find_config_option(&self.session.config_options, &["model"], &["model"]);

        let effort_opt = find_config_option(
            &self.session.config_options,
            &["thought_level", "reasoning_effort", "effort"],
            &["effort", "thought", "reasoning"],
        );

        let mode_opt = find_config_option(&self.session.config_options, &["mode"], &["mode"]);

        let attach_hover = theme.bg_control;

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
            .tooltip(tooltip_text(tr!(cx, "composer.attach")))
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

        if let Some(opt) = model_opt
            && let Some(pill) =
                self.render_config_select(opt, ActiveDropdown::Model, SelectAlign::Left, None, cx)
        {
            left_toolbar = left_toolbar.child(pill);
        }

        if let Some(opt) = effort_opt
            && let Some(pill) =
                self.render_config_select(opt, ActiveDropdown::Effort, SelectAlign::Left, None, cx)
        {
            left_toolbar = left_toolbar.child(pill);
        }

        let mut right_toolbar = div().flex().items_center().gap(px(8.0)).flex_shrink_0();

        if let Some(opt) = mode_opt
            && let Some(pill) = self.render_config_select(
                opt,
                ActiveDropdown::Mode,
                SelectAlign::Right,
                Some(IconName::Shield),
                cx,
            )
        {
            right_toolbar = right_toolbar.child(pill);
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
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.0))
                    .tooltip(tooltip_text(tip))
                    .child(ContextUsageRing::new(ratio).size(18.0)),
            );
        }

        let action_btn = if running && !has_content {
            let stop_hover = theme.bg_control_active;

            div()
                .id("composer-stop-btn")
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded_full()
                .bg(theme.bg_control_hover)
                .cursor_pointer()
                .hover(move |s| s.bg(stop_hover))
                .tooltip(tooltip_text(tr!(cx, "composer.stop")))
                .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                    cx.emit(ComposerEvent::CancelTurn);
                }))
                .child(
                    Icon::new(IconName::Square)
                        .size(px(12.0))
                        .color(theme.fg_primary),
                )
        } else {
            let accent_hover = theme.accent_hover;

            let tip = if running {
                tr!(cx, "composer.queue_send")
            } else {
                tr!(cx, "composer.send")
            };

            let mut send_btn = div()
                .id("composer-send-btn")
                .flex()
                .items_center()
                .justify_center()
                .size(px(32.0))
                .rounded_full()
                .bg(theme.accent)
                .tooltip(tooltip_text(tip))
                .child(
                    Icon::new(IconName::ArrowUp)
                        .size(px(15.0))
                        .color(theme.accent_fg),
                );

            if has_content {
                send_btn = send_btn
                    .cursor_pointer()
                    .hover(move |s| s.bg(accent_hover))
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

        let mut card = div()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(20.0))
            .border_1()
            .border_color(border_color)
            .bg(surface)
            .shadow(theme.shadow_card.clone())
            .drag_over::<ExternalPaths>(move |style, _paths, _window, _cx| {
                style.border_color(drop_border).bg(drop_bg)
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.attach_paths(paths.0.to_vec(), cx);
            }));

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

        if let Some(prompt_card) = self.render_active_prompt_card(cx) {
            column = column.child(prompt_card);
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

        if let Some(error_msg) = &self.session.last_error
            && !error_msg.trim().is_empty()
        {
            column = column.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .mb(px(8.0))
                    .px(px(12.0))
                    .py(px(7.0))
                    .rounded(px(10.0))
                    .bg(theme.danger_soft)
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .size(px(13.0))
                            .color(theme.danger),
                    )
                    .child(div().flex_1().min_w_0().child(error_msg.clone())),
            );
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
                        this.confirm_completion_at(idx, window, cx);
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

fn find_config_option<'a>(
    options: &'a [ChatConfigOption],
    categories: &[&str],
    id_keywords: &[&str],
) -> Option<&'a ChatConfigOption> {
    options
        .iter()
        .find(|opt| {
            opt.category
                .as_deref()
                .is_some_and(|cat| categories.iter().any(|c| cat.eq_ignore_ascii_case(c)))
        })
        .or_else(|| {
            options.iter().find(|opt| {
                let lower = opt.id.to_ascii_lowercase();

                id_keywords.iter().any(|kw| lower.contains(kw))
            })
        })
}

fn compute_composer_height(
    textarea_height: Pixels,
    session: &ComposerSessionState,
    plan_steps_height_px: f32,
    attachment_count: usize,
    reference_count: usize,
) -> Pixels {
    // 6px top padding + 2px card borders + 44px bottom toolbar (36px min-h + 8px bottom pad).
    let mut height = 52.0 + f32::from(textarea_height);

    if attachment_count > 0 {
        height += 62.0;
    } else if reference_count > 0 {
        height += 40.0;
    }

    height += estimate_prompt_stack_height(
        &session.pending_permissions,
        &session.pending_questions,
        &session.pending_url_elicitations,
        &session.plan,
        session.plan_docked,
        plan_steps_height_px,
    );

    if session
        .last_error
        .as_deref()
        .is_some_and(|msg| !msg.trim().is_empty())
    {
        height += 42.0;
    }

    if !session.queued_prompts.is_empty() {
        let rows = session.queued_prompts.len().min(6) as f32;

        height += 50.0 + rows * 32.0;
    }

    px(height.ceil())
}

enum DroppedPathOutcome {
    Image {
        bytes: Vec<u8>,
        media_type: &'static str,
        label: String,
    },
    TooLarge {
        label: String,
    },
    FileOrDir {
        is_dir: bool,
    },
    Error(String),
}

fn inspect_dropped_path(path: &Path) -> DroppedPathOutcome {
    let label = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file")
        .to_string();

    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => return DroppedPathOutcome::Error(err.to_string()),
    };

    if meta.is_dir() {
        return DroppedPathOutcome::FileOrDir { is_dir: true };
    }

    if !meta.is_file() {
        return DroppedPathOutcome::Error(format!("{label} is not a regular file"));
    }

    let mut header = [0u8; 16];

    let read_len = match File::open(path).and_then(|mut file| file.read(&mut header)) {
        Ok(n) => n,
        Err(err) => return DroppedPathOutcome::Error(err.to_string()),
    };

    let sniffed = sniff_image_media_type(&header[..read_len]);

    if let Some(media_type) = sniffed {
        if meta.len() as usize > MAX_IMAGE_BLOB_BYTES {
            return DroppedPathOutcome::TooLarge { label };
        }

        match fs::read(path) {
            Ok(bytes) => DroppedPathOutcome::Image {
                bytes,
                media_type,
                label,
            },
            Err(err) => DroppedPathOutcome::Error(err.to_string()),
        }
    } else {
        DroppedPathOutcome::FileOrDir { is_dir: false }
    }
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
