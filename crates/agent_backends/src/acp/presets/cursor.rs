//! Cursor ACP preset plugin providing global and workspace `.cursor/mcp.json` discovery.

use std::collections::BTreeMap;
use std::path::Path;

use nmd_agent_core::harness::{DiscoveredExternalMcp, ExternalMcpOrigin};
use nmd_agent_core::time::now_ms;
use nmd_storage::mcp::McpServerScope;

use crate::acp::preset::AcpPresetPlugin;
use crate::shared::workspace_helpers::{discover_mcp_json_file, resolve_agent_home_in_env};

const CURSOR_GLOBAL_MCP_ORIGIN: ExternalMcpOrigin = ExternalMcpOrigin {
    key: "cursor-global",
    display_name: "Cursor (~/.cursor/mcp.json)",
    scope: McpServerScope::Global,
};

const CURSOR_WORKSPACE_MCP_ORIGIN: ExternalMcpOrigin = ExternalMcpOrigin {
    key: "cursor-workspace",
    display_name: "Cursor (.cursor/mcp.json)",
    scope: McpServerScope::Workspace,
};

pub(crate) struct CursorPresetPlugin;

impl AcpPresetPlugin for CursorPresetPlugin {
    fn preset_id(&self) -> &'static str {
        "cursor"
    }

    fn label(&self) -> &'static str {
        "Cursor"
    }

    fn default_command(&self) -> &'static str {
        "cursor-agent"
    }

    fn default_args(&self) -> &'static [&'static str] {
        &["acp"]
    }

    fn discover_external_mcp_blocking(
        &self,
        workspace_dir: Option<&Path>,
        env: &BTreeMap<String, String>,
    ) -> Vec<DiscoveredExternalMcp> {
        let mut results = Vec::new();
        let timestamp = now_ms();
        let home = resolve_agent_home_in_env(env);

        if let Some(entry) = discover_mcp_json_file(
            CURSOR_GLOBAL_MCP_ORIGIN,
            home.join(".cursor").join("mcp.json"),
            timestamp,
        ) {
            results.push(entry);
        }

        if let Some(root) = workspace_dir
            && let Some(entry) = discover_mcp_json_file(
                CURSOR_WORKSPACE_MCP_ORIGIN,
                root.join(".cursor").join("mcp.json"),
                timestamp,
            )
        {
            results.push(entry);
        }

        results
    }
}
