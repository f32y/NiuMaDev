//! OpenCode ACP preset plugin advertising child-session update support.

use std::sync::Arc;

use crate::acp::dialect::OpenCodeAcpHook;
use crate::acp::preset::AcpPresetPlugin;
use crate::shared::acp_transport::AcpDialectHook;

pub(crate) struct OpenCodePresetPlugin;

impl AcpPresetPlugin for OpenCodePresetPlugin {
    fn preset_id(&self) -> &'static str {
        "opencode"
    }

    fn label(&self) -> &'static str {
        "OpenCode"
    }

    fn default_command(&self) -> &'static str {
        "opencode"
    }

    fn default_args(&self) -> &'static [&'static str] {
        &["acp"]
    }

    fn create_hook(&self) -> Option<Arc<dyn AcpDialectHook>> {
        Some(Arc::new(OpenCodeAcpHook))
    }
}
