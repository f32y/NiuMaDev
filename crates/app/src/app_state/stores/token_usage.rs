//! Isolated GPUI store for local token usage analytics snapshots and refresh watchers.

use gpui::{Context, Task};
use nmd_chat::usage::RefreshTokenUsageOptions;
use nmd_protocol::token_usage::{TokenUsageSnapshot, TokenUsageStatus};

use crate::app_runtime::AppRuntime;
use crate::app_state::stores::{WatchSnapshotStore, spawn_periodic_poll};

/// Standalone GPUI entity holding the latest ccusage token analytics snapshot.
///
/// Observing `TokenUsageStore` instead of `AppState` isolates background token scans
/// to `SidebarTokenUsageButton` and `TokenStatsSettingsPanel`.
pub struct TokenUsageStore {
    runtime: AppRuntime,
    pub(super) core: WatchSnapshotStore<TokenUsageSnapshot>,
    in_flight_sessions: Option<bool>,
    window_active: bool,
    periodic_task: Option<Task<()>>,
}

impl TokenUsageStore {
    pub fn new(runtime: AppRuntime) -> Self {
        Self {
            runtime,
            core: WatchSnapshotStore::new(TokenUsageSnapshot::default()),
            in_flight_sessions: None,
            window_active: true,
            periodic_task: None,
        }
    }

    pub fn is_refreshing(&self) -> bool {
        self.core.slot.value.status == TokenUsageStatus::Fetching
    }

    pub fn set_window_active(&mut self, active: bool) {
        self.window_active = active;
    }

    pub fn apply_snapshot(&mut self, incoming: TokenUsageSnapshot, cx: &mut Context<Self>) -> bool {
        self.core.apply(incoming, cx)
    }

    pub fn refresh(&mut self, options: RefreshTokenUsageOptions, cx: &mut Context<Self>) {
        let wants_sessions = options.include_sessions;

        if let Some(in_flight_sessions) = self.in_flight_sessions
            && !options.force
            && (!wants_sessions || in_flight_sessions)
        {
            return;
        }

        // Let TokenUsageService publish Fetching over its watch channel when real work begins
        // so in-memory TTL or backoff hits trigger zero observer wakeups.
        self.in_flight_sessions = Some(wants_sessions);
        let store_weak = cx.weak_entity();

        let cached = self.runtime.chat_runtime_ref().get_token_usage();

        self.runtime.bridge_ready_runtime(
            cx,
            "Token usage refresh failed",
            move || Ok(cached),
            move |rt| async move { rt.refresh_token_usage(options).await },
            move |result, async_cx| {
                let _ = store_weak.update(async_cx, |store, cx| {
                    store.in_flight_sessions = None;

                    if let Ok(snapshot) = result {
                        store.apply_snapshot(snapshot, cx);
                    }
                });
            },
        );
    }

    pub fn start_watchers(&mut self, cx: &mut Context<Self>) {
        let (initial, rx) = {
            let rt = self.runtime.chat_runtime_ref();
            (rt.get_token_usage(), rt.subscribe_token_usage())
        };

        self.apply_snapshot(initial, cx);
        self.core.subscribe(rx, cx, |store, next, cx| {
            store.apply_snapshot(next, cx);
        });

        self.periodic_task = spawn_periodic_poll(&self.runtime, cx, |this, is_initial, cx| {
            this.update(cx, |store, cx| {
                if is_initial || (store.core.notifier.is_visible() && store.window_active) {
                    store.refresh(RefreshTokenUsageOptions::default(), cx);
                }
            })
            .is_ok()
        });
    }
}
