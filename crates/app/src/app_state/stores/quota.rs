//! Isolated GPUI store for subscription provider quota snapshots and polling watchers.

use std::collections::{BTreeMap, HashSet};

use gpui::{Context, Task};
use nmd_base::id::ProviderId;
use nmd_chat::quota::is_subscription_quota_provider_in_registry;
use nmd_protocol::quota::{ProviderQuotaSnapshot, ProviderQuotaStatus, QuotaDisplayMode};
use nmd_storage::provider::ProviderConfig;
use nmd_ui::AsyncWeakEntity;

use crate::app_runtime::AppRuntime;
use crate::app_state::AppState;
use crate::app_state::stores::{WatchSnapshotStore, spawn_periodic_poll};

/// Standalone GPUI entity tracking provider subscription quota snapshots and display mode.
///
/// Observing `QuotaStore` instead of `AppState` keeps quota polling and countdown redraws
/// isolated to `SidebarQuotaButton` and `UsageSettingsPanel`.
pub struct QuotaStore {
    runtime: AppRuntime,
    pub(super) core: WatchSnapshotStore<BTreeMap<ProviderId, ProviderQuotaSnapshot>>,
    display_mode: QuotaDisplayMode,
    providers_revision: u64,
    in_flight_all: bool,
    in_flight_providers: HashSet<ProviderId>,
    window_active: bool,
    periodic_task: Option<Task<()>>,
}

impl QuotaStore {
    pub fn new(runtime: AppRuntime, display_mode: QuotaDisplayMode) -> Self {
        Self {
            runtime,
            core: WatchSnapshotStore::new(BTreeMap::new()),
            display_mode,
            providers_revision: 0,
            in_flight_all: false,
            in_flight_providers: HashSet::new(),
            window_active: true,
            periodic_task: None,
        }
    }

    pub fn providers_revision(&self) -> u64 {
        self.providers_revision
    }

    pub fn display_mode(&self) -> QuotaDisplayMode {
        self.display_mode
    }

    pub fn is_refreshing_all(&self, providers: &[ProviderConfig]) -> bool {
        let quotas = &self.core.slot.value;

        providers.iter().any(|provider| {
            provider.enabled
                && is_subscription_quota_provider_in_registry(self.runtime.harnesses(), provider)
                && quotas
                    .get(&provider.id)
                    .is_some_and(|snap| snap.status == ProviderQuotaStatus::Fetching)
        })
    }

    pub fn set_window_active(&mut self, active: bool) {
        self.window_active = active;
    }

    fn quotas_map(
        quotas: Vec<ProviderQuotaSnapshot>,
    ) -> BTreeMap<ProviderId, ProviderQuotaSnapshot> {
        quotas
            .into_iter()
            .map(|snap| (snap.provider_id.clone(), snap))
            .collect()
    }

    pub fn apply_quotas(
        &mut self,
        quotas: Vec<ProviderQuotaSnapshot>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.core.apply(Self::quotas_map(quotas), cx)
    }

    pub fn set_display_mode(&mut self, mode: QuotaDisplayMode, cx: &mut Context<Self>) -> bool {
        if self.display_mode == mode {
            return false;
        }

        self.display_mode = mode;
        self.core.bump_and_notify(cx);

        true
    }

    /// Synchronizes quota state after provider config changes (delete, reset, or save).
    pub fn on_providers_changed(
        &mut self,
        clear_provider: Option<&ProviderId>,
        bump_providers_revision: bool,
        cx: &mut Context<Self>,
    ) {
        let removed = clear_provider.is_some_and(|provider_id| {
            self.in_flight_providers.remove(provider_id);
            self.core.slot.value.remove(provider_id).is_some()
        });

        if bump_providers_revision {
            self.providers_revision = self.providers_revision.wrapping_add(1);
        }

        if removed {
            self.core.bump_and_notify(cx);
        } else if bump_providers_revision {
            self.core.notifier.notify(cx);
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
                .is_some_and(|p| {
                    !p.enabled
                        || !is_subscription_quota_provider_in_registry(self.runtime.harnesses(), p)
                })
                || !self.in_flight_providers.insert(pid.clone())
            {
                return;
            }
        } else {
            if (!providers.is_empty()
                && !providers.iter().any(|p| {
                    p.enabled
                        && is_subscription_quota_provider_in_registry(self.runtime.harnesses(), p)
                }))
                || self.in_flight_all
            {
                return;
            }

            self.in_flight_all = true;
        }

        // Let ProviderQuotaService publish Fetching over its watch channel when real work begins
        // so in-memory TTL or backoff hits trigger zero observer wakeups.
        let store_weak = cx.weak_entity();
        let target_for_done = provider_id.clone();

        let cached = self.runtime.chat_runtime_ref().get_provider_quotas();

        self.runtime.bridge_ready_runtime(
            cx,
            "Quota refresh failed",
            move || Ok(cached),
            move |rt| async move { rt.refresh_provider_quota(provider_id, force).await },
            move |result, async_cx| {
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
            },
        );
    }

    pub fn start_watchers(&mut self, app_state: AsyncWeakEntity<AppState>, cx: &mut Context<Self>) {
        let (initial, rx) = {
            let rt = self.runtime.chat_runtime_ref();
            (rt.get_provider_quotas(), rt.subscribe_provider_quotas())
        };

        if !initial.is_empty() {
            self.apply_quotas(initial, cx);
        }

        self.core.subscribe(rx, cx, |store, next, cx| {
            store.apply_quotas(next, cx);
        });

        self.periodic_task = spawn_periodic_poll(&self.runtime, cx, move |this, is_initial, cx| {
            if !is_initial {
                let should_poll = this
                    .read_with(cx, |store, _| {
                        store.core.notifier.is_visible() && store.window_active
                    })
                    .unwrap_or(false);

                if !should_poll {
                    return true;
                }
            }

            app_state
                .update(cx, |store, cx| {
                    store.refresh_provider_quotas(None, false, cx);
                })
                .is_ok()
        });
    }
}
