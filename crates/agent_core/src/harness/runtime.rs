//! Asynchronous harness runtime, client spawning, model discovery, and CLI probing traits.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use nmd_base::id::ProviderId;
use nmd_protocol::provider::{
    DiscoveredProviderModel, HarnessType, ModelOptionDescriptor, ProviderStatusSnapshot,
};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::ProviderConfig;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::agent_client::{
    BoxFuture, ChatSessionStart, ClientEvent, OpenSessionRequest, ProviderTelemetryHandle,
    SharedAgentClient,
};
use crate::error::ChatError;
use crate::provider_env::extract_thought_descriptor_from_config_options;

pub const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const PER_MODEL_PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(8);
const PER_MODEL_PROBE_STEP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PER_MODEL_PROBES: usize = 24;

/// Discovers per-model thought-level choices from an initialized `AgentClient` session by
/// inspecting the initial config options and probing other model choices via `set_config_option`
/// within a bounded time budget.
pub async fn discover_per_model_options_via_client(
    client: &SharedAgentClient,
    started: &ChatSessionStart,
) -> Vec<DiscoveredProviderModel> {
    let Some(model_opt) = started.config_options.iter().find(|opt| opt.is_model()) else {
        return Vec::new();
    };
    if model_opt.options.is_empty() {
        return Vec::new();
    }

    let mut thought_by_slug: HashMap<String, Option<Vec<ModelOptionDescriptor>>> = HashMap::new();
    let initial_thought = extract_thought_descriptor_from_config_options(&started.config_options);

    if !model_opt.current_value.trim().is_empty() {
        thought_by_slug.insert(model_opt.current_value.clone(), initial_thought);
    }

    let deadline = Instant::now() + PER_MODEL_PROBE_TOTAL_BUDGET;
    let mut probed_count = 0usize;

    for choice in &model_opt.options {
        if choice.value == model_opt.current_value || probed_count >= MAX_PER_MODEL_PROBES {
            continue;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };

        let step_budget = remaining.min(PER_MODEL_PROBE_STEP_TIMEOUT);
        probed_count += 1;

        match timeout(
            step_budget,
            client.set_config_option(
                started.external_chat_id.clone(),
                model_opt.id.clone(),
                choice.value.clone(),
            ),
        )
        .await
        {
            Ok(Ok(updated_options)) => {
                let model_thought =
                    extract_thought_descriptor_from_config_options(&updated_options);
                thought_by_slug.insert(choice.value.clone(), model_thought);
            }
            Ok(Err(_)) | Err(_) => {
                break;
            }
        }
    }

    model_opt
        .options
        .iter()
        .map(|choice| DiscoveredProviderModel {
            slug: choice.value.clone(),
            name: choice.name.clone(),
            description: choice.description.clone(),
            is_default: (model_opt.current_value == choice.value).then_some(true),
            options: thought_by_slug.get(&choice.value).cloned().flatten(),
        })
        .collect()
}

/// Runs a bounded initialize + open_session + per-model option probe on a freshly spawned client
/// and always closes the client before returning.
pub async fn discover_models_via_spawned_client(
    client: SharedAgentClient,
    cwd: String,
) -> Result<Vec<DiscoveredProviderModel>, ChatError> {
    let started = timeout(MODEL_DISCOVERY_TIMEOUT, async {
        client.initialize().await?;
        client
            .open_session(OpenSessionRequest::start(cwd, Vec::new(), Vec::new()))
            .await
    })
    .await;

    let result = match started {
        Ok(Ok(session_start)) => {
            Ok(discover_per_model_options_via_client(&client, &session_start).await)
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(ChatError::internal("Timed out discovering provider models")),
    };

    client.close().await;

    result
}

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
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
        Box::pin(async move {
            let cwd = request.cwd.to_string_lossy().into_owned();
            let (client, _events_rx) = self.spawn_client(request).await?;
            discover_models_via_spawned_client(client, cwd).await
        })
    }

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
    /// When `ignore_disabled` is true, disabled providers are probed instead of returning `Disabled`.
    fn verify_provider<'a>(
        &'a self,
        provider: &'a ProviderConfig,
        base_env: &'a BTreeMap<String, String>,
        ignore_disabled: bool,
    ) -> BoxFuture<'a, ProviderStatusSnapshot>;

    /// Scans the local host environment for onboarding candidates owned by this harness.
    /// `provider_envs` optionally supplies pre-resolved per-provider environments overlaid on `base_env`.
    fn detect_onboarding_candidates<'a>(
        &'a self,
        existing: &'a [ProviderConfig],
        base_env: &'a BTreeMap<String, String>,
        provider_envs: &'a BTreeMap<ProviderId, BTreeMap<String, String>>,
    ) -> BoxFuture<'a, Vec<OnboardingHarnessCandidate>>;
}
