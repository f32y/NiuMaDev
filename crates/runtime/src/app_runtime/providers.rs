//! Provider CRUD, secret encryption, pool invalidation, status probing, model discovery, and defaults.

use std::collections::BTreeMap;
use std::env;
use std::sync::Arc;

use nmd_protocol::chat::ChatConfigOption;
use nmd_protocol::id::ProviderId;
use nmd_protocol::provider::{
    AntigravityProviderOptions, BUILTIN_ANTIGRAVITY_PROVIDER_ID, BUILTIN_CLAUDE_CODE_PROVIDER_ID,
    BUILTIN_CODEX_PROVIDER_ID, BUILTIN_DSH_PROVIDER_ID, ClaudeProviderOptions,
    CodexProviderOptions, DiscoveredProviderModel, DshProviderOptions, ProviderConfig,
    ProviderEnvVar, ProviderOptions, ProviderStatusSnapshot,
};
use nmd_storage::secret_cipher::{
    SecretScope, prepare_custom_api_for_storage, prepare_env_vars_for_storage,
    redact_custom_api_for_client, redact_env_vars_for_client,
};
use nmd_storage::{CoalesceKey, DbWrite, StorageError};

use super::AppRuntime;
use crate::client_factory::ClientSpawnRequest;
use crate::error::RuntimeError;
use crate::host_events::HostEvent;
use crate::provider_ops::{
    extract_discovered_models_from_config_options, is_provider_runtime_equal,
    resolve_effective_provider_env, verify_provider_draft as run_verify_provider_draft,
};
use crate::time::now_ms;

impl AppRuntime {
    pub async fn list_providers(&self) -> Result<Vec<ProviderConfig>, RuntimeError> {
        let providers = self
            .db
            .read(|db| {
                let mut providers = db.list_providers()?;

                for provider in &mut providers {
                    let secrets = db.list_provider_secrets(&provider.id)?;

                    provider.env = redact_env_vars_for_client(&provider.env, &secrets);
                }

                Ok(providers)
            })
            .await?;

        Ok(providers)
    }

    pub async fn upsert_provider(&self, provider: &ProviderConfig) -> Result<(), RuntimeError> {
        let _ = self.upsert_provider_with_secrets(provider).await?;

        Ok(())
    }

    /// Saves a provider configuration, encrypting sensitive environment variables while
    /// preserving existing ciphertexts for untouched redacted entries. Returns the saved
    /// redacted configuration and whether runtime-relevant settings changed.
    pub async fn upsert_provider_with_secrets(
        &self,
        submitted: &ProviderConfig,
    ) -> Result<(ProviderConfig, bool), RuntimeError> {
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

                let existing_secrets = db.read().list_provider_secrets(&submitted_clone.id)?;

                let mut prepared = prepare_env_vars_for_storage(
                    SecretScope::Provider(submitted_clone.id.as_str()),
                    &submitted_clone.env,
                    &existing_secrets,
                    &cipher,
                )?;

                let sanitized_api = prepare_custom_api_for_storage(
                    SecretScope::Provider(submitted_clone.id.as_str()),
                    submitted_clone.options.custom_api(),
                    &existing_secrets,
                    &mut prepared.encrypted_secrets,
                    &cipher,
                )?;

                let mut sanitized = submitted_clone.clone();

                sanitized.env = prepared.sanitized_env;
                sanitized.options.set_custom_api(sanitized_api);

                let runtime_changed = previous
                    .as_ref()
                    .is_none_or(|prev| !is_provider_runtime_equal(prev, &sanitized))
                    || prepared.encrypted_secrets != existing_secrets;

                db.transaction(|tx| {
                    tx.upsert_provider(&sanitized, now)?;
                    tx.replace_provider_secrets(
                        &submitted_clone.id,
                        &prepared.encrypted_secrets,
                        now,
                    )
                })?;

                let mut redacted = sanitized.clone();

                redacted.env =
                    redact_env_vars_for_client(&redacted.env, &prepared.encrypted_secrets);

                let redacted_api = redact_custom_api_for_client(
                    redacted.options.custom_api(),
                    &prepared.encrypted_secrets,
                );

                redacted.options.set_custom_api(redacted_api);

                Ok((previous, sanitized, redacted, runtime_changed))
            })
            .await?;

        self.invalidate_thought_level_memory_on_provider_update(
            &sanitized.id,
            previous.as_ref().and_then(|prev| prev.models.as_ref()),
            sanitized.models.as_ref(),
        );

        self.sync_provider_mcp_auto_allow(&sanitized);

        self.host_events.emit(HostEvent::ProvidersChanged);

        Ok((redacted, runtime_changed))
    }

    pub async fn save_provider(
        &self,
        submitted: &ProviderConfig,
    ) -> Result<ProviderConfig, RuntimeError> {
        let (saved, runtime_changed) = self.upsert_provider_with_secrets(submitted).await?;

        if runtime_changed {
            self.invalidate_provider_pools(Some(&saved.id)).await;
        }

        Ok(saved)
    }

    pub async fn delete_provider(&self, provider_id: &ProviderId) -> Result<bool, RuntimeError> {
        let pid = provider_id.clone();

        let deleted = self
            .db
            .write(move |db| {
                let providers = db.read().list_providers()?;

                if providers
                    .iter()
                    .find(|entry| entry.id == pid)
                    .is_some_and(|entry| entry.is_builtin)
                {
                    return Ok(Err(RuntimeError::invalid_request(
                        "Built-in providers cannot be deleted",
                    )));
                }

                Ok(Ok(db.delete_provider(&pid)?))
            })
            .await??;

        if deleted {
            self.invalidate_provider_pools(Some(provider_id)).await;

            self.host_events.emit(HostEvent::ProvidersChanged);
        }

        Ok(deleted)
    }

    pub async fn reset_builtin_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ProviderConfig, RuntimeError> {
        let template = default_builtin_providers()
            .into_iter()
            .find(|entry| &entry.id == provider_id)
            .ok_or_else(|| {
                RuntimeError::not_found(format!(
                    "Built-in provider '{}' not found",
                    provider_id.as_str()
                ))
            })?;

        let now = now_ms();
        let pid = provider_id.clone();

        let template = self
            .db
            .write(move |db| {
                let mut template = template;

                if let Some(existing) = db
                    .read()
                    .list_providers()?
                    .into_iter()
                    .find(|entry| entry.id == pid)
                {
                    template.sort_order = existing.sort_order;
                }

                db.transaction(|tx| {
                    tx.upsert_provider(&template, now)?;
                    tx.delete_provider_secrets(&pid)
                })?;

                Ok(template)
            })
            .await?;

        self.sync_provider_mcp_auto_allow(&template);
        self.invalidate_provider_pools(Some(provider_id)).await;

        self.host_events.emit(HostEvent::ProvidersChanged);

        Ok(template)
    }

    pub async fn get_global_env(&self) -> Result<Vec<ProviderEnvVar>, RuntimeError> {
        let env = self
            .db
            .read(|db| {
                let env = db.get_global_env()?;
                let secrets = db.list_global_secrets()?;

                Ok(redact_env_vars_for_client(&env, &secrets))
            })
            .await?;

        Ok(env)
    }

    pub async fn set_global_env(
        &self,
        submitted: &[ProviderEnvVar],
    ) -> Result<Vec<ProviderEnvVar>, RuntimeError> {
        let now = now_ms();
        let submitted_vec = submitted.to_vec();
        let cipher = Arc::clone(&self.cipher);

        let redacted = self
            .db
            .write(move |db| {
                let existing_secrets = db.read().list_global_secrets()?;

                let prepared = prepare_env_vars_for_storage(
                    SecretScope::Global,
                    &submitted_vec,
                    &existing_secrets,
                    &cipher,
                )?;

                db.transaction(|tx| {
                    tx.set_global_env(&prepared.sanitized_env, now)?;
                    tx.replace_global_secrets(&prepared.encrypted_secrets, now)
                })?;

                Ok(redact_env_vars_for_client(
                    &prepared.sanitized_env,
                    &prepared.encrypted_secrets,
                ))
            })
            .await?;

        self.invalidate_provider_pools(None).await;

        Ok(redacted)
    }

    pub async fn invalidate_provider_pools(&self, provider_id: Option<&ProviderId>) {
        self.client_factory
            .invalidate_provider_pools(provider_id)
            .await;
    }

    pub async fn verify_provider_draft(
        &self,
        draft: &ProviderConfig,
    ) -> Result<ProviderStatusSnapshot, RuntimeError> {
        let pid = draft.id.clone();

        let (provider_secrets, global_env, global_secrets) = self
            .db
            .read(move |db| {
                Ok((
                    db.list_provider_secrets(&pid)?,
                    db.get_global_env()?,
                    db.list_global_secrets()?,
                ))
            })
            .await?;

        Ok(run_verify_provider_draft(
            draft,
            &provider_secrets,
            &global_env,
            &global_secrets,
            &self.cipher,
            true,
        )
        .await)
    }

    pub async fn probe_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ProviderStatusSnapshot, RuntimeError> {
        let pid = provider_id.clone();

        let (provider, provider_secrets, global_env, global_secrets, cached_models) = self
            .db
            .read(move |db| {
                let Some(provider) = db
                    .list_providers()?
                    .into_iter()
                    .find(|entry| entry.id == pid)
                else {
                    return Ok(None);
                };

                let provider_secrets = db.list_provider_secrets(&pid)?;
                let global_env = db.get_global_env()?;
                let global_secrets = db.list_global_secrets()?;
                let cached_models = db.list_provider_model_caches()?.remove(&pid);

                Ok(Some((
                    provider,
                    provider_secrets,
                    global_env,
                    global_secrets,
                    cached_models,
                )))
            })
            .await?
            .ok_or_else(|| {
                RuntimeError::not_found(format!("Provider '{}' not found", provider_id.as_str()))
            })?;

        let mut snapshot = run_verify_provider_draft(
            &provider,
            &provider_secrets,
            &global_env,
            &global_secrets,
            &self.cipher,
            false,
        )
        .await;

        snapshot.discovered_models = cached_models;

        Ok(snapshot)
    }

    pub async fn probe_all_providers(&self) -> Result<Vec<ProviderStatusSnapshot>, RuntimeError> {
        let (providers, global_env, global_secrets, mut model_caches, secrets_by_provider) = self
            .db
            .read(|db| {
                let providers = db.list_providers()?;
                let global_env = db.get_global_env()?;
                let global_secrets = db.list_global_secrets()?;
                let model_caches = db.list_provider_model_caches()?;

                let mut secrets_by_provider = BTreeMap::new();

                for provider in &providers {
                    let secrets = db.list_provider_secrets(&provider.id)?;

                    secrets_by_provider.insert(provider.id.clone(), secrets);
                }

                Ok((
                    providers,
                    global_env,
                    global_secrets,
                    model_caches,
                    secrets_by_provider,
                ))
            })
            .await?;

        let mut handles = Vec::with_capacity(providers.len());

        for provider in providers {
            let provider_secrets = secrets_by_provider
                .get(&provider.id)
                .cloned()
                .unwrap_or_default();

            let global_env_clone = global_env.clone();
            let global_secrets_clone = global_secrets.clone();
            let cipher = Arc::clone(&self.cipher);
            let cached = model_caches.remove(&provider.id);

            handles.push(tokio::spawn(async move {
                let mut snap = run_verify_provider_draft(
                    &provider,
                    &provider_secrets,
                    &global_env_clone,
                    &global_secrets_clone,
                    &cipher,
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
    ) -> Result<Vec<DiscoveredProviderModel>, RuntimeError> {
        let pid = provider_id.clone();
        let cipher = Arc::clone(&self.cipher);

        let (provider, effective_env) = self
            .db
            .read(move |db| {
                let Some(provider) = db
                    .list_providers()?
                    .into_iter()
                    .find(|entry| entry.id == pid)
                else {
                    return Ok(None);
                };

                let provider_secrets = db.list_provider_secrets(&pid)?;
                let global_env = db.get_global_env()?;
                let global_secrets = db.list_global_secrets()?;

                let effective_env = resolve_effective_provider_env(
                    &provider,
                    &provider_secrets,
                    &global_env,
                    &global_secrets,
                    &cipher,
                );

                Ok(Some((provider, effective_env)))
            })
            .await?
            .ok_or_else(|| {
                RuntimeError::not_found(format!("Provider '{}' not found", provider_id.as_str()))
            })?;

        let cwd = env::temp_dir();

        let debug_log_path = self.resolve_debug_log_path(&provider);

        let models = self
            .client_factory
            .discover_provider_models(ClientSpawnRequest {
                provider,
                cwd,
                additional_dirs: Vec::new(),
                env_overrides: effective_env.overrides,
                unset_env: effective_env.unset_env,
                mcp_servers: Vec::new(),
                mcp_bridge_binary: self.mcp_bridge_binary.clone(),
                debug_log_path,
            })
            .await?;

        if !models.is_empty() {
            let pid = provider_id.clone();
            let models_write = models.clone();
            let now = now_ms();

            self.db
                .write(move |db| db.set_provider_model_cache(&pid, &models_write, now))
                .await?;
        }

        Ok(models)
    }

    pub(super) async fn resolve_provider_env(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(BTreeMap<String, String>, Vec<String>), RuntimeError> {
        let provider_clone = provider.clone();
        let cipher = Arc::clone(&self.cipher);

        let effective = self
            .db
            .read(move |db| {
                let provider_secrets = db.list_provider_secrets(&provider_clone.id)?;
                let global_env = db.get_global_env()?;
                let global_secrets = db.list_global_secrets()?;

                Ok(resolve_effective_provider_env(
                    &provider_clone,
                    &provider_secrets,
                    &global_env,
                    &global_secrets,
                    &cipher,
                ))
            })
            .await?;

        Ok((effective.overrides, effective.unset_env))
    }

    pub(super) fn cache_discovered_models_from_slots(
        &self,
        provider_id: &ProviderId,
        config_options: &[ChatConfigOption],
    ) {
        let discovered = extract_discovered_models_from_config_options(config_options);

        if !discovered.is_empty() {
            let pid = provider_id.clone();
            let now = now_ms();

            self.db
                .write_coalesced(CoalesceKey::ProviderModelCache(pid.clone()), move |db| {
                    let _ = db.set_provider_model_cache(&pid, &discovered, now);
                    Ok(())
                });
        }
    }

    pub async fn ensure_default_providers(&self) -> Result<Vec<ProviderConfig>, RuntimeError> {
        Ok(self.db.write(ensure_default_providers_in_db).await?)
    }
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
