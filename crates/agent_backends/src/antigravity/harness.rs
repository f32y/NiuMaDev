//! `Harness` and `HarnessRuntime` implementation for Antigravity over the shared ACP engine.

use std::sync::Arc;

use nmd_agent_core::agent_client::{
    BoxFuture, ClientEvent, ClientIdentity, SharedAgentClient, sanitize_additional_dirs,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    ClientSpawnRequest, Harness, HarnessCapabilities, HarnessConfigOps, HarnessDescriptor,
    HarnessDiagnostics, HarnessProbe, HarnessQuota, HarnessRuntime, HarnessSessionArchive,
    HarnessTemplate, HarnessWorkspaceIntegration,
};
use nmd_protocol::provider::HarnessType;
use nmd_storage::provider::HarnessOptions;
use tokio::sync::mpsc;

use crate::antigravity::archive::AntigravityArchive;
use crate::antigravity::config::AntigravityConfigOps;
use crate::antigravity::descriptor::{
    ANTIGRAVITY_DESCRIPTOR, ANTIGRAVITY_TEMPLATES, antigravity_capabilities,
};
use crate::antigravity::diagnostics::AntigravityDiagnostics;
use crate::antigravity::dialect::AntigravityDialectPlugin;
use crate::antigravity::quota::AntigravityQuota;
use crate::antigravity::workspace::AntigravityWorkspaceIntegration;
use crate::shared::acp_transport::spawn_acp_harness_client;
use crate::shared::probe_helpers::NativeCliProbe;

const ANTIGRAVITY_PROBE: NativeCliProbe = NativeCliProbe {
    ty: HarnessType::Antigravity,
    config_ops: &AntigravityConfigOps,
    tolerate_probe_failure: antigravity_capabilities().tolerates_version_probe_failure,
};

pub(crate) struct AntigravityHarness {
    client_identity: ClientIdentity,
}

impl AntigravityHarness {
    pub(crate) fn new(client_identity: ClientIdentity) -> Self {
        Self { client_identity }
    }
}

impl Harness for AntigravityHarness {
    fn ty(&self) -> HarnessType {
        HarnessType::Antigravity
    }

    fn descriptor(&self) -> &'static HarnessDescriptor {
        &ANTIGRAVITY_DESCRIPTOR
    }

    fn capabilities(&self) -> HarnessCapabilities {
        antigravity_capabilities()
    }

    fn templates(&self) -> &'static [HarnessTemplate] {
        ANTIGRAVITY_TEMPLATES
    }

    fn default_options(&self, _preset: Option<&str>) -> HarnessOptions {
        HarnessOptions::default_for(HarnessType::Antigravity)
    }

    fn config_ops(&self) -> &dyn HarnessConfigOps {
        &AntigravityConfigOps
    }

    fn runtime(&self) -> &dyn HarnessRuntime {
        self
    }

    fn probe(&self) -> &dyn HarnessProbe {
        &ANTIGRAVITY_PROBE
    }

    fn quota(&self) -> Option<&dyn HarnessQuota> {
        Some(&AntigravityQuota)
    }

    fn archive(&self) -> Option<&dyn HarnessSessionArchive> {
        Some(&AntigravityArchive)
    }

    fn workspace(&self) -> Option<&dyn HarnessWorkspaceIntegration> {
        Some(&AntigravityWorkspaceIntegration)
    }

    fn diagnostics(&self) -> Option<&dyn HarnessDiagnostics> {
        Some(&AntigravityDiagnostics)
    }
}

fn build_antigravity_launch_args(request: &ClientSpawnRequest) -> (String, Vec<String>) {
    let spec = AntigravityConfigOps.build_launch_spec(&request.provider.options);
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

    (spec.command, args)
}

impl HarnessRuntime for AntigravityHarness {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        Box::pin(async move {
            if request.provider.ty() != HarnessType::Antigravity {
                return Err(ChatError::invalid_request(
                    "Expected Antigravity provider options",
                ));
            }

            let (command, args) = build_antigravity_launch_args(&request);

            let policy = AntigravityConfigOps.resolve_session_policy(&request.provider.options);
            let hook = Arc::new(AntigravityDialectPlugin::new(
                &request.env_overrides,
                Some(policy),
            ));

            spawn_acp_harness_client(request, command, args, self.client_identity.clone(), hook)
                .await
        })
    }
}
