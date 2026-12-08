use std::collections::BTreeMap;

use nmt_protocol::id::ProviderId;
use nmt_protocol::provider::{
    AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions, CodexProviderOptions,
    DiscoveredProviderModel, DshProviderOptions, PromptCacheTtl, ProviderConfig, ProviderEnvVar,
    ProviderKind, ProviderModelSettings, ProviderOptions,
};
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};
use tracing::warn;

use super::{SqliteDatabase, parse_validated_array_json, u64_to_i64};
use crate::error::StorageError;

pub const GLOBAL_ENV_STATE_KEY: &str = "global_env";

const PROVIDER_SELECT_COLUMNS: &str = "id, kind, name, icon, accent_color, enabled, is_builtin,
  options_json, env_json, models_json, cache_ttl_json, sort_order";

fn serialize_provider_options(options: &ProviderOptions) -> Result<String, StorageError> {
    let json = match options {
        ProviderOptions::Antigravity(inner) => serde_json::to_string(inner)?,
        ProviderOptions::Claude(inner) => serde_json::to_string(inner)?,
        ProviderOptions::Codex(inner) => serde_json::to_string(inner)?,
        ProviderOptions::Dsh(inner) => serde_json::to_string(inner)?,
        ProviderOptions::Acp(inner) => serde_json::to_string(inner)?,
    };

    Ok(json)
}

fn deserialize_provider_options(
    kind: ProviderKind,
    options_json: &str,
) -> Result<ProviderOptions, serde_json::Error> {
    match kind {
        ProviderKind::Antigravity => Ok(ProviderOptions::Antigravity(serde_json::from_str::<
            AntigravityProviderOptions,
        >(options_json)?)),
        ProviderKind::Claude => Ok(ProviderOptions::Claude(serde_json::from_str::<
            ClaudeProviderOptions,
        >(options_json)?)),
        ProviderKind::Codex => Ok(ProviderOptions::Codex(serde_json::from_str::<
            CodexProviderOptions,
        >(options_json)?)),
        ProviderKind::Dsh => Ok(ProviderOptions::Dsh(serde_json::from_str::<
            DshProviderOptions,
        >(options_json)?)),
        ProviderKind::Acp => Ok(ProviderOptions::Acp(serde_json::from_str::<
            AcpProviderOptions,
        >(options_json)?)),
    }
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

    let Some(kind) = ProviderKind::parse(&kind_raw) else {
        warn!(provider_id = %id, kind = %kind_raw, "skipping provider row with unknown kind");

        return Ok(None);
    };

    let options = match deserialize_provider_options(kind, &options_json) {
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

impl SqliteDatabase {
    pub fn get_provider(
        &self,
        provider_id: &ProviderId,
    ) -> Result<Option<ProviderConfig>, StorageError> {
        let sql = format!(
            "SELECT {PROVIDER_SELECT_COLUMNS}
             FROM providers
             WHERE id = ?1"
        );

        let mut statement = self.conn.prepare_cached(&sql)?;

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

        let mut statement = self.conn.prepare_cached(&sql)?;

        let mut rows = statement.query([])?;
        let mut providers = Vec::new();

        while let Some(row) = rows.next()? {
            if let Some(provider) = decode_provider_row(row)? {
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

        let mut statement = self.conn.prepare_cached(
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
            provider.kind().as_str(),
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

    pub fn delete_provider(&self, provider_id: &ProviderId) -> Result<bool, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("DELETE FROM providers WHERE id = ?1")?;

        let changes = statement.execute([provider_id.as_str()])?;

        Ok(changes > 0)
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
                parse_validated_array_json::<DiscoveredProviderModel>(
                    Some(&models_json),
                    "provider_model_cache.models_json",
                ),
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

        Ok(parse_validated_array_json::<ProviderEnvVar>(
            raw.as_deref(),
            "app_state.global_env",
        ))
    }

    pub fn set_global_env(
        &self,
        env: &[ProviderEnvVar],
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.write_app_state_value(GLOBAL_ENV_STATE_KEY, env, updated_at_ms)
    }

    pub fn list_global_secrets(&self) -> Result<BTreeMap<String, Vec<u8>>, StorageError> {
        let mut statement = self
            .conn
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

    pub fn replace_global_secrets(
        &self,
        secrets: &BTreeMap<String, Vec<u8>>,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.savepoint(|| {
            self.conn
                .prepare_cached("DELETE FROM global_secrets")?
                .execute([])?;

            if secrets.is_empty() {
                return Ok(());
            }

            let mut insert_stmt = self.conn.prepare_cached(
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

    pub fn delete_global_secrets(&self) -> Result<(), StorageError> {
        self.conn
            .prepare_cached("DELETE FROM global_secrets")?
            .execute([])?;

        Ok(())
    }

    pub fn list_provider_secrets(
        &self,
        provider_id: &ProviderId,
    ) -> Result<BTreeMap<String, Vec<u8>>, StorageError> {
        let mut statement = self.conn.prepare_cached(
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

    pub fn replace_provider_secrets(
        &self,
        provider_id: &ProviderId,
        secrets: &BTreeMap<String, Vec<u8>>,
        updated_at_ms: u64,
    ) -> Result<(), StorageError> {
        self.savepoint(|| {
            let mut delete_stmt = self
                .conn
                .prepare_cached("DELETE FROM provider_secrets WHERE provider_id = ?1")?;

            delete_stmt.execute([provider_id.as_str()])?;

            if secrets.is_empty() {
                return Ok(());
            }

            let mut insert_stmt = self.conn.prepare_cached(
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

    pub fn delete_provider_secrets(&self, provider_id: &ProviderId) -> Result<(), StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("DELETE FROM provider_secrets WHERE provider_id = ?1")?;

        statement.execute([provider_id.as_str()])?;

        Ok(())
    }
}
