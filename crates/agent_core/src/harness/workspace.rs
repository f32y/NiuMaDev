//! Optional workspace trust, external MCP discovery, and background diagnostics interfaces.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nmd_protocol::chat::BackgroundTask;
use nmd_storage::mcp::{McpServerConfig, McpServerScope};

/// Origin metadata tagging a set of external MCP servers discovered on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExternalMcpOrigin {
    pub key: &'static str,
    pub display_name: &'static str,
    pub scope: McpServerScope,
}

/// External MCP configuration file discovered by a harness or generic workspace scanner.
#[derive(Clone, Debug)]
pub struct DiscoveredExternalMcp {
    pub origin: ExternalMcpOrigin,
    pub path: PathBuf,
    pub servers: Vec<McpServerConfig>,
    pub warnings: Vec<String>,
}

/// Outcome of a native workspace trust config file write attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustWriteOutcome {
    Granted,
    Unchanged,
    Skipped,
}

/// Optional workspace integration capability covering trust grants and external MCP discovery.
///
/// All `_blocking` methods perform filesystem I/O and must run on a blocking worker pool.
pub trait HarnessWorkspaceIntegration: Send + Sync {
    /// Repository-relative config or hook paths inspected before granting automatic folder trust.
    fn sensitive_repo_paths(&self) -> &'static [&'static str] {
        &[]
    }

    /// Whether this harness supports persisting folder trust grants on disk.
    fn supports_trust(&self) -> bool {
        false
    }

    /// Marks `workspace_dir` as trusted in this harness's local configuration store.
    fn grant_workspace_trust_blocking(
        &self,
        _workspace_dir: &Path,
        _env: &BTreeMap<String, String>,
    ) -> Result<TrustWriteOutcome, String> {
        Ok(TrustWriteOutcome::Skipped)
    }

    /// Scans this harness's global and optional workspace-local MCP configuration files.
    fn discover_external_mcp_blocking(
        &self,
        _workspace_dir: Option<&Path>,
        _env: &BTreeMap<String, String>,
    ) -> Vec<DiscoveredExternalMcp> {
        Vec::new()
    }
}

/// Optional diagnostics capability locating harness-managed background task logs on disk.
pub trait HarnessDiagnostics: Send + Sync {
    /// Resolves the local log path for a background task given session context and provider env.
    fn resolve_background_task_log_blocking(
        &self,
        _task: &BackgroundTask,
        _external_chat_id: Option<&str>,
        _env: &BTreeMap<String, String>,
    ) -> Option<PathBuf> {
        None
    }
}
