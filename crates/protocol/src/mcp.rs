use nmd_base::id::{McpServerId, WorkspaceId};
use serde::{Deserialize, Serialize};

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<McpKeyValueEntry>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: Vec<McpKeyValueEntry>,
    },
    Sse {
        url: String,
        #[serde(default)]
        headers: Vec<McpKeyValueEntry>,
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

/// Structured MCP server/tool attribution attached to a `PermissionPrompt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPermissionTarget {
    pub server_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl McpPermissionTarget {
    pub fn new(server_name: impl Into<String>, tool_name: Option<String>) -> Option<Self> {
        let trimmed_server = server_name.into().trim().to_string();

        if trimmed_server.is_empty() {
            return None;
        }

        let cleaned_tool = tool_name
            .map(|tool| tool.trim().to_string())
            .filter(|tool| !tool.is_empty());

        Some(Self {
            server_name: trimmed_server,
            tool_name: cleaned_tool,
        })
    }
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
