//! Isolated GPUI store for subscription provider quota snapshots and polling watchers.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use gpui::{Context, Task, WeakEntity};
use nmd_base::id::ProviderId;
use nmd_chat::quota::is_subscription_quota_provider;
use nmd_protocol::quota::{ProviderQuotaSnapshot, ProviderQuotaStatus, QuotaDisplayMode};
use nmd_storage::provider::ProviderConfig;

use super::super::AppState;
use crate::app_runtime::AppRuntime;

/// Standalone GPUI entity tracking provider subscription quota snapshots and display mode.
///
/// Observing `QuotaStore` instead of `AppState` keeps quota polling and countdown redraws
/// isolated to `SidebarQuotaButton` and `UsageSettingsPanel`.
pub struct QuotaStore {
    runtime: AppRuntime,
    quotas: BTreeMap<ProviderId, ProviderQuotaSnapshot>,
    display_mode: QuotaDisplayMode,
    revision: u64,
    providers_revision: u64,
    in_flight_all: bool,
    in_flight_providers: HashSet<ProviderId>,
    window_visible: bool,
    window_active: bool,
    dirty_while_hidden: bool,
    watch_task: Option<Task<()>>,
    periodic_task: Option<Task<()>>,
}

impl QuotaStore {
    pub fn new(runtime: AppRuntime, display_mode: QuotaDisplayMode) -> Self {
        Self {
            runtime,
            quotas: BTreeMap::new(),
            display_mode,
            revision: 0,
            providers_revision: 0,
            in_flight_all: false,
            in_flight_providers: HashSet::new(),
            window_visible: true,
            window_active: true,
            dirty_while_hidden: false,
            watch_task: None,
            periodic_task: None,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn providers_revision(&self) -> u64 {
        self.providers_revision
    }

    pub fn quotas(&self) -> &BTreeMap<ProviderId, ProviderQuotaSnapshot> {
        &self.quotas
    }

    pub fn display_mode(&self) -> QuotaDisplayMode {
        self.display_mode
    }

    pub fn is_refreshing_all(&self, providers: &[ProviderConfig]) -> bool {
        providers.iter().any(|provider| {
            provider.enabled
                && is_subscription_quota_provider(provider)
                && self
                    .quotas
                    .get(&provider.id)
                    .is_some_and(|snap| snap.status == ProviderQuotaStatus::Fetching)
        })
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

    pub fn set_window_active(&mut self, active: bool) {
        self.window_active = active;
    }

    fn emit_change(&mut self, cx: &mut Context<Self>) {
        if self.window_visible {
            self.dirty_while_hidden = false;
            cx.notify();
        } else {
            self.dirty_while_hidden = true;
        }
    }

    pub fn apply_quotas_silent(&mut self, quotas: Vec<ProviderQuotaSnapshot>) -> bool {
        let next: BTreeMap<ProviderId, ProviderQuotaSnapshot> = quotas
            .into_iter()
            .map(|snap| (snap.provider_id.clone(), snap))
            .collect();

        if self.quotas == next {
            return false;
        }

        self.quotas = next;

        true
    }

    pub fn apply_quotas(
        &mut self,
        quotas: Vec<ProviderQuotaSnapshot>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.apply_quotas_silent(quotas) {
            return false;
        }

        self.revision = self.revision.wrapping_add(1);
        self.emit_change(cx);
        true
    }

    pub fn set_display_mode(&mut self, mode: QuotaDisplayMode, cx: &mut Context<Self>) -> bool {
        if self.display_mode == mode {
            return false;
        }

        self.display_mode = mode;
        self.revision = self.revision.wrapping_add(1);
        self.emit_change(cx);

        true
    }

    /// Synchronizes quota state after provider config changes (delete, reset, or save).
    pub fn on_providers_changed(
        &mut self,
        clear_provider: Option<&ProviderId>,
        bump_providers_revision: bool,
        cx: &mut Context<Self>,
    ) {
        let mut removed = false;

        if let Some(provider_id) = clear_provider {
            removed |= self.quotas.remove(provider_id).is_some();
            self.in_flight_providers.remove(provider_id);
        }

        if removed {
            self.revision = self.revision.wrapping_add(1);
        }

        if bump_providers_revision {
            self.providers_revision = self.providers_revision.wrapping_add(1);
        }

        if removed || bump_providers_revision {
            self.emit_change(cx);
        }
    }

    pub fn refresh(
        &mut self,
        provider_id: Option<ProviderId>,
        force: bool,
        providers: &[ProviderConfig],
        cx: &mut Context<Self>,
    ) {
        if let Some(ref pid) = provider_id {
            if providers
                .iter()
                .find(|entry| &entry.id == pid)
                .is_some_and(|p| !p.enabled || !is_subscription_quota_provider(p))
            {
                return;
            }
            if !self.in_flight_providers.insert(pid.clone()) {
                return;
            }
        } else {
            if !providers.is_empty()
                && !providers
                    .iter()
                    .any(|p| p.enabled && is_subscription_quota_provider(p))
            {
                return;
            }
            if self.in_flight_all {
                return;
            }

            self.in_flight_all = true;
        }

        // Let ProviderQuotaService publish Fetching over its watch channel when real work begins
        // so in-memory TTL or backoff hits trigger zero observer wakeups.
        let store_weak = cx.weak_entity();
        let target_for_done = provider_id.clone();

        self.runtime
            .refresh_provider_quota(provider_id, force, cx, move |result, async_cx| {
                let _ = store_weak.update(async_cx, |store, cx| {
                    if let Some(pid) = target_for_done {
                        store.in_flight_providers.remove(&pid);
                    } else {
                        store.in_flight_all = false;
                    }

                    if let Ok(quotas) = result {
                        store.apply_quotas(quotas, cx);
                    }
                });
            });
    }

    pub fn start_watchers(&mut self, app_state: WeakEntity<AppState>, cx: &mut Context<Self>) {
        let initial = self.runtime.get_provider_quotas();

        if !initial.is_empty() && self.apply_quotas_silent(initial) {
            self.revision = self.revision.wrapping_add(1);
            self.emit_change(cx);
        }

        let mut rx = self.runtime.subscribe_provider_quotas();

        self.watch_task = Some(cx.spawn(async move |this, cx| {
            loop {
                if rx.changed().await.is_err() {
                    break;
                }

                let next = rx.borrow_and_update().clone();

                let alive = this
                    .update(cx, |store, cx| {
                        store.apply_quotas(next, cx);
                    })
                    .is_ok();

                if !alive {
                    break;
                }
            }
        }));

        if self.runtime.data_dir().is_none() {
            return;
        }

        self.periodic_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;

            let alive = app_state
                .update(cx, |store, cx| {
                    store.refresh_provider_quotas(None, false, cx);
                })
                .is_ok();

            if !alive {
                return;
            }

            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(15 * 60))
                    .await;

                let should_poll = this
                    .read_with(cx, |store, _| store.window_visible && store.window_active)
                    .unwrap_or(false);

                if !should_poll {
                    continue;
                }

                let alive = app_state
                    .update(cx, |store, cx| {
                        store.refresh_provider_quotas(None, false, cx);
                    })
                    .is_ok();

                if !alive {
                    break;
                }
            }
        }));
    }
}
