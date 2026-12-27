//! Extensible ACP preset plugin abstraction for CLI-specific overrides under [`super::AcpHarness`].

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use nmd_agent_core::harness::{CustomApiEnvSpec, DiscoveredExternalMcp};

use crate::shared::acp_transport::AcpDialectHook;

/// Behavioral overrides for an ACP preset whose static metadata lives in [`super::presets::ACP_TEMPLATES`].
pub(crate) trait AcpPresetPlugin: Send + Sync {
    fn preset_id(&self) -> &'static str;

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
