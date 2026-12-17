//! Per-chat Up/Down prompt history controller for `ComposerView`.

use gpui::{Context, Window};
use nmd_base::id::ChatId;
use nmd_chat_core::push_prompt_history_entry;
use nmd_chat_ui::MAX_PROMPT_HISTORY_ENTRIES;

use super::ComposerView;

impl ComposerView {
    pub(super) fn sync_history_navigation_capture(&self, cx: &mut Context<Self>) {
        self.prompt_history.sync_text_area_capture(
            &self.input,
            self.editing_queued_id.is_none(),
            cx,
        );
    }

    pub(super) fn restore_history_stashed_draft(
        &mut self,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) {
        if let Some(stashed_input) = self.prompt_history.cancel_browsing() {
            self.input.update(cx, |input, cx| {
                input.restore_snapshot(stashed_input, window, cx);
            });

            self.sync_input_flags(cx);
        }

        self.sync_history_navigation_capture(cx);
    }

    pub(super) fn navigate_history_up(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.editing_queued_id.is_some() {
            return;
        }

        if !self.prompt_history.is_browsing() {
            // Persist any pending debounced draft edits before entering history browse mode so
            // quitting while browsing never loses the real unsent draft.
            self.flush_pending_draft(cx);
        }

        if self
            .prompt_history
            .step_up_text_area(&self.input, Some(window), cx)
        {
            self.dismiss_completion(cx);
            self.finish_history_input_update(cx);
        } else {
            self.sync_history_navigation_capture(cx);
        }
    }

    pub(super) fn navigate_history_down(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.editing_queued_id.is_some() {
            return;
        }

        if self
            .prompt_history
            .step_down_text_area(&self.input, Some(window), cx)
        {
            self.dismiss_completion(cx);
            self.finish_history_input_update(cx);
        } else {
            self.sync_history_navigation_capture(cx);
        }
    }

    fn finish_history_input_update(&mut self, cx: &mut Context<Self>) {
        let prev_has_text = self.last_input_has_text;
        let prev_is_client_command = self.last_input_is_client_command;

        self.sync_input_flags(cx);
        self.report_height_if_changed(cx);
        self.sync_history_navigation_capture(cx);

        if self.last_input_has_text != prev_has_text
            || self.last_input_is_client_command != prev_is_client_command
        {
            cx.notify();
        }
    }

    pub fn record_submitted_prompt(
        &mut self,
        chat_id: Option<&ChatId>,
        raw_text: &str,
        cx: &mut Context<Self>,
    ) {
        if chat_id.is_none() || chat_id == self.session.chat_id.as_ref() {
            self.prompt_history.record_submitted(raw_text);
            self.sync_history_navigation_capture(cx);

            return;
        }

        if let Some(target_id) = chat_id
            && let Some(cached) = self.history_by_chat.get_mut(target_id)
        {
            push_prompt_history_entry(cached, raw_text, MAX_PROMPT_HISTORY_ENTRIES);
        }
    }

    pub(super) fn switch_chat_history(
        &mut self,
        previous_chat_id: Option<&ChatId>,
        next_chat_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(prev_id) = previous_chat_id {
            if self.store.read(cx).has_open_chat(prev_id) {
                let entries = self.prompt_history.take_entries();

                if entries.is_empty() {
                    self.history_by_chat.remove(prev_id);
                } else {
                    self.history_by_chat.insert(prev_id.clone(), entries);
                }
            } else {
                let _ = self.prompt_history.take_entries();

                self.history_by_chat.remove(prev_id);
            }
        } else {
            let _ = self.prompt_history.take_entries();
        }

        self.load_history_for_chat(next_chat_id.cloned(), true, cx);
    }

    pub(crate) fn reload_active_chat_history(&mut self, cx: &mut Context<Self>) {
        let chat_id = self.session.chat_id.clone();

        if let Some(ref id) = chat_id {
            self.history_by_chat.remove(id);
        }

        let _ = self.prompt_history.take_entries();

        self.load_history_for_chat(chat_id, false, cx);
    }

    fn load_history_for_chat(
        &mut self,
        chat_id: Option<ChatId>,
        use_cache: bool,
        cx: &mut Context<Self>,
    ) {
        self.history_load_gen = self.history_load_gen.wrapping_add(1);

        let Some(chat_id) = chat_id else {
            self.prompt_history.reset_with_entries(Vec::new());
            self.sync_history_navigation_capture(cx);

            return;
        };

        if let Some(live_prompts) = self
            .bridge
            .recent_user_prompts_if_active(&chat_id, MAX_PROMPT_HISTORY_ENTRIES)
        {
            self.history_by_chat.remove(&chat_id);
            self.prompt_history.reset_with_entries(live_prompts);
            self.sync_history_navigation_capture(cx);

            return;
        }

        if use_cache && let Some(cached) = self.history_by_chat.remove(&chat_id) {
            self.prompt_history.reset_with_entries(cached);
        } else {
            self.prompt_history.reset_with_entries(Vec::new());
        }

        self.sync_history_navigation_capture(cx);

        let expected_gen = self.history_load_gen;
        let target_chat_id = chat_id.clone();
        let bridge = self.bridge.clone();

        cx.spawn(async move |this, cx| {
            let loaded = bridge
                .load_recent_user_prompts(&chat_id, MAX_PROMPT_HISTORY_ENTRIES)
                .await;

            let Ok(prompts) = loaded else {
                return;
            };

            let _ = this.update(cx, |this, cx| {
                if this.history_load_gen != expected_gen
                    || this.session.chat_id.as_ref() != Some(&target_chat_id)
                {
                    return;
                }

                this.prompt_history.hydrate_loaded_entries(prompts);
                this.sync_history_navigation_capture(cx);
            });
        })
        .detach();
    }
}
