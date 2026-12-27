//! Extensible ACP preset plugin abstraction for CLI-specific overrides under [`super::AcpHarness`].

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use nmd_agent_core::harness::{CustomApiEnvSpec, DiscoveredExternalMcp};

use crate::shared::acp_transport::AcpDialectHook;

/// Plugin specializing one ACP preset (command/args, API protocol, dialect hook, repo paths, MCP).
pub(crate) trait AcpPresetPlugin: Send + Sync {
    fn preset_id(&self) -> &'static str;

    fn label(&self) -> &'static str;

    fn icon(&self) -> &'static str {
        self.preset_id()
    }

    fn default_command(&self) -> &'static str;

    fn default_args(&self) -> &'static [&'static str];

    fn custom_api_spec(&self) -> Option<CustomApiEnvSpec> {
        None
    }

    fn create_hook(&self) -> Option<Arc<dyn AcpDialectHook>> {
        None
    }

    fn discover_external_mcp_blocking(
        &self,
        _workspace_dir: Option<&Path>,
        _env: &BTreeMap<String, String>,
    ) -> Vec<DiscoveredExternalMcp> {
        Vec::new()
    }
}

/// Declarative ACP preset entry with no custom protocol or hook overrides.
pub(crate) struct StaticAcpPreset {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    pub(crate) icon: &'static str,
    pub(crate) default_command: &'static str,
    pub(crate) default_args: &'static [&'static str],
}

impl AcpPresetPlugin for StaticAcpPreset {
    fn preset_id(&self) -> &'static str {
        self.id
    }

    fn label(&self) -> &'static str {
        self.label
    }

    fn icon(&self) -> &'static str {
        self.icon
    }

    fn default_command(&self) -> &'static str {
        self.default_command
    }

    fn default_args(&self) -> &'static [&'static str] {
        self.default_args
    }
}
