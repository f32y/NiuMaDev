use std::collections::BTreeMap;

use nmd_protocol::id::{McpServerId, WorkspaceId};
use nmd_protocol::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::{SqliteDatabase, i64_to_u64, u64_to_i64};
use crate::error::StorageError;
use crate::secret_cipher::{SecretCipher, mcp_secret_aad};

const ENTRY_KIND_ENV: &str = "env";
const ENTRY_KIND_HEADER: &str = "header";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
enum StoredMcpSkeleton {
    #[serde(rename_all = "camelCase")]
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env_keys: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Http {
        url: String,
        #[serde(default)]
        header_keys: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Sse {
        url: String,
        #[serde(default)]
        header_keys: Vec<String>,
    },
}

struct RawMcpServerRow {
    id: String,
    name: String,
    scope: String,
    workspace_id: Option<String>,
    config_json: String,
    enabled: i64,
    updated_at_ms: i64,
}

fn split_transport_for_storage(
    transport: &McpTransportConfig,
) -> (StoredMcpSkeleton, &'static str, Vec<(&str, &str)>) {
    match transport {
        McpTransportConfig::Stdio { command, args, env } => {
            let mut keys = Vec::with_capacity(env.len());
            let mut secrets = Vec::with_capacity(env.len());

            for entry in env {
                keys.push(entry.name.clone());
                secrets.push((entry.name.as_str(), entry.value.as_str()));
            }

            (
                StoredMcpSkeleton::Stdio {
                    command: command.clone(),
                    args: args.clone(),
                    env_keys: keys,
                },
                ENTRY_KIND_ENV,
                secrets,
            )
        }
        McpTransportConfig::Http { url, headers } => {
            let mut keys = Vec::with_capacity(headers.len());
            let mut secrets = Vec::with_capacity(headers.len());

            for entry in headers {
                keys.push(entry.name.clone());
                secrets.push((entry.name.as_str(), entry.value.as_str()));
            }

            (
                StoredMcpSkeleton::Http {
                    url: url.clone(),
                    header_keys: keys,
                },
                ENTRY_KIND_HEADER,
                secrets,
            )
        }
        McpTransportConfig::Sse { url, headers } => {
            let mut keys = Vec::with_capacity(headers.len());
            let mut secrets = Vec::with_capacity(headers.len());

            for entry in headers {
                keys.push(entry.name.clone());
                secrets.push((entry.name.as_str(), entry.value.as_str()));
            }

            (
                StoredMcpSkeleton::Sse {
                    url: url.clone(),
                    header_keys: keys,
                },
                ENTRY_KIND_HEADER,
                secrets,
            )
        }
    }
}

fn decrypt_entries(
    server_id: &str,
    entry_kind: &str,
    keys: Vec<String>,
    encrypted_map: &BTreeMap<(String, String), Vec<u8>>,
    cipher: &SecretCipher,
) -> Vec<McpKeyValueEntry> {
    let mut entries = Vec::with_capacity(keys.len());

    for name in keys {
        let value = match encrypted_map.get(&(entry_kind.to_string(), name.clone())) {
            Some(ciphertext) => {
                let aad = mcp_secret_aad(server_id, entry_kind, &name);

                match cipher.decrypt_with_aad(ciphertext, aad.as_bytes()) {
                    Some(plaintext) => plaintext,
                    None => {
                        warn!(
                            server_id,
                            entry_kind,
                            entry_name = %name,
                            "failed to decrypt mcp secret; using empty value"
                        );

                        String::new()
                    }
                }
            }
            None => String::new(),
        };

        entries.push(McpKeyValueEntry { name, value });
    }

    entries
}

fn assemble_mcp_server(
    raw: RawMcpServerRow,
    encrypted_map: &BTreeMap<(String, String), Vec<u8>>,
    cipher: &SecretCipher,
) -> Option<McpServerConfig> {
    let skeleton = match serde_json::from_str::<StoredMcpSkeleton>(&raw.config_json) {
        Ok(skeleton) => skeleton,
        Err(error) => {
            warn!(server_id = %raw.id, %error, "skipping mcp_servers row with corrupted config_json");

            return None;
        }
    };

    let scope = match raw.scope.as_str() {
        "workspace" => McpServerScope::Workspace,
        "global" => McpServerScope::Global,
        other => {
            warn!(server_id = %raw.id, scope = other, "skipping mcp_servers row with invalid scope");

            return None;
        }
    };

    let transport = match skeleton {
        StoredMcpSkeleton::Stdio {
            command,
            args,
            env_keys,
        } => McpTransportConfig::Stdio {
            command,
            args,
            env: decrypt_entries(&raw.id, ENTRY_KIND_ENV, env_keys, encrypted_map, cipher),
        },
        StoredMcpSkeleton::Http { url, header_keys } => McpTransportConfig::Http {
            url,
            headers: decrypt_entries(
                &raw.id,
                ENTRY_KIND_HEADER,
                header_keys,
                encrypted_map,
                cipher,
            ),
        },
        StoredMcpSkeleton::Sse { url, header_keys } => McpTransportConfig::Sse {
            url,
            headers: decrypt_entries(
                &raw.id,
                ENTRY_KIND_HEADER,
                header_keys,
                encrypted_map,
                cipher,
            ),
        },
    };

    Some(McpServerConfig {
        id: McpServerId::from(raw.id),
        name: raw.name,
        scope,
        workspace_id: raw.workspace_id.map(WorkspaceId::from),
        enabled: raw.enabled == 1,
        updated_at_ms: i64_to_u64(raw.updated_at_ms),
        transport,
    })
}

impl SqliteDatabase {
    pub fn list_mcp_servers(
        &self,
        cipher: &SecretCipher,
    ) -> Result<Vec<McpServerConfig>, StorageError> {
        let raw_rows: Vec<RawMcpServerRow> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT id, name, scope, workspace_id, config_json, enabled, updated_at_ms
                 FROM mcp_servers
                 ORDER BY updated_at_ms DESC, id ASC",
            )?;

            let mapped = statement.query_map([], |row| {
                Ok(RawMcpServerRow {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    scope: row.get(2)?,
                    workspace_id: row.get(3)?,
                    config_json: row.get(4)?,
                    enabled: row.get(5)?,
                    updated_at_ms: row.get(6)?,
                })
            })?;

            mapped.collect::<Result<Vec<_>, _>>()?
        };

        if raw_rows.is_empty() {
            return Ok(Vec::new());
        }

        let mut secrets_by_server: BTreeMap<String, BTreeMap<(String, String), Vec<u8>>> =
            BTreeMap::new();

        {
            let mut statement = self.conn.prepare_cached(
                "SELECT server_id, entry_kind, entry_name, ciphertext FROM mcp_secrets",
            )?;

            let mut rows = statement.query([])?;

            while let Some(row) = rows.next()? {
                let server_id: String = row.get(0)?;
                let entry_kind: String = row.get(1)?;
                let entry_name: String = row.get(2)?;
                let ciphertext: Vec<u8> = row.get(3)?;

                secrets_by_server
                    .entry(server_id)
                    .or_default()
                    .insert((entry_kind, entry_name), ciphertext);
            }
        }

        let empty_map = BTreeMap::new();

        let mut servers = Vec::with_capacity(raw_rows.len());

        for raw in raw_rows {
            let encrypted_map = secrets_by_server.get(&raw.id).unwrap_or(&empty_map);

            if let Some(server) = assemble_mcp_server(raw, encrypted_map, cipher) {
                servers.push(server);
            }
        }

        Ok(servers)
    }

    pub fn get_mcp_server(
        &self,
        server_id: &McpServerId,
        cipher: &SecretCipher,
    ) -> Result<Option<McpServerConfig>, StorageError> {
        let raw_row: Option<RawMcpServerRow> = {
            let mut statement = self.conn.prepare_cached(
                "SELECT id, name, scope, workspace_id, config_json, enabled, updated_at_ms
                 FROM mcp_servers
                 WHERE id = ?1",
            )?;

            statement
                .query_row([server_id.as_str()], |row| {
                    Ok(RawMcpServerRow {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        scope: row.get(2)?,
                        workspace_id: row.get(3)?,
                        config_json: row.get(4)?,
                        enabled: row.get(5)?,
                        updated_at_ms: row.get(6)?,
                    })
                })
                .optional()?
        };

        let Some(raw) = raw_row else {
            return Ok(None);
        };

        let mut encrypted_map = BTreeMap::new();

        {
            let mut statement = self.conn.prepare_cached(
                "SELECT entry_kind, entry_name, ciphertext
                 FROM mcp_secrets
                 WHERE server_id = ?1",
            )?;

            let mut rows = statement.query([server_id.as_str()])?;

            while let Some(row) = rows.next()? {
                let entry_kind: String = row.get(0)?;
                let entry_name: String = row.get(1)?;
                let ciphertext: Vec<u8> = row.get(2)?;

                encrypted_map.insert((entry_kind, entry_name), ciphertext);
            }
        }

        Ok(assemble_mcp_server(raw, &encrypted_map, cipher))
    }

    pub fn upsert_mcp_server(
        &self,
        server: &McpServerConfig,
        cipher: &SecretCipher,
    ) -> Result<(), StorageError> {
        let (skeleton, entry_kind, entries) = split_transport_for_storage(&server.transport);
        let config_json = serde_json::to_string(&skeleton)?;

        let mut encrypted_rows = Vec::with_capacity(entries.len());

        for (name, value) in entries {
            let aad = mcp_secret_aad(server.id.as_str(), entry_kind, name);
            let ciphertext = cipher.encrypt_with_aad(value, aad.as_bytes())?;

            encrypted_rows.push((name.to_string(), ciphertext));
        }

        let updated_at = u64_to_i64(server.updated_at_ms);

        self.savepoint(|| {
            let mut upsert_stmt = self.conn.prepare_cached(
                "INSERT INTO mcp_servers (
                   id, name, scope, workspace_id, transport, config_json, enabled, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name,
                   scope = excluded.scope,
                   workspace_id = excluded.workspace_id,
                   transport = excluded.transport,
                   config_json = excluded.config_json,
                   enabled = excluded.enabled,
                   updated_at_ms = excluded.updated_at_ms",
            )?;

            upsert_stmt.execute(params![
                server.id.as_str(),
                server.name,
                server.scope.as_str(),
                server.workspace_id.as_deref(),
                server.transport.kind().as_str(),
                config_json,
                i64::from(server.enabled),
                updated_at,
            ])?;

            self.conn
                .prepare_cached("DELETE FROM mcp_secrets WHERE server_id = ?1")?
                .execute([server.id.as_str()])?;

            if !encrypted_rows.is_empty() {
                let mut insert_secret = self.conn.prepare_cached(
                    "INSERT INTO mcp_secrets (server_id, entry_kind, entry_name, ciphertext, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(server_id, entry_kind, entry_name) DO UPDATE SET
                       ciphertext = excluded.ciphertext,
                       updated_at_ms = excluded.updated_at_ms",
                )?;

                for (entry_name, ciphertext) in &encrypted_rows {
                    insert_secret.execute(params![
                        server.id.as_str(),
                        entry_kind,
                        entry_name,
                        ciphertext,
                        updated_at,
                    ])?;
                }
            }

            Ok(())
        })
    }

    pub fn delete_mcp_server(&self, server_id: &McpServerId) -> Result<bool, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("DELETE FROM mcp_servers WHERE id = ?1")?;

        let changes = statement.execute([server_id.as_str()])?;

        Ok(changes > 0)
    }
}
