//! Provider CRUD, secret encryption, pool invalidation, status probing, model discovery, and defaults.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{env, slice};

use nmd_agent_core::harness::HarnessRegistry;
use nmd_agent_core::provider_env::{
    provider_has_custom_endpoint_with_ops, resolve_effective_provider_env_with_ops,
};
use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::chat::ChatConfigOption;
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelDiscoveryOutcome, ModelDiscoverySource, ProviderStatusSnapshot,
};
use nmd_storage::provider::{ProviderConfig, ProviderEnvVar};
use nmd_storage::secret_cipher::{ResolvedEnvVar, ResolvedProviderSecrets};
use nmd_storage::{CoalesceKey, DbWrite, StorageError};
use parking_lot::Mutex;
use tracing::warn;

use crate::error::ChatError;
use crate::host_events::{HostEvent, HostEventBus};
use crate::model_discovery::{
    EndpointModelFetchError, fetch_models_from_endpoint, resolve_endpoint_target,
};
use crate::provider_ops::{
    EffectiveProviderEnv, OnboardingHarnessCandidate,
    detect_onboarding_harnesses as run_detect_onboarding_harnesses,
    extract_discovered_models_from_config_options, sanitize_endpoint_for_log,
    verify_provider_draft as run_verify_provider_draft, verify_provider_draft_with_base_env,
};
use crate::quota::{ProviderQuotaService, is_subscription_quota_provider_in_registry};
use crate::runtime::{ChatRuntime, CommitMode, WriteCommit};
use crate::time::now_ms;

type LoadedProviderContext = (
    ProviderConfig,
    ResolvedProviderSecrets,
    Vec<ResolvedEnvVar>,
    Option<Vec<DiscoveredProviderModel>>,
);

type AllProvidersWithSecrets = (
    Vec<ProviderConfig>,
    Vec<ResolvedEnvVar>,
    BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>,
    BTreeMap<ProviderId, ResolvedProviderSecrets>,
);

/// Tracks per-provider and global model-discovery epochs so out-of-order discovery completions
/// or runs started before a provider config/env write cannot overwrite newer model caches.
#[derive(Default)]
pub(super) struct ModelDiscoveryEpochs {
    global: AtomicU64,
    per_provider: Mutex<HashMap<ProviderId, u64>>,
}

impl ModelDiscoveryEpochs {
    pub(super) fn begin(&self, provider_id: &ProviderId) -> (u64, u64) {
        let mut map = self.per_provider.lock();
        let entry = map.entry(provider_id.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        let provider_epoch = *entry;
        let global_epoch = self.global.load(Ordering::Acquire);
        (global_epoch, provider_epoch)
    }

    pub(super) fn invalidate_provider(&self, provider_id: &ProviderId) {
        let mut map = self.per_provider.lock();
        let entry = map.entry(provider_id.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    pub(super) fn invalidate_all(&self) {
        self.global.fetch_add(1, Ordering::AcqRel);
    }

    pub(super) fn is_current(
        &self,
        provider_id: &ProviderId,
        global_epoch: u64,
        provider_epoch: u64,
    ) -> bool {
        let map = self.per_provider.lock();
        self.global.load(Ordering::Acquire) == global_epoch
            && map.get(provider_id).copied() == Some(provider_epoch)
    }
}

impl ChatRuntime {
    /// Trims and validates provider names and verifies at least one provider remains enabled
    /// after applying `submitted` onto `existing`.
    pub fn validate_provider_batch_save(
        existing: &[ProviderConfig],
        submitted: &mut [ProviderConfig],
    ) -> Result<(), ChatError> {
        for provider in submitted.iter_mut() {
            let trimmed_name = provider.name.trim().to_string();

            if trimmed_name.is_empty() {
                return Err(ChatError::invalid_request(
                    "provider name must not be empty",
                ));
            }

            provider.name = trimmed_name;
        }

        let mut simulated_enabled: HashMap<&ProviderId, bool> = existing
            .iter()
            .map(|entry| (&entry.id, entry.enabled))
            .collect();

        for provider in submitted.iter() {
            simulated_enabled.insert(&provider.id, provider.enabled);
        }

        if !simulated_enabled.is_empty() && !simulated_enabled.values().any(|&enabled| enabled) {
            return Err(ChatError::invalid_request(
                "at least one provider must remain enabled",
            ));
        }

        Ok(())
    }

    /// Validates deleting `provider_id` against `existing`: rejects missing providers, built-in
    /// providers, and deleting the final enabled provider.
    pub fn validate_provider_delete(
        existing: &[ProviderConfig],
        provider_id: &ProviderId,
    ) -> Result<(), ChatError> {
        let Some(target) = existing.iter().find(|entry| &entry.id == provider_id) else {
            return Err(ChatError::not_found("provider not found"));
        };

        if target.is_builtin {
            return Err(ChatError::invalid_request(
                "built-in providers cannot be deleted",
            ));
        }

        if target.enabled
            && !existing
                .iter()
                .any(|entry| &entry.id != provider_id && entry.enabled)
        {
            return Err(ChatError::invalid_request(
                "at least one provider must remain enabled",
            ));
        }

        Ok(())
    }

    /// Validates that `provider_id` exists and is enabled before selecting it as the default.
    pub fn validate_default_provider_id(
        providers: &[ProviderConfig],
        provider_id: &ProviderId,
    ) -> Result<(), ChatError> {
        let Some(provider) = providers.iter().find(|entry| &entry.id == provider_id) else {
            return Err(ChatError::not_found("provider not found"));
        };

        if !provider.enabled {
            return Err(ChatError::invalid_request(
                "enable the provider before setting it as default",
            ));
        }

        Ok(())
    }

    /// Returns a replacement default provider ID when `current_default_id` is no longer an enabled
    /// provider in `providers`, or `None` if already valid (or no enabled provider exists).
    pub fn resolve_fallback_default_provider_id(
        providers: &[ProviderConfig],
        current_default_id: &ProviderId,
    ) -> Option<ProviderId> {
        let current_valid = providers
            .iter()
            .any(|entry| entry.enabled && &entry.id == current_default_id);

        if current_valid {
            return None;
        }

        providers
            .iter()
            .find(|entry| entry.enabled)
            .map(|entry| entry.id.clone())
    }

    pub async fn list_providers(&self) -> Result<Vec<ProviderConfig>, ChatError> {
        Ok(self.db.read(|db| db.list_providers_redacted()).await?)
    }

    pub async fn upsert_provider(&self, provider: &ProviderConfig) -> Result<(), ChatError> {
        let _ = self
            .save_providers_inner(slice::from_ref(provider), false)
            .await?;
        Ok(())
    }

    pub async fn save_provider(
        &self,
        submitted: &ProviderConfig,
    ) -> Result<ProviderConfig, ChatError> {
        let mut outcomes = self
            .save_providers_inner(slice::from_ref(submitted), true)
            .await?;

        Ok(outcomes
            .pop()
            .expect("single provider save returns one outcome")
            .0)
    }

    /// Saves multiple provider configurations in a single database write pass, updating
    /// runtime caches and emitting `HostEvent::ProvidersChanged` once at the end.
    pub async fn save_providers_batch(
        &self,
        submitted: &[ProviderConfig],
    ) -> Result<Vec<ProviderConfig>, ChatError> {
        let outcomes = self.save_providers_inner(submitted, true).await?;
        Ok(outcomes.into_iter().map(|(redacted, _)| redacted).collect())
    }

    async fn save_providers_inner(
        &self,
        submitted: &[ProviderConfig],
        invalidate_pools: bool,
    ) -> Result<Vec<(ProviderConfig, bool)>, ChatError> {
        if submitted.is_empty() {
            return Ok(Vec::new());
        }

        let now = now_ms();
        let mut submitted_owned = submitted.to_vec();
        let cipher = Arc::clone(&self.cipher);
        let harnesses_for_write = Arc::clone(&self.harnesses);
        let epochs_for_write = Arc::clone(&self.model_discovery_epochs);

        let outcomes = self
            .db
            .write(move |db| {
                let existing = db.read().list_providers()?;

                if let Err(err) =
                    ChatRuntime::validate_provider_batch_save(&existing, &mut submitted_owned)
                {
                    return Ok(Err(err));
                }

                let mut existing_by_id: BTreeMap<ProviderId, ProviderConfig> = existing
                    .into_iter()
                    .map(|entry| (entry.id.clone(), entry))
                    .collect();

                let mut results = Vec::with_capacity(submitted_owned.len());

                for item in &submitted_owned {
                    let previous = existing_by_id.remove(&item.id);
                    let saved = db.save_provider_with_secrets(item, &cipher, now)?;

                    let runtime_changed = previous.as_ref().is_none_or(|prev| {
                        harnesses_for_write
                            .get(saved.sanitized.ty())
                            .is_none_or(|harness| {
                                !harness
                                    .config_ops()
                                    .is_runtime_config_equal(prev, &saved.sanitized)
                            })
                    }) || saved.secrets_changed;

                    if runtime_changed {
                        epochs_for_write.invalidate_provider(&saved.sanitized.id);
                    }

                    results.push((previous, saved.sanitized, saved.redacted, runtime_changed));
                }

                Ok(Ok(results))
            })
            .await??;

        let mut redacted_all = Vec::with_capacity(outcomes.len());
        let mut invalidated_pool_ids = Vec::new();
        let mut invalidated_quota_ids = Vec::new();
        let mut fallback_quota_ids = Vec::new();

        for (previous, sanitized, redacted, runtime_changed) in outcomes {
            self.invalidate_thought_level_memory_on_provider_update(
                &sanitized.id,
                previous.as_ref().and_then(|prev| prev.models.as_ref()),
                sanitized.models.as_ref(),
            );

            self.sync_provider_mcp_auto_allow(&sanitized);

            if runtime_changed {
                if invalidate_pools {
                    invalidated_pool_ids.push(sanitized.id.clone());
                }

                fallback_quota_ids.push(sanitized.id.clone());

                if redacted.enabled
                    && is_subscription_quota_provider_in_registry(&self.harnesses, &redacted)
                {
                    invalidated_quota_ids.push(sanitized.id);
                }
            }

            redacted_all.push((redacted, runtime_changed));
        }

        if let Ok(all) = self.list_providers().await {
            self.quota_service.sync_providers(all);
            for id in invalidated_quota_ids {
                self.quota_service.invalidate_provider(id);
            }
        } else {
            for id in fallback_quota_ids {
                self.quota_service.invalidate_provider(id);
            }
        }

        for id in invalidated_pool_ids {
            self.invalidate_provider_pools(Some(&id)).await;
        }

        self.host_events.emit(HostEvent::ProvidersChanged);

        Ok(redacted_all)
    }

    /// Deletes a non-builtin provider in FIFO DB order, refreshing quota metadata and emitting
    /// `HostEvent::ProvidersChanged` only after SQLite commits.
    pub fn commit_provider_delete(
        &self,
        provider_id: &ProviderId,
        mode: CommitMode,
    ) -> WriteCommit<bool> {
        let pid = provider_id.clone();
        let pid_commit = provider_id.clone();
        let quota_service = self.quota_service.clone();
        let epochs = Arc::clone(&self.model_discovery_epochs);

        self.commit_write(
            mode,
            move |db| {
                let deleted = delete_provider_in_db(db, &pid)?;
                if deleted {
                    epochs.invalidate_provider(&pid);
                }
                Ok(deleted)
            },
            move |db, deleted, events| {
                if *deleted {
                    sync_quota_after_provider_write(db, pid_commit, &quota_service, events);
                }
            },
        )
    }

    /// Validates a built-in provider reset template, resets it in SQLite in FIFO order, refreshes
    /// quota metadata, and emits `HostEvent::ProvidersChanged` only after SQLite commits.
    pub fn commit_builtin_provider_reset(
        &self,
        provider_id: &ProviderId,
        existing_sort_order: Option<u32>,
        mode: CommitMode,
    ) -> Result<(ProviderConfig, WriteCommit<ProviderConfig>), ChatError> {
        let template =
            builtin_provider_template(&self.harnesses, provider_id, existing_sort_order)?;
        let now = now_ms();
        let pid = provider_id.clone();
        let pid_commit = provider_id.clone();
        let template_write = template.clone();
        let keep_sort_order = existing_sort_order.is_some();
        let quota_service = self.quota_service.clone();
        let epochs = Arc::clone(&self.model_discovery_epochs);

        let commit = self.commit_write(
            mode,
            move |db| {
                let saved =
                    reset_builtin_provider_in_db(db, &pid, template_write, keep_sort_order, now)?;
                epochs.invalidate_provider(&pid);
                Ok(saved)
            },
            move |db, _saved, events| {
                sync_quota_after_provider_write(db, pid_commit, &quota_service, events);
            },
        );

        self.sync_provider_mcp_auto_allow(&template);

        Ok((template, commit))
    }

    pub async fn set_global_env(
        &self,
        submitted: &[ProviderEnvVar],
    ) -> Result<Vec<ProviderEnvVar>, ChatError> {
        let now = now_ms();
        let submitted_vec = submitted.to_vec();
        let cipher = Arc::clone(&self.cipher);
        let epochs = Arc::clone(&self.model_discovery_epochs);

        let redacted = self
            .db
            .write(move |db| {
                let saved = db.save_global_env_with_secrets(&submitted_vec, &cipher, now)?;
                epochs.invalidate_all();
                Ok(saved)
            })
            .await?;

        self.invalidate_provider_pools(None).await;

        if let Ok(all) = self.list_providers().await {
            for p in &all {
                self.quota_service.invalidate_provider(p.id.clone());
            }
            self.quota_service.sync_providers(all);
        }

        Ok(redacted)
    }

    async fn read_provider_secrets(
        &self,
        draft: &ProviderConfig,
    ) -> Result<(ResolvedProviderSecrets, Vec<ResolvedEnvVar>), ChatError> {
        let draft_clone = draft.clone();
        let cipher = Arc::clone(&self.cipher);

        Ok(self
            .db
            .read(move |db| {
                Ok((
                    db.resolve_provider_secrets(&draft_clone, &cipher)?,
                    db.resolve_global_env(&cipher)?,
                ))
            })
            .await?)
    }

    async fn read_stored_provider_context(
        &self,
        provider_id: &ProviderId,
        include_model_cache: bool,
    ) -> Result<LoadedProviderContext, ChatError> {
        let pid = provider_id.clone();
        let cipher = Arc::clone(&self.cipher);

        self.db
            .read(move |db| {
                let Some(provider) = db.get_provider(&pid)? else {
                    return Ok(None);
                };

                let secrets = db.resolve_provider_secrets(&provider, &cipher)?;
                let global_env = db.resolve_global_env(&cipher)?;

                let cached = if include_model_cache {
                    db.get_provider_model_cache(&pid)?
                } else {
                    None
                };

                Ok(Some((provider, secrets, global_env, cached)))
            })
            .await?
            .ok_or_else(|| {
                ChatError::not_found(format!("Provider '{}' not found", provider_id.as_str()))
            })
    }

    pub async fn verify_provider_draft(
        &self,
        draft: &ProviderConfig,
    ) -> Result<ProviderStatusSnapshot, ChatError> {
        let (provider_secrets, global_env) = self.read_provider_secrets(draft).await?;
        Ok(
            run_verify_provider_draft(&self.harnesses, draft, &provider_secrets, &global_env, true)
                .await,
        )
    }

    pub async fn probe_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ProviderStatusSnapshot, ChatError> {
        let (provider, provider_secrets, global_env, cached_models) =
            self.read_stored_provider_context(provider_id, true).await?;

        let mut snapshot = run_verify_provider_draft(
            &self.harnesses,
            &provider,
            &provider_secrets,
            &global_env,
            false,
        )
        .await;
        snapshot.discovered_models = cached_models;

        Ok(snapshot)
    }

    async fn read_all_providers_with_secrets(
        &self,
        include_model_caches: bool,
    ) -> Result<AllProvidersWithSecrets, ChatError> {
        let cipher = Arc::clone(&self.cipher);

        Ok(self
            .db
            .read(move |db| {
                let providers = db.list_providers()?;
                let global_env = db.resolve_global_env(&cipher)?;

                let model_caches = if include_model_caches {
                    db.list_provider_model_caches()?
                } else {
                    BTreeMap::new()
                };

                let mut secrets_by_provider = BTreeMap::new();

                for provider in &providers {
                    let secrets = db.resolve_provider_secrets(provider, &cipher)?;
                    secrets_by_provider.insert(provider.id.clone(), secrets);
                }

                Ok((providers, global_env, model_caches, secrets_by_provider))
            })
            .await?)
    }

    pub async fn detect_onboarding_harnesses(
        &self,
    ) -> Result<Vec<OnboardingHarnessCandidate>, ChatError> {
        let (providers, global_env, _, secrets_by_provider) =
            self.read_all_providers_with_secrets(false).await?;

        Ok(run_detect_onboarding_harnesses(
            Arc::clone(&self.harnesses),
            providers,
            secrets_by_provider,
            global_env,
        )
        .await)
    }

    pub async fn probe_all_providers(&self) -> Result<Vec<ProviderStatusSnapshot>, ChatError> {
        let (providers, global_env, mut model_caches, secrets_by_provider) =
            self.read_all_providers_with_secrets(true).await?;

        let base_env = Arc::new(LoginShellEnv::resolve_async().await);
        let global_env = Arc::new(global_env);
        let mut handles = Vec::with_capacity(providers.len());

        for provider in providers {
            let provider_secrets = secrets_by_provider
                .get(&provider.id)
                .cloned()
                .unwrap_or_default();
            let base_env_clone = Arc::clone(&base_env);
            let global_env_clone = Arc::clone(&global_env);
            let harnesses_clone = Arc::clone(&self.harnesses);
            let cached = model_caches.remove(&provider.id);

            handles.push(tokio::spawn(async move {
                let mut snap = verify_provider_draft_with_base_env(
                    &harnesses_clone,
                    &provider,
                    &provider_secrets,
                    &global_env_clone,
                    &base_env_clone,
                    false,
                )
                .await;
                snap.discovered_models = cached;

                snap
            }));
        }

        let mut snapshots = Vec::with_capacity(handles.len());

        for handle in handles {
            if let Ok(snap) = handle.await {
                snapshots.push(snap);
            }
        }

        Ok(snapshots)
    }

    pub async fn refresh_provider_models(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ModelDiscoveryOutcome, ChatError> {
        let (provider, secrets, global_env, _) = self
            .read_stored_provider_context(provider_id, false)
            .await?;
        let effective_env = self.resolve_effective_provider_env(&provider, &secrets, &global_env);
        self.discover_and_cache_provider_models(provider, effective_env, secrets.custom_api_key)
            .await
    }

    pub async fn refresh_provider_models_for_draft(
        &self,
        draft: &ProviderConfig,
    ) -> Result<ModelDiscoveryOutcome, ChatError> {
        let (secrets, global_env) = self.read_provider_secrets(draft).await?;
        let effective_env = self.resolve_effective_provider_env(draft, &secrets, &global_env);

        self.discover_and_cache_provider_models(
            draft.clone(),
            effective_env,
            secrets.custom_api_key,
        )
        .await
    }

    async fn discover_and_cache_provider_models(
        &self,
        provider: ProviderConfig,
        effective_env: EffectiveProviderEnv,
        custom_api_key: Option<String>,
    ) -> Result<ModelDiscoveryOutcome, ChatError> {
        let provider_id = provider.id.clone();
        let provider_kind = provider.ty();
        let (global_epoch, provider_epoch) = self.model_discovery_epochs.begin(&provider_id);

        let endpoint_target = if self.provider_has_custom_endpoint(&provider) {
            let shell_env = LoginShellEnv::resolve_async().await;

            resolve_endpoint_target(
                &self.harnesses,
                &provider,
                &effective_env,
                custom_api_key.as_deref(),
                &shell_env,
            )
        } else {
            None
        };

        let mut fallback_reason: Option<String> = None;

        if let Some(target) = endpoint_target {
            match fetch_models_from_endpoint(&target).await {
                Ok(models) => {
                    let applied = self
                        .persist_discovered_models(
                            &provider_id,
                            &models,
                            global_epoch,
                            provider_epoch,
                        )
                        .await?;

                    if applied
                        && self.model_discovery_epochs.is_current(
                            &provider_id,
                            global_epoch,
                            provider_epoch,
                        )
                        && let Some(harness) = self.harnesses.get(provider_kind)
                    {
                        harness
                            .runtime()
                            .on_external_models_discovered(&provider_id)
                            .await;
                    }

                    return Ok(ModelDiscoveryOutcome {
                        models,
                        source: ModelDiscoverySource::CustomEndpoint,
                        endpoint_error: None,
                        stale: !applied,
                    });
                }
                Err(EndpointModelFetchError::Unsupported { message, .. }) => {
                    warn!(
                        provider_id = provider_id.as_str(),
                        protocol = target.protocol.as_str(),
                        endpoint = %sanitize_endpoint_for_log(&target.base_url),
                        reason = message.as_str(),
                        "custom endpoint does not support model listing; falling back to harness CLI"
                    );

                    fallback_reason = Some(message);
                }
                Err(EndpointModelFetchError::Failed(message)) => {
                    return Err(ChatError::internal(message));
                }
            }
        }

        let req = self.build_spawn_request(
            provider,
            env::temp_dir(),
            effective_env.overrides,
            effective_env.unset_env,
        );

        let models = match (
            self.discover_provider_models_via_runtime(req).await,
            &fallback_reason,
        ) {
            (Ok(models), _) => models,
            (Err(cli_err), Some(endpoint_err)) => {
                return Err(ChatError::internal(format!(
                    "Custom endpoint model discovery failed ({endpoint_err}); CLI fallback failed: {cli_err}"
                )));
            }
            (Err(cli_err), None) => return Err(cli_err),
        };

        let applied = self
            .persist_discovered_models(&provider_id, &models, global_epoch, provider_epoch)
            .await?;

        let source = if fallback_reason.is_some() {
            ModelDiscoverySource::HarnessCliFallback
        } else {
            ModelDiscoverySource::HarnessCli
        };

        Ok(ModelDiscoveryOutcome {
            models,
            source,
            endpoint_error: fallback_reason,
            stale: !applied,
        })
    }

    async fn persist_discovered_models(
        &self,
        provider_id: &ProviderId,
        models: &[DiscoveredProviderModel],
        global_epoch: u64,
        provider_epoch: u64,
    ) -> Result<bool, ChatError> {
        if !self
            .model_discovery_epochs
            .is_current(provider_id, global_epoch, provider_epoch)
        {
            return Ok(false);
        }

        if models.is_empty() {
            return Ok(true);
        }

        let pid = provider_id.clone();
        let models_write = models.to_vec();
        let epochs = Arc::clone(&self.model_discovery_epochs);
        let now = now_ms();

        // Check staleness inside the serialized SQLite write actor so concurrent provider saves
        // and overlapping discovery runs obey a strict total order.
        let applied = self
            .db
            .write(move |db| {
                if !epochs.is_current(&pid, global_epoch, provider_epoch) {
                    return Ok(false);
                }

                db.set_provider_model_cache(&pid, &models_write, now)?;
                Ok(true)
            })
            .await?;

        Ok(applied)
    }

    pub(super) async fn load_provider_discovered_models(
        &self,
        provider_id: &ProviderId,
    ) -> Vec<DiscoveredProviderModel> {
        let pid = provider_id.clone();

        self.db
            .read(move |db| db.get_provider_model_cache(&pid))
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    pub(super) fn provider_has_custom_endpoint(&self, provider: &ProviderConfig) -> bool {
        self.harnesses.get(provider.ty()).is_some_and(|harness| {
            provider_has_custom_endpoint_with_ops(provider, harness.config_ops())
        })
    }

    pub(super) fn resolve_effective_provider_env(
        &self,
        provider: &ProviderConfig,
        secrets: &ResolvedProviderSecrets,
        global_env: &[ResolvedEnvVar],
    ) -> EffectiveProviderEnv {
        match self.harnesses.get(provider.ty()) {
            Some(harness) => resolve_effective_provider_env_with_ops(
                provider,
                harness.config_ops(),
                secrets,
                global_env,
            ),
            None => EffectiveProviderEnv::from_resolved_entries(global_env),
        }
    }

    /// Resolves effective provider environment overrides and unset keys using stored secrets and
    /// global environment entries.
    pub async fn resolve_effective_provider_env_for(
        &self,
        provider: &ProviderConfig,
    ) -> Result<EffectiveProviderEnv, ChatError> {
        let (secrets, global_env) = self.read_provider_secrets(provider).await?;
        Ok(self.resolve_effective_provider_env(provider, &secrets, &global_env))
    }

    pub(super) async fn resolve_provider_env(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(BTreeMap<String, String>, Vec<String>), ChatError> {
        let effective = self.resolve_effective_provider_env_for(provider).await?;
        Ok((effective.overrides, effective.unset_env))
    }

    pub(super) fn cache_discovered_models_from_slots(
        &self,
        provider: &ProviderConfig,
        config_options: &[ChatConfigOption],
    ) {
        let discovered = extract_discovered_models_from_config_options(config_options);

        if discovered.is_empty() {
            return;
        }

        let pid = provider.id.clone();
        let preserve_existing = self.provider_has_custom_endpoint(provider);
        let now = now_ms();

        self.db
            .write_coalesced(CoalesceKey::ProviderModelCache(pid.clone()), move |db| {
                if preserve_existing
                    && db
                        .read()
                        .get_provider_model_cache(&pid)
                        .ok()
                        .flatten()
                        .is_some_and(|existing| !existing.is_empty())
                {
                    return Ok(());
                }

                let _ = db.set_provider_model_cache(&pid, &discovered, now);

                Ok(())
            });
    }

    pub async fn ensure_default_providers(&self) -> Result<Vec<ProviderConfig>, ChatError> {
        let harnesses = Arc::clone(&self.harnesses);
        Ok(self
            .db
            .write(move |db| ensure_default_providers_in_db(db, &harnesses))
            .await?)
    }
}

fn sync_quota_after_provider_write(
    db: &DbWrite<'_>,
    pid: ProviderId,
    quota_service: &ProviderQuotaService,
    events: &HostEventBus,
) {
    quota_service.invalidate_provider(pid);

    if let Ok(all) = db.read().list_providers_redacted() {
        quota_service.sync_providers(all);
    }

    events.emit(HostEvent::ProvidersChanged);
}

fn delete_provider_in_db(db: &mut DbWrite<'_>, pid: &ProviderId) -> Result<bool, ChatError> {
    let existing = db.read().list_providers()?;

    if !existing.iter().any(|entry| &entry.id == pid) {
        return Ok(false);
    }

    ChatRuntime::validate_provider_delete(&existing, pid)?;

    Ok(db.delete_provider(pid)?)
}

fn builtin_provider_template(
    harnesses: &HarnessRegistry,
    provider_id: &ProviderId,
    existing_sort_order: Option<u32>,
) -> Result<ProviderConfig, ChatError> {
    let mut template = harnesses
        .default_builtin_providers()
        .into_iter()
        .find(|entry| &entry.id == provider_id)
        .ok_or_else(|| {
            ChatError::not_found(format!(
                "Built-in provider '{}' not found",
                provider_id.as_str()
            ))
        })?;

    if let Some(sort_order) = existing_sort_order {
        template.sort_order = sort_order;
    }

    Ok(template)
}

fn reset_builtin_provider_in_db(
    db: &mut DbWrite<'_>,
    pid: &ProviderId,
    mut template: ProviderConfig,
    sort_order_already_resolved: bool,
    now: u64,
) -> Result<ProviderConfig, StorageError> {
    if !sort_order_already_resolved && let Some(existing) = db.read().get_provider(pid)? {
        template.sort_order = existing.sort_order;
    }

    db.reset_provider_clearing_secrets(&template, now)?;
    Ok(template)
}

/// Seeds built-in providers inside a write transaction when the `providers` table is empty.
pub fn ensure_default_providers_in_db(
    db: &mut DbWrite<'_>,
    harnesses: &HarnessRegistry,
) -> Result<Vec<ProviderConfig>, StorageError> {
    let existing = db.read().list_providers()?;

    if !existing.is_empty() {
        return Ok(existing);
    }

    let defaults = harnesses.default_builtin_providers();
    let now = now_ms();

    db.transaction(|tx| {
        for provider in &defaults {
            tx.upsert_provider(provider, now)?;
        }
        Ok(())
    })?;

    Ok(defaults)
}

#[cfg(test)]
mod tests {
    use nmd_protocol::provider::ProviderType;

    use super::*;

    #[test]
    fn provider_crud_validators_enforce_all_invariants() {
        let mut builtin = ProviderConfig::test("claude", "Claude Code", ProviderType::Claude);
        builtin.is_builtin = true;
        builtin.enabled = true;

        let mut custom = ProviderConfig::test("custom-1", "Custom", ProviderType::Acp);
        custom.is_builtin = false;
        custom.enabled = false;

        let existing = vec![builtin.clone(), custom.clone()];

        // Blank name is rejected.
        let mut blank_name = custom.clone();
        blank_name.name = "   ".to_string();
        assert!(
            ChatRuntime::validate_provider_batch_save(&existing, slice::from_mut(&mut blank_name))
                .is_err()
        );

        // Trimmed name is written back when valid.
        let mut untrimmed = custom.clone();
        untrimmed.name = "  Custom Renamed  ".to_string();
        ChatRuntime::validate_provider_batch_save(&existing, slice::from_mut(&mut untrimmed))
            .expect("trimmed name valid");
        assert_eq!(untrimmed.name, "Custom Renamed");

        // Disabling the final enabled provider is rejected.
        let mut disable_last = builtin.clone();
        disable_last.enabled = false;

        assert!(
            ChatRuntime::validate_provider_batch_save(
                &existing,
                slice::from_mut(&mut disable_last),
            )
            .is_err()
        );

        // Built-in providers cannot be deleted.
        assert!(ChatRuntime::validate_provider_delete(&existing, &builtin.id).is_err());

        // Deleting a disabled custom provider succeeds while builtin remains enabled.
        ChatRuntime::validate_provider_delete(&existing, &custom.id).expect("delete disabled");

        // Deleting the final enabled custom provider is rejected.
        let only_custom = vec![ProviderConfig::test("only", "Only", ProviderType::Acp)];
        assert!(
            ChatRuntime::validate_provider_delete(&only_custom, &ProviderId::from("only")).is_err()
        );

        // Default provider validation and fallback resolution.
        assert!(ChatRuntime::validate_default_provider_id(&existing, &custom.id).is_err());
        ChatRuntime::validate_default_provider_id(&existing, &builtin.id).expect("enabled default");
        assert_eq!(
            ChatRuntime::resolve_fallback_default_provider_id(&existing, &builtin.id),
            None
        );
        assert_eq!(
            ChatRuntime::resolve_fallback_default_provider_id(&existing, &custom.id),
            Some(builtin.id)
        );
    }
}
