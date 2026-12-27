//! Per-chat Up/Down prompt history controller for `ComposerView`.

use gpui::{Context, Window};
use nmd_base::id::ChatId;
use nmd_chat_core::push_prompt_history_entry;
use nmd_chat_ui::MAX_PROMPT_HISTORY_ENTRIES;

use crate::views::composer_view::ComposerView;

impl ComposerView {
    pub(super) fn sync_history_navigation_capture(&self, cx: &mut Context<Self>) {
        self.draft.history.sync_text_area_capture(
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
        if let Some(stashed_input) = self.draft.history.cancel_browsing() {
            self.input.update(cx, |input, cx| {
                input.restore_snapshot(stashed_input, window, cx)
            });
            self.sync_input_flags(cx);
        }

        self.sync_history_navigation_capture(cx);
    }

    pub(super) fn step_history(&mut self, up: bool, window: &Window, cx: &mut Context<Self>) {
        if self.editing_queued_id.is_some() {
            return;
        }

        let moved = if up {
            let chat_id = self.session.chat_id.clone();
            self.draft
                .step_history_up(chat_id.as_ref(), &self.input, &self.store, Some(window), cx)
        } else {
            self.draft.step_history_down(&self.input, Some(window), cx)
        };

        if moved {
            self.dismiss_completion(cx);
            let prev = (self.last_input_has_text, self.last_input_is_client_command);
            self.sync_input_flags(cx);
            self.report_height_if_changed(cx);
            self.sync_history_navigation_capture(cx);

            if prev != (self.last_input_has_text, self.last_input_is_client_command) {
                cx.notify();
            }
        } else {
            self.sync_history_navigation_capture(cx);
        }
    }

    pub fn record_submitted_prompt(
        &mut self,
        chat_id: Option<&ChatId>,
        raw_text: &str,
        cx: &mut Context<Self>,
    ) {
        if chat_id.is_none() || chat_id == self.session.chat_id.as_ref() {
            self.draft.history.record_submitted(raw_text);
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
        let entries = self.draft.history.take_entries();

        if let Some(prev_id) = previous_chat_id {
            if self.store.read(cx).has_open_chat(prev_id) && !entries.is_empty() {
                self.history_by_chat.insert(prev_id.clone(), entries);
            } else {
                self.history_by_chat.remove(prev_id);
            }
        }

        self.load_history_for_chat(next_chat_id.cloned(), true, cx);
    }

    pub(crate) fn reload_active_chat_history(&mut self, cx: &mut Context<Self>) {
        let chat_id = self.session.chat_id.clone();
        if let Some(ref id) = chat_id {
            self.history_by_chat.remove(id);
        }
        let _ = self.draft.history.take_entries();
        self.load_history_for_chat(chat_id, false, cx);
    }

    fn load_history_for_chat(
        &mut self,
        chat_id: Option<ChatId>,
        use_cache: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(chat_id) = chat_id else {
            self.draft.bump_history_load_gen();
            self.draft.history.reset_with_entries(Vec::new());
            self.sync_history_navigation_capture(cx);
            return;
        };

        let initial = if use_cache {
            self.history_by_chat.remove(&chat_id).unwrap_or_default()
        } else {
            Vec::new()
        };

        self.draft.history.reset_with_entries(initial);
        self.sync_history_navigation_capture(cx);

        let target_chat_id = chat_id.clone();
        let bridge = self.bridge.clone();

        self.draft.load_history(
            chat_id,
            &bridge,
            |this| &mut this.draft,
            move |this, cx| {
                if this.session.chat_id.as_ref() == Some(&target_chat_id) {
                    this.sync_history_navigation_capture(cx);
                }
            },
            cx,
        );
    }
}
