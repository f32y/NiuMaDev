use std::time::Duration;

use nmd_base::id::{McpServerId, WorkspaceId};
use serde::{Deserialize, Serialize};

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

impl McpServerScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace => "workspace",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpServerTransport {
    Stdio,
    Http,
    Sse,
}

impl McpServerTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }
}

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
