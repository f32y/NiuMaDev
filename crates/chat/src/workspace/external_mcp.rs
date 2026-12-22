pub use nmd_storage::mcp::McpImportConflictStrategy;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use nmd_base::id::{McpServerId, WorkspaceId};
use nmd_storage::DbWrite;
use nmd_storage::mcp::{
    McpKeyValueEntry, McpServerConfig, McpServerScope, McpServerTransport, McpTransportConfig,
};
use nmd_storage::secret_cipher::SecretCipher;
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item};
use uuid::Uuid;

use crate::error::ChatError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExternalMcpSource {
    ClaudeGlobal,
    WorkspaceMcpJson,
    CursorGlobal,
    CursorWorkspace,
    CodexGlobal,
    CodexWorkspace,
    CustomJson,
}

#[derive(Clone, Debug)]
pub struct ParsedMcpImport {
    pub servers: Vec<McpServerConfig>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct DiscoveredExternalMcp {
    pub source: ExternalMcpSource,
    pub path: PathBuf,
    pub servers: Vec<McpServerConfig>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct McpImportReport {
    pub imported_count: usize,
    pub updated_count: usize,
    pub skipped_count: usize,
    pub warnings: Vec<String>,
    pub servers: Vec<McpServerConfig>,
}

pub fn normalize_mcp_key_value_entries(entries: &[McpKeyValueEntry]) -> Vec<McpKeyValueEntry> {
    let mut order = Vec::new();
    let mut by_name: HashMap<String, McpKeyValueEntry> = HashMap::new();

    for entry in entries {
        let name = entry.name.trim();

        if name.is_empty() {
            continue;
        }

        if !by_name.contains_key(name) {
            order.push(name.to_string());
        }

        by_name.insert(
            name.to_string(),
            McpKeyValueEntry {
                name: name.to_string(),
                value: entry.value.clone(),
            },
        );
    }

    order
        .into_iter()
        .filter_map(|name| by_name.remove(&name))
        .collect()
}

pub fn validate_mcp_http_url(raw_url: &str) -> Result<String, ChatError> {
    let trimmed = raw_url.trim();

    if trimmed.is_empty() {
        return Err(ChatError::invalid_request("MCP server URL is required"));
    }

    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| {
            ChatError::invalid_request(format!(
                "MCP server URL must use http:// or https:// (received '{trimmed}')"
            ))
        })?;

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");

    if authority.is_empty() || authority.contains(char::is_whitespace) {
        return Err(ChatError::invalid_request(format!(
            "Invalid MCP server URL: '{trimmed}'"
        )));
    }

    Ok(trimmed.to_string())
}

/// Extracts `host:port` suitable for TCP dialing from a validated `http://` or `https://` URL.
pub fn extract_http_host_port(url: &str) -> Option<String> {
    let (default_port, rest) = if let Some(after) = url.strip_prefix("https://") {
        (443_u16, after)
    } else {
        let after = url.strip_prefix("http://")?;

        (80_u16, after)
    };

    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;

    if host_port.is_empty() {
        return None;
    }

    if host_port.starts_with('[') {
        if host_port.contains("]:") {
            Some(host_port.to_string())
        } else {
            Some(format!("{host_port}:{default_port}"))
        }
    } else if host_port.contains(':') {
        Some(host_port.to_string())
    } else {
        Some(format!("{host_port}:{default_port}"))
    }
}

pub fn sort_mcp_servers(servers: &[McpServerConfig]) -> Vec<McpServerConfig> {
    let mut out = servers.to_vec();

    out.sort_by(|a, b| {
        let scope_rank = |scope: McpServerScope| match scope {
            McpServerScope::Global => 0_u8,
            McpServerScope::Workspace => 1_u8,
        };

        scope_rank(a.scope)
            .cmp(&scope_rank(b.scope))
            .then_with(|| {
                let ws_a = a.workspace_id.as_ref().map_or("", WorkspaceId::as_str);
                let ws_b = b.workspace_id.as_ref().map_or("", WorkspaceId::as_str);

                ws_a.cmp(ws_b)
            })
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.updated_at_ms.cmp(&b.updated_at_ms))
    });

    out
}

/// Resolves active enabled MCP servers for a workspace; enabled workspace-scoped servers
/// override global servers sharing the same name (case-insensitive).
pub fn resolve_effective_mcp_servers(
    all_servers: &[McpServerConfig],
    workspace_id: &WorkspaceId,
) -> Vec<McpServerConfig> {
    let ordered = sort_mcp_servers(all_servers);

    let mut order_keys = Vec::new();
    let mut by_name: HashMap<String, McpServerConfig> = HashMap::new();

    for server in &ordered {
        if !server.enabled || server.scope != McpServerScope::Global {
            continue;
        }

        let key = server.name.trim().to_lowercase();

        if !by_name.contains_key(&key) {
            order_keys.push(key.clone());
        }

        by_name.insert(key, server.clone());
    }

    for server in &ordered {
        if !server.enabled
            || server.scope != McpServerScope::Workspace
            || server.workspace_id.as_ref() != Some(workspace_id)
        {
            continue;
        }

        let key = server.name.trim().to_lowercase();

        if !by_name.contains_key(&key) {
            order_keys.push(key.clone());
        }

        by_name.insert(key, server.clone());
    }

    order_keys
        .into_iter()
        .filter_map(|key| by_name.remove(&key))
        .collect()
}

/// Parses MCP server definitions from `.mcp.json`, Claude/Cursor `{ "mcpServers": { ... } }`,
/// VS Code `{ "servers": { ... } }`, a direct name-to-config map, or a single server object.
pub fn parse_mcp_config_json(
    raw_json: &str,
    scope: McpServerScope,
    workspace_id: Option<WorkspaceId>,
    now_ms: u64,
) -> Result<ParsedMcpImport, ChatError> {
    let cleaned = raw_json.trim_start_matches('\u{feff}').trim();

    if cleaned.is_empty() {
        return Err(ChatError::invalid_request("MCP JSON input is empty"));
    }

    let parsed: Value = serde_json::from_str(cleaned)
        .map_err(|err| ChatError::invalid_request(format!("Invalid JSON: {err}")))?;

    let Some(root_obj) = parsed.as_object() else {
        return Err(ChatError::invalid_request(
            "Expected a JSON object such as { \"mcpServers\": { ... } }",
        ));
    };

    let scoped_ws = if scope == McpServerScope::Workspace {
        workspace_id
    } else {
        None
    };

    let mut servers = Vec::new();
    let mut warnings = Vec::new();

    let wrapped = root_obj
        .get("mcpServers")
        .and_then(Value::as_object)
        .or_else(|| root_obj.get("servers").and_then(Value::as_object));

    if let Some(map) = wrapped {
        for (name, entry) in map {
            push_parsed_json_server(
                name,
                entry,
                scope,
                scoped_ws.clone(),
                now_ms,
                &mut servers,
                &mut warnings,
            );
        }
    } else if let Some(single_name) = root_obj.get("name").and_then(Value::as_str)
        && (root_obj.get("command").and_then(Value::as_str).is_some()
            || root_obj.get("url").and_then(Value::as_str).is_some()
            || root_obj.get("serverUrl").and_then(Value::as_str).is_some())
    {
        push_parsed_json_server(
            single_name,
            &parsed,
            scope,
            scoped_ws,
            now_ms,
            &mut servers,
            &mut warnings,
        );
    } else {
        for (name, entry) in root_obj {
            push_parsed_json_server(
                name,
                entry,
                scope,
                scoped_ws.clone(),
                now_ms,
                &mut servers,
                &mut warnings,
            );
        }
    }

    if servers.is_empty() {
        let detail = warnings
            .first()
            .cloned()
            .unwrap_or_else(|| "No valid MCP server definitions found in JSON.".to_string());

        return Err(ChatError::invalid_request(detail));
    }

    Ok(ParsedMcpImport { servers, warnings })
}

/// Parses `[mcp_servers.<name>]` tables (including `.env` and `.http_headers` subtables
/// and inline tables) from Codex `config.toml` files using `toml_edit`.
pub fn parse_codex_mcp_toml(
    raw_toml: &str,
    scope: McpServerScope,
    workspace_id: Option<WorkspaceId>,
    now_ms: u64,
) -> ParsedMcpImport {
    let cleaned = raw_toml.trim_start_matches('\u{feff}');

    let mut servers = Vec::new();
    let mut warnings = Vec::new();

    let doc = match cleaned.parse::<DocumentMut>() {
        Ok(doc) => doc,
        Err(err) => {
            warnings.push(format!("Failed to parse Codex config.toml: {err}"));

            return ParsedMcpImport { servers, warnings };
        }
    };

    let Some(mcp_table) = doc.get("mcp_servers").and_then(Item::as_table_like) else {
        return ParsedMcpImport { servers, warnings };
    };

    let scoped_ws = if scope == McpServerScope::Workspace {
        workspace_id
    } else {
        None
    };

    for (raw_name, server_item) in mcp_table.iter() {
        let Some(entry) = server_item.as_table_like() else {
            continue;
        };

        let name = raw_name.to_string();
        let enabled = entry.get("enabled").and_then(Item::as_bool).unwrap_or(true);

        let command = entry
            .get("command")
            .and_then(Item::as_str)
            .map(str::to_string);

        let args: Vec<String> = entry
            .get("args")
            .and_then(Item::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|val| val.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let url = entry.get("url").and_then(Item::as_str).map(str::to_string);
        let env_map = extract_toml_string_table(entry.get("env"));

        let mut headers_map = extract_toml_string_table(entry.get("http_headers"));

        for (key, value) in extract_toml_string_table(entry.get("headers")) {
            headers_map.insert(key, value);
        }

        if let Some(command) = command.filter(|c| !c.trim().is_empty()) {
            let env: Vec<McpKeyValueEntry> = env_map
                .into_iter()
                .map(|(k, v)| McpKeyValueEntry { name: k, value: v })
                .collect();

            servers.push(McpServerConfig {
                id: McpServerId::from(format!("mcp-{}", Uuid::new_v4())),
                name,
                scope,
                workspace_id: scoped_ws.clone(),
                enabled,
                transport: McpTransportConfig::Stdio {
                    command,
                    args,
                    env: normalize_mcp_key_value_entries(&env),
                    share_via_http: false,
                },
                updated_at_ms: now_ms,
            });
        } else if let Some(raw_url) = url {
            match validate_mcp_http_url(&raw_url) {
                Ok(valid_url) => {
                    let headers: Vec<McpKeyValueEntry> = headers_map
                        .into_iter()
                        .map(|(k, v)| McpKeyValueEntry { name: k, value: v })
                        .collect();

                    servers.push(McpServerConfig {
                        id: McpServerId::from(format!("mcp-{}", Uuid::new_v4())),
                        name,
                        scope,
                        workspace_id: scoped_ws.clone(),
                        enabled,
                        transport: McpTransportConfig::Http {
                            url: valid_url,
                            headers: normalize_mcp_key_value_entries(&headers),
                            launch: None,
                        },
                        updated_at_ms: now_ms,
                    });
                }
                Err(error) => {
                    warnings.push(format!("Skipped Codex MCP '{name}': {error}"));
                }
            }
        } else {
            warnings.push(format!(
                "Skipped Codex MCP '{name}': missing 'command' or 'url'."
            ));
        }
    }

    ParsedMcpImport { servers, warnings }
}

fn extract_toml_string_table(item: Option<&Item>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();

    if let Some(table) = item.and_then(Item::as_table_like) {
        for (key, val) in table.iter() {
            if let Some(text) = val.as_str() {
                out.insert(key.to_string(), text.to_string());
            }
        }
    }

    out
}

/// Discovers external MCP server configs across Claude, Cursor, and Codex global and
/// workspace config files without failing on missing files.
pub fn discover_external_mcp_configs(
    home_dir: Option<&Path>,
    workspace_root: Option<&Path>,
    workspace_id: Option<&WorkspaceId>,
    now_ms: u64,
) -> Vec<DiscoveredExternalMcp> {
    let mut results = Vec::new();

    if let Some(home) = home_dir {
        // Claude global (~/.claude.json -> top-level mcpServers).
        let claude_path = home.join(".claude.json");

        if let Ok(raw) = fs::read_to_string(&claude_path)
            && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            && let Some(mcp_map) = parsed.get("mcpServers").and_then(Value::as_object)
            && !mcp_map.is_empty()
        {
            let wrapped =
                serde_json::to_string(&json!({ "mcpServers": mcp_map })).unwrap_or_default();

            if let Ok(imported) =
                parse_mcp_config_json(&wrapped, McpServerScope::Global, None, now_ms)
            {
                results.push(DiscoveredExternalMcp {
                    source: ExternalMcpSource::ClaudeGlobal,
                    path: claude_path,
                    servers: imported.servers,
                    warnings: imported.warnings,
                });
            }
        }

        // Cursor global (~/.cursor/mcp.json).
        let cursor_global = home.join(".cursor").join("mcp.json");

        if let Ok(raw) = fs::read_to_string(&cursor_global)
            && let Ok(imported) = parse_mcp_config_json(&raw, McpServerScope::Global, None, now_ms)
        {
            results.push(DiscoveredExternalMcp {
                source: ExternalMcpSource::CursorGlobal,
                path: cursor_global,
                servers: imported.servers,
                warnings: imported.warnings,
            });
        }

        // Codex global (~/.codex/config.toml).
        let codex_global = home.join(".codex").join("config.toml");

        if let Ok(raw) = fs::read_to_string(&codex_global) {
            let imported = parse_codex_mcp_toml(&raw, McpServerScope::Global, None, now_ms);

            if !imported.servers.is_empty() {
                results.push(DiscoveredExternalMcp {
                    source: ExternalMcpSource::CodexGlobal,
                    path: codex_global,
                    servers: imported.servers,
                    warnings: imported.warnings,
                });
            }
        }
    }

    if let Some(root) = workspace_root {
        let ws_scope = if workspace_id.is_some() {
            McpServerScope::Workspace
        } else {
            McpServerScope::Global
        };

        // Workspace .mcp.json (Claude / standard MCP).
        let ws_mcp = root.join(".mcp.json");

        if let Ok(raw) = fs::read_to_string(&ws_mcp)
            && let Ok(imported) =
                parse_mcp_config_json(&raw, ws_scope, workspace_id.cloned(), now_ms)
        {
            results.push(DiscoveredExternalMcp {
                source: ExternalMcpSource::WorkspaceMcpJson,
                path: ws_mcp,
                servers: imported.servers,
                warnings: imported.warnings,
            });
        }

        // Workspace .cursor/mcp.json.
        let cursor_ws = root.join(".cursor").join("mcp.json");

        if let Ok(raw) = fs::read_to_string(&cursor_ws)
            && let Ok(imported) =
                parse_mcp_config_json(&raw, ws_scope, workspace_id.cloned(), now_ms)
        {
            results.push(DiscoveredExternalMcp {
                source: ExternalMcpSource::CursorWorkspace,
                path: cursor_ws,
                servers: imported.servers,
                warnings: imported.warnings,
            });
        }

        // Workspace .codex/config.toml.
        let codex_ws = root.join(".codex").join("config.toml");

        if let Ok(raw) = fs::read_to_string(&codex_ws) {
            let imported = parse_codex_mcp_toml(&raw, ws_scope, workspace_id.cloned(), now_ms);

            if !imported.servers.is_empty() {
                results.push(DiscoveredExternalMcp {
                    source: ExternalMcpSource::CodexWorkspace,
                    path: codex_ws,
                    servers: imported.servers,
                    warnings: imported.warnings,
                });
            }
        }
    }

    results
}

/// Imports parsed MCP servers into SQLite with `Overwrite` or `Skip` conflict resolution.
pub fn import_mcp_servers_into_db(
    db: &mut DbWrite<'_>,
    cipher: &SecretCipher,
    incoming: ParsedMcpImport,
    strategy: McpImportConflictStrategy,
) -> Result<McpImportReport, ChatError> {
    let existing = db.read().list_mcp_servers(cipher)?;

    let mut existing_by_key: HashMap<(McpServerScope, Option<WorkspaceId>, String), McpServerId> =
        HashMap::new();

    for srv in &existing {
        existing_by_key.insert(
            (
                srv.scope,
                srv.workspace_id.clone(),
                srv.name.trim().to_lowercase(),
            ),
            srv.id.clone(),
        );
    }

    let mut imported_count = 0_usize;
    let mut updated_count = 0_usize;
    let mut skipped_count = 0_usize;

    for mut server in incoming.servers {
        let key = (
            server.scope,
            server.workspace_id.clone(),
            server.name.trim().to_lowercase(),
        );

        if let Some(existing_id) = existing_by_key.get(&key).cloned() {
            if strategy == McpImportConflictStrategy::Skip {
                skipped_count += 1;

                continue;
            }

            server.id = existing_id;

            db.upsert_mcp_server(&server, cipher)?;

            updated_count += 1;
        } else {
            existing_by_key.insert(key, server.id.clone());
            db.upsert_mcp_server(&server, cipher)?;

            imported_count += 1;
        }
    }

    let all_after = sort_mcp_servers(&db.read().list_mcp_servers(cipher)?);

    Ok(McpImportReport {
        imported_count,
        updated_count,
        skipped_count,
        warnings: incoming.warnings,
        servers: all_after,
    })
}

fn push_parsed_json_server(
    name: &str,
    entry: &Value,
    scope: McpServerScope,
    workspace_id: Option<WorkspaceId>,
    now_ms: u64,
    out_servers: &mut Vec<McpServerConfig>,
    warnings: &mut Vec<String>,
) {
    let trimmed_name = name.trim();

    if trimmed_name.is_empty() {
        warnings.push("Skipped MCP server entry with empty name.".to_string());

        return;
    }

    let Some(obj) = entry.as_object() else {
        warnings.push(format!(
            "Skipped '{trimmed_name}': expected an object configuration."
        ));

        return;
    };

    let Some(transport_kind) = infer_imported_transport(obj) else {
        warnings.push(format!(
            "Skipped '{trimmed_name}': could not determine transport (missing 'command' or 'url')."
        ));

        return;
    };

    let enabled = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .or_else(|| obj.get("disabled").and_then(Value::as_bool).map(|d| !d))
        .unwrap_or(true);

    let transport = match transport_kind {
        McpServerTransport::Stdio => {
            let command = obj
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            if command.is_empty() {
                warnings.push(format!(
                    "Skipped '{trimmed_name}': stdio server requires a non-empty 'command'."
                ));

                return;
            }

            let args: Vec<String> = obj
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            let env = parse_raw_key_value_map(obj.get("env"));

            McpTransportConfig::Stdio {
                command: command.to_string(),
                args,
                env,
                share_via_http: false,
            }
        }
        McpServerTransport::Http | McpServerTransport::Sse => {
            let raw_url = obj
                .get("url")
                .or_else(|| obj.get("serverUrl"))
                .and_then(Value::as_str)
                .unwrap_or("");

            let valid_url = match validate_mcp_http_url(raw_url) {
                Ok(u) => u,
                Err(error) => {
                    warnings.push(format!("Skipped '{trimmed_name}': {error}"));

                    return;
                }
            };

            let headers = parse_raw_key_value_map(obj.get("headers"));

            if transport_kind == McpServerTransport::Sse {
                McpTransportConfig::Sse {
                    url: valid_url,
                    headers,
                    launch: None,
                }
            } else {
                McpTransportConfig::Http {
                    url: valid_url,
                    headers,
                    launch: None,
                }
            }
        }
    };

    out_servers.push(McpServerConfig {
        id: McpServerId::from(format!("mcp-{}", Uuid::new_v4())),
        name: trimmed_name.to_string(),
        scope,
        workspace_id,
        enabled,
        transport,
        updated_at_ms: now_ms,
    });
}

fn infer_imported_transport(entry: &Map<String, Value>) -> Option<McpServerTransport> {
    let declared = entry
        .get("type")
        .or_else(|| entry.get("transport"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    match declared.as_str() {
        "stdio" => return Some(McpServerTransport::Stdio),
        "sse" => return Some(McpServerTransport::Sse),
        "http" | "streamable-http" | "streamable_http" | "streamablehttp" => {
            return Some(McpServerTransport::Http);
        }
        _ => {}
    }

    if entry
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| !c.trim().is_empty())
    {
        return Some(McpServerTransport::Stdio);
    }

    let url = entry
        .get("url")
        .or_else(|| entry.get("serverUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())?;

    let path_only = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    if path_only.ends_with("/sse") {
        Some(McpServerTransport::Sse)
    } else {
        Some(McpServerTransport::Http)
    }
}

fn parse_raw_key_value_map(raw: Option<&Value>) -> Vec<McpKeyValueEntry> {
    let Some(val) = raw else {
        return Vec::new();
    };

    if let Some(arr) = val.as_array() {
        let entries: Vec<McpKeyValueEntry> = arr
            .iter()
            .filter_map(|item| {
                let obj = item.as_object()?;
                let name = obj.get("name")?.as_str()?.trim();
                let value = obj.get("value")?.as_str()?;

                (!name.is_empty()).then(|| McpKeyValueEntry {
                    name: name.to_string(),
                    value: value.to_string(),
                })
            })
            .collect();

        return normalize_mcp_key_value_entries(&entries);
    }

    if let Some(obj) = val.as_object() {
        let mut entries = Vec::new();

        for (k, v) in obj {
            let name = k.trim();

            if name.is_empty() || v.is_null() {
                continue;
            }

            let text = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => continue,
            };

            entries.push(McpKeyValueEntry {
                name: name.to_string(),
                value: text,
            });
        }

        return normalize_mcp_key_value_entries(&entries);
    }

    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_codex_mcp_toml_handles_multiline_arrays_and_subtables() {
        let raw = "\u{feff}
[mcp_servers.docs]
command = \"npx\"
args = [
    \"-y\",
    \"@example/docs-mcp\",
]
env = { MODE = \"strict\" }

[mcp_servers.remote]
url = \"https://mcp.example.com/rpc\"
enabled = false

[mcp_servers.remote.http_headers]
Authorization = \"Bearer secret\"
";

        let parsed = parse_codex_mcp_toml(raw, McpServerScope::Global, None, 100);

        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.servers.len(), 2);

        match &parsed.servers[0].transport {
            McpTransportConfig::Stdio {
                command, args, env, ..
            } => {
                assert_eq!(command, "npx");
                assert_eq!(
                    args,
                    &vec!["-y".to_string(), "@example/docs-mcp".to_string()]
                );
                assert_eq!(env.len(), 1);
                assert_eq!(env[0].name, "MODE");
                assert_eq!(env[0].value, "strict");
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }

        assert!(!parsed.servers[1].enabled);

        match &parsed.servers[1].transport {
            McpTransportConfig::Http { url, headers, .. } => {
                assert_eq!(url, "https://mcp.example.com/rpc");
                assert_eq!(headers.len(), 1);
                assert_eq!(headers[0].name, "Authorization");
            }
            other => panic!("expected http transport, got {other:?}"),
        }
    }
}
