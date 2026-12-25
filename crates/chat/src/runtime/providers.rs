//! Provider CRUD, secret encryption, pool invalidation, status probing, model discovery, and defaults.

use std::collections::BTreeMap;
use std::env;
use std::sync::Arc;

use nmd_base::id::ProviderId;
use nmd_platform::login_env::LoginShellEnv;
use nmd_protocol::chat::ChatConfigOption;
use nmd_protocol::provider::{
    DiscoveredProviderModel, ModelDiscoveryOutcome, ModelDiscoverySource, ProviderStatusSnapshot,
    ProviderType,
};
use nmd_storage::provider::{
    AntigravityProviderOptions, BUILTIN_ANTIGRAVITY_PROVIDER_ID, BUILTIN_CLAUDE_CODE_PROVIDER_ID,
    BUILTIN_CODEX_PROVIDER_ID, BUILTIN_DSH_PROVIDER_ID, ClaudeProviderOptions,
    CodexProviderOptions, DshProviderOptions, ProviderConfig, ProviderEnvVar, ProviderOptions,
};
use nmd_storage::{CoalesceKey, DbWrite, StorageError};
use tokio::runtime::Handle as TokioHandle;
use tracing::warn;

use super::ChatRuntime;
use crate::client_factory::ClientSpawnRequest;
use crate::error::ChatError;
use crate::host_events::HostEvent;
use crate::model_discovery::{
    EndpointModelFetchError, fetch_models_from_endpoint, resolve_endpoint_target,
};
use crate::provider_ops::{
    EffectiveProviderEnv, extract_discovered_models_from_config_options, is_provider_runtime_equal,
    provider_has_custom_endpoint, resolve_effective_provider_env, sanitize_endpoint_for_log,
    verify_provider_draft as run_verify_provider_draft,
};
use crate::quota::is_subscription_quota_provider;
use crate::time::now_ms;

impl ChatRuntime {
    pub async fn list_providers(&self) -> Result<Vec<ProviderConfig>, ChatError> {
        let providers = self.db.read(|db| db.list_providers_redacted()).await?;
        Ok(providers)
    }

    pub async fn upsert_provider(&self, provider: &ProviderConfig) -> Result<(), ChatError> {
        let _ = self.upsert_provider_with_secrets(provider).await?;
        Ok(())
    }

    /// Saves a provider configuration, encrypting sensitive environment variables while
    /// preserving existing ciphertexts for untouched redacted entries. Returns the saved
    /// redacted configuration and whether runtime-relevant settings changed.
    pub async fn upsert_provider_with_secrets(
        &self,
        submitted: &ProviderConfig,
    ) -> Result<(ProviderConfig, bool), ChatError> {
        let now = now_ms();
        let submitted_clone = submitted.clone();
        let cipher = Arc::clone(&self.cipher);

        let (previous, sanitized, redacted, runtime_changed) = self
            .db
            .write(move |db| {
                let previous = db
                    .read()
                    .list_providers()?
                    .into_iter()
                    .find(|entry| entry.id == submitted_clone.id);

                let saved = db.save_provider_with_secrets(&submitted_clone, &cipher, now)?;
                let runtime_changed = previous
                    .as_ref()
                    .is_none_or(|prev| !is_provider_runtime_equal(prev, &saved.sanitized))
                    || saved.secrets_changed;

                Ok((previous, saved.sanitized, saved.redacted, runtime_changed))
            })
            .await?;

        self.invalidate_thought_level_memory_on_provider_update(
            &sanitized.id,
            previous.as_ref().and_then(|prev| prev.models.as_ref()),
            sanitized.models.as_ref(),
        );

        self.sync_provider_mcp_auto_allow(&sanitized);

        if let Ok(all) = self.list_providers().await {
            self.quota_service.sync_providers(all);
            if runtime_changed && redacted.enabled && is_subscription_quota_provider(&redacted) {
                self.quota_service.invalidate_provider(sanitized.id.clone());
            }
        } else if runtime_changed {
            self.quota_service.invalidate_provider(sanitized.id.clone());
        }

        self.host_events.emit(HostEvent::ProvidersChanged);

        Ok((redacted, runtime_changed))
    }

    pub async fn save_provider(
        &self,
        submitted: &ProviderConfig,
    ) -> Result<ProviderConfig, ChatError> {
        let (saved, runtime_changed) = self.upsert_provider_with_secrets(submitted).await?;
        if runtime_changed {
            self.invalidate_provider_pools(Some(&saved.id)).await;
        }
        Ok(saved)
    }

    /// Saves multiple provider configurations in a single database write pass, updating
    /// runtime caches and emitting `HostEvent::ProvidersChanged` once at the end.
    pub async fn save_providers_batch(
        &self,
        submitted: &[ProviderConfig],
    ) -> Result<Vec<ProviderConfig>, ChatError> {
        if submitted.is_empty() {
            return Ok(Vec::new());
        }

        let now = now_ms();
        let submitted_owned = submitted.to_vec();
        let cipher = Arc::clone(&self.cipher);

        let outcomes = self
            .db
            .write(move |db| {
                let existing = db.read().list_providers()?;
                let mut existing_by_id: BTreeMap<ProviderId, ProviderConfig> = existing
                    .into_iter()
                    .map(|entry| (entry.id.clone(), entry))
                    .collect();
                let mut results = Vec::with_capacity(submitted_owned.len());

                for item in &submitted_owned {
                    let previous = existing_by_id.remove(&item.id);
                    let saved = db.save_provider_with_secrets(item, &cipher, now)?;
                    let runtime_changed = previous
                        .as_ref()
                        .is_none_or(|prev| !is_provider_runtime_equal(prev, &saved.sanitized))
                        || saved.secrets_changed;
                    results.push((previous, saved.sanitized, saved.redacted, runtime_changed));
                }

                Ok(results)
            })
            .await?;
        let mut redacted_all = Vec::with_capacity(outcomes.len());

        let mut invalidated_pool_ids = Vec::new();
        let mut invalidated_quota_ids = Vec::new();

        for (previous, sanitized, redacted, runtime_changed) in outcomes {
            self.invalidate_thought_level_memory_on_provider_update(
                &sanitized.id,
                previous.as_ref().and_then(|prev| prev.models.as_ref()),
                sanitized.models.as_ref(),
            );

            self.sync_provider_mcp_auto_allow(&sanitized);

            if runtime_changed {
                invalidated_pool_ids.push(sanitized.id.clone());
                if redacted.enabled && is_subscription_quota_provider(&redacted) {
                    invalidated_quota_ids.push(sanitized.id);
                }
            }

            redacted_all.push(redacted);
        }

        if let Ok(all) = self.list_providers().await {
            self.quota_service.sync_providers(all);
        }

        for id in invalidated_quota_ids {
            self.quota_service.invalidate_provider(id);
        }

        for id in invalidated_pool_ids {
            self.invalidate_provider_pools(Some(&id)).await;
        }

        self.host_events.emit(HostEvent::ProvidersChanged);

        Ok(redacted_all)
    }

    pub async fn delete_provider(&self, provider_id: &ProviderId) -> Result<bool, ChatError> {
        let pid = provider_id.clone();

        let deleted = self
            .db
            .try_write(move |db| delete_provider_in_db(db, &pid))
            .await?;

        if deleted {
            self.invalidate_provider_pools(Some(provider_id)).await;
            self.quota_service.invalidate_provider(provider_id.clone());
            if let Ok(all) = self.list_providers().await {
                self.quota_service.sync_providers(all);
            }
            self.host_events.emit(HostEvent::ProvidersChanged);
        }

        Ok(deleted)
    }

    /// Enqueues a non-builtin provider deletion in FIFO DB order, refreshes quota metadata, and
    /// emits `HostEvent::ProvidersChanged` only after SQLite commits.
    pub fn delete_provider_detached(&self, provider_id: &ProviderId) {
        let pid = provider_id.clone();
        let quota_service = self.quota_service.clone();
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
            let deleted = match delete_provider_in_db(db, &pid) {
                Ok(deleted) => deleted,
                Err(ChatError::Storage(err)) => return Err(err),
                Err(_) => return Ok(()),
            };

            if deleted {
                quota_service.invalidate_provider(pid);
                if let Ok(all) = db.read().list_providers_redacted() {
                    quota_service.sync_providers(all);
                }
                host_events.emit(HostEvent::ProvidersChanged);
            }

            Ok(())
        });
    }

    pub async fn reset_builtin_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ProviderConfig, ChatError> {
        let template = builtin_provider_template(provider_id, None)?;
        let now = now_ms();
        let pid = provider_id.clone();

        let template = self
            .db
            .write(move |db| reset_builtin_provider_in_db(db, &pid, template, false, now))
            .await?;
        self.sync_provider_mcp_auto_allow(&template);
        self.invalidate_provider_pools(Some(provider_id)).await;

        self.quota_service.invalidate_provider(provider_id.clone());

        if let Ok(all) = self.list_providers().await {
            self.quota_service.sync_providers(all);
        }

        self.host_events.emit(HostEvent::ProvidersChanged);

        Ok(template)
    }

    /// Validates a built-in provider reset template, enqueues the DB reset and quota sync in FIFO
    /// order, and emits `HostEvent::ProvidersChanged` only after SQLite commits.
    pub fn reset_builtin_provider_detached(
        &self,
        provider_id: &ProviderId,
        existing_sort_order: Option<u32>,
    ) -> Result<ProviderConfig, ChatError> {
        let template = builtin_provider_template(provider_id, existing_sort_order)?;
        let now = now_ms();
        let pid = provider_id.clone();
        let template_write = template.clone();
        let keep_sort_order = existing_sort_order.is_some();
        let quota_service = self.quota_service.clone();
        let host_events = self.host_events.clone();

        self.db.write_detached(move |db| {
            let _ = reset_builtin_provider_in_db(db, &pid, template_write, keep_sort_order, now)?;
            quota_service.invalidate_provider(pid);

            if let Ok(all) = db.read().list_providers_redacted() {
                quota_service.sync_providers(all);
            }

            host_events.emit(HostEvent::ProvidersChanged);

            Ok(())
        });

        self.sync_provider_mcp_auto_allow(&template);

        Ok(template)
    }

    pub async fn get_global_env(&self) -> Result<Vec<ProviderEnvVar>, ChatError> {
        let env = self.db.read(|db| db.get_global_env_redacted()).await?;
        Ok(env)
    }

    pub async fn set_global_env(
        &self,
        submitted: &[ProviderEnvVar],
    ) -> Result<Vec<ProviderEnvVar>, ChatError> {
        let now = now_ms();
        let submitted_vec = submitted.to_vec();
        let cipher = Arc::clone(&self.cipher);
        let redacted = self
            .db
            .write(move |db| db.save_global_env_with_secrets(&submitted_vec, &cipher, now))
            .await?;
        self.invalidate_provider_pools(None).await;

        Ok(redacted)
    }

    pub async fn invalidate_provider_pools(&self, provider_id: Option<&ProviderId>) {
        if TokioHandle::try_current().is_err()
            && let Some(handle) = self.resolve_tokio_handle()
        {
            let factory = Arc::clone(&self.client_factory);
            let pid = provider_id.cloned();

            let _ = handle
                .spawn(async move {
                    factory.invalidate_provider_pools(pid.as_ref()).await;
                })
                .await;
        } else {
            self.client_factory
                .invalidate_provider_pools(provider_id)
                .await;
        }

        if let Some(pid) = provider_id {
            self.quota_service.invalidate_provider(pid.clone());
        } else if let Ok(all) = self.list_providers().await {
            for p in &all {
                self.quota_service.invalidate_provider(p.id.clone());
            }
            self.quota_service.sync_providers(all);
        }
    }

    pub async fn verify_provider_draft(
        &self,
        draft: &ProviderConfig,
    ) -> Result<ProviderStatusSnapshot, ChatError> {
        let draft_clone = draft.clone();
        let cipher = Arc::clone(&self.cipher);

        let (provider_secrets, global_env) = self
            .db
            .read(move |db| {
                Ok((
                    db.resolve_provider_secrets(&draft_clone, &cipher)?,
                    db.resolve_global_env(&cipher)?,
                ))
            })
            .await?;

        Ok(run_verify_provider_draft(draft, &provider_secrets, &global_env, true).await)
    }

    pub async fn probe_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ProviderStatusSnapshot, ChatError> {
        let pid = provider_id.clone();
        let cipher = Arc::clone(&self.cipher);

        let (provider, provider_secrets, global_env, cached_models) = self
            .db
            .read(move |db| {
                let Some(provider) = db
                    .list_providers()?
                    .into_iter()
                    .find(|entry| entry.id == pid)
                else {
                    return Ok(None);
                };

                let provider_secrets = db.resolve_provider_secrets(&provider, &cipher)?;
                let global_env = db.resolve_global_env(&cipher)?;
                let cached_models = db.get_provider_model_cache(&pid)?;

                Ok(Some((
                    provider,
                    provider_secrets,
                    global_env,
                    cached_models,
                )))
            })
            .await?
            .ok_or_else(|| {
                ChatError::not_found(format!("Provider '{}' not found", provider_id.as_str()))
            })?;
        let mut snapshot =
            run_verify_provider_draft(&provider, &provider_secrets, &global_env, false).await;
        snapshot.discovered_models = cached_models;

        Ok(snapshot)
    }

    pub async fn probe_all_providers(&self) -> Result<Vec<ProviderStatusSnapshot>, ChatError> {
        let cipher = Arc::clone(&self.cipher);

        let (providers, global_env, mut model_caches, secrets_by_provider) = self
            .db
            .read(move |db| {
                let providers = db.list_providers()?;
                let global_env = db.resolve_global_env(&cipher)?;
                let model_caches = db.list_provider_model_caches()?;
                let mut secrets_by_provider = BTreeMap::new();

                for provider in &providers {
                    let secrets = db.resolve_provider_secrets(provider, &cipher)?;
                    secrets_by_provider.insert(provider.id.clone(), secrets);
                }

                Ok((providers, global_env, model_caches, secrets_by_provider))
            })
            .await?;
        let global_env = Arc::new(global_env);
        let mut handles = Vec::with_capacity(providers.len());

        for provider in providers {
            let provider_secrets = secrets_by_provider
                .get(&provider.id)
                .cloned()
                .unwrap_or_default();
            let global_env_clone = Arc::clone(&global_env);
            let cached = model_caches.remove(&provider.id);

            handles.push(tokio::spawn(async move {
                let mut snap = run_verify_provider_draft(
                    &provider,
                    &provider_secrets,
                    &global_env_clone,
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
        let pid = provider_id.clone();
        let cipher = Arc::clone(&self.cipher);

        let (provider, effective_env, custom_api_key) = self
            .db
            .read(move |db| {
                let Some(provider) = db
                    .list_providers()?
                    .into_iter()
                    .find(|entry| entry.id == pid)
                else {
                    return Ok(None);
                };

                let provider_secrets = db.resolve_provider_secrets(&provider, &cipher)?;
                let global_env = db.resolve_global_env(&cipher)?;
                let effective_env =
                    resolve_effective_provider_env(&provider, &provider_secrets, &global_env);

                Ok(Some((
                    provider,
                    effective_env,
                    provider_secrets.custom_api_key,
                )))
            })
            .await?
            .ok_or_else(|| {
                ChatError::not_found(format!("Provider '{}' not found", provider_id.as_str()))
            })?;

        self.discover_and_cache_provider_models(provider, effective_env, custom_api_key)
            .await
    }

    pub async fn refresh_provider_models_for_draft(
        &self,
        draft: &ProviderConfig,
    ) -> Result<ModelDiscoveryOutcome, ChatError> {
        let draft_clone = draft.clone();
        let cipher = Arc::clone(&self.cipher);

        let (effective_env, custom_api_key) = self
            .db
            .read(move |db| {
                let provider_secrets = db.resolve_provider_secrets(&draft_clone, &cipher)?;
                let global_env = db.resolve_global_env(&cipher)?;
                let effective_env =
                    resolve_effective_provider_env(&draft_clone, &provider_secrets, &global_env);
                Ok((effective_env, provider_secrets.custom_api_key))
            })
            .await?;

        self.discover_and_cache_provider_models(draft.clone(), effective_env, custom_api_key)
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

        let endpoint_target = if provider_has_custom_endpoint(&provider) {
            let shell_env = LoginShellEnv::resolve_async().await;

            resolve_endpoint_target(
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
                    self.persist_discovered_models(&provider_id, &models)
                        .await?;

                    if provider_kind == ProviderType::Dsh {
                        self.invalidate_provider_pools(Some(&provider_id)).await;
                    }

                    return Ok(ModelDiscoveryOutcome {
                        models,
                        source: ModelDiscoverySource::CustomEndpoint,
                        endpoint_error: None,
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

        let cwd = env::temp_dir();
        let debug_log_path = self.resolve_debug_log_path(&provider);

        let cli_result = self
            .client_factory
            .discover_provider_models(ClientSpawnRequest {
                provider,
                cwd,
                additional_dirs: Vec::new(),
                env_overrides: effective_env.overrides,
                unset_env: effective_env.unset_env,
                mcp_servers: Vec::new(),
                mcp_bridge_binary: self.resolved_mcp_bridge_binary(),
                debug_log_path,
                discovered_models: Vec::new(),
                telemetry: None,
            })
            .await;

        let models = match (cli_result, &fallback_reason) {
            (Ok(models), _) => models,
            (Err(cli_err), Some(endpoint_err)) => {
                return Err(ChatError::internal(format!(
                    "Custom endpoint model discovery failed ({endpoint_err}); CLI fallback failed: {cli_err}"
                )));
            }
            (Err(cli_err), None) => return Err(cli_err),
        };

        self.persist_discovered_models(&provider_id, &models)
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
        })
    }

    async fn persist_discovered_models(
        &self,
        provider_id: &ProviderId,
        models: &[DiscoveredProviderModel],
    ) -> Result<(), ChatError> {
        if models.is_empty() {
            return Ok(());
        }

        let pid = provider_id.clone();
        let models_write = models.to_vec();
        let now = now_ms();
        self.db
            .write(move |db| db.set_provider_model_cache(&pid, &models_write, now))
            .await?;

        Ok(())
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

    pub(super) async fn resolve_provider_env(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(BTreeMap<String, String>, Vec<String>), ChatError> {
        let provider_clone = provider.clone();
        let cipher = Arc::clone(&self.cipher);

        let effective = self
            .db
            .read(move |db| {
                let provider_secrets = db.resolve_provider_secrets(&provider_clone, &cipher)?;
                let global_env = db.resolve_global_env(&cipher)?;

                Ok(resolve_effective_provider_env(
                    &provider_clone,
                    &provider_secrets,
                    &global_env,
                ))
            })
            .await?;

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
        let preserve_existing = provider_has_custom_endpoint(provider);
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
        Ok(self.db.write(ensure_default_providers_in_db).await?)
    }
}

fn delete_provider_in_db(db: &mut DbWrite<'_>, pid: &ProviderId) -> Result<bool, ChatError> {
    let providers = db.read().list_providers()?;

    if providers
        .iter()
        .find(|entry| &entry.id == pid)
        .is_some_and(|entry| entry.is_builtin)
    {
        return Err(ChatError::invalid_request(
            "Built-in providers cannot be deleted",
        ));
    }

    Ok(db.delete_provider(pid)?)
}

fn builtin_provider_template(
    provider_id: &ProviderId,
    existing_sort_order: Option<u32>,
) -> Result<ProviderConfig, ChatError> {
    let mut template = default_builtin_providers()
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
    if !sort_order_already_resolved
        && let Some(existing) = db
            .read()
            .list_providers()?
            .into_iter()
            .find(|entry| &entry.id == pid)
    {
        template.sort_order = existing.sort_order;
    }

    db.reset_provider_clearing_secrets(&template, now)?;

    Ok(template)
}

/// Seeds built-in providers inside a write transaction when the `providers` table is empty.
pub fn ensure_default_providers_in_db(
    db: &mut DbWrite<'_>,
) -> Result<Vec<ProviderConfig>, StorageError> {
    let existing = db.read().list_providers()?;

    if !existing.is_empty() {
        return Ok(existing);
    }

    let defaults = default_builtin_providers();
    let now = now_ms();

    db.transaction(|tx| {
        for provider in &defaults {
            tx.upsert_provider(provider, now)?;
        }
        Ok(())
    })?;

    Ok(defaults)
}

pub fn default_builtin_providers() -> Vec<ProviderConfig> {
    vec![
        ProviderConfig {
            id: ProviderId::from(BUILTIN_ANTIGRAVITY_PROVIDER_ID),
            name: "Antigravity".to_string(),
            icon: "antigravity".to_string(),
            accent_color: Some("#2f75c3".to_string()),
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Antigravity(AntigravityProviderOptions {
                binary_path: String::new(),
                allow_bypass_permissions: true,
                auto_allow_mcp_in_auto_mode: false,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        },
        ProviderConfig {
            id: ProviderId::from(BUILTIN_CLAUDE_CODE_PROVIDER_ID),
            name: "Claude Code".to_string(),
            icon: "claudecode".to_string(),
            accent_color: Some("#d97706".to_string()),
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Claude(ClaudeProviderOptions {
                binary_path: String::new(),
                config_dir: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 1,
        },
        ProviderConfig {
            id: ProviderId::from(BUILTIN_CODEX_PROVIDER_ID),
            name: "Codex".to_string(),
            icon: "codex".to_string(),
            accent_color: Some("#10b981".to_string()),
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Codex(CodexProviderOptions {
                binary_path: String::new(),
                home_path: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 2,
        },
        ProviderConfig {
            id: ProviderId::from(BUILTIN_DSH_PROVIDER_ID),
            name: "DeepSeek".to_string(),
            icon: "deepseek".to_string(),
            accent_color: Some("#6366f1".to_string()),
            enabled: true,
            is_builtin: true,
            options: ProviderOptions::Dsh(DshProviderOptions {
                binary_path: String::new(),
                home_path: String::new(),
                allow_bypass_permissions: true,
                extra_args: Vec::new(),
                debug_log: false,
                custom_api: None,
            }),
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 3,
        },
    ]
}
