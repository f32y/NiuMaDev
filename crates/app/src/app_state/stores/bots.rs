//! Isolated GPUI stores for Bot items and Bot automation schedules/runs.

use std::sync::Arc;

use gpui::{Context, Task, WeakEntity};
use nmd_base::id::ChatId;
use nmd_protocol::bot::{BotAutomationsSnapshot, BotItemsSnapshot};

use super::super::AppState;
use crate::app_runtime::AppRuntime;

/// Standalone GPUI entity holding the latest `BotItemsSnapshot`.
///
/// Observing `BotItemsStore` ensures Bot item mutations never wake shell views or
/// unrelated Bot automation tabs.
pub struct BotItemsStore {
    snapshot: Arc<BotItemsSnapshot>,
    revision: u64,
    window_visible: bool,
    dirty_while_hidden: bool,
    watch_task: Option<Task<()>>,
}

impl Default for BotItemsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BotItemsStore {
    pub fn new() -> Self {
        Self {
            snapshot: Arc::new(BotItemsSnapshot::default()),
            revision: 0,
            window_visible: true,
            dirty_while_hidden: false,
            watch_task: None,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn snapshot(&self) -> &Arc<BotItemsSnapshot> {
        &self.snapshot
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if visible && self.dirty_while_hidden {
            self.dirty_while_hidden = false;
            cx.notify();
        }
    }

    pub fn apply_snapshot(&mut self, next: Arc<BotItemsSnapshot>, cx: &mut Context<Self>) -> bool {
        if *self.snapshot == *next {
            return false;
        }

        self.snapshot = next;
        self.revision = self.revision.wrapping_add(1);

        if self.window_visible {
            self.dirty_while_hidden = false;
            cx.notify();
        } else {
            self.dirty_while_hidden = true;
        }

        true
    }

    pub fn start_watcher(&mut self, runtime: &AppRuntime, cx: &mut Context<Self>) {
        let initial = runtime.bot_items_snapshot();
        self.apply_snapshot(initial, cx);

        if let Some(mut rx) = runtime.subscribe_bot_items() {
            self.watch_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    if rx.changed().await.is_err() {
                        break;
                    }

                    let next = Arc::clone(&*rx.borrow_and_update());

                    let alive = this
                        .update(cx, |store, cx| {
                            store.apply_snapshot(next, cx);
                        })
                        .is_ok();

                    if !alive {
                        break;
                    }
                }
            }));
        }
    }
}

/// Standalone GPUI entity holding the latest `BotAutomationsSnapshot`.
pub struct BotAutomationsStore {
    snapshot: Arc<BotAutomationsSnapshot>,
    revision: u64,
    window_visible: bool,
    dirty_while_hidden: bool,
    watch_task: Option<Task<()>>,
}

impl Default for BotAutomationsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BotAutomationsStore {
    pub fn new() -> Self {
        Self {
            snapshot: Arc::new(BotAutomationsSnapshot::default()),
            revision: 0,
            window_visible: true,
            dirty_while_hidden: false,
            watch_task: None,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn snapshot(&self) -> &Arc<BotAutomationsSnapshot> {
        &self.snapshot
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        if visible && self.dirty_while_hidden {
            self.dirty_while_hidden = false;
            cx.notify();
        }
    }

    pub fn apply_snapshot(
        &mut self,
        next: Arc<BotAutomationsSnapshot>,
        cx: &mut Context<Self>,
    ) -> Option<Vec<ChatId>> {
        if *self.snapshot == *next {
            return None;
        }

        let run_chat_ids: Vec<ChatId> = next
            .recent_runs
            .iter()
            .filter_map(|run| run.chat_id.clone())
            .collect();

        self.snapshot = next;
        self.revision = self.revision.wrapping_add(1);

        if self.window_visible {
            self.dirty_while_hidden = false;
            cx.notify();
        } else {
            self.dirty_while_hidden = true;
        }

        Some(run_chat_ids)
    }

    pub fn start_watcher(
        &mut self,
        runtime: &AppRuntime,
        app_state: WeakEntity<AppState>,
        cx: &mut Context<Self>,
    ) {
        let initial = runtime.bot_automations_snapshot();

        if let Some(run_chat_ids) = self.apply_snapshot(initial, cx)
            && !run_chat_ids.is_empty()
        {
            let _ = app_state.update(cx, |store, cx| {
                store.ensure_bot_run_chats_loaded(&run_chat_ids, cx);
            });
        }

        if let Some(mut rx) = runtime.subscribe_bot_automations() {
            self.watch_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    if rx.changed().await.is_err() {
                        break;
                    }

                    let next = Arc::clone(&*rx.borrow_and_update());

                    let run_chat_ids = this
                        .update(cx, |store, cx| store.apply_snapshot(next, cx))
                        .ok();

                    let Some(maybe_ids) = run_chat_ids else {
                        break;
                    };

                    if let Some(ids) = maybe_ids
                        && !ids.is_empty()
                    {
                        let _ = app_state.update(cx, |store, cx| {
                            store.ensure_bot_run_chats_loaded(&ids, cx);
                        });
                    }
                }
            }));
        }
    }
}
