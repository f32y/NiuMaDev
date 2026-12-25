//! Isolated GPUI store for provider CLI probe statuses, model discovery notices, and refresh spinners.

use std::collections::{BTreeMap, HashSet};

use gpui::Context;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::ProviderStatusSnapshot;

use super::super::ProviderModelNotice;

/// Standalone GPUI entity holding volatile provider health and model-discovery status.
///
/// Observing `ProviderHealthStore` isolates CLI probes, model discovery spinners, and
/// warning banners from `AppState` and unrelated shell views.
pub struct ProviderHealthStore {
    statuses: BTreeMap<ProviderId, ProviderStatusSnapshot>,
    last_checked_ms: Option<u64>,
    status_revision: u64,
    model_notices: BTreeMap<ProviderId, ProviderModelNotice>,
    notices_revision: u64,
    refreshing_models: HashSet<ProviderId>,
    refreshing_revision: u64,
    window_visible: bool,
    dirty_while_hidden: bool,
}

impl Default for ProviderHealthStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderHealthStore {
    pub fn new() -> Self {
        Self {
            statuses: BTreeMap::new(),
            last_checked_ms: None,
            status_revision: 0,
            model_notices: BTreeMap::new(),
            notices_revision: 0,
            refreshing_models: HashSet::new(),
            refreshing_revision: 0,
            window_visible: true,
            dirty_while_hidden: false,
        }
    }

    pub fn status(&self, provider_id: &ProviderId) -> Option<&ProviderStatusSnapshot> {
        self.statuses.get(provider_id)
    }

    pub fn last_checked_ms(&self) -> Option<u64> {
        self.last_checked_ms
    }

    pub fn status_revision(&self) -> u64 {
        self.status_revision
    }

    pub fn model_notice(&self, provider_id: &ProviderId) -> Option<&ProviderModelNotice> {
        self.model_notices.get(provider_id)
    }

    pub fn notices_revision(&self) -> u64 {
        self.notices_revision
    }

    pub fn is_models_refreshing(&self, provider_id: &ProviderId) -> bool {
        self.refreshing_models.contains(provider_id)
    }

    pub fn refreshing_revision(&self) -> u64 {
        self.refreshing_revision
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

    fn emit_change(&mut self, cx: &mut Context<Self>) {
        if self.window_visible {
            self.dirty_while_hidden = false;
            cx.notify();
        } else {
            self.dirty_while_hidden = true;
        }
    }

    fn apply_status_inner(&mut self, snapshot: ProviderStatusSnapshot) -> bool {
        let next_checked = Some(self.last_checked_ms.map_or(snapshot.checked_at_ms, |prev| {
            prev.max(snapshot.checked_at_ms)
        }));
        let checked_changed = self.last_checked_ms != next_checked;
        self.last_checked_ms = next_checked;
        let status_changed = self.statuses.get(&snapshot.provider_id) != Some(&snapshot);

        if status_changed {
            self.statuses.insert(snapshot.provider_id.clone(), snapshot);
        }

        status_changed || checked_changed
    }

    pub fn apply_status(
        &mut self,
        snapshot: ProviderStatusSnapshot,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.apply_status_inner(snapshot) {
            return false;
        }

        self.status_revision = self.status_revision.wrapping_add(1);
        self.emit_change(cx);
        true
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

        if !changed {
            return false;
        }

        self.status_revision = self.status_revision.wrapping_add(1);
        self.emit_change(cx);

        true
    }

    pub fn set_models_refreshing(
        &mut self,
        provider_id: ProviderId,
        refreshing: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let changed = if refreshing {
            self.refreshing_models.insert(provider_id)
        } else {
            self.refreshing_models.remove(&provider_id)
        };

        if !changed {
            return false;
        }

        self.refreshing_revision = self.refreshing_revision.wrapping_add(1);
        self.emit_change(cx);

        true
    }

    fn apply_notice_inner(
        &mut self,
        provider_id: &ProviderId,
        notice: Option<ProviderModelNotice>,
    ) -> bool {
        let normalized = notice.and_then(|entry| match entry {
            ProviderModelNotice::FallbackWarning(msg) => {
                let trimmed = msg.trim();
                (!trimmed.is_empty())
                    .then(|| ProviderModelNotice::FallbackWarning(trimmed.to_string()))
            }
            ProviderModelNotice::FetchError(msg) => {
                let trimmed = msg.trim();
                (!trimmed.is_empty()).then(|| ProviderModelNotice::FetchError(trimmed.to_string()))
            }
        });

        match normalized {
            Some(next) => {
                if self.model_notices.get(provider_id) == Some(&next) {
                    false
                } else {
                    self.model_notices.insert(provider_id.clone(), next);
                    true
                }
            }
            None => self.model_notices.remove(provider_id).is_some(),
        }
    }

    pub fn set_model_notice(
        &mut self,
        provider_id: ProviderId,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.apply_notice_inner(&provider_id, notice) {
            return false;
        }

        self.notices_revision = self.notices_revision.wrapping_add(1);
        self.emit_change(cx);
        true
    }

    pub fn complete_models_refresh(
        &mut self,
        provider_id: &ProviderId,
        notice: Option<ProviderModelNotice>,
        cx: &mut Context<Self>,
    ) -> bool {
        let refreshing_changed = self.refreshing_models.remove(provider_id);
        let notice_changed = self.apply_notice_inner(provider_id, notice);

        if refreshing_changed {
            self.refreshing_revision = self.refreshing_revision.wrapping_add(1);
        }
        if notice_changed {
            self.notices_revision = self.notices_revision.wrapping_add(1);
        }

        if refreshing_changed || notice_changed {
            self.emit_change(cx);
            true
        } else {
            false
        }
    }

    pub fn remove_provider(&mut self, provider_id: &ProviderId, cx: &mut Context<Self>) {
        let status_removed = self.statuses.remove(provider_id).is_some();
        let notice_removed = self.model_notices.remove(provider_id).is_some();
        let refreshing_removed = self.refreshing_models.remove(provider_id);

        if status_removed {
            self.status_revision = self.status_revision.wrapping_add(1);
        }
        if notice_removed {
            self.notices_revision = self.notices_revision.wrapping_add(1);
        }
        if refreshing_removed {
            self.refreshing_revision = self.refreshing_revision.wrapping_add(1);
        }

        if status_removed || notice_removed || refreshing_removed {
            self.emit_change(cx);
        }
    }

    pub fn clear_notice(&mut self, provider_id: &ProviderId, cx: &mut Context<Self>) {
        if self.model_notices.remove(provider_id).is_some() {
            self.notices_revision = self.notices_revision.wrapping_add(1);
            self.emit_change(cx);
        }
    }
}
