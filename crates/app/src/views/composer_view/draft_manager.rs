//! Composer draft persistence, per-chat draft switching, queued-prompt editing, and quote/reference insertion.

use std::collections::HashSet;
use std::mem;
#[cfg(test)]
use std::path::PathBuf;

use gpui::{App, Context, Window};
use nmd_base::id::ChatId;
use nmd_chat_ui::parse_client_command;
#[cfg(test)]
use nmd_chat_ui::{ATTACHMENT_PREVIEW_MAX_EDGE_PX, decode_image_preview_bytes};
use nmd_protocol::chat::{BlobRef, FileReference, RewoundPromptDraft, StoredComposerDraft};
#[cfg(test)]
use nmd_storage::blob_store::{MAX_ATTACHMENTS_PER_MESSAGE, normalize_image_media_type};

use crate::views::chat_draft::insert_quote_into_input;
use crate::views::composer_view::{
    AttachmentPreview, ComposerEvent, ComposerView, SavedComposerDraft,
};

impl ComposerView {
    pub fn load_rewound_draft(
        &mut self,
        draft: &RewoundPromptDraft,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(item_id) = self.editing_queued_id.take() {
            if let Some(stashed) = self.stashed_draft.take() {
                self.drop_unreferenced_preview_images(stashed.previews.into_values(), cx);
            }
            self.emit_queued_prompt_editing(self.session.chat_id.clone(), item_id, false, cx);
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

    pub(super) fn load_draft_content(
        &mut self,
        text: &str,
        attachments: &[BlobRef],
        references: &[FileReference],
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        self.bump_draft_generation();
        self.draft.set_input_silently(&self.input, text, window, cx);
        self.draft.state.clear();
        let retired_previews = mem::take(&mut self.attachment_previews);
        self.draft.state.references = references.to_vec();

        for blob_ref in attachments {
            self.draft.state.attachments.push(blob_ref.clone());
            self.attachment_previews
                .insert(blob_ref.blob_id.clone(), AttachmentPreview::placeholder());
        }

        self.drop_unreferenced_preview_images(retired_previews.into_values(), cx);
        self.load_missing_attachment_previews(cx);
        self.sync_input_flags(cx);
        self.refresh_completion_trigger(cx);
        self.report_height_if_changed(cx);
        cx.notify();
    }

    pub(super) fn capture_draft(&self, cx: &App) -> SavedComposerDraft {
        SavedComposerDraft {
            input: self.input.read(cx).snapshot(),
            state: self.draft.state.clone(),
            previews: self.attachment_previews.clone(),
        }
    }

    pub(super) fn sync_input_flags(&mut self, cx: &App) {
        let text = self.input.read(cx).text();
        self.last_input_has_text = !text.trim().is_empty();
        self.last_input_is_client_command =
            parse_client_command(text, self.client_command_capabilities()).is_some();
    }

    pub(super) fn schedule_draft_persist(&mut self, cx: &mut Context<Self>) {
        if self.editing_queued_id.is_none()
            && let Some(chat_id) = self.session.chat_id.clone()
        {
            self.draft.schedule_persist(
                &chat_id,
                &self.input,
                &self.store,
                |this| &mut this.draft,
                cx,
            );
        }
    }

    pub(super) fn persist_active_draft_now(&mut self, cx: &mut Context<Self>) {
        if self.editing_queued_id.is_none() {
            let chat_id = self.session.chat_id.clone();
            self.draft
                .persist_now(chat_id.as_ref(), &self.input, &self.store, cx);
        }
    }

    /// Immediately persists any pending debounced edits for the active chat to `AppState` and SQLite.
    pub(crate) fn flush_pending_draft(&mut self, cx: &mut App) {
        if self.editing_queued_id.is_some() {
            self.draft.cancel_pending_save();
            return;
        }

        let chat_id = self.session.chat_id.clone();
        self.draft
            .flush_now(chat_id.as_ref(), &self.input, &self.store, cx);
    }

    pub(super) fn restore_persisted_draft(
        &mut self,
        draft: &StoredComposerDraft,
        cx: &mut Context<Self>,
    ) {
        let prev = self.draft.set_suppress_persist(true);
        self.draft.clear_dirty();
        self.load_draft_content(&draft.text, &draft.attachments, &draft.references, None, cx);
        self.draft.set_suppress_persist(prev);
    }

    pub(super) fn apply_draft(
        &mut self,
        draft: SavedComposerDraft,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        self.bump_draft_generation();
        self.completion.suppress_next_refresh = false;
        self.input
            .update(cx, |i, cx| i.restore_snapshot(draft.input, window, cx));
        self.draft.state = draft.state;
        let retired_previews = mem::replace(&mut self.attachment_previews, draft.previews);
        self.drop_unreferenced_preview_images(retired_previews.into_values(), cx);
        self.load_missing_attachment_previews(cx);
        self.sync_input_flags(cx);
    }

    pub(super) fn restore_stashed_draft(
        &mut self,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        let draft = self.stashed_draft.take().unwrap_or_default();
        self.apply_draft(draft, window, cx);
        self.dismiss_completion(cx);
        self.refresh_completion_trigger(cx);
        self.report_height_if_changed(cx);
        cx.notify();
    }

    pub(super) fn handle_chat_switch(
        &mut self,
        previous_chat_id: Option<&ChatId>,
        next_chat_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) {
        self.draft.cancel_pending_save();
        self.queued_panel
            .update(cx, |p, cx| p.reset_for_chat_switch(cx));

        if let Some(item_id) = self.editing_queued_id.take() {
            let restored = self.stashed_draft.take().unwrap_or_default();
            self.apply_draft(restored, None, cx);
            self.emit_queued_prompt_editing(previous_chat_id.cloned(), item_id, false, cx);
        } else {
            self.restore_history_stashed_draft(None, cx);
        }

        if let Some(prev_id) = previous_chat_id {
            if self.store.read(cx).has_open_chat(prev_id) {
                let outgoing = self.capture_draft(cx);
                let stored = self.draft.capture_stored(&self.input, cx);

                let replaced = if outgoing.is_empty() {
                    self.drafts_by_chat.remove(prev_id)
                } else {
                    self.drafts_by_chat.insert(prev_id.clone(), outgoing)
                };

                if let Some(old_draft) = replaced {
                    self.drop_unreferenced_preview_images(old_draft.previews.into_values(), cx);
                }

                if self.draft.is_dirty() {
                    self.store
                        .update(cx, |s, _| s.save_chat_draft(prev_id, stored));
                }
            } else if let Some(old_draft) = self.drafts_by_chat.remove(prev_id) {
                self.drop_unreferenced_preview_images(old_draft.previews.into_values(), cx);
            }
        }

        self.draft.clear_dirty();

        if let Some(incoming) = next_chat_id.and_then(|id| self.drafts_by_chat.remove(id)) {
            self.apply_draft(incoming, None, cx);
        } else if let Some(persisted) =
            next_chat_id.and_then(|id| self.store.read(cx).draft_for_chat(id).cloned())
        {
            self.restore_persisted_draft(&persisted, cx);
        } else {
            self.apply_draft(SavedComposerDraft::default(), None, cx);
        }

        self.switch_chat_history(previous_chat_id, next_chat_id, cx);
        self.dismiss_completion(cx);
        self.close_dropdown(None, cx);
    }

    pub(super) fn begin_edit_queued_prompt(
        &mut self,
        item_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self
            .session
            .queued_prompts
            .iter()
            .find(|e| e.id == item_id)
            .cloned()
        else {
            return;
        };
        if self.editing_queued_id.as_deref() == Some(item_id.as_str()) {
            self.focus_input(window, cx);
            return;
        }

        if self.editing_queued_id.is_none() {
            self.restore_history_stashed_draft(Some(window), cx);
            self.flush_pending_draft(cx);
            if let Some(prev) = self.stashed_draft.replace(self.capture_draft(cx)) {
                self.drop_unreferenced_preview_images(prev.previews.into_values(), cx);
            }
        }

        let prev_id = self.editing_queued_id.replace(item_id.clone());
        self.sync_history_navigation_capture(cx);
        self.sync_queued_panel(cx);
        self.sync_input_flags(cx);
        self.emit_queued_prompt_editing(self.session.chat_id.clone(), item_id, true, cx);

        if let Some(prev_id) = prev_id {
            self.emit_queued_prompt_editing(self.session.chat_id.clone(), prev_id, false, cx);
        }

        let refs = item.references.unwrap_or_default();
        self.load_draft_content(&item.text, &item.attachments, &refs, Some(window), cx);
        self.focus_input(window, cx);
    }

    fn finish_edit_queued_prompt(&mut self, window: Option<&Window>, cx: &mut Context<Self>) {
        self.editing_queued_id = None;
        self.sync_history_navigation_capture(cx);
        self.sync_queued_panel(cx);
        self.sync_input_flags(cx);
        self.restore_stashed_draft(window, cx);
    }

    pub(super) fn cancel_edit_queued_prompt(
        &mut self,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(item_id) = self.editing_queued_id.take() {
            self.finish_edit_queued_prompt(window, cx);
            self.emit_queued_prompt_editing(self.session.chat_id.clone(), item_id, false, cx);
        }
    }

    pub(super) fn save_edit_queued_prompt(
        &mut self,
        raw: &str,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(item_id) = self.editing_queued_id.clone() else {
            return false;
        };

        let trimmed = raw.trim();

        if !self.draft.state.has_payload(trimmed) {
            return false;
        }

        let (attachments, references) = (
            self.draft.state.attachments.clone(),
            self.draft.state.references.clone(),
        );
        self.finish_edit_queued_prompt(window, cx);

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
        self.completion.suppress_next_refresh = false;

        if self.draft.history.on_user_edit() {
            self.sync_history_navigation_capture(cx);
        }

        self.input.update(cx, |i, cx| i.set_text(text, window, cx));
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
        self.draft.state.attachments.len()
    }

    #[cfg(test)]
    pub(crate) fn references(&self) -> &[FileReference] {
        &self.draft.state.references
    }

    #[cfg(test)]
    pub(crate) fn completion_item_count(&self) -> usize {
        self.completion.popup.as_ref().map_or(0, |c| c.items.len())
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
        if self.draft.state.attachments.len() + self.pending_image_slots
            >= MAX_ATTACHMENTS_PER_MESSAGE
        {
            self.emit_attachment_limit(cx);
            return;
        }

        let normalized = normalize_image_media_type(media_type);

        match self.bridge.store_image_blob(&bytes, &normalized) {
            Ok(blob) => {
                let preview = decode_image_preview_bytes(
                    &bytes,
                    Some(&normalized),
                    ATTACHMENT_PREVIEW_MAX_EDGE_PX,
                    &cx.svg_renderer(),
                )
                .ok();
                self.push_stored_image_attachment(blob, preview, "test-image.png".to_string(), cx);
            }
            Err(err) => self.emit_attachment_error(err.to_string(), cx),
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

    pub fn clear_draft(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.bump_draft_generation();
        self.draft.discard_pending_save();
        self.completion.suppress_next_refresh = false;
        self.draft.history.on_user_edit();
        self.draft.clear_input_silently(&self.input, window, cx);
        self.sync_history_navigation_capture(cx);

        self.draft.state.clear();
        let retired_previews = mem::take(&mut self.attachment_previews);
        self.drop_unreferenced_preview_images(retired_previews.into_values(), cx);
        self.last_input_has_text = false;
        self.last_input_is_client_command = false;

        if self.editing_queued_id.is_none() {
            let chat_id = self.session.chat_id.clone();
            self.draft
                .clear_persisted(chat_id.as_ref(), &self.store, cx);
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
        if !insert_quote_into_input(&self.input, raw_text, window, cx) {
            return false;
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
        } else {
            let sep = if current.ends_with("\n\n") {
                ""
            } else if current.ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };

            format!("{current}{sep}{trimmed}")
        };

        self.input
            .update(cx, |i, cx| i.set_text_and_emit(next, window.as_deref(), cx));

        if let Some(window) = window {
            self.focus_input(window, cx);
        }

        self.report_height_if_changed(cx);
        cx.notify();

        true
    }

    pub fn has_draft_content(&self, cx: &App) -> bool {
        !self.input.read(cx).text().trim().is_empty() || !self.draft.state.is_empty()
    }

    pub fn clear_file_references(&mut self, cx: &mut Context<Self>) {
        if !self.draft.state.references.is_empty() {
            self.draft.state.references.clear();
            self.finish_media_mutation(true, cx);
        }
    }

    /// Adds a workspace `@` file reference chip, returning `false` if already present.
    pub fn add_file_reference(
        &mut self,
        file_ref: FileReference,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        let added = self.draft.state.add_reference(file_ref);

        if let Some(window) = window {
            self.focus_input(window, cx);
        }
        if added {
            self.finish_media_mutation(false, cx);
        }

        added
    }

    pub fn saved_draft_count(&self) -> usize {
        self.drafts_by_chat.len()
    }

    pub fn cached_history_count(&self) -> usize {
        self.history_by_chat.len()
    }

    pub fn retain_drafts(&mut self, open_chat_ids: &HashSet<ChatId>, cx: &mut App) {
        let mut retired = Vec::new();

        self.drafts_by_chat.retain(|id, saved| {
            if open_chat_ids.contains(id) {
                true
            } else {
                retired.extend(mem::take(&mut saved.previews).into_values());
                false
            }
        });

        self.drop_unreferenced_preview_images(retired, cx);

        self.history_by_chat
            .retain(|id, _| open_chat_ids.contains(id));
    }
}
