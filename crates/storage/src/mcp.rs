use std::collections::HashMap;
use std::time::Duration;

use nmd_base::id::{McpServerId, WorkspaceId};
use nmd_base::impl_str_enum;
use serde::{Deserialize, Serialize};

use crate::error::StorageError;

/// Idle delay before NiuMaDev stops a shared/managed MCP server after all sessions using it close.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpSharedIdleShutdown {
    Immediate,
    #[default]
    FiveMinutes,
    TenMinutes,
    Never,
}

impl McpSharedIdleShutdown {
    pub const ALL: &[Self] = &[
        Self::Immediate,
        Self::FiveMinutes,
        Self::TenMinutes,
        Self::Never,
    ];

    pub fn duration(self) -> Option<Duration> {
        match self {
            Self::Immediate => Some(Duration::ZERO),
            Self::FiveMinutes => Some(Duration::from_secs(5 * 60)),
            Self::TenMinutes => Some(Duration::from_secs(10 * 60)),
            Self::Never => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpServerScope {
    Global,
    Workspace,
}

impl_str_enum!(McpServerScope {
    Global => "global",
    Workspace => "workspace",
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpServerTransport {
    Stdio,
    Http,
    Sse,
}

impl_str_enum!(McpServerTransport {
    Stdio => "stdio",
    Http => "http",
    Sse => "sse",
});

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpKeyValueEntry {
    pub name: String,
    pub value: String,
}

/// Optional external process launch spec supervised by NiuMaDev for a shared HTTP/SSE MCP server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpManagedLaunch {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<McpKeyValueEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
pub enum McpTransportConfig {
    #[serde(rename_all = "camelCase")]
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<McpKeyValueEntry>,
        #[serde(default)]
        share_via_http: bool,
    },
    #[serde(rename_all = "camelCase")]
    Http {
        url: String,
        #[serde(default)]
        headers: Vec<McpKeyValueEntry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<McpManagedLaunch>,
    },
    #[serde(rename_all = "camelCase")]
    Sse {
        url: String,
        #[serde(default)]
        headers: Vec<McpKeyValueEntry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launch: Option<McpManagedLaunch>,
    },
}

impl McpTransportConfig {
    pub fn kind(&self) -> McpServerTransport {
        match self {
            Self::Stdio { .. } => McpServerTransport::Stdio,
            Self::Http { .. } => McpServerTransport::Http,
            Self::Sse { .. } => McpServerTransport::Sse,
        }
    }

    pub fn is_managed_or_shared(&self) -> bool {
        match self {
            Self::Stdio { share_via_http, .. } => *share_via_http,
            Self::Http { launch, .. } | Self::Sse { launch, .. } => launch.is_some(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    pub id: McpServerId,
    pub name: String,
    pub scope: McpServerScope,
    pub workspace_id: Option<WorkspaceId>,
    pub enabled: bool,
    pub updated_at_ms: u64,
    #[serde(flatten)]
    pub transport: McpTransportConfig,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpImportConflictStrategy {
    #[default]
    Overwrite,
    Skip,
}

/// Normalizes an MCP server name into a canonical case-insensitive lookup key.
pub fn normalize_mcp_server_key(server_name: &str) -> Option<String> {
    let trimmed = server_name.trim();

    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_ascii_lowercase())
    }
}

/// Deduplicates and trims MCP key/value entries (env vars or HTTP headers) preserving first-seen
/// key order while keeping the last value for duplicate names.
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

/// Validates and trims an `http://` or `https://` MCP server URL with a non-empty host.
pub fn validate_mcp_http_url(raw_url: &str) -> Result<String, StorageError> {
    let trimmed = raw_url.trim();

    if trimmed.is_empty() {
        return Err(StorageError::InvalidInput(
            "MCP server URL is required".to_string(),
        ));
    }

    let Some(after_scheme) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return Err(StorageError::InvalidInput(format!(
            "MCP server URL must use http:// or https:// (received '{trimmed}')"
        )));
    };

    if !is_valid_http_authority_and_tail(after_scheme) {
        return Err(StorageError::InvalidInput(format!(
            "Invalid MCP server URL: '{trimmed}'"
        )));
    }

    Ok(trimmed.to_string())
}

fn is_valid_http_authority_and_tail(after_scheme: &str) -> bool {
    if after_scheme.is_empty()
        || after_scheme.starts_with(['/', '?', '#'])
        || after_scheme
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return false;
    }

    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);

    if host_port.is_empty() {
        return false;
    }

    if let Some(rest) = host_port.strip_prefix('[') {
        let Some((ipv6, suffix)) = rest.split_once(']') else {
            return false;
        };

        if ipv6.is_empty()
            || !ipv6
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return false;
        }

        return match suffix {
            "" => true,
            _ => suffix.strip_prefix(':').is_some_and(is_valid_mcp_port),
        };
    }

    let (host, port) = match host_port.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (host_port, None),
    };

    if host.is_empty()
        || host.chars().any(|ch| {
            matches!(
                ch,
                ':' | '[' | ']' | '\\' | '<' | '>' | '"' | '\'' | '^' | '`' | '{' | '}' | '|' | '@'
            )
        })
    {
        return false;
    }

    port.is_none_or(is_valid_mcp_port)
}

fn is_valid_mcp_port(port: &str) -> bool {
    port == "${PORT}"
        || (!port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok())
}

fn trim_non_empty_args(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .map(|val| val.trim().to_string())
        .filter(|val| !val.is_empty())
        .collect()
}

fn generate_mcp_server_id() -> McpServerId {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    McpServerId::from(format!(
        "mcp-{}-{}-{}-{}-{}",
        hex::encode(&bytes[0..4]),
        hex::encode(&bytes[4..6]),
        hex::encode(&bytes[6..8]),
        hex::encode(&bytes[8..10]),
        hex::encode(&bytes[10..16]),
    ))
}

/// Validates and normalizes HTTP/SSE transport URL, headers, and optional managed launch spec.
pub fn normalize_http_transport(
    url: &str,
    headers: &[McpKeyValueEntry],
    launch: Option<McpManagedLaunch>,
) -> Result<(String, Vec<McpKeyValueEntry>, Option<McpManagedLaunch>), StorageError> {
    let url = validate_mcp_http_url(url)?;
    let headers = normalize_mcp_key_value_entries(headers);

    let launch = match launch {
        None => None,
        Some(launch) => {
            let command = launch.command.trim().to_string();

            if command.is_empty() {
                return Err(StorageError::InvalidInput(
                    "Managed HTTP/SSE MCP server requires a launch command".to_string(),
                ));
            }

            Some(McpManagedLaunch {
                command,
                args: trim_non_empty_args(launch.args),
                env: normalize_mcp_key_value_entries(&launch.env),
            })
        }
    };

    Ok((url, headers, launch))
}

fn normalize_mcp_server_inner(
    mut server: McpServerConfig,
    validate_workspace_scope: bool,
) -> Result<McpServerConfig, StorageError> {
    let name = server.name.trim().to_string();

    if name.is_empty() {
        return Err(StorageError::InvalidInput(
            "MCP server name must not be empty".to_string(),
        ));
    }

    server.name = name;

    if server.scope == McpServerScope::Global {
        server.workspace_id = None;
    } else if validate_workspace_scope && server.workspace_id.is_none() {
        return Err(StorageError::InvalidInput(
            "workspace scope requires selecting a workspace".to_string(),
        ));
    }

    server.transport = match server.transport {
        McpTransportConfig::Stdio {
            command,
            args,
            env,
            share_via_http,
        } => {
            let command = command.trim().to_string();

            if command.is_empty() {
                return Err(StorageError::InvalidInput(
                    "Stdio MCP server requires a command".to_string(),
                ));
            }

            McpTransportConfig::Stdio {
                command,
                args: trim_non_empty_args(args),
                env: normalize_mcp_key_value_entries(&env),
                share_via_http,
            }
        }
        McpTransportConfig::Http {
            url,
            headers,
            launch,
        } => {
            let (url, headers, launch) = normalize_http_transport(&url, &headers, launch)?;
            McpTransportConfig::Http {
                url,
                headers,
                launch,
            }
        }
        McpTransportConfig::Sse {
            url,
            headers,
            launch,
        } => {
            let (url, headers, launch) = normalize_http_transport(&url, &headers, launch)?;
            McpTransportConfig::Sse {
                url,
                headers,
                launch,
            }
        }
    };

    if server.id.as_str().trim().is_empty() {
        server.id = generate_mcp_server_id();
    }

    Ok(server)
}

/// Validates and normalizes an MCP server configuration before saving or importing.
pub fn normalize_mcp_server(server: McpServerConfig) -> Result<McpServerConfig, StorageError> {
    normalize_mcp_server_inner(server, true)
}

/// Normalizes MCP server fields inside storage writes while deferring invalid workspace-scope
/// rows to SQLite's table CHECK constraint.
pub(crate) fn normalize_mcp_server_for_storage(
    server: McpServerConfig,
) -> Result<McpServerConfig, StorageError> {
    normalize_mcp_server_inner(server, false)
}

/// Persisted "Always allow" approval entry for an MCP server.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerApproval {
    pub server_name: String,
    pub approved_at_ms: u64,
}

/// Persisted collection of client-managed MCP server approvals stored in `app_state`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedMcpApprovals {
    #[serde(default)]
    pub always_allowed_servers: Vec<McpServerApproval>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_mcp_server_trims_fields_filters_blank_args_and_dedups_env() {
        let server = McpServerConfig {
            id: McpServerId::from("   "),
            name: "  GitHub MCP  ".to_string(),
            scope: McpServerScope::Global,
            workspace_id: Some(WorkspaceId::from("ignored-ws")),
            enabled: true,
            updated_at_ms: 42,
            transport: McpTransportConfig::Stdio {
                command: "  npx  ".to_string(),
                args: vec![
                    "  -y ".to_string(),
                    "   ".to_string(),
                    "@mcp/github".to_string(),
                ],
                env: vec![
                    McpKeyValueEntry {
                        name: " ".to_string(),
                        value: "skip".to_string(),
                    },
                    McpKeyValueEntry {
                        name: " TOKEN ".to_string(),
                        value: "first".to_string(),
                    },
                    McpKeyValueEntry {
                        name: "TOKEN".to_string(),
                        value: "second".to_string(),
                    },
                ],
                share_via_http: false,
            },
        };

        let normalized = normalize_mcp_server(server).expect("normalize stdio");
        assert!(normalized.id.as_str().starts_with("mcp-"));
        assert_eq!(normalized.name, "GitHub MCP");
        assert_eq!(normalized.workspace_id, None);
        assert_eq!(normalized.updated_at_ms, 42);

        match normalized.transport {
            McpTransportConfig::Stdio {
                command, args, env, ..
            } => {
                assert_eq!(command, "npx");
                assert_eq!(args, vec!["-y".to_string(), "@mcp/github".to_string()]);
                assert_eq!(
                    env,
                    vec![McpKeyValueEntry {
                        name: "TOKEN".to_string(),
                        value: "second".to_string(),
                    }]
                );
            }
            other => panic!("expected stdio transport, got {other:?}"),
        }
    }

    #[test]
    fn validate_mcp_http_url_checks_scheme_host_and_port() {
        assert_eq!(
            validate_mcp_http_url("  https://mcp.example.com/sse  ").expect("https"),
            "https://mcp.example.com/sse"
        );
        assert_eq!(
            validate_mcp_http_url("http://[::1]:3000/mcp").expect("ipv6"),
            "http://[::1]:3000/mcp"
        );
        assert_eq!(
            validate_mcp_http_url("http://127.0.0.1:${PORT}/mcp").expect("port placeholder"),
            "http://127.0.0.1:${PORT}/mcp"
        );
        assert!(validate_mcp_http_url("   ").is_err());
        assert!(validate_mcp_http_url("ftp://example.com").is_err());
        assert!(validate_mcp_http_url("http://").is_err());
        assert!(validate_mcp_http_url("http:///path").is_err());
        assert!(validate_mcp_http_url("http://example.com:99999").is_err());
        assert!(validate_mcp_http_url("http://bad host/mcp").is_err());
    }

    #[test]
    fn normalize_mcp_server_key_trims_and_lowercases_ascii() {
        assert_eq!(
            normalize_mcp_server_key("  GitHub "),
            Some("github".to_string())
        );
        assert_eq!(normalize_mcp_server_key("   "), None);
    }
}
