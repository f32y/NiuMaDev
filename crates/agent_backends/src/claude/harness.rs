//! `Harness` and `HarnessRuntime` implementation for Claude Code.

use std::collections::HashMap;
use std::sync::Arc;

use nmd_agent_core::agent_client::{
    AgentClient, BoxFuture, ClientEvent, OpenSessionRequest, SharedAgentClient,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    ClientSpawnRequest, Harness, HarnessCapabilities, HarnessConfigOps, HarnessDescriptor,
    HarnessProbe, HarnessQuota, HarnessRuntime, HarnessSessionArchive, HarnessTemplate,
    HarnessWorkspaceIntegration,
};
use nmd_agent_core::provider_env::extract_discovered_models_from_config_options;
use nmd_agent_core::stdio_transport::StdioTransportConfig;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::{DiscoveredProviderModel, HarnessType};
use nmd_storage::provider::HarnessOptions;
use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::archive::ClaudeArchive;
use super::client::{ClaudeClient, ClaudeLaunchConfig};
use super::config::ClaudeConfigOps;
use super::descriptor::{CLAUDE_DESCRIPTOR, CLAUDE_TEMPLATES, claude_capabilities};
use super::probe::ClaudeProbe;
use super::quota::{ClaudeQuota, ScopedLimitNameCache};
use super::workspace::ClaudeWorkspaceIntegration;
use crate::shared::probe_helpers::MODEL_DISCOVERY_TIMEOUT;

pub(crate) struct ClaudeHarness {
    scoped_names: ScopedLimitNameCache,
    quota: ClaudeQuota,
}

impl ClaudeHarness {
    pub(crate) fn new() -> Self {
        let scoped_names = Arc::new(RwLock::new(HashMap::new()));
        let quota = ClaudeQuota::new(Arc::clone(&scoped_names));

        Self {
            scoped_names,
            quota,
        }
    }
}

fn claude_launch_config_from_request(
    request: ClientSpawnRequest,
) -> Result<ClaudeLaunchConfig, ChatError> {
    if request.provider.ty() != HarnessType::Claude {
        return Err(ChatError::invalid_request(
            "Expected Claude provider options",
        ));
    }

    let opts = &request.provider.options;
    let config_dir = (!opts.config_dir.trim().is_empty()).then(|| opts.config_dir.clone());

    Ok(ClaudeLaunchConfig {
        binary_path: opts.command.clone(),
        config_dir,
        allow_bypass_permissions: true,
        extra_args: opts.args.clone(),
        cwd: request.cwd,
        env_overrides: request.env_overrides,
        unset_env: request.unset_env,
        transport_config: StdioTransportConfig::default(),
        debug_log_path: request.debug_log_path,
    })
}

impl Harness for ClaudeHarness {
    fn ty(&self) -> HarnessType {
        HarnessType::Claude
    }

    fn descriptor(&self) -> &'static HarnessDescriptor {
        &CLAUDE_DESCRIPTOR
    }

    fn capabilities(&self) -> HarnessCapabilities {
        claude_capabilities()
    }

    fn templates(&self) -> &'static [HarnessTemplate] {
        CLAUDE_TEMPLATES
    }

    fn default_options(&self, _preset: Option<&str>) -> HarnessOptions {
        HarnessOptions::default_for(HarnessType::Claude)
    }

    fn config_ops(&self) -> &dyn HarnessConfigOps {
        &ClaudeConfigOps
    }

    fn runtime(&self) -> &dyn HarnessRuntime {
        self
    }

    fn probe(&self) -> &dyn HarnessProbe {
        &ClaudeProbe
    }

    fn quota(&self) -> Option<&dyn HarnessQuota> {
        Some(&self.quota)
    }

    fn archive(&self) -> Option<&dyn HarnessSessionArchive> {
        Some(&ClaudeArchive)
    }

    fn workspace(&self) -> Option<&dyn HarnessWorkspaceIntegration> {
        Some(&ClaudeWorkspaceIntegration)
    }
}

impl HarnessRuntime for ClaudeHarness {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        Box::pin(async move {
            let provider_id = request.provider.id.clone();
            let telemetry = request.telemetry.clone();
            let launch = claude_launch_config_from_request(request)?;

            let (client, events_rx) = ClaudeClient::new_with_quota_state(
                launch,
                telemetry,
                provider_id,
                Arc::clone(&self.scoped_names),
            );

            Ok((client as SharedAgentClient, events_rx))
        })
    }

    fn discover_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
        Box::pin(async move {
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
        })
    }

    fn invalidate_pool<'a>(&'a self, provider_id: Option<&'a ProviderId>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut cache = self.scoped_names.write();

            match provider_id {
                Some(id) => {
                    cache.remove(id);
                }
                None => cache.clear(),
            }
        })
    }
}
