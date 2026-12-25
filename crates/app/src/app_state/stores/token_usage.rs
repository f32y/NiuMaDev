//! Isolated GPUI store for local token usage analytics snapshots and refresh watchers.

use std::time::Duration;

use gpui::{Context, Task};
use nmd_chat::usage::RefreshTokenUsageOptions;
use nmd_protocol::token_usage::{TokenUsageSnapshot, TokenUsageStatus};

use super::{VisibilityNotifier, spawn_periodic_refresh, spawn_watch_loop};
use crate::app_runtime::AppRuntime;

/// Standalone GPUI entity holding the latest ccusage token analytics snapshot.
///
/// Observing `TokenUsageStore` instead of `AppState` isolates background token scans
/// to `SidebarTokenUsageButton` and `TokenStatsSettingsPanel`.
pub struct TokenUsageStore {
    runtime: AppRuntime,
    snapshot: TokenUsageSnapshot,
    revision: u64,
    in_flight_sessions: Option<bool>,
    notifier: VisibilityNotifier,
    window_active: bool,
    watch_task: Option<Task<()>>,
    periodic_task: Option<Task<()>>,
}

impl TokenUsageStore {
    pub fn new(runtime: AppRuntime) -> Self {
        Self {
            runtime,
            snapshot: TokenUsageSnapshot::default(),
            revision: 0,
            in_flight_sessions: None,
            notifier: VisibilityNotifier::new(),
            window_active: true,
            watch_task: None,
            periodic_task: None,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn snapshot(&self) -> &TokenUsageSnapshot {
        &self.snapshot
    }

    pub fn is_refreshing(&self) -> bool {
        self.snapshot.status == TokenUsageStatus::Fetching
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.notifier.set_visible(visible, cx);
    }

    pub fn set_window_active(&mut self, active: bool) {
        self.window_active = active;
    }

    fn emit_change(&mut self, cx: &mut Context<Self>) {
        self.notifier.notify(cx);
    }

    pub fn apply_snapshot_silent(&mut self, incoming: TokenUsageSnapshot) -> bool {
        if self.snapshot == incoming {
            return false;
        }

        self.snapshot = incoming;
        true
    }

    pub fn apply_snapshot(&mut self, incoming: TokenUsageSnapshot, cx: &mut Context<Self>) -> bool {
        if !self.apply_snapshot_silent(incoming) {
            return false;
        }

        self.revision = self.revision.wrapping_add(1);
        self.emit_change(cx);
        true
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

        self.runtime
            .refresh_token_usage(options, cx, move |result, async_cx| {
                let _ = store_weak.update(async_cx, |store, cx| {
                    store.in_flight_sessions = None;

                    if let Ok(snapshot) = result {
                        store.apply_snapshot(snapshot, cx);
                    }
                });
            });
    }

    pub fn start_watchers(&mut self, cx: &mut Context<Self>) {
        let initial = self.runtime.get_token_usage();

        if self.apply_snapshot_silent(initial) {
            self.revision = self.revision.wrapping_add(1);
            self.emit_change(cx);
        }

        let rx = self.runtime.subscribe_token_usage();
        self.watch_task = Some(spawn_watch_loop(rx, cx, |store, next, cx| {
            store.apply_snapshot(next, cx);
        }));

        if self.runtime.data_dir().is_none() {
            return;
        }

        self.periodic_task = Some(spawn_periodic_refresh(
            Duration::from_secs(2),
            Duration::from_secs(15 * 60),
            cx,
            |this, is_initial, cx| {
                this.update(cx, |store, cx| {
                    if is_initial || (store.notifier.is_visible() && store.window_active) {
                        store.refresh(RefreshTokenUsageOptions::default(), cx);
                    }
                })
                .is_ok()
            },
        ));
    }
}
