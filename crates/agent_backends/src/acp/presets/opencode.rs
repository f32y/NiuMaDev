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

    fn create_hook(&self) -> Option<Arc<dyn AcpDialectHook>> {
        Some(Arc::new(OpenCodeAcpHook))
    }
}
