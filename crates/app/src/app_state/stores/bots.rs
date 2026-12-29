//! Isolated GPUI stores for Bot items and Bot automation schedules/runs.

use std::sync::Arc;

use gpui::{Context, WeakEntity};
use nmd_base::id::ChatId;
use nmd_protocol::bot::{BotAutomationsSnapshot, BotItemsSnapshot};

use crate::app_runtime::AppRuntime;
use crate::app_state::AppState;
use crate::app_state::stores::WatchSnapshotStore;

/// Standalone GPUI entity holding the latest `BotItemsSnapshot`.
///
/// Observing `BotItemsStore` ensures Bot item mutations never wake shell views or
/// unrelated Bot automation tabs.
#[derive(Default)]
pub struct BotItemsStore {
    pub(super) core: WatchSnapshotStore<Arc<BotItemsSnapshot>>,
}

impl BotItemsStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_snapshot(&mut self, next: Arc<BotItemsSnapshot>, cx: &mut Context<Self>) -> bool {
        self.core.apply(next, cx)
    }

    pub fn stop_watcher(&mut self, cx: &mut Context<Self>) {
        self.core.stop();
        self.apply_snapshot(Arc::new(BotItemsSnapshot::default()), cx);
    }

    pub fn start_watcher(&mut self, runtime: &AppRuntime, cx: &mut Context<Self>) {
        if let Some(svc) = runtime.bot_service() {
            self.apply_snapshot(svc.items_snapshot(), cx);
            self.core
                .subscribe(svc.subscribe_items(), cx, |store, next, cx| {
                    store.apply_snapshot(next, cx);
                });
        }
    }
}

/// Standalone GPUI entity holding the latest `BotAutomationsSnapshot`.
#[derive(Default)]
pub struct BotAutomationsStore {
    pub(super) core: WatchSnapshotStore<Arc<BotAutomationsSnapshot>>,
}

impl BotAutomationsStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_snapshot(
        &mut self,
        next: Arc<BotAutomationsSnapshot>,
        cx: &mut Context<Self>,
    ) -> Option<Vec<ChatId>> {
        if !self.core.apply(next, cx) {
            return None;
        }

        Some(
            self.core
                .slot
                .value
                .recent_runs
                .iter()
                .filter_map(|run| run.chat_id.clone())
                .collect(),
        )
    }

    pub fn stop_watcher(&mut self, cx: &mut Context<Self>) {
        self.core.stop();
        let _ = self.apply_snapshot(Arc::new(BotAutomationsSnapshot::default()), cx);
    }

    pub fn start_watcher(
        &mut self,
        runtime: &AppRuntime,
        app_state: WeakEntity<AppState>,
        cx: &mut Context<Self>,
    ) {
        if let Some(svc) = runtime.bot_service() {
            if let Some(ids) = self.apply_snapshot(svc.automations_snapshot(), cx)
                && !ids.is_empty()
            {
                let _ = app_state.update(cx, |store, cx| {
                    store.ensure_bot_run_chats_loaded(&ids, cx);
                });
            }

            self.core.subscribe_then(
                svc.subscribe_automations(),
                cx,
                |store, next, cx| store.apply_snapshot(next, cx),
                move |maybe_ids, cx| {
                    if let Some(ids) = maybe_ids
                        && !ids.is_empty()
                    {
                        let _ = app_state.update(cx, |store, cx| {
                            store.ensure_bot_run_chats_loaded(&ids, cx);
                        });
                    }
                },
            );
        }
    }
}
