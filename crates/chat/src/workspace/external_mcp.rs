pub use nmd_agent_core::harness::{DiscoveredExternalMcp, ExternalMcpOrigin};
pub use nmd_agent_core::utils::extract_http_host_port;
pub use nmd_storage::mcp::{McpImportConflictStrategy, normalize_mcp_key_value_entries};

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::{env, fs};

use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::HarnessRegistry;
use nmd_agent_core::provider_env::{remove_env_key, set_env_key};
use nmd_base::id::{McpServerId, WorkspaceId};
use nmd_storage::mcp::{
    McpKeyValueEntry, McpServerConfig, McpServerScope, McpServerTransport, McpTransportConfig,
    normalize_mcp_server, normalize_mcp_server_key,
    validate_mcp_http_url as validate_storage_mcp_http_url,
};
use nmd_storage::secret_cipher::SecretCipher;
use nmd_storage::{DbWrite, StorageError};
use serde_json::{Map, Value};
use uuid::Uuid;

pub const WORKSPACE_MCP_JSON_ORIGIN: ExternalMcpOrigin = ExternalMcpOrigin {
    key: "workspace-mcp-json",
    display_name: "Workspace (.mcp.json)",
    scope: McpServerScope::Workspace,
};

#[derive(Clone, Debug)]
pub struct ParsedMcpImport {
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

pub fn validate_mcp_http_url(raw_url: &str) -> Result<String, ChatError> {
    validate_storage_mcp_http_url(raw_url).map_err(|err| match err {
        StorageError::InvalidInput(msg) => ChatError::invalid_request(msg),
        other => ChatError::from(other),
    })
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
            .then_with(|| {
                let key_a = normalize_mcp_server_key(&a.name).unwrap_or_default();
                let key_b = normalize_mcp_server_key(&b.name).unwrap_or_default();
                key_a.cmp(&key_b)
            })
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

    let mut insert_matching = |predicate: &dyn Fn(&McpServerConfig) -> bool| {
        for server in &ordered {
            if !server.enabled || !predicate(server) {
                continue;
            }

            let Some(key) = normalize_mcp_server_key(&server.name) else {
                continue;
            };

            if !by_name.contains_key(&key) {
                order_keys.push(key.clone());
            }

            by_name.insert(key, server.clone());
        }
    };

    insert_matching(&|s| s.scope == McpServerScope::Global);
    insert_matching(&|s| {
        s.scope == McpServerScope::Workspace && s.workspace_id.as_ref() == Some(workspace_id)
    });

    order_keys
        .into_iter()
        .filter_map(|key| by_name.remove(&key))
        .collect()
}

/// Parses MCP server definitions from `.mcp.json`, `{ "mcpServers": { ... } }`,
/// `{ "servers": { ... } }`, a direct name-to-config map, or a single server object.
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

/// Discovers external MCP server configs across all registered harnesses and generic
/// workspace `.mcp.json` using the supplied environment map.
pub fn discover_external_mcp_configs_with_env(
    harnesses: &HarnessRegistry,
    home_dir: Option<&Path>,
    env_map: &BTreeMap<String, String>,
    workspace_root: Option<&Path>,
    workspace_id: Option<&WorkspaceId>,
    now_ms: u64,
) -> Vec<DiscoveredExternalMcp> {
    let mut effective_env = env_map.clone();

    if let Some(home) = home_dir {
        let home_str = home.to_string_lossy().into_owned();
        set_env_key(&mut effective_env, "HOME", &home_str);
        set_env_key(&mut effective_env, "USERPROFILE", &home_str);
        remove_env_key(&mut effective_env, "HOMEDRIVE");
        remove_env_key(&mut effective_env, "HOMEPATH");
    }

    let mut results = Vec::new();

    for harness in harnesses.all() {
        let Some(ws_integration) = harness.workspace() else {
            continue;
        };

        for mut entry in
            ws_integration.discover_external_mcp_blocking(workspace_root, &effective_env)
        {
            let effective_scope = match entry.origin.scope {
                McpServerScope::Global => McpServerScope::Global,
                McpServerScope::Workspace => {
                    if workspace_id.is_some() {
                        McpServerScope::Workspace
                    } else {
                        McpServerScope::Global
                    }
                }
            };

            let scoped_ws = if effective_scope == McpServerScope::Workspace {
                workspace_id.cloned()
            } else {
                None
            };

            for server in &mut entry.servers {
                server.scope = effective_scope;
                server.workspace_id = scoped_ws.clone();
                server.updated_at_ms = now_ms;
            }

            results.push(entry);
        }
    }

    if let Some(root) = workspace_root {
        let path = root.join(".mcp.json");

        if let Ok(raw) = fs::read_to_string(&path) {
            let ws_scope = if workspace_id.is_some() {
                McpServerScope::Workspace
            } else {
                McpServerScope::Global
            };

            if let Ok(imported) =
                parse_mcp_config_json(&raw, ws_scope, workspace_id.cloned(), now_ms)
            {
                results.push(DiscoveredExternalMcp {
                    origin: WORKSPACE_MCP_JSON_ORIGIN,
                    path,
                    servers: imported.servers,
                    warnings: imported.warnings,
                });
            }
        }
    }

    results
}

/// Discovers external MCP server configs across all registered harnesses and generic
/// workspace `.mcp.json` files without failing on missing files.
pub fn discover_external_mcp_configs(
    harnesses: &HarnessRegistry,
    home_dir: Option<&Path>,
    workspace_root: Option<&Path>,
    workspace_id: Option<&WorkspaceId>,
    now_ms: u64,
) -> Vec<DiscoveredExternalMcp> {
    let env_map: BTreeMap<String, String> = env::vars().collect();

    discover_external_mcp_configs_with_env(
        harnesses,
        home_dir,
        &env_map,
        workspace_root,
        workspace_id,
        now_ms,
    )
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
        if let Some(name_key) = normalize_mcp_server_key(&srv.name) {
            existing_by_key.insert(
                (srv.scope, srv.workspace_id.clone(), name_key),
                srv.id.clone(),
            );
        }
    }

    let mut imported_count = 0_usize;
    let mut updated_count = 0_usize;
    let mut skipped_count = 0_usize;
    let mut warnings = incoming.warnings;

    for raw_server in incoming.servers {
        let mut server = match normalize_mcp_server(raw_server) {
            Ok(normalized) => normalized,
            Err(err) => {
                warnings.push(format!("Skipped invalid MCP server: {err}"));
                skipped_count += 1;
                continue;
            }
        };

        let Some(name_key) = normalize_mcp_server_key(&server.name) else {
            skipped_count += 1;
            continue;
        };

        let key = (server.scope, server.workspace_id.clone(), name_key);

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
        warnings,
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use nmd_agent_core::harness::{HarnessWorkspaceIntegration, MockHarness};
    use nmd_protocol::provider::HarnessType;
    use nmd_storage::Database;
    use tempfile::tempdir;

    use super::*;

    struct MockMcpWorkspace;

    impl HarnessWorkspaceIntegration for MockMcpWorkspace {
        fn discover_external_mcp_blocking(
            &self,
            workspace_dir: Option<&Path>,
            env: &BTreeMap<String, String>,
        ) -> Vec<DiscoveredExternalMcp> {
            let mut found = Vec::new();

            if let Some(home) = env.get("HOME") {
                found.push(DiscoveredExternalMcp {
                    origin: ExternalMcpOrigin {
                        key: "mock-global",
                        display_name: "Mock Global",
                        scope: McpServerScope::Global,
                    },
                    path: PathBuf::from(home).join("mock.json"),
                    servers: vec![McpServerConfig {
                        id: McpServerId::from("mcp-mock-global"),
                        name: "mock_global".to_string(),
                        scope: McpServerScope::Global,
                        workspace_id: None,
                        enabled: true,
                        transport: McpTransportConfig::Stdio {
                            command: "npx".to_string(),
                            args: vec!["-y".to_string(), "@mcp/mock".to_string()],
                            env: Vec::new(),
                            share_via_http: false,
                        },
                        updated_at_ms: 1,
                    }],
                    warnings: Vec::new(),
                });
            }

            if let Some(root) = workspace_dir {
                found.push(DiscoveredExternalMcp {
                    origin: ExternalMcpOrigin {
                        key: "mock-workspace",
                        display_name: "Mock Workspace",
                        scope: McpServerScope::Workspace,
                    },
                    path: root.join(".mock/mcp.json"),
                    servers: vec![McpServerConfig {
                        id: McpServerId::from("mcp-mock-ws"),
                        name: "mock_ws".to_string(),
                        scope: McpServerScope::Workspace,
                        workspace_id: None,
                        enabled: true,
                        transport: McpTransportConfig::Stdio {
                            command: "node".to_string(),
                            args: vec!["server.js".to_string()],
                            env: Vec::new(),
                            share_via_http: false,
                        },
                        updated_at_ms: 1,
                    }],
                    warnings: Vec::new(),
                });
            }

            found
        }
    }

    #[test]
    fn discover_external_mcp_aggregates_harnesses_and_stamps_workspace_scope() {
        let temp = tempdir().expect("temp dir");
        let home = temp.path().join("home");
        let ws = temp.path().join("repo");
        fs::create_dir_all(&home).expect("home");
        fs::create_dir_all(&ws).expect("ws");

        fs::write(
            ws.join(".mcp.json"),
            r#"{"mcpServers":{"repo_srv":{"command":"npx","args":["-y","@mcp/repo"]}}}"#,
        )
        .expect("write .mcp.json");

        let harnesses = HarnessRegistry::from_harnesses(vec![Arc::new(
            MockHarness::new(HarnessType::Claude).with_workspace(Arc::new(MockMcpWorkspace)),
        )]);
        let ws_id = WorkspaceId::from("ws-1");

        let discovered = discover_external_mcp_configs_with_env(
            &harnesses,
            Some(&home),
            &BTreeMap::new(),
            Some(&ws),
            Some(&ws_id),
            42,
        );

        assert_eq!(discovered.len(), 3);
        let global_entry = discovered
            .iter()
            .find(|entry| entry.origin.key == "mock-global")
            .expect("global entry");
        assert_eq!(global_entry.servers[0].scope, McpServerScope::Global);
        assert_eq!(global_entry.servers[0].workspace_id, None);
        assert_eq!(global_entry.servers[0].updated_at_ms, 42);

        let ws_entry = discovered
            .iter()
            .find(|entry| entry.origin.key == "mock-workspace")
            .expect("workspace entry");
        assert_eq!(ws_entry.servers[0].scope, McpServerScope::Workspace);
        assert_eq!(ws_entry.servers[0].workspace_id, Some(ws_id.clone()));

        let repo_entry = discovered
            .iter()
            .find(|entry| entry.origin.key == WORKSPACE_MCP_JSON_ORIGIN.key)
            .expect(".mcp.json entry");
        assert_eq!(repo_entry.servers[0].name, "repo_srv");
        assert_eq!(repo_entry.servers[0].workspace_id, Some(ws_id));
    }

    #[test]
    fn import_mcp_servers_normalizes_untrimmed_fields_and_resolves_conflicts_via_canonical_key() {
        let cipher = SecretCipher::ephemeral();

        let raw_import = ParsedMcpImport {
            servers: vec![McpServerConfig {
                id: McpServerId::from(""),
                name: "  GitHub  ".to_string(),
                scope: McpServerScope::Global,
                workspace_id: Some(WorkspaceId::from("should-clear")),
                enabled: true,
                updated_at_ms: 100,
                transport: McpTransportConfig::Stdio {
                    command: "  npx  ".to_string(),
                    args: vec![
                        " -y ".to_string(),
                        "   ".to_string(),
                        "@mcp/github".to_string(),
                    ],
                    env: vec![
                        McpKeyValueEntry {
                            name: " ".to_string(),
                            value: "ignored".to_string(),
                        },
                        McpKeyValueEntry {
                            name: " TOKEN ".to_string(),
                            value: "v1".to_string(),
                        },
                    ],
                    share_via_http: false,
                },
            }],
            warnings: Vec::new(),
        };

        let conflict_import = ParsedMcpImport {
            servers: vec![McpServerConfig {
                id: McpServerId::from("mcp-different"),
                name: "github".to_string(),
                scope: McpServerScope::Global,
                workspace_id: None,
                enabled: true,
                updated_at_ms: 200,
                transport: McpTransportConfig::Stdio {
                    command: "node".to_string(),
                    args: vec!["server.js".to_string()],
                    env: Vec::new(),
                    share_via_http: false,
                },
            }],
            warnings: Vec::new(),
        };

        let (_db, (first_report, skip_report, overwrite_report)) =
            Database::open_in_memory_and_hydrate(|tx| {
                let first = import_mcp_servers_into_db(
                    tx,
                    &cipher,
                    raw_import,
                    McpImportConflictStrategy::Overwrite,
                )
                .expect("first import");

                let skipped = import_mcp_servers_into_db(
                    tx,
                    &cipher,
                    conflict_import.clone(),
                    McpImportConflictStrategy::Skip,
                )
                .expect("skip import");

                let overwritten = import_mcp_servers_into_db(
                    tx,
                    &cipher,
                    conflict_import,
                    McpImportConflictStrategy::Overwrite,
                )
                .expect("overwrite import");

                Ok((first, skipped, overwritten))
            })
            .expect("hydrate db");

        assert_eq!(first_report.imported_count, 1);
        assert_eq!(first_report.servers.len(), 1);
        let saved = &first_report.servers[0];
        assert_eq!(saved.name, "GitHub");
        assert_eq!(saved.workspace_id, None);
        assert!(!saved.id.as_str().is_empty());

        match &saved.transport {
            McpTransportConfig::Stdio {
                command, args, env, ..
            } => {
                assert_eq!(command, "npx");
                assert_eq!(args, &vec!["-y".to_string(), "@mcp/github".to_string()]);
                assert_eq!(
                    env,
                    &vec![McpKeyValueEntry {
                        name: "TOKEN".to_string(),
                        value: "v1".to_string(),
                    }]
                );
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }

        assert_eq!(skip_report.skipped_count, 1);
        assert_eq!(skip_report.updated_count, 0);

        assert_eq!(overwrite_report.updated_count, 1);
        assert_eq!(overwrite_report.servers.len(), 1);
        assert_eq!(overwrite_report.servers[0].id, saved.id);
        assert_eq!(overwrite_report.servers[0].name, "github");
    }
}
