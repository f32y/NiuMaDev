//! Workspace repo paths and external MCP discovery aggregated across ACP presets.

use std::collections::BTreeMap;
use std::path::Path;

use nmd_agent_core::harness::{DiscoveredExternalMcp, HarnessWorkspaceIntegration};

use crate::acp::presets::SPECIAL_ACP_PLUGINS;
use crate::acp::presets::gemini_cli::GEMINI_SENSITIVE_REPO_PATHS;

pub(crate) struct AcpWorkspaceIntegration;

impl HarnessWorkspaceIntegration for AcpWorkspaceIntegration {
    fn sensitive_repo_paths(&self) -> &'static [&'static str] {
        GEMINI_SENSITIVE_REPO_PATHS
    }

    fn supports_trust(&self) -> bool {
        false
    }

    fn discover_external_mcp_blocking(
        &self,
        workspace_dir: Option<&Path>,
        env: &BTreeMap<String, String>,
    ) -> Vec<DiscoveredExternalMcp> {
        let mut results = Vec::new();

        for plugin in SPECIAL_ACP_PLUGINS {
            results.extend(plugin.discover_external_mcp_blocking(workspace_dir, env));
        }

        results
    }
}
