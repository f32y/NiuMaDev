use std::collections::BTreeMap;

use nmd_base::id::{McpServerId, WorkspaceId};
use rusqlite::{Result as SqliteResult, Row, params};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::database::query_helpers::{RowCursor, exec_cached, exec_changed, query_all};
use crate::database::{DbRead, DbWrite, i64_to_u64, u64_to_i64};
use crate::error::StorageError;
use crate::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerConfig, McpServerScope, McpTransportConfig,
    normalize_mcp_server_for_storage,
};
use crate::secret_cipher::{SecretCipher, mcp_secret_aad};

const ENTRY_KIND_ENV: &str = "env";
const ENTRY_KIND_HEADER: &str = "header";

type SecretEntry<'a> = (&'static str, &'a str, &'a str);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredMcpManagedLaunch {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env_keys: Vec<String>,
}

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
        #[serde(default)]
        share_via_http: bool,
    },
    #[serde(rename_all = "camelCase")]
    Http {
        url: String,
        #[serde(default)]
        header_keys: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<StoredMcpManagedLaunch>,
    },
    #[serde(rename_all = "camelCase")]
    Sse {
        url: String,
        #[serde(default)]
        header_keys: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<StoredMcpManagedLaunch>,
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

fn collect_secret_entries<'a>(
    kind: &'static str,
    entries: &'a [McpKeyValueEntry],
    secrets: &mut Vec<SecretEntry<'a>>,
) -> Vec<String> {
    let mut keys = Vec::with_capacity(entries.len());

    for entry in entries {
        keys.push(entry.name.clone());
        secrets.push((kind, entry.name.as_str(), entry.value.as_str()));
    }

    keys
}

fn map_raw_mcp_row(row: &Row<'_>) -> SqliteResult<RawMcpServerRow> {
    let mut c = RowCursor::new(row);

    Ok(RawMcpServerRow {
        id: c.text()?,
        name: c.text()?,
        scope: c.text()?,
        workspace_id: c.opt_text()?,
        config_json: c.text()?,
        enabled: c.next()?,
        updated_at_ms: c.next()?,
    })
}

fn split_transport_for_storage(
    transport: &McpTransportConfig,
) -> (StoredMcpSkeleton, Vec<SecretEntry<'_>>) {
    let mut secrets = Vec::new();

    let skeleton = match transport {
        McpTransportConfig::Stdio {
            command,
            args,
            env,
            share_via_http,
        } => StoredMcpSkeleton::Stdio {
            command: command.clone(),
            args: args.clone(),
            env_keys: collect_secret_entries(ENTRY_KIND_ENV, env, &mut secrets),
            share_via_http: *share_via_http,
        },
        McpTransportConfig::Http {
            url,
            headers,
            launch,
        }
        | McpTransportConfig::Sse {
            url,
            headers,
            launch,
        } => {
            let header_keys = collect_secret_entries(ENTRY_KIND_HEADER, headers, &mut secrets);

            let stored_launch = launch.as_ref().map(|l| StoredMcpManagedLaunch {
                command: l.command.clone(),
                args: l.args.clone(),
                env_keys: collect_secret_entries(ENTRY_KIND_ENV, &l.env, &mut secrets),
            });

            if matches!(transport, McpTransportConfig::Http { .. }) {
                StoredMcpSkeleton::Http {
                    url: url.clone(),
                    header_keys,
                    launch: stored_launch,
                }
            } else {
                StoredMcpSkeleton::Sse {
                    url: url.clone(),
                    header_keys,
                    launch: stored_launch,
                }
            }
        }
    };

    (skeleton, secrets)
}

fn decrypt_entries(
    server_id: &str,
    entry_kind: &str,
    keys: Vec<String>,
    encrypted_map: &BTreeMap<(String, String), Vec<u8>>,
    cipher: &SecretCipher,
) -> Vec<McpKeyValueEntry> {
    keys.into_iter()
        .map(|name| {
            let value = encrypted_map
                .get(&(entry_kind.to_string(), name.clone()))
                .map(|ciphertext| {
                    let aad = mcp_secret_aad(server_id, entry_kind, &name);

                    cipher
                        .decrypt_with_aad(ciphertext, aad.as_bytes())
                        .unwrap_or_else(|| {
                            warn!(
                                server_id,
                                entry_kind,
                                entry_name = %name,
                                "failed to decrypt mcp secret; using empty value"
                            );

                            String::new()
                        })
                })
                .unwrap_or_default();

            McpKeyValueEntry { name, value }
        })
        .collect()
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

    let is_http = matches!(skeleton, StoredMcpSkeleton::Http { .. });

    let transport = match skeleton {
        StoredMcpSkeleton::Stdio {
            command,
            args,
            env_keys,
            share_via_http,
        } => McpTransportConfig::Stdio {
            command,
            args,
            env: decrypt_entries(&raw.id, ENTRY_KIND_ENV, env_keys, encrypted_map, cipher),
            share_via_http,
        },
        StoredMcpSkeleton::Http {
            url,
            header_keys,
            launch,
        }
        | StoredMcpSkeleton::Sse {
            url,
            header_keys,
            launch,
        } => {
            let headers = decrypt_entries(
                &raw.id,
                ENTRY_KIND_HEADER,
                header_keys,
                encrypted_map,
                cipher,
            );

            let launch = launch.map(|l| McpManagedLaunch {
                command: l.command,
                args: l.args,
                env: decrypt_entries(&raw.id, ENTRY_KIND_ENV, l.env_keys, encrypted_map, cipher),
            });

            if is_http {
                McpTransportConfig::Http {
                    url,
                    headers,
                    launch,
                }
            } else {
                McpTransportConfig::Sse {
                    url,
                    headers,
                    launch,
                }
            }
        }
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

impl DbRead<'_> {
    fn hydrate_mcp_servers(
        &self,
        raw_rows: Vec<RawMcpServerRow>,
        cipher: &SecretCipher,
    ) -> Result<Vec<McpServerConfig>, StorageError> {
        if raw_rows.is_empty() {
            return Ok(Vec::new());
        }

        let secret_rows = query_all(
            self.raw(),
            "SELECT server_id, entry_kind, entry_name, ciphertext FROM mcp_secrets",
            [],
            |row| {
                let mut c = RowCursor::new(row);
                Ok((c.text()?, c.text()?, c.text()?, c.next::<Vec<u8>>()?))
            },
        )?;

        let mut secrets_by_server: BTreeMap<String, BTreeMap<(String, String), Vec<u8>>> =
            BTreeMap::new();

        for (server_id, entry_kind, entry_name, ciphertext) in secret_rows {
            secrets_by_server
                .entry(server_id)
                .or_default()
                .insert((entry_kind, entry_name), ciphertext);
        }

        let empty_map = BTreeMap::new();

        Ok(raw_rows
            .into_iter()
            .filter_map(|raw| {
                let encrypted_map = secrets_by_server.get(&raw.id).unwrap_or(&empty_map);
                assemble_mcp_server(raw, encrypted_map, cipher)
            })
            .collect())
    }

    pub fn list_mcp_servers(
        &self,
        cipher: &SecretCipher,
    ) -> Result<Vec<McpServerConfig>, StorageError> {
        let raw_rows = query_all(
            self.raw(),
            "SELECT m.id, m.name, m.scope, m.workspace_id, m.config_json, m.enabled, m.updated_at_ms
             FROM mcp_servers m
             LEFT JOIN workspaces w ON w.id = m.workspace_id
             WHERE m.scope = 'global' OR w.removed_at_ms IS NULL
             ORDER BY m.updated_at_ms DESC, m.id ASC",
            [],
            map_raw_mcp_row,
        )?;

        self.hydrate_mcp_servers(raw_rows, cipher)
    }

    pub fn list_workspace_mcp_servers(
        &self,
        workspace_id: &WorkspaceId,
        cipher: &SecretCipher,
    ) -> Result<Vec<McpServerConfig>, StorageError> {
        let raw_rows = query_all(
            self.raw(),
            "SELECT id, name, scope, workspace_id, config_json, enabled, updated_at_ms
             FROM mcp_servers
             WHERE scope = 'workspace' AND workspace_id = ?1
             ORDER BY updated_at_ms DESC, id ASC",
            [workspace_id.as_str()],
            map_raw_mcp_row,
        )?;

        self.hydrate_mcp_servers(raw_rows, cipher)
    }
}

impl DbWrite<'_> {
    pub fn upsert_mcp_server(
        &mut self,
        server: &McpServerConfig,
        cipher: &SecretCipher,
    ) -> Result<(), StorageError> {
        let server = normalize_mcp_server_for_storage(server.clone())?;
        let (skeleton, entries) = split_transport_for_storage(&server.transport);
        let config_json = serde_json::to_string(&skeleton)?;
        let mut encrypted_rows = Vec::with_capacity(entries.len());

        for (entry_kind, name, value) in entries {
            let aad = mcp_secret_aad(server.id.as_str(), entry_kind, name);
            let ciphertext = cipher.encrypt_with_aad(value, aad.as_bytes())?;
            encrypted_rows.push((entry_kind, name.to_string(), ciphertext));
        }

        let updated_at = u64_to_i64(server.updated_at_ms);

        self.transaction(|tx| {
            exec_cached(
                tx.raw(),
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
                params![
                    server.id.as_str(),
                    server.name,
                    server.scope.as_str(),
                    server.workspace_id.as_deref(),
                    server.transport.kind().as_str(),
                    config_json,
                    i64::from(server.enabled),
                    updated_at,
                ],
            )?;

            exec_cached(
                tx.raw(),
                "DELETE FROM mcp_secrets WHERE server_id = ?1",
                [server.id.as_str()],
            )?;

            if !encrypted_rows.is_empty() {
                let mut insert_secret = tx.raw().prepare_cached(
                    "INSERT INTO mcp_secrets (server_id, entry_kind, entry_name, ciphertext, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(server_id, entry_kind, entry_name) DO UPDATE SET
                       ciphertext = excluded.ciphertext,
                       updated_at_ms = excluded.updated_at_ms",
                )?;

                for (entry_kind, entry_name, ciphertext) in &encrypted_rows {
                    insert_secret.execute(params![
                        server.id.as_str(),
                        *entry_kind,
                        entry_name,
                        ciphertext,
                        updated_at,
                    ])?;
                }
            }

            Ok(())
        })
    }

    pub fn delete_mcp_server(&mut self, server_id: &McpServerId) -> Result<bool, StorageError> {
        exec_changed(
            self.raw(),
            "DELETE FROM mcp_servers WHERE id = ?1",
            [server_id.as_str()],
        )
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::McpServerId;

    use crate::Database;
    use crate::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
    use crate::secret_cipher::SecretCipher;

    #[test]
    fn upsert_mcp_server_normalizes_untrimmed_fields_before_persisting() {
        let cipher = SecretCipher::ephemeral();

        let raw = McpServerConfig {
            id: McpServerId::from("mcp-norm-1"),
            name: "  Docs Server  ".to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            updated_at_ms: 500,
            transport: McpTransportConfig::Stdio {
                command: "  npx  ".to_string(),
                args: vec![" -y ".to_string(), "  ".to_string(), "docs-mcp".to_string()],
                env: vec![
                    McpKeyValueEntry {
                        name: "  API_KEY  ".to_string(),
                        value: "secret".to_string(),
                    },
                    McpKeyValueEntry {
                        name: "   ".to_string(),
                        value: "ignored".to_string(),
                    },
                ],
                share_via_http: false,
            },
        };

        let (_db, stored) = Database::open_in_memory_and_hydrate(|tx| {
            tx.upsert_mcp_server(&raw, &cipher)?;
            tx.read().list_mcp_servers(&cipher)
        })
        .expect("upsert and list");

        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].name, "Docs Server");
        assert_eq!(stored[0].updated_at_ms, 500);

        match &stored[0].transport {
            McpTransportConfig::Stdio {
                command, args, env, ..
            } => {
                assert_eq!(command, "npx");
                assert_eq!(args, &vec!["-y".to_string(), "docs-mcp".to_string()]);
                assert_eq!(
                    env,
                    &vec![McpKeyValueEntry {
                        name: "API_KEY".to_string(),
                        value: "secret".to_string(),
                    }]
                );
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }
    }
}
