use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use nmd_protocol::id::{McpServerId, WorkspaceId};
use nmd_protocol::mcp::{
    McpKeyValueEntry, McpServerConfig, McpServerScope, McpServerTransport, McpTransportConfig,
};
use nmd_storage::database::SqliteDatabase;
use nmd_storage::secret_cipher::SecretCipher;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::RuntimeError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum McpImportConflictStrategy {
    #[default]
    Overwrite,
    Skip,
}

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

pub fn validate_mcp_http_url(raw_url: &str) -> Result<String, RuntimeError> {
    let trimmed = raw_url.trim();

    if trimmed.is_empty() {
        return Err(RuntimeError::invalid_request("MCP server URL is required"));
    }

    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| {
            RuntimeError::invalid_request(format!(
                "MCP server URL must use http:// or https:// (received '{trimmed}')"
            ))
        })?;

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");

    if authority.is_empty() || authority.contains(char::is_whitespace) {
        return Err(RuntimeError::invalid_request(format!(
            "Invalid MCP server URL: '{trimmed}'"
        )));
    }

    Ok(trimmed.to_string())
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
) -> Result<ParsedMcpImport, RuntimeError> {
    let cleaned = raw_json.trim_start_matches('\u{feff}').trim();

    if cleaned.is_empty() {
        return Err(RuntimeError::invalid_request("MCP JSON input is empty"));
    }

    let parsed: Value = serde_json::from_str(cleaned)
        .map_err(|err| RuntimeError::invalid_request(format!("Invalid JSON: {err}")))?;

    let Some(root_obj) = parsed.as_object() else {
        return Err(RuntimeError::invalid_request(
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

        return Err(RuntimeError::invalid_request(detail));
    }

    Ok(ParsedMcpImport { servers, warnings })
}

/// Parses `[mcp_servers.<name>]` tables (including `.env` and `.http_headers` subtables)
/// from Codex `config.toml` files.
pub fn parse_codex_mcp_toml(
    raw_toml: &str,
    scope: McpServerScope,
    workspace_id: Option<WorkspaceId>,
    now_ms: u64,
) -> ParsedMcpImport {
    #[derive(Default)]
    struct RawCodexMcp {
        command: Option<String>,
        args: Vec<String>,
        url: Option<String>,
        enabled: Option<bool>,
        env: BTreeMap<String, String>,
        headers: BTreeMap<String, String>,
    }

    let cleaned = raw_toml.trim_start_matches('\u{feff}');

    let mut section = SectionKind::Other;
    let mut order = Vec::new();
    let mut raw_servers: HashMap<String, RawCodexMcp> = HashMap::new();

    for raw_line in cleaned.lines() {
        let line = strip_toml_comment(raw_line).trim();

        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') && !line.starts_with("[[") {
            let header = line[1..line.len() - 1].trim();

            section = parse_codex_mcp_section_header(header);

            if let SectionKind::Server(ref name)
            | SectionKind::ServerEnv(ref name)
            | SectionKind::ServerHeaders(ref name) = section
                && !raw_servers.contains_key(name)
            {
                order.push(name.clone());
                raw_servers.insert(name.clone(), RawCodexMcp::default());
            }

            continue;
        }

        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };

        let key = parse_toml_key(lhs.trim());
        let val = rhs.trim();

        match &section {
            SectionKind::Other => {}
            SectionKind::Server(name) => {
                if let Some(entry) = raw_servers.get_mut(name) {
                    match key.as_str() {
                        "command" => {
                            if let Some(s) = parse_toml_string(val) {
                                entry.command = Some(s);
                            }
                        }
                        "args" => {
                            entry.args = parse_toml_string_array(val);
                        }
                        "url" => {
                            if let Some(s) = parse_toml_string(val) {
                                entry.url = Some(s);
                            }
                        }
                        "enabled" => {
                            if val == "true" {
                                entry.enabled = Some(true);
                            } else if val == "false" {
                                entry.enabled = Some(false);
                            }
                        }
                        "env" => {
                            for (k, v) in parse_toml_inline_string_table(val) {
                                entry.env.insert(k, v);
                            }
                        }
                        "http_headers" | "headers" => {
                            for (k, v) in parse_toml_inline_string_table(val) {
                                entry.headers.insert(k, v);
                            }
                        }
                        _ => {}
                    }
                }
            }
            SectionKind::ServerEnv(name) => {
                if let Some(entry) = raw_servers.get_mut(name)
                    && let Some(s) = parse_toml_string(val)
                {
                    entry.env.insert(key, s);
                }
            }
            SectionKind::ServerHeaders(name) => {
                if let Some(entry) = raw_servers.get_mut(name)
                    && let Some(s) = parse_toml_string(val)
                {
                    entry.headers.insert(key, s);
                }
            }
        }
    }

    let scoped_ws = if scope == McpServerScope::Workspace {
        workspace_id
    } else {
        None
    };

    let mut servers = Vec::new();
    let mut warnings = Vec::new();

    for name in order {
        let Some(raw) = raw_servers.remove(&name) else {
            continue;
        };

        let enabled = raw.enabled.unwrap_or(true);

        if let Some(command) = raw.command.filter(|c| !c.trim().is_empty()) {
            let env: Vec<McpKeyValueEntry> = raw
                .env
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
                    args: raw.args,
                    env: normalize_mcp_key_value_entries(&env),
                },
                updated_at_ms: now_ms,
            });
        } else if let Some(raw_url) = raw.url {
            match validate_mcp_http_url(&raw_url) {
                Ok(valid_url) => {
                    let headers: Vec<McpKeyValueEntry> = raw
                        .headers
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
    db: &SqliteDatabase,
    cipher: &SecretCipher,
    incoming: ParsedMcpImport,
    strategy: McpImportConflictStrategy,
) -> Result<McpImportReport, RuntimeError> {
    let existing = db.list_mcp_servers(cipher)?;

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

    let all_after = sort_mcp_servers(&db.list_mcp_servers(cipher)?);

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
                }
            } else {
                McpTransportConfig::Http {
                    url: valid_url,
                    headers,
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

fn parse_codex_mcp_section_header(header: &str) -> SectionKind {
    let parts = split_toml_dotted_keys(header);

    if parts.first().map(String::as_str) != Some("mcp_servers") {
        return SectionKind::Other;
    }

    match parts.len() {
        2 if !parts[1].is_empty() => SectionKind::Server(parts[1].clone()),
        3 if !parts[1].is_empty() && parts[2] == "env" => SectionKind::ServerEnv(parts[1].clone()),
        3 if !parts[1].is_empty() && matches!(parts[2].as_str(), "http_headers" | "headers") => {
            SectionKind::ServerHeaders(parts[1].clone())
        }
        _ => SectionKind::Other,
    }
}

enum SectionKind {
    Other,
    Server(String),
    ServerEnv(String),
    ServerHeaders(String),
}

fn split_toml_dotted_keys(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('"') => {
                if ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else if ch == '"' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            _ => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch == '.' {
                    parts.push(current.trim().to_string());
                    current.clear();
                } else {
                    current.push(ch);
                }
            }
        }
    }

    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }

    parts
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();

    let mut quote: Option<u8> = None;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];

        match quote {
            Some(b'"') => {
                if b == b'\\' {
                    i += 2;

                    continue;
                } else if b == b'"' {
                    quote = None;
                }
            }
            Some(b'\'') => {
                if b == b'\'' {
                    quote = None;
                }
            }
            _ => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'#' {
                    return &line[..i];
                }
            }
        }

        i += 1;
    }

    line
}

fn parse_toml_key(raw: &str) -> String {
    parse_toml_string(raw).unwrap_or_else(|| raw.trim().to_string())
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();

    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        return serde_json::from_str::<String>(trimmed).ok();
    }

    if trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2 {
        return Some(trimmed[1..trimmed.len() - 1].to_string());
    }

    None
}

fn parse_toml_string_array(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();

    if let Ok(arr) = serde_json::from_str::<Vec<String>>(trimmed) {
        return arr;
    }

    if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
        return Vec::new();
    }

    let inner = &trimmed[1..trimmed.len() - 1];

    split_top_level_commas(inner)
        .into_iter()
        .filter_map(|item| parse_toml_string(&item))
        .collect()
}

fn parse_toml_inline_string_table(raw: &str) -> Vec<(String, String)> {
    let trimmed = raw.trim();

    if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
        return Vec::new();
    }

    let inner = &trimmed[1..trimmed.len() - 1];

    split_top_level_commas(inner)
        .into_iter()
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            let key = parse_toml_key(k);
            let val = parse_toml_string(v)?;

            (!key.is_empty()).then_some((key, val))
        })
        .collect()
}

fn split_top_level_commas(input: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('"') => {
                current.push(ch);

                if ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else if ch == '"' {
                    quote = None;
                }
            }
            Some('\'') => {
                current.push(ch);

                if ch == '\'' {
                    quote = None;
                }
            }
            _ => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);

                    current.push(ch);
                } else if ch == ',' {
                    let trimmed = current.trim();

                    if !trimmed.is_empty() {
                        items.push(trimmed.to_string());
                    }

                    current.clear();
                } else {
                    current.push(ch);
                }
            }
        }
    }

    let tail = current.trim();

    if !tail.is_empty() {
        items.push(tail.to_string());
    }

    items
}
