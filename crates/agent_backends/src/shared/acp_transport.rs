//! Pure ACP dialect hook abstraction and launch configuration shared by ACP-based harnesses.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use nmd_agent_core::agent_client::{
    BoxFuture, ClientEvent, ClientIdentity, ClientSessionPolicy, LoadedSubagentHistory,
};
use nmd_agent_core::error::ChatError;
use nmd_base::id::SubagentId;
use nmd_base::path::is_previewable_image_path;
use nmd_protocol::chat::ToolLocation;
use serde_json::{Map, Value};
use tokio::sync::mpsc;

#[cfg(any(test, feature = "test-support"))]
use crate::acp::dialect::AcpDialect;

/// Side-effect events returned by [`AcpDialectHook::observe_session_update`].
#[derive(Default)]
pub(crate) struct AcpHookUpdateOutcome {
    pub(crate) before: Vec<ClientEvent>,
    pub(crate) after: Vec<ClientEvent>,
    pub(crate) subagent_events: Vec<ClientEvent>,
    pub(crate) should_trigger_background_scan: bool,
}

/// Launch parameters for spawning an [`crate::acp::AcpClient`] with an injected [`AcpDialectHook`].
pub(crate) struct AcpTransportLaunch {
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) env_overrides: BTreeMap<String, String>,
    pub(crate) unset_env: Vec<String>,
    pub(crate) client_identity: ClientIdentity,
    pub(crate) mcp_bridge_binary: Option<String>,
    pub(crate) debug_log_path: Option<PathBuf>,
    pub(crate) hook: Arc<dyn AcpDialectHook>,
}

/// Extension hook injected into [`crate::acp::AcpClient`] so generic ACP transport and JSON-RPC
/// handling stay free of concrete harness rules.
pub(crate) trait AcpDialectHook: Send + Sync {
    #[cfg(any(test, feature = "test-support"))]
    fn dialect(&self) -> AcpDialect {
        AcpDialect::Generic
    }

    fn session_policy(&self) -> ClientSessionPolicy {
        ClientSessionPolicy::default()
    }

    fn initialize_meta(&self) -> Option<Map<String, Value>> {
        None
    }

    fn reset_for_session(&self, _session_id: &str, _capture_baseline: bool) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn on_replay_finished(&self) {}

    fn observe_session_update(
        &self,
        _update: &Map<String, Value>,
        _normalized: &mut [ClientEvent],
        _replaying: bool,
    ) -> AcpHookUpdateOutcome {
        AcpHookUpdateOutcome::default()
    }

    fn trigger_background_scan(
        &self,
        _session_id: String,
        _events_tx: mpsc::UnboundedSender<ClientEvent>,
    ) {
    }

    fn handle_custom_notification(
        &self,
        _method: &str,
        _params: &Value,
        _events_tx: &mpsc::UnboundedSender<ClientEvent>,
    ) -> bool {
        false
    }

    fn on_live_title_emitted(&self, _title: &str) {}

    fn on_prompt_finished<'a>(
        &'a self,
        _session_id: &'a str,
        _events_tx: &'a mpsc::UnboundedSender<ClientEvent>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn poll_background_work<'a>(
        &'a self,
        _session_id: &'a str,
        _events_tx: &'a mpsc::UnboundedSender<ClientEvent>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn load_subagent_history(
        &self,
        _parent_session_id: String,
        _subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        Box::pin(async { Ok(None) })
    }

    fn close(&self) {}
}

/// Extracts deduplicated previewable local image paths from tool locations.
pub(crate) fn extract_previewable_image_locations(
    locations: &[ToolLocation],
) -> Option<Vec<String>> {
    let mut seen = HashSet::new();
    let mut paths = Vec::new();

    for location in locations {
        if is_previewable_image_path(&location.path) && seen.insert(location.path.as_str()) {
            paths.push(location.path.clone());
        }
    }

    (!paths.is_empty()).then_some(paths)
}
