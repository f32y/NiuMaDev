use serde::{Deserialize, Serialize};

use crate::id::{McpServerId, WorkspaceId};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpImportConflictStrategy {
    Overwrite,
    Skip,
}
