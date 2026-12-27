//! `Harness` and `HarnessRuntime` implementation for generic ACP agents and presets.

use std::sync::Arc;

use nmd_agent_core::agent_client::{BoxFuture, ClientEvent, ClientIdentity, SharedAgentClient};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    ClientSpawnRequest, Harness, HarnessCapabilities, HarnessConfigOps, HarnessDescriptor,
    HarnessProbe, HarnessRuntime, HarnessTemplate, HarnessWorkspaceIntegration,
};
use nmd_protocol::provider::{DiscoveredProviderModel, HarnessType};
use nmd_storage::provider::HarnessOptions;
use tokio::sync::mpsc;

use super::client::AcpClient;
use super::config::AcpConfigOps;
use super::descriptor::{ACP_DESCRIPTOR, acp_capabilities};
use super::dialect::GenericAcpHook;
use super::presets::{ACP_TEMPLATES, find_acp_preset};
use super::probe::AcpProbe;
use super::workspace::AcpWorkspaceIntegration;
use crate::shared::acp_transport::AcpTransportLaunch;
use crate::shared::probe_helpers::discover_models_via_spawned_client;

pub(crate) struct AcpHarness {
    client_identity: ClientIdentity,
}

impl AcpHarness {
    pub(crate) fn new(client_identity: ClientIdentity) -> Self {
        Self { client_identity }
    }
}

impl Harness for AcpHarness {
    fn ty(&self) -> HarnessType {
        HarnessType::Acp
    }

    fn descriptor(&self) -> &'static HarnessDescriptor {
        &ACP_DESCRIPTOR
    }

    fn capabilities(&self) -> HarnessCapabilities {
        acp_capabilities()
    }

    fn templates(&self) -> &'static [HarnessTemplate] {
        ACP_TEMPLATES
    }

    fn default_options(&self, preset: Option<&str>) -> HarnessOptions {
        if let Some(plugin) = preset.and_then(find_acp_preset) {
            return HarnessOptions {
                preset: Some(plugin.preset_id().to_string()),
                command: plugin.default_command().to_string(),
                args: plugin
                    .default_args()
                    .iter()
                    .map(|arg| (*arg).to_string())
                    .collect(),
                ..HarnessOptions::default_for(HarnessType::Acp)
            };
        }

        HarnessOptions {
            preset: Some("custom".to_string()),
            ..HarnessOptions::default_for(HarnessType::Acp)
        }
    }

    fn config_ops(&self) -> &dyn HarnessConfigOps {
        &AcpConfigOps
    }

    fn runtime(&self) -> &dyn HarnessRuntime {
        self
    }

    fn probe(&self) -> &dyn HarnessProbe {
        &AcpProbe
    }

    fn workspace(&self) -> Option<&dyn HarnessWorkspaceIntegration> {
        Some(&AcpWorkspaceIntegration)
    }
}

impl HarnessRuntime for AcpHarness {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        Box::pin(async move {
            if request.provider.ty() != HarnessType::Acp {
                return Err(ChatError::invalid_request("Expected ACP provider options"));
            }

            let spec = AcpConfigOps.build_launch_spec(&request.provider.options);

            if spec.command.trim().is_empty() {
                return Err(ChatError::invalid_request(
                    "ACP provider command cannot be empty",
                ));
            }

            let hook = request
                .provider
                .options
                .preset
                .as_deref()
                .and_then(find_acp_preset)
                .and_then(|plugin| plugin.create_hook())
                .unwrap_or_else(|| Arc::new(GenericAcpHook));

            let (client, events_rx) = AcpClient::spawn_with_hook(AcpTransportLaunch {
                command: spec.command,
                args: spec.args,
                cwd: request.cwd,
                env_overrides: request.env_overrides,
                unset_env: request.unset_env,
                client_identity: self.client_identity.clone(),
                mcp_bridge_binary: request.mcp_bridge_binary,
                debug_log_path: request.debug_log_path,
                hook,
            })
            .await?;

            Ok((client as SharedAgentClient, events_rx))
        })
    }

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
}
