//! Agent client factory trait, default multi-driver spawner, and ACP/provider launch builders.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nmd_protocol::id::ProviderId;
use nmd_protocol::mcp::McpServerConfig;
use nmd_protocol::provider::{
    ACP_PRESETS, DiscoveredProviderModel, ProviderConfig, ProviderOptions,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::acp::{AcpClient, AcpDialect, AcpLaunchConfig};
use crate::agent_client::{BoxFuture, ClientEvent, SharedAgentClient, sanitize_additional_dirs};
use crate::claude::{ClaudeClient, ClaudeLaunchConfig};
use crate::codex::{CodexClient, CodexPoolKey, CodexProcessPool, ProcessCodexConnector};
use crate::dsh::normalize::compute_dsh_mcp_fingerprint;
use crate::dsh::{DshClient, DshPoolKey, DshProcessPool, ProcessDshConnector};
use crate::error::RuntimeError;
use crate::provider_ops::{
    antigravity_args_have_endpoint, codex_models_to_discovered, dsh_catalog_to_discovered,
    extract_discovered_models_from_config_options,
};
use crate::stdio_transport::StdioTransportConfig;

pub(crate) const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);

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
}

/// Factory creating provider-specific `AgentClient` instances. Tests can supply an in-memory
/// implementation while production uses `DefaultAgentClientFactory`.
pub trait AgentClientFactory: Send + Sync {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<
        '_,
        Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>,
    >;

    fn discover_provider_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, RuntimeError>> {
        Box::pin(async move {
            let cwd = request.cwd.to_string_lossy().into_owned();
            let (client, _events_rx) = self.spawn_client(request).await?;

            let discovered = timeout(MODEL_DISCOVERY_TIMEOUT, async {
                client.initialize().await?;

                let started = client.start_chat(cwd, Vec::new(), Vec::new()).await?;

                Ok::<Vec<DiscoveredProviderModel>, RuntimeError>(
                    extract_discovered_models_from_config_options(&started.config_options),
                )
            })
            .await;

            client.close().await;

            match discovered {
                Ok(result) => result,
                Err(_) => Err(RuntimeError::internal(
                    "Timed out discovering provider models",
                )),
            }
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

pub struct DefaultAgentClientFactory {
    codex_pool: Arc<CodexProcessPool>,
    dsh_pool: Arc<DshProcessPool>,
}

impl DefaultAgentClientFactory {
    pub fn new() -> Self {
        Self::with_pools(
            CodexProcessPool::new(Arc::new(ProcessCodexConnector)),
            DshProcessPool::new(Arc::new(ProcessDshConnector)),
        )
    }

    pub fn with_codex_pool(codex_pool: Arc<CodexProcessPool>) -> Self {
        Self::with_pools(
            codex_pool,
            DshProcessPool::new(Arc::new(ProcessDshConnector)),
        )
    }

    pub fn with_dsh_pool(dsh_pool: Arc<DshProcessPool>) -> Self {
        Self::with_pools(
            CodexProcessPool::new(Arc::new(ProcessCodexConnector)),
            dsh_pool,
        )
    }

    pub fn with_pools(codex_pool: Arc<CodexProcessPool>, dsh_pool: Arc<DshProcessPool>) -> Self {
        Self {
            codex_pool,
            dsh_pool,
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
    ) -> BoxFuture<
        '_,
        Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), RuntimeError>,
    > {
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

                    let key = DshPoolKey {
                        provider_id: request.provider.id.clone(),
                        binary_path: opts.binary_path.clone(),
                        home_path: opts.home_path.clone(),
                        allow_bypass_permissions: true,
                        extra_args: opts.extra_args.clone(),
                        env_overrides: request.env_overrides,
                        unset_env: request.unset_env,
                        mcp_fingerprint,
                        debug_log: opts.debug_log,
                    };

                    let server = self.dsh_pool.acquire_with_debug_log(
                        key,
                        request.mcp_servers,
                        request.debug_log_path,
                    );

                    let (client, events_rx) = DshClient::new(server);

                    Ok((client as SharedAgentClient, events_rx))
                }
                ProviderOptions::Antigravity(_) | ProviderOptions::Acp(_) => {
                    let launch = build_acp_launch_config(&request)?;
                    let (client, events_rx) = AcpClient::spawn(launch).await?;

                    Ok((client as SharedAgentClient, events_rx))
                }
            }
        })
    }

    fn discover_provider_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, RuntimeError>> {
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
                        .map_err(|_| {
                            RuntimeError::internal("Timed out discovering Codex models")
                        })??;

                    if catalog.requires_auth {
                        return Err(RuntimeError::auth_required(
                            "Codex account is not signed in.",
                        ));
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
                            RuntimeError::internal("Timed out discovering DeepSeek models")
                        })??;

                    Ok(catalog
                        .models
                        .as_ref()
                        .map(dsh_catalog_to_discovered)
                        .unwrap_or_default())
                }
                ProviderOptions::Antigravity(_)
                | ProviderOptions::Claude(_)
                | ProviderOptions::Acp(_) => {
                    let cwd = request.cwd.to_string_lossy().into_owned();
                    let (client, _events_rx) = self.spawn_client(request).await?;

                    let discovered = timeout(MODEL_DISCOVERY_TIMEOUT, async {
                        client.initialize().await?;

                        let started = client.start_chat(cwd, Vec::new(), Vec::new()).await?;

                        Ok::<Vec<DiscoveredProviderModel>, RuntimeError>(
                            extract_discovered_models_from_config_options(&started.config_options),
                        )
                    })
                    .await;

                    client.close().await;

                    match discovered {
                        Ok(result) => result,
                        Err(_) => Err(RuntimeError::internal(
                            "Timed out discovering provider models",
                        )),
                    }
                }
            }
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

pub(crate) fn provider_debug_log_enabled(options: &ProviderOptions) -> bool {
    match options {
        ProviderOptions::Antigravity(opts) => opts.debug_log,
        ProviderOptions::Claude(opts) => opts.debug_log,
        ProviderOptions::Codex(opts) => opts.debug_log,
        ProviderOptions::Dsh(opts) => opts.debug_log,
        ProviderOptions::Acp(opts) => opts.debug_log,
    }
}

pub(crate) fn resolve_provider_debug_log_path(
    debug_log_dir: Option<&Path>,
    provider: &ProviderConfig,
    timestamp_ms: u64,
) -> Option<PathBuf> {
    if !provider_debug_log_enabled(&provider.options) {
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
) -> Result<AcpLaunchConfig, RuntimeError> {
    match &request.provider.options {
        ProviderOptions::Antigravity(opts) => {
            let command = if opts.binary_path.trim().is_empty() {
                "agy".to_string()
            } else {
                opts.binary_path.clone()
            };

            let mut args = vec!["acp".to_string()];

            let endpoint = request.provider.options.custom_api_endpoint();

            if !endpoint.is_empty() && !antigravity_args_have_endpoint(&opts.extra_args) {
                args.push("--cloud_code_endpoint".to_string());
                args.push(endpoint.to_string());
            }

            args.extend(opts.extra_args.clone());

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
                command,
                args,
                cwd: request.cwd.clone(),
                env_overrides: request.env_overrides.clone(),
                unset_env: request.unset_env.clone(),
                dialect: AcpDialect::Antigravity,
                mcp_bridge_binary: request.mcp_bridge_binary.clone(),
                debug_log_path: request.debug_log_path.clone(),
            })
        }
        ProviderOptions::Acp(opts) => {
            let preset = opts
                .preset
                .as_deref()
                .and_then(|id| ACP_PRESETS.iter().find(|entry| entry.id == id));

            let command = if opts.command.trim().is_empty() {
                preset
                    .map(|entry| entry.default_command.to_string())
                    .unwrap_or_default()
            } else {
                opts.command.clone()
            };

            if command.trim().is_empty() {
                return Err(RuntimeError::invalid_request(
                    "ACP provider command cannot be empty",
                ));
            }

            let args = if opts.args.is_empty() {
                preset
                    .map(|entry| {
                        entry
                            .default_args
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                opts.args.clone()
            };

            let dialect = match opts.preset.as_deref() {
                Some("opencode") => AcpDialect::OpenCode,
                _ => AcpDialect::Generic,
            };

            Ok(AcpLaunchConfig {
                command,
                args,
                cwd: request.cwd.clone(),
                env_overrides: request.env_overrides.clone(),
                unset_env: request.unset_env.clone(),
                dialect,
                mcp_bridge_binary: request.mcp_bridge_binary.clone(),
                debug_log_path: request.debug_log_path.clone(),
            })
        }
        ProviderOptions::Claude(_) | ProviderOptions::Codex(_) | ProviderOptions::Dsh(_) => {
            Err(RuntimeError::unsupported(format!(
                "Provider backend '{}' does not use ACP transport",
                request.provider.kind().as_str()
            )))
        }
    }
}

/// Returns the default built-in provider configurations seeded into a fresh SQLite database.
pub(crate) fn provider_auto_allow_mcp_in_auto_mode(provider: &ProviderConfig) -> bool {
    matches!(
        &provider.options,
        ProviderOptions::Antigravity(opts) if opts.auto_allow_mcp_in_auto_mode
    )
}
