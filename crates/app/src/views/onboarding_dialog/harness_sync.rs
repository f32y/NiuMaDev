//! Background harness detection, batch provider persistence, and silent model pre-warming
//! for [`OnboardingDialog`].

use std::collections::{HashMap, HashSet};

use gpui::{App, Context};
use nmd_base::id::ProviderId;
use nmd_chat::provider_ops::{
    OnboardingDetectState, OnboardingHarnessCandidate, build_acp_preset_provider_config,
};
use nmd_protocol::provider::ProviderType;

use crate::views::onboarding_dialog::{OnboardingDialog, OnboardingMode, OnboardingStep};
use crate::views::view_helpers::refresh_provider_models_silently;

#[derive(Clone, Debug)]
pub(super) struct HarnessRowState {
    pub(super) key: String,
    pub(super) existing_provider_id: Option<ProviderId>,
    pub(super) acp_preset_id: Option<&'static str>,
    pub(super) name: String,
    pub(super) icon: String,
    pub(super) ty: ProviderType,
    pub(super) is_builtin: bool,
    pub(super) detect_state: OnboardingDetectState,
    pub(super) resolved_path: Option<String>,
    pub(super) version: Option<String>,
    pub(super) enabled: bool,
    pub(super) is_new_discovery: bool,
}

impl HarnessRowState {
    pub(super) fn from_candidate(
        candidate: OnboardingHarnessCandidate,
        mode: OnboardingMode,
    ) -> Self {
        let key = if let Some(id) = &candidate.existing_provider_id {
            format!("existing:{}", id.as_str())
        } else if let Some(preset_id) = candidate.acp_preset_id {
            format!("preset:{preset_id}")
        } else {
            format!("name:{}", candidate.name)
        };

        let is_new_discovery =
            mode == OnboardingMode::Rerun && candidate.existing_provider_id.is_none();

        let enabled = match mode {
            OnboardingMode::FirstLaunch => {
                candidate.detect_state == OnboardingDetectState::Installed
            }
            OnboardingMode::Rerun => {
                if candidate.existing_provider_id.is_some() {
                    candidate.currently_enabled.unwrap_or(false)
                } else {
                    candidate.detect_state == OnboardingDetectState::Installed
                }
            }
        };

        Self {
            key,
            existing_provider_id: candidate.existing_provider_id,
            acp_preset_id: candidate.acp_preset_id,
            name: candidate.name,
            icon: candidate.icon,
            ty: candidate.ty,
            is_builtin: candidate.is_builtin,
            detect_state: candidate.detect_state,
            resolved_path: candidate.resolved_path,
            version: candidate.version,
            enabled,
            is_new_discovery,
        }
    }

    pub(super) fn is_acp_preset(&self) -> bool {
        self.acp_preset_id.is_some()
    }
}

impl OnboardingDialog {
    pub(super) fn start_harness_scan(&mut self, preserve_toggles: bool, cx: &mut Context<Self>) {
        self.scan_generation = self.scan_generation.wrapping_add(1);
        let generation = self.scan_generation;
        self.scanning = true;
        cx.notify();
        let bridge = self.store.read(cx).runtime().clone();
        let dialog_weak = cx.entity().downgrade();

        bridge.detect_onboarding_harnesses(cx, move |candidates, async_cx| {
            let _ = dialog_weak.update(async_cx, |this, cx| {
                if this.scan_generation != generation {
                    return;
                }
                this.apply_scan_results(candidates, preserve_toggles, cx);
            });
        });
    }

    fn apply_scan_results(
        &mut self,
        candidates: Vec<OnboardingHarnessCandidate>,
        preserve_toggles: bool,
        cx: &mut Context<Self>,
    ) {
        let previous: HashMap<String, (bool, OnboardingDetectState, Option<ProviderId>)> =
            if preserve_toggles {
                self.rows
                    .iter()
                    .map(|row| {
                        (
                            row.key.clone(),
                            (
                                row.enabled,
                                row.detect_state.clone(),
                                row.existing_provider_id.clone(),
                            ),
                        )
                    })
                    .collect()
            } else {
                HashMap::new()
            };

        let mut next_rows = Vec::with_capacity(candidates.len());

        for candidate in candidates {
            let mut row = HarnessRowState::from_candidate(candidate, self.mode);

            if let Some((prev_enabled, prev_state, prev_id)) = previous.get(&row.key) {
                if row.existing_provider_id.is_none() {
                    row.existing_provider_id = prev_id.clone();
                }

                if *prev_state == OnboardingDetectState::NotFound
                    && row.detect_state == OnboardingDetectState::Installed
                {
                    row.enabled = true;
                } else {
                    row.enabled = *prev_enabled;
                }
            }

            next_rows.push(row);
        }

        self.rows = next_rows;
        self.scanning = false;
        self.ensure_valid_default_selection(cx);
        cx.notify();
    }

    fn ensure_valid_default_selection(&mut self, cx: &App) {
        if let Some(current_key) = &self.selected_default_key
            && self
                .rows
                .iter()
                .any(|row| &row.key == current_key && row.enabled)
        {
            return;
        }

        if self.mode == OnboardingMode::Rerun {
            let store_default = self.store.read(cx).default_provider_id().clone();

            if let Some(matched) = self.rows.iter().find(|row| {
                row.enabled && row.existing_provider_id.as_ref() == Some(&store_default)
            }) {
                self.selected_default_key = Some(matched.key.clone());
                return;
            }
        }

        self.selected_default_key = self
            .rows
            .iter()
            .find(|row| {
                row.enabled
                    && row.is_builtin
                    && row.detect_state == OnboardingDetectState::Installed
            })
            .or_else(|| {
                self.rows
                    .iter()
                    .find(|row| row.enabled && row.detect_state == OnboardingDetectState::Installed)
            })
            .or_else(|| self.rows.iter().find(|row| row.enabled))
            .map(|row| row.key.clone());
    }

    pub(super) fn toggle_harness_row(&mut self, key: &str, enabled: bool, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key) {
            row.enabled = enabled;
        }
        self.ensure_valid_default_selection(cx);
        cx.notify();
    }

    pub(super) fn set_default_harness(&mut self, key: &str, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key) {
            if !row.enabled {
                row.enabled = true;
            }
            self.selected_default_key = Some(row.key.clone());
            cx.notify();
        }
    }

    pub(super) fn commit_harnesses_and_advance(&mut self, cx: &mut Context<Self>) {
        let any_enabled = self.rows.iter().any(|row| row.enabled);

        let mut next_sort_order = self
            .store
            .read(cx)
            .providers()
            .iter()
            .map(|provider| provider.sort_order)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        // 1. Collect newly enabled ACP preset providers and any existing provider enabled-flag
        //    changes into a single batch save so all DB writes and AppState updates run once.
        let mut batch_configs = Vec::new();
        let mut new_preset_row_ids: Vec<(String, ProviderId)> = Vec::new();

        {
            let store_ref = self.store.read(cx);
            let existing_providers = store_ref.providers();

            for row in &mut self.rows {
                if row.enabled && row.existing_provider_id.is_none() {
                    let Some(preset_id) = row.acp_preset_id else {
                        continue;
                    };

                    // Deduplicate against store in case a matching ACP preset was added concurrently.
                    let already_present = existing_providers.iter().find_map(|entry| {
                        (entry.ty() == row.ty && entry.options.preset.as_deref() == Some(preset_id))
                            .then(|| entry.id.clone())
                    });

                    if let Some(existing_id) = already_present {
                        row.existing_provider_id = Some(existing_id);
                        continue;
                    }

                    if let Some(config) = build_acp_preset_provider_config(
                        store_ref.runtime().harnesses(),
                        preset_id,
                        next_sort_order,
                    ) {
                        next_sort_order = next_sort_order.saturating_add(1);
                        new_preset_row_ids.push((row.key.clone(), config.id.clone()));
                        batch_configs.push(config);
                    }
                }
            }

            // 2. Include existing providers whose enabled state changed. Disable unchecked
            //    providers only when at least one provider remains enabled.
            for row in &self.rows {
                let Some(provider_id) = row.existing_provider_id.as_ref() else {
                    continue;
                };
                if !row.enabled && !any_enabled {
                    continue;
                }

                if let Some(existing) = store_ref.provider_by_id(provider_id)
                    && existing.enabled != row.enabled
                {
                    let mut updated = existing.clone();
                    updated.enabled = row.enabled;
                    batch_configs.push(updated);
                }
            }
        }

        // 3. Resolve target default provider ID across both existing and newly created rows.
        let default_provider_id = self.selected_default_key.as_ref().and_then(|default_key| {
            self.rows
                .iter()
                .find(|row| &row.key == default_key && row.enabled)
                .and_then(|row| {
                    row.existing_provider_id.clone().or_else(|| {
                        new_preset_row_ids
                            .iter()
                            .find(|(key, _)| key == &row.key)
                            .map(|(_, id)| id.clone())
                    })
                })
        });

        let batch_task = self.store.update(cx, |store, cx| {
            store.apply_provider_batch(batch_configs, default_provider_id, cx)
        });

        cx.spawn(async move |this, cx| {
            if let Ok(saved_batch) = batch_task.await {
                let saved_ids: HashSet<ProviderId> =
                    saved_batch.into_iter().map(|entry| entry.id).collect();

                let _ = this.update(cx, |this, _cx| {
                    for (row_key, preset_provider_id) in new_preset_row_ids {
                        if saved_ids.contains(&preset_provider_id)
                            && let Some(row) = this.rows.iter_mut().find(|r| r.key == row_key)
                        {
                            row.existing_provider_id = Some(preset_provider_id);
                        }
                    }
                });
            }

            // 4. Silently kick off concurrent background model list discovery for every enabled
            //    runnable Harness whose model cache is still empty.
            let _ = this.update(cx, |this, cx| {
                let targets: Vec<ProviderId> = this
                    .rows
                    .iter()
                    .filter(|row| {
                        row.enabled && row.detect_state != OnboardingDetectState::NotFound
                    })
                    .filter_map(|row| row.existing_provider_id.clone())
                    .collect();

                for provider_id in targets {
                    let already_cached_or_running = {
                        let state = this.store.read(cx);
                        !state.provider_models(&provider_id).is_empty()
                            || state.is_provider_models_refreshing(&provider_id, cx)
                    };

                    if already_cached_or_running
                        || !this.triggered_model_refreshes.insert(provider_id.clone())
                    {
                        continue;
                    }

                    this.enqueue_or_dispatch_model_refresh(provider_id, cx);
                }

                this.go_to_step(OnboardingStep::Workspace, cx);
            });
        })
        .detach();
    }

    fn enqueue_or_dispatch_model_refresh(
        &mut self,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) {
        let (runtime_ready, has_runtime_error) = {
            let state = self.store.read(cx);
            (state.runtime_ready(), state.runtime_error().is_some())
        };

        if runtime_ready {
            self.dispatch_model_refresh(provider_id, cx);
        } else if !has_runtime_error && !self.pending_model_refreshes.contains(&provider_id) {
            self.pending_model_refreshes.push(provider_id);
        }
    }

    pub(super) fn dispatch_model_refresh(
        &mut self,
        provider_id: ProviderId,
        cx: &mut Context<Self>,
    ) {
        refresh_provider_models_silently(&self.store, provider_id, cx);
    }

    pub(super) fn skip_onboarding(&mut self, cx: &mut Context<Self>) {
        // Silently pre-warm the default provider's model cache if our scan already confirmed it
        // is locally installed and has no cached models yet.
        let default_target = {
            let store = self.store.read(cx);

            store.default_provider().and_then(|provider| {
                let installed = self.rows.iter().any(|row| {
                    row.existing_provider_id.as_ref() == Some(&provider.id)
                        && row.detect_state == OnboardingDetectState::Installed
                });

                (installed
                    && store.provider_models(&provider.id).is_empty()
                    && !store.is_provider_models_refreshing(&provider.id, cx)
                    && store.runtime_ready())
                .then(|| provider.id.clone())
            })
        };

        if let Some(provider_id) = default_target {
            self.dispatch_model_refresh(provider_id, cx);
        }

        self.finish_onboarding(cx);
    }
}
