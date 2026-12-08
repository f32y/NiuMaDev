use std::collections::BTreeMap;

use nmt_protocol::id::ProviderId;
use nmt_protocol::provider::{
    DiscoveredProviderModel, PromptCacheTtl, ProviderConfig, ProviderEnvVar, ProviderModelSettings,
    ProviderOptions,
};
use rusqlite::{OptionalExtension, Row, params};
use serde_json::{Map, Value};

use super::{SqliteDatabase, parse_validated_array_json, u64_to_i64};
use crate::error::StorageError;

const GLOBAL_ENV_STATE_KEY: &str = "global_env";

fn parse_provider_options(driver: &str, config_json: &str) -> Option<ProviderOptions> {
    let config_value: Value = serde_json::from_str(config_json).ok()?;

    let mut wrapper = Map::new();

    wrapper.insert("driver".to_string(), Value::String(driver.to_string()));
    wrapper.insert("config".to_string(), config_value);

    serde_json::from_value(Value::Object(wrapper)).ok()
}

fn serialize_provider_inner_config(options: &ProviderOptions) -> Result<String, StorageError> {
    let json = match options {
        ProviderOptions::Antigravity(inner) => serde_json::to_string(inner)?,
        ProviderOptions::Claude(inner) => serde_json::to_string(inner)?,
        ProviderOptions::Codex(inner) => serde_json::to_string(inner)?,
        ProviderOptions::Dsh(inner) => serde_json::to_string(inner)?,
        ProviderOptions::Acp(inner) => serde_json::to_string(inner)?,
    };

    Ok(json)
}

fn parse_prompt_cache_ttl(raw: Option<&str>) -> Option<PromptCacheTtl> {
    let parsed: PromptCacheTtl = serde_json::from_str(raw?).ok()?;

    parsed.normalize()
}

fn map_provider_row(row: &Row<'_>) -> Result<Option<ProviderConfig>, rusqlite::Error> {
    let id: String = row.get(0)?;
    let driver: String = row.get(1)?;
    let name: String = row.get(2)?;
    let icon: String = row.get(3)?;
    let accent_color: Option<String> = row.get(4)?;
    let enabled: i64 = row.get(5)?;
    let is_builtin: i64 = row.get(6)?;
    let config_json: String = row.get(7)?;
    let env_json: String = row.get(8)?;
    let models_json: Option<String> = row.get(9)?;
    let cache_ttl_json: Option<String> = row.get(10)?;
    let sort_order: i64 = row.get(11)?;

    let Some(options) = parse_provider_options(&driver, &config_json) else {
        return Ok(None);
    };

    let models = models_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<ProviderModelSettings>(raw).ok());

    let prompt_cache_ttl = parse_prompt_cache_ttl(cache_ttl_json.as_deref());
    let env = parse_validated_array_json::<ProviderEnvVar>(Some(&env_json));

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

impl SqliteDatabase {
    pub fn get_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<Option<ProviderConfig>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, driver, name, icon, accent_color, enabled, is_builtin,
                    config_json, env_json, models_json, cache_ttl_json, sort_order
             FROM providers
             WHERE id = ?1",
        )?;

        Ok(statement
            .query_row([provider_id.as_str()], map_provider_row)
            .optional()?
            .flatten())
    }

    pub fn list_providers(&self) -> Result<Vec<ProviderConfig>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, driver, name, icon, accent_color, enabled, is_builtin,
                    config_json, env_json, models_json, cache_ttl_json, sort_order
             FROM providers
             ORDER BY sort_order ASC, updated_at_ms ASC",
        )?;

        let mut rows = statement.query([])?;
        let mut providers = Vec::new();

        while let Some(row) = rows.next()? {
            if let Some(provider) = map_provider_row(row)? {
                providers.push(provider);
            }
        }

        Ok(providers)
    }

    pub fn upsert_provider(
        &self,
        provider: &ProviderConfig,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        let config_json = serialize_provider_inner_config(&provider.options)?;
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

        let mut statement = self.conn.prepare_cached(
            "INSERT INTO providers (
               id, driver, name, icon, accent_color, enabled, is_builtin,
               config_json, env_json, models_json, cache_ttl_json, sort_order, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
               driver = excluded.driver,
               name = excluded.name,
               icon = excluded.icon,
               accent_color = excluded.accent_color,
               enabled = excluded.enabled,
               is_builtin = excluded.is_builtin,
               config_json = excluded.config_json,
               env_json = excluded.env_json,
               models_json = excluded.models_json,
               cache_ttl_json = excluded.cache_ttl_json,
               sort_order = excluded.sort_order,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            provider.id.as_str(),
            provider.kind().as_str(),
            provider.name,
            provider.icon,
            provider.accent_color.as_deref(),
            i64::from(provider.enabled),
            i64::from(provider.is_builtin),
            config_json,
            env_json,
            models_json.as_deref(),
            cache_ttl_json.as_deref(),
            i64::from(provider.sort_order),
            u64_to_i64(updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn delete_provider(&self, provider_id: &ProviderId) -> Result<bool, StorageError> {
        self.savepoint(|| {
            let mut delete_secrets = self
                .conn
                .prepare_cached("DELETE FROM provider_secrets WHERE owner_id = ?1")?;

            delete_secrets.execute([provider_id.as_str()])?;

            let mut delete_cache = self
                .conn
                .prepare_cached("DELETE FROM provider_model_cache WHERE provider_id = ?1")?;

            delete_cache.execute([provider_id.as_str()])?;

            let mut delete_row = self
                .conn
                .prepare_cached("DELETE FROM providers WHERE id = ?1")?;

            let changes = delete_row.execute([provider_id.as_str()])?;

            Ok(changes > 0)
        })
    }

    pub fn list_provider_model_caches(
        &self,
    ) -> Result<BTreeMap<ProviderId, Vec<DiscoveredProviderModel>>, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT provider_id, models_json FROM provider_model_cache")?;

        let mut rows = statement.query([])?;
        let mut caches = BTreeMap::new();

        while let Some(row) = rows.next()? {
            let provider_id: String = row.get(0)?;
            let models_json: String = row.get(1)?;

            caches.insert(
                ProviderId::from(provider_id),
                parse_validated_array_json::<DiscoveredProviderModel>(Some(&models_json)),
            );
        }

        Ok(caches)
    }

    pub fn set_provider_model_cache(
        &self,
        provider_id: &ProviderId,
        models: &[DiscoveredProviderModel],
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        let models_json = serde_json::to_string(models)?;

        let mut statement = self.conn.prepare_cached(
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

    pub fn delete_provider_model_cache(
        &self,
        provider_id: &ProviderId,
    ) -> Result<(), StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("DELETE FROM provider_model_cache WHERE provider_id = ?1")?;

        statement.execute([provider_id.as_str()])?;

        Ok(())
    }

    pub fn get_global_env(&self) -> Result<Vec<ProviderEnvVar>, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT value_json FROM app_state WHERE key = ?1")?;

        let raw: Option<String> = statement
            .query_row([GLOBAL_ENV_STATE_KEY], |row| row.get(0))
            .optional()?;

        Ok(parse_validated_array_json::<ProviderEnvVar>(raw.as_deref()))
    }

    pub fn set_global_env(
        &self,
        env: &[ProviderEnvVar],
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(GLOBAL_ENV_STATE_KEY, env, updated_at_ms)
    }

    pub fn list_provider_secrets(
        &self,
        owner_id: &str,
    ) -> Result<BTreeMap<String, Vec<u8>>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT env_name, ciphertext FROM provider_secrets WHERE owner_id = ?1",
        )?;

        let mut rows = statement.query([owner_id])?;
        let mut secrets = BTreeMap::new();

        while let Some(row) = rows.next()? {
            let env_name: String = row.get(0)?;
            let ciphertext: Vec<u8> = row.get(1)?;

            secrets.insert(env_name, ciphertext);
        }

        Ok(secrets)
    }

    pub fn replace_provider_secrets(
        &self,
        owner_id: &str,
        secrets: &BTreeMap<String, Vec<u8>>,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.savepoint(|| {
            let mut delete_stmt = self
                .conn
                .prepare_cached("DELETE FROM provider_secrets WHERE owner_id = ?1")?;

            delete_stmt.execute([owner_id])?;

            if secrets.is_empty() {
                return Ok(());
            }

            let mut insert_stmt = self.conn.prepare_cached(
                "INSERT INTO provider_secrets (owner_id, env_name, ciphertext, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;

            let updated_at = u64_to_i64(updated_at_ms);

            for (env_name, ciphertext) in secrets {
                insert_stmt.execute(params![owner_id, env_name, ciphertext, updated_at])?;
            }

            Ok(())
        })
    }

    pub fn delete_provider_secrets(&self, owner_id: &str) -> Result<(), StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("DELETE FROM provider_secrets WHERE owner_id = ?1")?;

        statement.execute([owner_id])?;

        Ok(())
    }
}
