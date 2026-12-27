//! Shared atomic trust-file locking, path canonicalization, and generic MCP config file parsers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::{env, fs};

use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{DiscoveredExternalMcp, ExternalMcpOrigin};
use nmd_agent_core::provider_env::get_env_value;
use nmd_base::id::{McpServerId, WorkspaceId};
use nmd_base::path::strip_windows_verbatim_prefix;
use nmd_platform::fs::{AtomicWriteOptions, write_file_atomically as write_atomic_with_options};
use nmd_platform::path::{
    normalize_path_for_compare, resolve_home_dir, resolve_home_dir_from_lookup,
};
use nmd_storage::StorageError;
use nmd_storage::mcp::{
    McpKeyValueEntry, McpServerConfig, McpServerScope, McpServerTransport, McpTransportConfig,
    normalize_mcp_key_value_entries, validate_mcp_http_url as validate_storage_mcp_http_url,
};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item};
use uuid::Uuid;

/// Outcome of a native workspace trust config file write attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrustWriteOutcome {
    Granted,
    Unchanged,
    Skipped,
}

/// Parsed MCP server list and non-fatal warnings returned by generic config parsers.
#[derive(Clone, Debug, Default)]
pub(crate) struct ParsedMcpImport {
    pub(crate) servers: Vec<McpServerConfig>,
    pub(crate) warnings: Vec<String>,
}

/// Resolves the effective user home directory from `env_map` or the host OS.
pub(crate) fn resolve_agent_home_in_env(env_map: &BTreeMap<String, String>) -> PathBuf {
    if let Some(home) =
        resolve_home_dir_from_lookup(|key| get_env_value(env_map, key).map(str::to_string))
    {
        return home;
    }
    if let Some(home) = resolve_home_dir() {
        return home;
    }

    env::current_dir().unwrap_or_else(|_| env::temp_dir())
}

/// Returns whether `raw` denotes a Windows UNC network share path.
pub(crate) fn is_unc_path(raw: &str) -> bool {
    let trimmed = raw.trim();

    if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        return rest.len() >= 4
            && rest[..3].eq_ignore_ascii_case("UNC")
            && rest.as_bytes()[3] == b'\\';
    }
    if let Some(rest) = trimmed.strip_prefix("//?/") {
        return rest.len() >= 4
            && rest[..3].eq_ignore_ascii_case("UNC")
            && rest.as_bytes()[3] == b'/';
    }
    if let Some(rest) = trimmed.strip_prefix(r"\\") {
        return !rest.is_empty()
            && !rest.starts_with('?')
            && !rest.starts_with('.')
            && !rest.starts_with('\\');
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        return !rest.is_empty()
            && !rest.starts_with('?')
            && !rest.starts_with('.')
            && !rest.starts_with('/');
    }

    false
}

pub(crate) fn normalize_comparison_key(raw: &str) -> String {
    normalize_path_for_compare(&strip_windows_verbatim_prefix(raw))
}

pub(crate) fn is_filesystem_root(key: &str) -> bool {
    if key == "/" {
        return true;
    }

    let bytes = key.as_bytes();

    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || (bytes.len() == 3 && bytes[2] == b'/'))
    {
        return true;
    }

    if let Some(unc) = key.strip_prefix("//") {
        let segs: Vec<&str> = unc.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() <= 2 {
            return true;
        }
    }

    false
}

fn should_probe_filesystem_path(raw_path: &str) -> bool {
    if is_unc_path(raw_path) {
        return false;
    }

    let key = normalize_comparison_key(raw_path);
    !key.is_empty() && !key.starts_with("//") && !is_filesystem_root(&key)
}

pub(crate) fn clean_posix_path(path: &Path) -> String {
    let raw = strip_windows_verbatim_prefix(&path.to_string_lossy());

    if is_unc_path(&raw) {
        let normalized = raw.replace('\\', "/");
        let rest = normalized.trim_start_matches('/');
        let mut segments: Vec<&str> = Vec::new();

        for seg in rest.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }

            if seg == ".." {
                if segments.len() > 2 {
                    segments.pop();
                }
            } else {
                segments.push(seg);
            }
        }

        return format!("//{}", segments.join("/"));
    }

    let mut clean = PathBuf::new();

    for comp in Path::new(&raw).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }

    let rendered = clean.to_string_lossy().replace('\\', "/");

    if rendered.len() > 1 && rendered.ends_with('/') {
        let trimmed = rendered.trim_end_matches('/');

        if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
            return format!("{trimmed}/");
        }

        return trimmed.to_string();
    }

    rendered
}

pub(crate) fn collect_path_forms(folder_path: &str) -> Vec<String> {
    let mut forms = Vec::new();
    let mut seen = HashSet::new();
    let stripped = strip_windows_verbatim_prefix(folder_path);

    if seen.insert(stripped.clone()) {
        forms.push(stripped.clone());
    }

    let cleaned = clean_posix_path(Path::new(&stripped));

    if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
        forms.push(cleaned);
    }

    if should_probe_filesystem_path(&stripped)
        && let Ok(canon) = fs::canonicalize(&stripped)
    {
        let canon_str = strip_windows_verbatim_prefix(&canon.to_string_lossy());

        if seen.insert(canon_str.clone()) {
            forms.push(canon_str.clone());
        }

        let canon_posix = canon_str.replace('\\', "/");

        if seen.insert(canon_posix.clone()) {
            forms.push(canon_posix);
        }
    }

    forms
}

pub(crate) fn canonicalize_trust_path(folder_path: &str) -> String {
    let stripped = strip_windows_verbatim_prefix(folder_path);

    if !should_probe_filesystem_path(&stripped) {
        return stripped;
    }

    fs::canonicalize(&stripped)
        .map(|p| strip_windows_verbatim_prefix(&p.to_string_lossy()))
        .unwrap_or_else(|_| clean_posix_path(Path::new(&stripped)))
}

/// Serializes concurrent mutations targeting the same config file path across worker threads.
pub(crate) fn with_path_lock<T, F>(path: &Path, operation: F) -> T
where
    F: FnOnce() -> T,
{
    static PATH_LOCKS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();

    struct PathLockCleanupGuard {
        locks: &'static Mutex<HashMap<String, Weak<Mutex<()>>>>,
        key: String,
    }

    impl Drop for PathLockCleanupGuard {
        fn drop(&mut self) {
            let mut guard = self.locks.lock();

            if guard
                .get(&self.key)
                .is_some_and(|weak| weak.strong_count() == 0)
            {
                guard.remove(&self.key);
            }
        }
    }

    let locks = PATH_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = normalize_comparison_key(&path.to_string_lossy());

    let _cleanup = PathLockCleanupGuard {
        locks,
        key: key.clone(),
    };

    let entry_lock = {
        let mut guard = locks.lock();

        if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
            existing
        } else {
            let created = Arc::new(Mutex::new(()));
            guard.insert(key, Arc::downgrade(&created));
            created
        }
    };

    let _guard = entry_lock.lock();

    operation()
}

pub(crate) fn write_trust_file_atomically(path: &Path, content: &[u8]) -> Result<(), String> {
    write_atomic_with_options(
        path,
        content,
        AtomicWriteOptions {
            create_parents: true,
            mode_0600: true,
            sync_all: true,
            ..AtomicWriteOptions::default()
        },
    )
    .map_err(|err| format!("Failed writing trust file {}: {err}", path.display()))
}

/// Locks `config_path`, loads its JSON object, runs `mutate`, and atomically writes back when granted.
pub(crate) fn mutate_json_trust_config(
    config_path: &Path,
    create_if_missing: bool,
    mutate: impl FnOnce(&mut Map<String, Value>) -> TrustWriteOutcome,
) -> TrustWriteOutcome {
    with_path_lock(config_path, || {
        let mut config = match fs::read_to_string(config_path) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(map)) => map,
                _ => return TrustWriteOutcome::Skipped,
            },
            Err(err) if create_if_missing && err.kind() == ErrorKind::NotFound => Map::new(),
            Err(_) => return TrustWriteOutcome::Skipped,
        };

        match mutate(&mut config) {
            TrustWriteOutcome::Granted => {
                let Ok(mut rendered) = serde_json::to_string_pretty(&Value::Object(config)) else {
                    return TrustWriteOutcome::Skipped;
                };

                rendered.push('\n');

                if write_trust_file_atomically(config_path, rendered.as_bytes()).is_ok() {
                    TrustWriteOutcome::Granted
                } else {
                    TrustWriteOutcome::Skipped
                }
            }
            other => other,
        }
    })
}

fn validate_mcp_http_url(raw_url: &str) -> Result<String, ChatError> {
    validate_storage_mcp_http_url(raw_url).map_err(|err| match err {
        StorageError::InvalidInput(msg) => ChatError::invalid_request(msg),
        other => ChatError::from(other),
    })
}

/// Parses MCP server definitions from standard `{ "mcpServers": { ... } }`, `{ "servers": { ... } }`,
/// direct map, or single-server JSON documents.
pub(crate) fn parse_mcp_config_json(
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

/// Parses `[mcp_servers.<name>]` TOML tables into [`ParsedMcpImport`].
pub(crate) fn parse_mcp_toml(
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
            warnings.push(format!("Failed to parse TOML MCP config: {err}"));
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

        let name = raw_name.trim().to_string();

        if name.is_empty() {
            warnings.push("Skipped MCP server entry with empty name.".to_string());
            continue;
        }

        let enabled = entry.get("enabled").and_then(Item::as_bool).unwrap_or(true);

        let command = entry
            .get("command")
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string);

        let args: Vec<String> = entry
            .get("args")
            .and_then(Item::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|val| val.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let url = entry.get("url").and_then(Item::as_str).map(str::to_string);
        let env_map = extract_toml_string_table(entry.get("env"));
        let mut headers_map = extract_toml_string_table(entry.get("http_headers"));

        for (key, value) in extract_toml_string_table(entry.get("headers")) {
            headers_map.insert(key, value);
        }

        if let Some(command) = command {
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
                    warnings.push(format!("Skipped MCP '{name}': {error}"));
                }
            }
        } else {
            warnings.push(format!("Skipped MCP '{name}': missing 'command' or 'url'."));
        }
    }

    ParsedMcpImport { servers, warnings }
}

/// Discovers external MCP servers from a standard JSON file if it exists and contains entries.
pub(crate) fn discover_mcp_json_file(
    origin: ExternalMcpOrigin,
    path: PathBuf,
    now_ms: u64,
) -> Option<DiscoveredExternalMcp> {
    let raw = fs::read_to_string(&path).ok()?;
    let imported = parse_mcp_config_json(&raw, origin.scope, None, now_ms).ok()?;

    if imported.servers.is_empty() && imported.warnings.is_empty() {
        return None;
    }

    Some(DiscoveredExternalMcp {
        origin,
        path,
        servers: imported.servers,
        warnings: imported.warnings,
    })
}

/// Discovers external MCP servers nested under top-level `"mcpServers"` inside a larger JSON file.
pub(crate) fn discover_mcp_servers_key_file(
    origin: ExternalMcpOrigin,
    path: PathBuf,
    now_ms: u64,
) -> Option<DiscoveredExternalMcp> {
    let raw = fs::read_to_string(&path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let mcp_map = parsed
        .get("mcpServers")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())?;
    let wrapped = serde_json::to_string(&json!({ "mcpServers": mcp_map })).ok()?;
    let imported = parse_mcp_config_json(&wrapped, origin.scope, None, now_ms).ok()?;

    if imported.servers.is_empty() && imported.warnings.is_empty() {
        return None;
    }

    Some(DiscoveredExternalMcp {
        origin,
        path,
        servers: imported.servers,
        warnings: imported.warnings,
    })
}

/// Discovers external MCP servers from a TOML file containing `[mcp_servers.*]` tables.
pub(crate) fn discover_mcp_toml_file(
    origin: ExternalMcpOrigin,
    path: PathBuf,
    now_ms: u64,
) -> Option<DiscoveredExternalMcp> {
    let raw = fs::read_to_string(&path).ok()?;
    let imported = parse_mcp_toml(&raw, origin.scope, None, now_ms);

    if imported.servers.is_empty() && imported.warnings.is_empty() {
        return None;
    }

    Some(DiscoveredExternalMcp {
        origin,
        path,
        servers: imported.servers,
        warnings: imported.warnings,
    })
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

fn push_parsed_json_server(
    raw_name: &str,
    entry: &Value,
    scope: McpServerScope,
    workspace_id: Option<WorkspaceId>,
    now_ms: u64,
    out_servers: &mut Vec<McpServerConfig>,
    warnings: &mut Vec<String>,
) {
    let trimmed_name = raw_name.trim();

    if trimmed_name.is_empty() {
        warnings.push("Skipped MCP server entry with empty name.".to_string());
        return;
    }

    let Some(obj) = entry.as_object() else {
        warnings.push(format!(
            "Skipped '{trimmed_name}': server definition must be a JSON object."
        ));
        return;
    };

    let Some(transport_kind) = infer_imported_transport(obj) else {
        warnings.push(format!(
            "Skipped '{trimmed_name}': missing 'command' or 'url'."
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
                        .map(str::trim)
                        .filter(|arg| !arg.is_empty())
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
