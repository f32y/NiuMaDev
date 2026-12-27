//! Asynchronous harness runtime, client spawning, model discovery, and CLI probing traits.

use std::collections::BTreeMap;
use std::path::PathBuf;

use nmd_base::id::ProviderId;
use nmd_protocol::provider::{DiscoveredProviderModel, HarnessType, ProviderStatusSnapshot};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::ProviderConfig;
use tokio::sync::mpsc;

use crate::agent_client::{BoxFuture, ClientEvent, ProviderTelemetryHandle, SharedAgentClient};
use crate::error::ChatError;

/// Unified parameters passed to [`HarnessRuntime::spawn_client`] and [`HarnessRuntime::discover_models`].
#[derive(Clone, Debug)]
pub struct ClientSpawnRequest {
    pub provider: ProviderConfig,
    pub cwd: PathBuf,
    pub additional_dirs: Vec<String>,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub mcp_bridge_binary: Option<String>,
    pub debug_log_path: Option<PathBuf>,
    pub discovered_models: Vec<DiscoveredProviderModel>,
    pub telemetry: Option<ProviderTelemetryHandle>,
}

/// Asynchronous runtime facade owning client creation, model discovery, and internal pools.
pub trait HarnessRuntime: Send + Sync {
    /// Spawns or attaches an `AgentClient` for the requested provider and returns its event stream.
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>;

    /// Discovers selectable models and per-model option descriptors via the harness runtime.
    fn discover_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>>;

    /// Notifies the runtime after direct HTTP model discovery updates a provider's model list.
    fn on_external_models_discovered<'a>(
        &'a self,
        _provider_id: &'a ProviderId,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Returns a shared MCP approval grant scope key when the harness shares an MCP session across chats.
    fn shared_mcp_grant_scope(&self, _provider_id: &ProviderId) -> Option<String> {
        None
    }

    /// Invalidates cached pooled processes for one provider or for all providers when `None`.
    fn invalidate_pool<'a>(&'a self, _provider_id: Option<&'a ProviderId>) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Shuts down all background pools and child processes owned by this harness runtime.
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Installation classification returned for each harness candidate during onboarding scans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnboardingDetectState {
    /// Executable is directly installed on the host and ready to launch.
    Installed,
    /// Harness is available on demand through a package runner such as `npx`.
    AvailableViaPackageRunner { runner: String },
    /// Executable was not found in the effective environment `PATH`.
    NotFound,
}

/// Candidate harness entry produced during the first-launch onboarding environment scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnboardingHarnessCandidate {
    pub existing_provider_id: Option<ProviderId>,
    pub acp_preset_id: Option<&'static str>,
    pub name: String,
    pub icon: String,
    pub ty: HarnessType,
    pub is_builtin: bool,
    pub detect_state: OnboardingDetectState,
    pub resolved_path: Option<String>,
    pub version: Option<String>,
    pub currently_enabled: Option<bool>,
}

/// Asynchronous CLI verification and onboarding candidate discovery interface.
pub trait HarnessProbe: Send + Sync {
    /// Verifies a provider configuration (saved or draft) against `base_env`.
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, ProviderStatusSnapshot>;

    /// Scans the local host environment for onboarding candidates owned by this harness.
    fn detect_onboarding_candidates<'a>(
        &'a self,
        existing: &'a [ProviderConfig],
        base_env: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, Vec<OnboardingHarnessCandidate>>;
}
