use std::collections::{BTreeMap, HashMap};

use nmd_base::id::ProviderId;
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderType};
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};
use serde_json::{Value, json};
use tracing::warn;

use super::{DbRead, DbWrite, parse_validated_array_json, u64_to_i64};
use crate::error::StorageError;
use crate::provider::{
    PromptCacheTtl, ProviderConfig, ProviderEnvVar, ProviderModelSettings, ProviderOptions,
};
use crate::secret_cipher::{
    PROVIDER_CUSTOM_API_KEY_SECRET_NAME, ResolvedEnvVar, ResolvedProviderSecrets,
    SavedProviderSecrets, SecretCipher, SecretScope, prepare_custom_api_for_storage,
    prepare_env_vars_for_storage, redact_custom_api_for_client, redact_env_vars_for_client,
    resolve_stored_custom_api_key, resolve_stored_env_vars,
};

pub const GLOBAL_ENV_STATE_KEY: &str = "global_env";

const PROVIDER_SELECT_COLUMNS: &str = "id, kind, name, icon, accent_color, enabled, is_builtin,
  options_json, env_json, models_json, cache_ttl_json, sort_order";

fn serialize_provider_options(options: &ProviderOptions) -> Result<String, StorageError> {
    let tagged = serde_json::to_value(options)?;
    let config = tagged
        .get("config")
        .ok_or_else(|| StorageError::InvalidInput("missing serialized provider config".into()))?;
    Ok(serde_json::to_string(config)?)
}

fn deserialize_provider_options(
    ty: ProviderType,
    options_json: &str,
) -> Result<ProviderOptions, serde_json::Error> {
    let config: Value = serde_json::from_str(options_json)?;
    serde_json::from_value(json!({
        "driver": ty.as_str(),
        "config": config,
    }))
}

fn decode_provider_row(row: &Row<'_>) -> SqliteResult<Option<ProviderConfig>> {
    let id: String = row.get(0)?;
    let kind_raw: String = row.get(1)?;
    let name: String = row.get(2)?;
    let icon: String = row.get(3)?;
    let accent_color: Option<String> = row.get(4)?;
    let enabled: i64 = row.get(5)?;
    let is_builtin: i64 = row.get(6)?;
    let options_json: String = row.get(7)?;
    let env_json: String = row.get(8)?;
    let models_json: Option<String> = row.get(9)?;
    let cache_ttl_json: Option<String> = row.get(10)?;
    let sort_order: i64 = row.get(11)?;

    let Some(ty) = ProviderType::parse(&kind_raw) else {
        warn!(provider_id = %id, kind = %kind_raw, "skipping provider row with unknown kind");
        return Ok(None);
    };

    let options = match deserialize_provider_options(ty, &options_json) {
        Ok(options) => options,
        Err(error) => {
            warn!(provider_id = %id, %error, "skipping provider row with invalid options_json");
            return Ok(None);
        }
    };

    let env = parse_validated_array_json::<ProviderEnvVar>(Some(&env_json), "providers.env_json");

    let models = models_json.as_deref().and_then(|raw| {
        match serde_json::from_str::<ProviderModelSettings>(raw) {
            Ok(settings) => Some(settings),
            Err(error) => {
                warn!(provider_id = %id, %error, "ignoring corrupted providers.models_json");
                None
            }
        }
    });

    let prompt_cache_ttl = cache_ttl_json.as_deref().and_then(|raw| {
        match serde_json::from_str::<PromptCacheTtl>(raw) {
            Ok(ttl) => ttl.normalize(),
            Err(error) => {
                warn!(provider_id = %id, %error, "ignoring corrupted providers.cache_ttl_json");
                None
            }
        }
    });

    Ok(Some(ProviderConfig {
        id: ProviderId::from(id),
        name,
        icon,
        accent_color,
        enabled: enabled == 1,
        is_builtin: is_builtin == 1,
        options,
        env,
        models,
        prompt_cache_ttl,
        sort_order: sort_order.max(0) as u32,
    }))
}

impl DbRead<'_> {
    pub fn get_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<Option<ProviderConfig>, StorageError> {
        let sql = format!(
            "SELECT {PROVIDER_SELECT_COLUMNS}
             FROM providers
             WHERE id = ?1"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;
        let row = statement
            .query_row([provider_id.as_str()], decode_provider_row)
            .optional()?;

        Ok(row.flatten())
    }

    pub fn list_providers(&self) -> Result<Vec<ProviderConfig>, StorageError> {
        let sql = format!(
            "SELECT {PROVIDER_SELECT_COLUMNS}
             FROM providers
             ORDER BY sort_order ASC, id ASC"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;

        let mut rows = statement.query([])?;
        let mut providers = Vec::new();

        while let Some(row) = rows.next()? {
            if let Some(provider) = decode_provider_row(row)? {
                providers.push(provider);
            }
        }

        Ok(providers)
    }

    pub fn get_provider_model_cache(
        &self,
        provider_id: &ProviderId,
    ) -> Result<Option<Vec<DiscoveredProviderModel>>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT models_json FROM provider_model_cache WHERE provider_id = ?1",
        )?;
        let raw: Option<String> = statement
            .query_row([provider_id.as_str()], |row| row.get(0))
            .optional()?;

        Ok(raw.map(|models_json| {
            parse_validated_array_json::<DiscoveredProviderModel>(
                Some(&models_json),
                "provider_model_cache.models_json",
            )
        }))
    }

    pub fn list_provider_model_caches(
        &self,
    ) -> Result<BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("SELECT provider_id, models_json FROM provider_model_cache")?;
        let mut rows = statement.query([])?;
        let mut caches = BTreeMap::new();

        while let Some(row) = rows.next()? {
            let provider_id: String = row.get(0)?;
            let models_json: String = row.get(1)?;

            caches.insert(
                ProviderId::from(provider_id),
                parse_validated_array_json::<DiscoveredProviderModel>(
                    Some(&models_json),
                    "provider_model_cache.models_json",
                ),
            );
        }

        Ok(caches)
    }

    pub fn get_global_env(&self) -> Result<Vec<ProviderEnvVar>, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("SELECT value_json FROM app_state WHERE key = ?1")?;
        let raw: Option<String> = statement
            .query_row([GLOBAL_ENV_STATE_KEY], |row| row.get(0))
            .optional()?;

        Ok(parse_validated_array_json::<ProviderEnvVar>(
            raw.as_deref(),
            "app_state.global_env",
        ))
    }

    pub fn get_provider_redacted(
        &self,
        provider_id: &ProviderId,
    ) -> Result<Option<ProviderConfig>, StorageError> {
        let Some(mut provider) = self.get_provider(provider_id)? else {
            return Ok(None);
        };

        let secrets = self.list_provider_secrets(&provider.id)?;
        provider.env = redact_env_vars_for_client(&provider.env, &secrets);
        let redacted_api = redact_custom_api_for_client(provider.options.custom_api(), &secrets);
        provider.options.set_custom_api(redacted_api);

        Ok(Some(provider))
    }

    pub fn list_providers_redacted(&self) -> Result<Vec<ProviderConfig>, StorageError> {
        let mut providers = self.list_providers()?;
        let mut secrets_by_provider = self.list_all_provider_secrets()?;
        let empty = BTreeMap::new();

        for provider in &mut providers {
            let secrets = secrets_by_provider
                .remove(&provider.id)
                .unwrap_or_else(|| empty.clone());
            provider.env = redact_env_vars_for_client(&provider.env, &secrets);
            let redacted_api =
                redact_custom_api_for_client(provider.options.custom_api(), &secrets);
            provider.options.set_custom_api(redacted_api);
        }

        Ok(providers)
    }

    pub fn get_global_env_redacted(&self) -> Result<Vec<ProviderEnvVar>, StorageError> {
        let env = self.get_global_env()?;
        let secrets = self.list_global_secrets()?;
        Ok(redact_env_vars_for_client(&env, &secrets))
    }

    pub fn resolve_global_env(
        &self,
        cipher: &SecretCipher,
    ) -> Result<Vec<ResolvedEnvVar>, StorageError> {
        let env = self.get_global_env()?;
        let secrets = self.list_global_secrets()?;

        Ok(resolve_stored_env_vars(
            SecretScope::Global,
            &env,
            &secrets,
            cipher,
        ))
    }

    pub fn resolve_provider_secrets(
        &self,
        provider: &ProviderConfig,
        cipher: &SecretCipher,
    ) -> Result<ResolvedProviderSecrets, StorageError> {
        let secrets = self.list_provider_secrets(&provider.id)?;
        let scope = SecretScope::Provider(provider.id.as_str());

        let env_vars = resolve_stored_env_vars(scope, &provider.env, &secrets, cipher);
        let custom_api_key =
            resolve_stored_custom_api_key(scope, provider.options.custom_api(), &secrets, cipher);
        let custom_api_secret_stored = secrets.contains_key(PROVIDER_CUSTOM_API_KEY_SECRET_NAME);

        Ok(ResolvedProviderSecrets {
            env_vars,
            custom_api_key,
            custom_api_secret_stored,
        })
    }

    pub(crate) fn list_global_secrets(&self) -> Result<BTreeMap<String, Vec<u8>>, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("SELECT env_name, ciphertext FROM global_secrets")?;
        let mut rows = statement.query([])?;
        let mut secrets = BTreeMap::new();

        while let Some(row) = rows.next()? {
            let env_name: String = row.get(0)?;
            let ciphertext: Vec<u8> = row.get(1)?;
            secrets.insert(env_name, ciphertext);
        }

        Ok(secrets)
    }

    pub(crate) fn list_all_provider_secrets(
        &self,
    ) -> Result<HashMap<ProviderId, BTreeMap<String, Vec<u8>>>, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("SELECT provider_id, env_name, ciphertext FROM provider_secrets")?;
        let mut rows = statement.query([])?;
        let mut secrets: HashMap<ProviderId, BTreeMap<String, Vec<u8>>> = HashMap::new();

        while let Some(row) = rows.next()? {
            let provider_id: String = row.get(0)?;
            let env_name: String = row.get(1)?;
            let ciphertext: Vec<u8> = row.get(2)?;
            secrets
                .entry(ProviderId::from(provider_id))
                .or_default()
                .insert(env_name, ciphertext);
        }

        Ok(secrets)
    }

    pub(crate) fn list_provider_secrets(
        &self,
        provider_id: &ProviderId,
    ) -> Result<BTreeMap<String, Vec<u8>>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT env_name, ciphertext FROM provider_secrets WHERE provider_id = ?1",
        )?;
        let mut rows = statement.query([provider_id.as_str()])?;
        let mut secrets = BTreeMap::new();

        while let Some(row) = rows.next()? {
            let env_name: String = row.get(0)?;
            let ciphertext: Vec<u8> = row.get(1)?;
            secrets.insert(env_name, ciphertext);
        }

        Ok(secrets)
    }
}

impl DbWrite<'_> {
    pub fn upsert_provider(
        &mut self,
        provider: &ProviderConfig,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        let options_json = serialize_provider_options(&provider.options)?;
        let env_json = serde_json::to_string(&provider.env)?;

        let models_json = match &provider.models {
            Some(models) => Some(serde_json::to_string(models)?),
            None => None,
        };

        let cache_ttl_json = match provider
            .prompt_cache_ttl
            .and_then(PromptCacheTtl::normalize)
        {
            Some(ttl) => Some(serde_json::to_string(&ttl)?),
            None => None,
        };

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO providers (
               id, kind, name, icon, accent_color, enabled, is_builtin,
               options_json, env_json, models_json, cache_ttl_json, sort_order, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
               kind = excluded.kind,
               name = excluded.name,
               icon = excluded.icon,
               accent_color = excluded.accent_color,
               enabled = excluded.enabled,
               is_builtin = excluded.is_builtin,
               options_json = excluded.options_json,
               env_json = excluded.env_json,
               models_json = excluded.models_json,
               cache_ttl_json = excluded.cache_ttl_json,
               sort_order = excluded.sort_order,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            provider.id.as_str(),
            provider.ty().as_str(),
            provider.name,
            provider.icon,
            provider.accent_color.as_deref(),
            i64::from(provider.enabled),
            i64::from(provider.is_builtin),
            options_json,
            env_json,
            models_json.as_deref(),
            cache_ttl_json.as_deref(),
            i64::from(provider.sort_order),
            u64_to_i64(updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn delete_provider(&mut self, provider_id: &ProviderId) -> Result<bool, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("DELETE FROM providers WHERE id = ?1")?;
        let changes = statement.execute([provider_id.as_str()])?;
        Ok(changes > 0)
    }

    pub fn set_provider_model_cache(
        &mut self,
        provider_id: &ProviderId,
        models: &[DiscoveredProviderModel],
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        let models_json = serde_json::to_string(models)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO provider_model_cache (provider_id, models_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(provider_id) DO UPDATE SET
               models_json = excluded.models_json,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            provider_id.as_str(),
            models_json,
            u64_to_i64(updated_at_ms)
        ])?;

        Ok(())
    }

    pub fn set_global_env(
        &mut self,
        env: &[ProviderEnvVar],
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(GLOBAL_ENV_STATE_KEY, env, updated_at_ms)
    }

    /// Sanitizes and saves a provider alongside its encrypted sensitive env vars and custom API
    /// key in a single transaction, returning both the persisted sanitized config and a client-safe
    /// redacted view.
    pub fn save_provider_with_secrets(
        &mut self,
        submitted: &ProviderConfig,
        cipher: &SecretCipher,
        updated_at_ms: u64,
    ) -> Result<SavedProviderSecrets, StorageError> {
        let existing_secrets = self.read().list_provider_secrets(&submitted.id)?;
        let scope = SecretScope::Provider(submitted.id.as_str());
        let mut prepared =
            prepare_env_vars_for_storage(scope, &submitted.env, &existing_secrets, cipher)?;

        let sanitized_api = prepare_custom_api_for_storage(
            scope,
            submitted.options.custom_api(),
            &existing_secrets,
            &mut prepared.encrypted_secrets,
            cipher,
        )?;

        let mut sanitized = submitted.clone();
        sanitized.env = prepared.sanitized_env;
        sanitized.options.set_custom_api(sanitized_api);

        let secrets_changed = prepared.encrypted_secrets != existing_secrets;
        self.transaction(|tx| {
            tx.upsert_provider(&sanitized, updated_at_ms)?;
            tx.replace_provider_secrets(&submitted.id, &prepared.encrypted_secrets, updated_at_ms)
        })?;
        let mut redacted = sanitized.clone();
        redacted.env = redact_env_vars_for_client(&redacted.env, &prepared.encrypted_secrets);
        let redacted_api = redact_custom_api_for_client(
            redacted.options.custom_api(),
            &prepared.encrypted_secrets,
        );
        redacted.options.set_custom_api(redacted_api);

        Ok(SavedProviderSecrets {
            sanitized,
            redacted,
            secrets_changed,
        })
    }

    /// Sanitizes and saves global environment variables alongside their encrypted secrets in a
    /// single transaction, returning the client-safe redacted view.
    pub fn save_global_env_with_secrets(
        &mut self,
        submitted: &[ProviderEnvVar],
        cipher: &SecretCipher,
        updated_at_ms: u64,
    ) -> Result<Vec<ProviderEnvVar>, StorageError> {
        let existing_secrets = self.read().list_global_secrets()?;

        let prepared = prepare_env_vars_for_storage(
            SecretScope::Global,
            submitted,
            &existing_secrets,
            cipher,
        )?;

        self.transaction(|tx| {
            tx.set_global_env(&prepared.sanitized_env, updated_at_ms)?;
            tx.replace_global_secrets(&prepared.encrypted_secrets, updated_at_ms)
        })?;

        Ok(redact_env_vars_for_client(
            &prepared.sanitized_env,
            &prepared.encrypted_secrets,
        ))
    }

    /// Upserts a provider configuration and removes all stored secrets for that provider in one
    /// transaction (used when resetting a built-in provider to factory defaults).
    pub fn reset_provider_clearing_secrets(
        &mut self,
        provider: &ProviderConfig,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.transaction(|tx| {
            tx.upsert_provider(provider, updated_at_ms)?;
            tx.delete_provider_secrets(&provider.id)
        })
    }

    pub(crate) fn replace_global_secrets(
        &mut self,
        secrets: &BTreeMap<String, Vec<u8>>,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.transaction(|tx| {
            tx.raw()
                .prepare_cached("DELETE FROM global_secrets")?
                .execute([])?;

            if secrets.is_empty() {
                return Ok(());
            }

            let mut insert_stmt = tx.raw().prepare_cached(
                "INSERT INTO global_secrets (env_name, ciphertext, updated_at_ms)
                 VALUES (?1, ?2, ?3)",
            )?;
            let updated_at = u64_to_i64(updated_at_ms);

            for (env_name, ciphertext) in secrets {
                insert_stmt.execute(params![env_name, ciphertext, updated_at])?;
            }

            Ok(())
        })
    }

    pub(crate) fn replace_provider_secrets(
        &mut self,
        provider_id: &ProviderId,
        secrets: &BTreeMap<String, Vec<u8>>,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.transaction(|tx| {
            let mut delete_stmt = tx
                .raw()
                .prepare_cached("DELETE FROM provider_secrets WHERE provider_id = ?1")?;
            delete_stmt.execute([provider_id.as_str()])?;

            if secrets.is_empty() {
                return Ok(());
            }

            let mut insert_stmt = tx.raw().prepare_cached(
                "INSERT INTO provider_secrets (provider_id, env_name, ciphertext, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            let updated_at = u64_to_i64(updated_at_ms);

            for (env_name, ciphertext) in secrets {
                insert_stmt.execute(params![
                    provider_id.as_str(),
                    env_name,
                    ciphertext,
                    updated_at
                ])?;
            }

            Ok(())
        })
    }

    pub(crate) fn delete_provider_secrets(
        &mut self,
        provider_id: &ProviderId,
    ) -> Result<(), StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("DELETE FROM provider_secrets WHERE provider_id = ?1")?;
        statement.execute([provider_id.as_str()])?;
        Ok(())
    }
}
