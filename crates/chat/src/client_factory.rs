//! Optional client factory test override and generic provider launch helpers.

pub use nmd_agent_core::agent_client::ClientIdentity;
pub use nmd_agent_core::harness::ClientSpawnRequest;

use std::env;
use std::path::{Path, PathBuf};

use nmd_agent_core::harness::{HarnessRegistry, discover_models_via_spawned_client};
use nmd_base::format::sanitize_ascii_ident;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::DiscoveredProviderModel;
use nmd_storage::provider::ProviderConfig;
use tokio::sync::mpsc;

use crate::agent_client::{BoxFuture, ClientEvent, SharedAgentClient};
use crate::error::ChatError;

/// Optional factory override for injecting synthetic `AgentClient` instances in tests.
/// Production sessions spawn clients directly through [`HarnessRegistry`].
pub trait AgentClientFactory: Send + Sync {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>;

    fn discover_provider_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
        Box::pin(async move {
            let cwd = request.cwd.to_string_lossy().into_owned();
            let (client, _events_rx) = self.spawn_client(request).await?;
            discover_models_via_spawned_client(client, cwd).await
        })
    }

    fn invalidate_provider_pools<'a>(
        &'a self,
        _provider_id: Option<&'a ProviderId>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

pub(crate) fn resolve_provider_debug_log_path(
    debug_log_dir: Option<&Path>,
    provider: &ProviderConfig,
    timestamp_ms: u64,
) -> Option<PathBuf> {
    if !provider.options.debug_log() {
        return None;
    }

    let logs_dir = debug_log_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("niumadev-logs"));

    let sanitized = sanitize_ascii_ident(provider.id.as_str(), '_');

    let prefix = if sanitized.is_empty() {
        "provider"
    } else {
        sanitized.as_str()
    };

    Some(logs_dir.join(format!("{prefix}-{timestamp_ms}.log")))
}

pub(crate) fn provider_auto_allow_mcp_in_auto_mode(
    harnesses: &HarnessRegistry,
    provider: &ProviderConfig,
) -> bool {
    harnesses.get(provider.ty()).is_some_and(|harness| {
        harness.capabilities().supports_mcp_auto_allow_in_auto_mode
            && harness
                .config_ops()
                .auto_allow_mcp_in_auto_mode(&provider.options)
    })
}
