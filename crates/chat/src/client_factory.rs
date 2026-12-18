//! Agent client factory trait, default multi-driver spawner, and ACP/provider launch builders.

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nmd_base::id::ProviderId;
use nmd_protocol::provider::{DiscoveredProviderModel, ModelOptionDescriptor};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::acp::{AcpClient, AcpDialect, AcpLaunchConfig};
use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientEvent, SharedAgentClient,
    sanitize_additional_dirs,
};
use crate::claude::{ClaudeClient, ClaudeLaunchConfig};
use crate::codex::{CodexClient, CodexPoolKey, CodexProcessPool, ProcessCodexConnector};
use crate::drivers::driver_for_kind;
use crate::dsh::normalize::{
    build_dsh_custom_endpoint_patch, compute_dsh_custom_endpoint_fingerprint,
    compute_dsh_mcp_fingerprint,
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
}

/// Factory creating provider-specific `AgentClient` instances. Tests can supply an in-memory
/// implementation while production uses `DefaultAgentClientFactory`.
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

            let started = timeout(MODEL_DISCOVERY_TIMEOUT, async {
                client.initialize().await?;

                client.start_chat(cwd, Vec::new(), Vec::new()).await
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientIdentity {
    pub name: String,
    pub version: String,
}

impl ClientIdentity {
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

impl Default for ClientIdentity {
    fn default() -> Self {
        Self::new("NiuMaDev", "0.0.0")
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
                ProviderOptions::Claude(opts) => {
                    let config_dir =
                        (!opts.config_dir.trim().is_empty()).then(|| opts.config_dir.clone());

                    let (client, events_rx) = ClaudeClient::new(ClaudeLaunchConfig {
                        binary_path: opts.binary_path.clone(),
                        config_dir,
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        cwd: request.cwd,
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        transport_config: StdioTransportConfig::default(),
                        debug_log_path: request.debug_log_path,
                    });

                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Codex(opts) => {
                    let key = CodexPoolKey {
                        provider_id: request.provider.id.clone(),
                        binary_path: opts.binary_path.clone(),
                        home_path: opts.home_path.clone(),
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        debug_log: opts.debug_log,
                    };

                    let server = self
                        .codex_pool
                        .acquire_with_debug_log(key, request.debug_log_path);

                    let (client, events_rx) = CodexClient::new(server);

                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Dsh(opts) => {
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
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        mcp_fingerprint,
                        custom_endpoint_fingerprint,
                        debug_log: opts.debug_log,
                    };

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
                ProviderOptions::Codex(opts) => {
                    let key = CodexPoolKey {
                        provider_id: request.provider.id.clone(),
                        binary_path: opts.binary_path.clone(),
                        home_path: opts.home_path.clone(),
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        debug_log: opts.debug_log,
                    };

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
                ProviderOptions::Dsh(opts) => {
                    let mcp_fingerprint = compute_dsh_mcp_fingerprint(&request.mcp_servers);

                    let key = DshPoolKey {
                        provider_id: request.provider.id.clone(),
                        binary_path: opts.binary_path.clone(),
                        home_path: opts.home_path.clone(),
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        mcp_fingerprint,
                        custom_endpoint_fingerprint: String::new(),
                        debug_log: opts.debug_log,
                    };

                    let server = self.dsh_pool.acquire_with_debug_log(
                        key,
                        request.mcp_servers,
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
                ProviderOptions::Claude(opts) => {
                    let cwd = request.cwd.to_string_lossy().into_owned();

                    let config_dir =
                        (!opts.config_dir.trim().is_empty()).then(|| opts.config_dir.clone());

                    let (claude_client, _events_rx) = ClaudeClient::new(ClaudeLaunchConfig {
                        binary_path: opts.binary_path.clone(),
                        config_dir,
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        cwd: request.cwd,
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        transport_config: StdioTransportConfig::default(),
                        debug_log_path: request.debug_log_path,
                    });

                    let discovered = timeout(MODEL_DISCOVERY_TIMEOUT, async {
                        claude_client.initialize().await?;

                        let started = claude_client
                            .start_chat(cwd, Vec::new(), Vec::new())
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

                    let started = timeout(MODEL_DISCOVERY_TIMEOUT, async {
                        client.initialize().await?;

                        client.start_chat(cwd, Vec::new(), Vec::new()).await
                    })
                    .await;

                    let result = match started {
                        Ok(Ok(session_start)) => Ok(discover_per_model_options_via_client(
                            &client,
                            &session_start,
                        )
                        .await),
                        Ok(Err(err)) => Err(err),
                        Err(_) => Err(ChatError::internal("Timed out discovering provider models")),
                    };

                    client.close().await;

                    result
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
            let ProviderOptions::Codex(opts) = &request.provider.options else {
                return Ok((None, None));
            };

            let key = CodexPoolKey {
                provider_id: request.provider.id.clone(),
                binary_path: opts.binary_path.clone(),
                home_path: opts.home_path.clone(),
                allow_bypass_permissions: true,
                extra_args: opts.extra_args.clone(),
                env_overrides: request.env_overrides,
                unset_env: request.unset_env,
                debug_log: opts.debug_log,
            };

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

    let sanitized: String = provider
        .id
        .as_str()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();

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
    let kind = request.provider.kind();

    match &request.provider.options {
        ProviderOptions::Antigravity(_) => {
            let spec = driver_for_kind(kind).build_launch_spec(&request.provider.options);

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
            let spec = driver_for_kind(kind).build_launch_spec(&request.provider.options);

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
                kind.as_str()
            )))
        }
    }
}

pub(crate) fn provider_auto_allow_mcp_in_auto_mode(provider: &ProviderConfig) -> bool {
    driver_for_kind(provider.kind())
        .capabilities()
        .supports_mcp_auto_allow_in_auto_mode
        && matches!(
            &provider.options,
            ProviderOptions::Antigravity(opts) if opts.auto_allow_mcp_in_auto_mode
        )
}
