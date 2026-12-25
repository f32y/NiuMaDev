//! Shared composer draft persistence, attachment/reference state, and prompt-history
//! navigation controller reused by `ComposerView` and `SideChatPane`.

use std::time::Duration;

use gpui::{App, Context, Entity, Focusable, Task, Window};
use nmd_base::id::ChatId;
use nmd_chat_core::ComposerDraftState;
use nmd_chat_ui::{InputHistoryNavigator, MAX_PROMPT_HISTORY_ENTRIES, append_quote_block};
use nmd_protocol::chat::StoredComposerDraft;
use nmd_ui::{TextAreaSnapshot, TextAreaView};

use crate::app_runtime::AppRuntime;
use crate::app_state::AppState;

const DRAFT_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Default)]
pub(crate) struct ChatDraftController {
    pub(crate) state: ComposerDraftState,
    pub(crate) history: InputHistoryNavigator<TextAreaSnapshot>,
    dirty: bool,
    suppress_persist: bool,
    save_task: Option<Task<()>>,
    history_load_gen: u64,
}

impl ChatDraftController {
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub(crate) fn clear_dirty(&mut self) {
        self.dirty = false;
    }

    pub(crate) fn set_suppress_persist(&mut self, suppressed: bool) -> bool {
        let prev = self.suppress_persist;
        self.suppress_persist = suppressed;
        prev
    }

    pub(crate) fn cancel_pending_save(&mut self) {
        self.save_task = None;
    }

    pub(crate) fn discard_pending_save(&mut self) {
        self.save_task = None;
        self.dirty = false;
    }

    pub(crate) fn set_input_silently(
        &mut self,
        input: &Entity<TextAreaView>,
        text: &str,
        window: Option<&Window>,
        cx: &mut App,
    ) {
        let prev = self.set_suppress_persist(true);
        input.update(cx, |input, cx| {
            input.set_text_and_emit(text, window, cx);
        });
        self.set_suppress_persist(prev);
    }

    pub(crate) fn clear_input_silently(
        &mut self,
        input: &Entity<TextAreaView>,
        window: &Window,
        cx: &mut App,
    ) {
        let prev = self.set_suppress_persist(true);
        input.update(cx, |input, cx| {
            input.clear(window, cx);
        });
        self.set_suppress_persist(prev);
    }

    pub(crate) fn capture_stored(
        &self,
        input: &Entity<TextAreaView>,
        cx: &App,
    ) -> StoredComposerDraft {
        self.state
            .to_stored_draft(input.read(cx).text().to_string())
    }

    pub(crate) fn schedule_persist<V: 'static>(
        &mut self,
        chat_id: &ChatId,
        input: &Entity<TextAreaView>,
        store: &Entity<AppState>,
        controller: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        if self.suppress_persist {
            return;
        }

        self.dirty = true;

        if input.read(cx).text().is_empty() && self.state.is_empty() {
            self.flush_now(Some(chat_id), input, store, cx);
            return;
        }

        let chat_id = chat_id.clone();
        let input = input.clone();
        let store = store.clone();

        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAFT_SAVE_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                let ctrl = controller(this);
                ctrl.save_task = None;
                ctrl.flush_now(Some(&chat_id), &input, &store, cx);
            });
        }));
    }

    pub(crate) fn persist_now(
        &mut self,
        chat_id: Option<&ChatId>,
        input: &Entity<TextAreaView>,
        store: &Entity<AppState>,
        cx: &mut App,
    ) {
        if self.suppress_persist || chat_id.is_none() {
            return;
        }

        self.dirty = true;
        self.flush_now(chat_id, input, store, cx);
    }

    pub(crate) fn flush_now(
        &mut self,
        chat_id: Option<&ChatId>,
        input: &Entity<TextAreaView>,
        store: &Entity<AppState>,
        cx: &mut App,
    ) {
        self.save_task = None;

        if !self.dirty {
            return;
        }

        self.dirty = false;

        let Some(chat_id) = chat_id else {
            return;
        };

        let stored = self.capture_stored(input, cx);
        store.update(cx, |store, _| {
            store.save_chat_draft(chat_id, stored);
        });
    }

    pub(crate) fn clear_persisted(
        &mut self,
        chat_id: Option<&ChatId>,
        store: &Entity<AppState>,
        cx: &mut App,
    ) {
        self.save_task = None;
        self.dirty = false;

        if let Some(chat_id) = chat_id {
            store.update(cx, |store, _| {
                store.clear_chat_draft(chat_id);
            });
        }
    }

    pub(crate) fn bump_history_load_gen(&mut self) -> u64 {
        self.history_load_gen = self.history_load_gen.wrapping_add(1);
        self.history_load_gen
    }

    pub(crate) fn load_history<V: 'static>(
        &mut self,
        chat_id: ChatId,
        bridge: &AppRuntime,
        controller: fn(&mut V) -> &mut Self,
        on_hydrated: impl FnOnce(&mut V, &mut Context<V>) + 'static,
        cx: &mut Context<V>,
    ) {
        let expected_gen = self.bump_history_load_gen();
        let load_fut = bridge.load_recent_user_prompts(&chat_id, MAX_PROMPT_HISTORY_ENTRIES, cx);

        cx.spawn(async move |this, cx| {
            let Ok(prompts) = load_fut.await else {
                return;
            };

            let _ = this.update(cx, |this, cx| {
                let ctrl = controller(this);
                if ctrl.history_load_gen != expected_gen {
                    return;
                }
                ctrl.history.hydrate_loaded_entries(prompts);
                on_hydrated(this, cx);
            });
        })
        .detach();
    }

    pub(crate) fn step_history_up(
        &mut self,
        chat_id: Option<&ChatId>,
        input: &Entity<TextAreaView>,
        store: &Entity<AppState>,
        window: Option<&Window>,
        cx: &mut App,
    ) -> bool {
        if !self.history.is_browsing() {
            // Persist pending debounced draft edits before entering history browse mode so
            // quitting while browsing never loses the unsent draft.
            self.flush_now(chat_id, input, store, cx);
        }

        self.history.step_up_text_area(input, window, cx)
    }

    pub(crate) fn step_history_down(
        &mut self,
        input: &Entity<TextAreaView>,
        window: Option<&Window>,
        cx: &mut App,
    ) -> bool {
        self.history.step_down_text_area(input, window, cx)
    }
}

/// Inserts a formatted Markdown blockquote into `input` and optionally focuses it.
pub(crate) fn insert_quote_into_input(
    input: &Entity<TextAreaView>,
    raw_text: &str,
    window: Option<&mut Window>,
    cx: &mut App,
) -> bool {
    let current = input.read(cx).text().to_string();

    let Some(next) = append_quote_block(&current, raw_text) else {
        return false;
    };

    input.update(cx, |input, cx| {
        input.set_text_and_emit(next, window.as_deref(), cx);
    });

    if let Some(window) = window {
        window.focus(&input.focus_handle(cx), cx);
    }

    true
}
