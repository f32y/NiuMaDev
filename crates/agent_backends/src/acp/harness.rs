//! `Harness` and `HarnessRuntime` implementation for generic ACP agents and presets.

use std::sync::Arc;

use nmd_agent_core::agent_client::{BoxFuture, ClientEvent, ClientIdentity, SharedAgentClient};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    ClientSpawnRequest, Harness, HarnessCapabilities, HarnessConfigOps, HarnessDescriptor,
    HarnessProbe, HarnessRuntime, HarnessTemplate, HarnessWorkspaceIntegration,
};
use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::HarnessOptions;
use tokio::sync::mpsc;

use crate::acp::config::AcpConfigOps;
use crate::acp::descriptor::{ACP_DESCRIPTOR, acp_capabilities};
use crate::acp::dialect::GenericAcpHook;
use crate::acp::presets::{ACP_TEMPLATES, find_acp_preset_plugin, find_acp_template};
use crate::acp::probe::AcpProbe;
use crate::acp::workspace::AcpWorkspaceIntegration;
use crate::shared::acp_transport::spawn_acp_harness_client;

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
        if let Some(template) = preset.and_then(find_acp_template) {
            return HarnessOptions {
                preset: template.preset_id.map(str::to_string),
                command: template.default_command.to_string(),
                args: template
                    .default_args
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
                .and_then(find_acp_preset_plugin)
                .and_then(|plugin| plugin.create_hook())
                .unwrap_or_else(|| Arc::new(GenericAcpHook));

            spawn_acp_harness_client(
                request,
                spec.command,
                spec.args,
                self.client_identity.clone(),
                hook,
            )
            .await
        })
    }
}
