//! Isolated GPUI store for provider CLI probe statuses, model discovery notices, and refresh spinners.

use std::collections::{BTreeMap, HashMap, HashSet};

use gpui::Context;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::ProviderStatusSnapshot;

use crate::app_state::ProviderModelNotice;
use crate::app_state::stores::{SnapshotSlot, VisibilityNotifier};

fn normalize_notice(notice: Option<ProviderModelNotice>) -> Option<ProviderModelNotice> {
    let trim = |msg: String| {
        let trimmed = msg.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };

    notice.and_then(|entry| match entry {
        ProviderModelNotice::FallbackWarning(msg) => {
            trim(msg).map(ProviderModelNotice::FallbackWarning)
        }
        ProviderModelNotice::FetchError(msg) => trim(msg).map(ProviderModelNotice::FetchError),
    })
}

/// Standalone GPUI entity holding volatile provider health and model-discovery status.
///
/// Observing `ProviderHealthStore` isolates CLI probes, model discovery spinners, and
/// warning banners from `AppState` and unrelated shell views.
#[derive(Default)]
pub struct ProviderHealthStore {
    statuses: SnapshotSlot<BTreeMap<ProviderId, ProviderStatusSnapshot>>,
    last_checked_ms: Option<u64>,
    model_notices: SnapshotSlot<BTreeMap<ProviderId, ProviderModelNotice>>,
    refreshing_models: SnapshotSlot<HashSet<ProviderId>>,
    model_refresh_epochs: HashMap<ProviderId, u64>,
    notifier: VisibilityNotifier,
}

impl ProviderHealthStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn status(&self, provider_id: &ProviderId) -> Option<&ProviderStatusSnapshot> {
        self.statuses.value.get(provider_id)
    }

    pub fn last_checked_ms(&self) -> Option<u64> {
        self.last_checked_ms
    }

    pub fn status_revision(&self) -> u64 {
        self.statuses.revision
    }

    pub fn model_notice(&self, provider_id: &ProviderId) -> Option<&ProviderModelNotice> {
        self.model_notices.value.get(provider_id)
    }

    pub fn notices_revision(&self) -> u64 {
        self.model_notices.revision
    }

    pub fn is_models_refreshing(&self, provider_id: &ProviderId) -> bool {
        self.refreshing_models.value.contains(provider_id)
    }

    pub fn refreshing_revision(&self) -> u64 {
        self.refreshing_models.revision
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.notifier.set_visible(visible, cx);
    }

    fn notify_if(&mut self, changed: bool, cx: &mut Context<Self>) -> bool {
        if changed {
            self.notifier.notify(cx);
        }
        changed
    }

    fn apply_status_inner(&mut self, snapshot: ProviderStatusSnapshot) -> bool {
        let next_checked = Some(self.last_checked_ms.map_or(snapshot.checked_at_ms, |prev| {
            prev.max(snapshot.checked_at_ms)
        }));
        let checked_changed = self.last_checked_ms != next_checked;
        self.last_checked_ms = next_checked;
        let status_changed = self.statuses.value.get(&snapshot.provider_id) != Some(&snapshot);

        if status_changed {
            self.statuses
                .value
                .insert(snapshot.provider_id.clone(), snapshot);
        }

        status_changed || checked_changed
    }

    pub fn apply_status(
        &mut self,
        snapshot: ProviderStatusSnapshot,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.apply_status_inner(snapshot);

        if changed {
            self.statuses.bump();
        }

        self.notify_if(changed, cx)
    }

    pub fn apply_statuses(
        &mut self,
        snapshots: Vec<ProviderStatusSnapshot>,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut changed = false;

        for snapshot in snapshots {
            changed |= self.apply_status_inner(snapshot);
        }

        if changed {
            self.statuses.bump();
        }

        self.notify_if(changed, cx)
    }

    /// Marks `provider_id` as refreshing models, optionally clearing its notice, and returns a
    /// per-provider epoch used to drop stale async discovery callbacks.
    pub fn begin_models_refresh(
        &mut self,
        provider_id: ProviderId,
        clear_notice: bool,
        cx: &mut Context<Self>,
    ) -> u64 {
        let entry = self
            .model_refresh_epochs
            .entry(provider_id.clone())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        let epoch = *entry;

        let notice_changed = clear_notice && self.apply_notice_slot(&provider_id, None);
        let refreshing_changed = self.refreshing_models.mutate(|set| set.insert(provider_id));
        self.notify_if(refreshing_changed || notice_changed, cx);

        epoch
    }

    pub fn is_models_refresh_current(&self, provider_id: &ProviderId, epoch: u64) -> bool {
        self.model_refresh_epochs.get(provider_id).copied() == Some(epoch)
    }

    pub fn set_models_refreshing(
        &mut self,
        provider_id: ProviderId,
        refreshing: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.refreshing_models.mutate(|set| {
            if refreshing {
                set.insert(provider_id)
            } else {
                set.remove(&provider_id)
            }
        });

        self.notify_if(changed, cx)
    }

    fn apply_notice_slot(
        &mut self,
        provider_id: &ProviderId,
        notice: Option<ProviderModelNotice>,
    ) -> bool {
        let normalized = normalize_notice(notice);

        self.model_notices.mutate(|map| match normalized {
            Some(next) if map.get(provider_id) == Some(&next) => false,
            Some(next) => {
                map.insert(provider_id.clone(), next);
                true
            }
            None => map.remove(provider_id).is_some(),
        })
    }

    #[cfg(test)]
    pub fn set_model_notice(
        &mut self,
        provider_id: ProviderId,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = self.apply_notice_slot(&provider_id, notice);
        self.notify_if(changed, cx)
    }

    pub fn complete_models_refresh(
        &mut self,
        provider_id: &ProviderId,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) -> bool {
        let refreshing_changed = self.refreshing_models.mutate(|set| set.remove(provider_id));
        let notice_changed = self.apply_notice_slot(provider_id, notice);
        self.notify_if(refreshing_changed || notice_changed, cx)
    }

    pub fn remove_provider(&mut self, provider_id: &ProviderId, cx: &mut Context<Self>) {
        self.model_refresh_epochs.remove(provider_id);
        let status_removed = self.statuses.mutate(|m| m.remove(provider_id).is_some());
        let notice_removed = self
            .model_notices
            .mutate(|m| m.remove(provider_id).is_some());
        let refreshing_removed = self.refreshing_models.mutate(|s| s.remove(provider_id));
        self.notify_if(status_removed || notice_removed || refreshing_removed, cx);
    }

    pub fn clear_notice(&mut self, provider_id: &ProviderId, cx: &mut Context<Self>) {
        let removed = self
            .model_notices
            .mutate(|m| m.remove(provider_id).is_some());
        self.notify_if(removed, cx);
    }
}
