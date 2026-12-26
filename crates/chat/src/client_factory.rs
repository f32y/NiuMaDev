//! Agent client factory trait, default multi-driver spawner, and ACP/provider launch builders.

pub use nmd_agent_core::agent_client::ClientIdentity;

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nmd_base::format::sanitize_ascii_ident;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::{DiscoveredProviderModel, ModelOptionDescriptor};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::acp::{AcpClient, AcpDialect, AcpLaunchConfig};
use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientEvent, OpenSessionRequest,
    ProviderTelemetryHandle, SharedAgentClient, sanitize_additional_dirs,
};
use crate::claude::{ClaudeClient, ClaudeLaunchConfig};
use crate::codex::{CodexClient, CodexPoolKey, CodexProcessPool, ProcessCodexConnector};
use crate::drivers::driver_for_kind;
use crate::dsh::normalize::{
    DshCustomEndpointPatch, build_dsh_custom_endpoint_patch,
    compute_dsh_custom_endpoint_fingerprint, compute_dsh_mcp_fingerprint,
};
use crate::dsh::{DshClient, DshPoolKey, DshProcessPool, ProcessDshConnector};
use crate::error::ChatError;
use crate::provider_ops::{
    codex_models_to_discovered, dsh_catalog_to_discovered,
    extract_discovered_models_from_config_options, extract_thought_descriptor_from_config_options,
};
use crate::quota::service::CodexRateLimitsPair;
use crate::stdio_transport::StdioTransportConfig;

pub(crate) const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const PER_MODEL_PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(8);
const PER_MODEL_PROBE_STEP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PER_MODEL_PROBES: usize = 24;

/// Discovers per-model thought-level choices from an initialized `AgentClient` session by
/// inspecting the initial config options and probing other model choices via `set_config_option`
/// within a bounded time budget.
pub(crate) async fn discover_per_model_options_via_client(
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

/// Factory creating provider-specific `AgentClient` instances. Tests can supply an in-memory
/// implementation while production uses `DefaultAgentClientFactory`.
async fn discover_models_via_spawned_client(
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

    fn probe_codex_rate_limits(
        &self,
        _request: ClientSpawnRequest,
        _timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<CodexRateLimitsPair, ChatError>> {
        Box::pin(async move { Ok((None, None)) })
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

pub struct DefaultAgentClientFactory {
    codex_pool: Arc<CodexProcessPool>,
    dsh_pool: Arc<DshProcessPool>,
    client_identity: ClientIdentity,
}

impl DefaultAgentClientFactory {
    pub fn new() -> Self {
        Self::with_client_identity(ClientIdentity::default())
    }

    pub fn with_client_identity(client_identity: ClientIdentity) -> Self {
        Self::with_pools_and_identity(
            CodexProcessPool::with_client_identity(
                Arc::new(ProcessCodexConnector),
                client_identity.clone(),
            ),
            DshProcessPool::new(Arc::new(ProcessDshConnector)),
            client_identity,
        )
    }

    pub fn with_codex_pool(codex_pool: Arc<CodexProcessPool>) -> Self {
        let client_identity = codex_pool.client_identity().clone();
        Self::with_pools_and_identity(
            codex_pool,
            DshProcessPool::new(Arc::new(ProcessDshConnector)),
            client_identity,
        )
    }

    pub fn with_dsh_pool(dsh_pool: Arc<DshProcessPool>) -> Self {
        Self::with_pools(
            CodexProcessPool::new(Arc::new(ProcessCodexConnector)),
            dsh_pool,
        )
    }

    pub fn with_pools(codex_pool: Arc<CodexProcessPool>, dsh_pool: Arc<DshProcessPool>) -> Self {
        let client_identity = codex_pool.client_identity().clone();
        Self::with_pools_and_identity(codex_pool, dsh_pool, client_identity)
    }

    fn with_pools_and_identity(
        codex_pool: Arc<CodexProcessPool>,
        dsh_pool: Arc<DshProcessPool>,
        client_identity: ClientIdentity,
    ) -> Self {
        Self {
            codex_pool,
            dsh_pool,
            client_identity,
        }
    }

    pub fn codex_pool(&self) -> &Arc<CodexProcessPool> {
        &self.codex_pool
    }

    pub fn dsh_pool(&self) -> &Arc<DshProcessPool> {
        &self.dsh_pool
    }
}

fn claude_launch_config_from_request(
    request: ClientSpawnRequest,
) -> Result<ClaudeLaunchConfig, ChatError> {
    let ProviderOptions::Claude(opts) = &request.provider.options else {
        return Err(ChatError::invalid_request(
            "Expected Claude provider options",
        ));
    };

    let config_dir = (!opts.config_dir.trim().is_empty()).then(|| opts.config_dir.clone());

    Ok(ClaudeLaunchConfig {
        binary_path: opts.binary_path.clone(),
        config_dir,
        allow_bypass_permissions: true,
        extra_args: opts.extra_args.clone(),
        cwd: request.cwd,
        env_overrides: request.env_overrides,
        unset_env: request.unset_env,
        transport_config: StdioTransportConfig::default(),
        debug_log_path: request.debug_log_path,
    })
}

fn codex_pool_key_from_request(request: &ClientSpawnRequest) -> Result<CodexPoolKey, ChatError> {
    let ProviderOptions::Codex(opts) = &request.provider.options else {
        return Err(ChatError::invalid_request(
            "Expected Codex provider options",
        ));
    };

    Ok(CodexPoolKey {
        provider_id: request.provider.id.clone(),
        binary_path: opts.binary_path.clone(),
        home_path: opts.home_path.clone(),
        allow_bypass_permissions: true,
        extra_args: opts.extra_args.clone(),
        env_overrides: request.env_overrides.clone(),
        unset_env: request.unset_env.clone(),
        debug_log: opts.debug_log,
    })
}

fn build_dsh_pool_key(
    request: &ClientSpawnRequest,
) -> Result<(DshPoolKey, Option<DshCustomEndpointPatch>), ChatError> {
    let ProviderOptions::Dsh(opts) = &request.provider.options else {
        return Err(ChatError::invalid_request(
            "Expected DeepSeek provider options",
        ));
    };

    let mcp_fingerprint = compute_dsh_mcp_fingerprint(&request.mcp_servers);

    let custom_endpoint = build_dsh_custom_endpoint_patch(
        &request.provider,
        &request.env_overrides,
        &request.discovered_models,
    );
    let custom_endpoint_fingerprint =
        compute_dsh_custom_endpoint_fingerprint(custom_endpoint.as_ref());

    let key = DshPoolKey {
        provider_id: request.provider.id.clone(),
        binary_path: opts.binary_path.clone(),
        home_path: opts.home_path.clone(),
        allow_bypass_permissions: true,
        extra_args: opts.extra_args.clone(),
        env_overrides: request.env_overrides.clone(),
        unset_env: request.unset_env.clone(),
        mcp_fingerprint,
        custom_endpoint_fingerprint,
        debug_log: opts.debug_log,
    };

    Ok((key, custom_endpoint))
}

impl Default for DefaultAgentClientFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentClientFactory for DefaultAgentClientFactory {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        Box::pin(async move {
            match &request.provider.options {
                ProviderOptions::Claude(_) => {
                    let telemetry = request.telemetry.clone();
                    let launch = claude_launch_config_from_request(request)?;
                    let (client, events_rx) = ClaudeClient::new_with_telemetry(launch, telemetry);
                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Codex(_) => {
                    let key = codex_pool_key_from_request(&request)?;
                    let server = self
                        .codex_pool
                        .acquire_with_debug_log(key, request.debug_log_path);
                    let (client, events_rx) =
                        CodexClient::new_with_telemetry(server, request.telemetry);
                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Dsh(_) => {
                    let (key, custom_endpoint) = build_dsh_pool_key(&request)?;

                    let server = self.dsh_pool.acquire_with_options(
                        key,
                        request.mcp_servers,
                        custom_endpoint,
                        request.debug_log_path,
                    );
                    let (client, events_rx) = DshClient::new(server);
                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_) => {
                    let launch = build_acp_launch_config(&request, self.client_identity.clone())?;
                    let (client, events_rx) = AcpClient::spawn(launch).await?;
                    Ok((client as SharedAgentClient, events_rx))
                }
            }
        })
    }

    fn discover_provider_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
        Box::pin(async move {
            match &request.provider.options {
                ProviderOptions::Codex(_) => {
                    let key = codex_pool_key_from_request(&request)?;

                    let server = self
                        .codex_pool
                        .acquire_with_debug_log(key, request.debug_log_path);
                    let catalog = timeout(MODEL_DISCOVERY_TIMEOUT, server.ensure_ready())
                        .await
                        .map_err(|_| ChatError::internal("Timed out discovering Codex models"))??;

                    if catalog.requires_auth {
                        return Err(ChatError::auth_required("Codex account is not signed in."));
                    }

                    Ok(codex_models_to_discovered(&catalog.models))
                }
                ProviderOptions::Dsh(_) => {
                    let (key, custom_endpoint) = build_dsh_pool_key(&request)?;

                    let server = self.dsh_pool.acquire_with_options(
                        key,
                        request.mcp_servers,
                        custom_endpoint,
                        request.debug_log_path,
                    );

                    let catalog = timeout(MODEL_DISCOVERY_TIMEOUT, server.ensure_ready())
                        .await
                        .map_err(|_| {
                            ChatError::internal("Timed out discovering DeepSeek models")
                        })??;

                    Ok(catalog
                        .models
                        .as_ref()
                        .map(dsh_catalog_to_discovered)
                        .unwrap_or_default())
                }
                ProviderOptions::Claude(_) => {
                    let cwd = request.cwd.to_string_lossy().into_owned();
                    let launch = claude_launch_config_from_request(request)?;
                    let (claude_client, _events_rx) = ClaudeClient::new(launch);

                    let discovered = timeout(MODEL_DISCOVERY_TIMEOUT, async {
                        claude_client.initialize().await?;
                        let started = claude_client
                            .open_session(OpenSessionRequest::start(cwd, Vec::new(), Vec::new()))
                            .await?;
                        let per_model = claude_client.discovered_models();

                        if !per_model.is_empty() {
                            Ok::<Vec<DiscoveredProviderModel>, ChatError>(per_model)
                        } else {
                            Ok(extract_discovered_models_from_config_options(
                                &started.config_options,
                            ))
                        }
                    })
                    .await;

                    claude_client.close().await;

                    match discovered {
                        Ok(result) => result,
                        Err(_) => Err(ChatError::internal("Timed out discovering Claude models")),
                    }
                }
                ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_) => {
                    let cwd = request.cwd.to_string_lossy().into_owned();
                    let (client, _events_rx) = self.spawn_client(request).await?;
                    discover_models_via_spawned_client(client, cwd).await
                }
            }
        })
    }

    fn probe_codex_rate_limits(
        &self,
        request: ClientSpawnRequest,
        timeout_duration: Duration,
    ) -> BoxFuture<'_, Result<CodexRateLimitsPair, ChatError>> {
        Box::pin(async move {
            if !matches!(request.provider.options, ProviderOptions::Codex(_)) {
                return Ok((None, None));
            }

            let key = codex_pool_key_from_request(&request)?;

            self.codex_pool
                .read_rate_limits(key, request.debug_log_path, timeout_duration)
                .await
        })
    }

    fn invalidate_provider_pools<'a>(
        &'a self,
        provider_id: Option<&'a ProviderId>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.codex_pool.invalidate(provider_id).await;
            self.dsh_pool.invalidate(provider_id).await;
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.codex_pool.shutdown().await;
            self.dsh_pool.shutdown().await;
        })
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

pub(crate) fn build_acp_launch_config(
    request: &ClientSpawnRequest,
    client_identity: ClientIdentity,
) -> Result<AcpLaunchConfig, ChatError> {
    let ty = request.provider.ty();

    match &request.provider.options {
        ProviderOptions::Antigravity(_) => {
            let spec = driver_for_kind(ty).build_launch_spec(&request.provider.options);
            let mut args = spec.args;
            let cwd_str = request.cwd.to_string_lossy();

            for dir in sanitize_additional_dirs(&cwd_str, &request.additional_dirs) {
                args.push("--add-dir".to_string());
                args.push(dir);
            }

            if let Some(log_path) = &request.debug_log_path
                && !args
                    .iter()
                    .any(|arg| arg == "--log-file" || arg.starts_with("--log-file="))
            {
                args.push("--log-file".to_string());
                args.push(log_path.to_string_lossy().into_owned());
            }

            Ok(AcpLaunchConfig {
                command: spec.command,
                args,
                cwd: request.cwd.clone(),
                env_overrides: request.env_overrides.clone(),
                unset_env: request.unset_env.clone(),
                dialect: AcpDialect::Antigravity,
                client_identity,
                mcp_bridge_binary: request.mcp_bridge_binary.clone(),
                debug_log_path: request.debug_log_path.clone(),
            })
        }
        ProviderOptions::Acp(opts) => {
            let spec = driver_for_kind(ty).build_launch_spec(&request.provider.options);

            if spec.command.trim().is_empty() {
                return Err(ChatError::invalid_request(
                    "ACP provider command cannot be empty",
                ));
            }

            let dialect = match opts.preset.as_deref() {
                Some("opencode") => AcpDialect::OpenCode,
                _ => AcpDialect::Generic,
            };

            Ok(AcpLaunchConfig {
                command: spec.command,
                args: spec.args,
                cwd: request.cwd.clone(),
                env_overrides: request.env_overrides.clone(),
                unset_env: request.unset_env.clone(),
                dialect,
                client_identity,
                mcp_bridge_binary: request.mcp_bridge_binary.clone(),
                debug_log_path: request.debug_log_path.clone(),
            })
        }
        ProviderOptions::Claude(_) | ProviderOptions::Codex(_) | ProviderOptions::Dsh(_) => {
            Err(ChatError::unsupported(format!(
                "Provider backend '{}' does not use ACP transport",
                ty.as_str()
            )))
        }
    }
}

pub(crate) fn provider_auto_allow_mcp_in_auto_mode(provider: &ProviderConfig) -> bool {
    driver_for_kind(provider.ty())
        .capabilities()
        .supports_mcp_auto_allow_in_auto_mode
        && matches!(
            &provider.options,
            ProviderOptions::Antigravity(opts) if opts.auto_allow_mcp_in_auto_mode
        )
}

#[cfg(test)]
mod tests {
    use nmd_protocol::provider::ProviderType;
    use nmd_storage::provider::{DshProviderOptions, ProviderApiConfig};

    use super::*;

    #[test]
    fn build_dsh_pool_key_includes_custom_endpoint_fingerprint() {
        let mut provider = ProviderConfig::test("dsh-1", "DeepSeek", ProviderType::Dsh);

        provider.options = ProviderOptions::Dsh(DshProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example/v1",
                "sk-dsh-1",
            )),
            ..DshProviderOptions::default()
        });

        let mut env_overrides = BTreeMap::new();
        env_overrides.insert(
            "DSH_BASE_URL".to_string(),
            "https://proxy.example/v1".to_string(),
        );
        env_overrides.insert("DEEPSEEK_API_KEY".to_string(), "sk-dsh-1".to_string());

        let request = ClientSpawnRequest {
            provider,
            cwd: PathBuf::from("/tmp"),
            additional_dirs: Vec::new(),
            env_overrides,
            unset_env: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_bridge_binary: None,
            debug_log_path: None,
            discovered_models: vec![DiscoveredProviderModel {
                slug: "deepseek-reasoner".to_string(),
                name: "DeepSeek Reasoner".to_string(),
                description: None,
                is_default: Some(true),
                options: None,
            }],
            telemetry: None,
        };

        let (key, patch) = build_dsh_pool_key(&request).expect("dsh pool key");
        assert!(patch.is_some());
        assert!(!key.custom_endpoint_fingerprint.is_empty());
    }
}
