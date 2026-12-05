use nmt_protocol::id::{McpServerId, WorkspaceId};
use nmt_protocol::mcp::{McpServerConfig, McpServerScope, McpTransportConfig};
use rusqlite::params;
use serde_json::{Value, json};

use super::{SqliteDatabase, i64_to_u64, parse_json_object, u64_to_i64};
use crate::error::StorageError;

impl SqliteDatabase {
    pub fn list_mcp_servers(&self) -> Result<Vec<McpServerConfig>, StorageError> {
        let mut statement = self.conn.prepare_cached(
            "SELECT id, name, scope, workspace_id, transport, config_json, enabled, updated_at_ms
             FROM mcp_servers
             ORDER BY
               CASE WHEN scope = 'global' THEN 0 ELSE 1 END ASC,
               LOWER(name) ASC,
               updated_at_ms ASC",
        )?;

        let mut rows = statement.query([])?;
        let mut servers = Vec::new();

        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let scope_raw: String = row.get(2)?;
            let workspace_id: Option<String> = row.get(3)?;
            let transport_raw: String = row.get(4)?;
            let config_json: String = row.get(5)?;
            let enabled: i64 = row.get(6)?;
            let updated_at_ms: i64 = row.get(7)?;

            let scope = match scope_raw.as_str() {
                "global" => McpServerScope::Global,
                "workspace" => McpServerScope::Workspace,
                _ => continue,
            };

            let mut payload = parse_json_object(&config_json);

            payload.insert("transport".to_string(), Value::String(transport_raw));

            let Ok(transport) =
                serde_json::from_value::<McpTransportConfig>(Value::Object(payload))
            else {
                continue;
            };

            servers.push(McpServerConfig {
                id: McpServerId::from(id),
                name,
                scope,
                workspace_id: workspace_id
                    .filter(|value| !value.is_empty())
                    .map(WorkspaceId::from),
                enabled: enabled == 1,
                updated_at_ms: i64_to_u64(updated_at_ms),
                transport,
            });
        }

        Ok(servers)
    }

    pub fn upsert_mcp_server(&self, server: &McpServerConfig) -> Result<(), StorageError> {
        let config_payload = match &server.transport {
            McpTransportConfig::Stdio { command, args, env } => {
                json!({ "command": command, "args": args, "env": env })
            }
            McpTransportConfig::Http { url, headers }
            | McpTransportConfig::Sse { url, headers } => {
                json!({ "url": url, "headers": headers })
            }
        };

        let config_json = serde_json::to_string(&config_payload)?;

        let mut statement = self.conn.prepare_cached(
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

        statement.execute(params![
            server.id.as_str(),
            server.name,
            server.scope.as_str(),
            server.workspace_id.as_deref(),
            server.transport.kind().as_str(),
            config_json,
            i64::from(server.enabled),
            u64_to_i64(server.updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn delete_mcp_server(&self, server_id: &McpServerId) -> Result<bool, StorageError> {
        let mut statement = self
            .conn
            .prepare_cached("DELETE FROM mcp_servers WHERE id = ?1")?;

        let changes = statement.execute([server_id.as_str()])?;

        Ok(changes > 0)
    }
}
