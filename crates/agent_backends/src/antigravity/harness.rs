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
use nmd_protocol::provider::{DiscoveredProviderModel, HarnessType};
use nmd_storage::provider::HarnessOptions;
use tokio::sync::mpsc;

use super::archive::AntigravityArchive;
use super::config::AntigravityConfigOps;
use super::descriptor::{ANTIGRAVITY_DESCRIPTOR, ANTIGRAVITY_TEMPLATES, antigravity_capabilities};
use super::diagnostics::AntigravityDiagnostics;
use super::dialect::AntigravityDialectPlugin;
use super::probe::AntigravityProbe;
use super::quota::AntigravityQuota;
use super::workspace::AntigravityWorkspaceIntegration;
use crate::acp::AcpClient;
use crate::shared::acp_transport::AcpTransportLaunch;
use crate::shared::probe_helpers::discover_models_via_spawned_client;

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
        &AntigravityProbe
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

            let (client, events_rx) = AcpClient::spawn_with_hook(AcpTransportLaunch {
                command,
                args,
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use nmd_base::id::ProviderId;
    use nmd_storage::provider::ProviderConfig;

    use super::*;

    #[test]
    fn antigravity_launch_args_deduplicate_add_dirs_and_append_log_file() {
        let mut options = HarnessOptions::default_for(HarnessType::Antigravity);
        options.debug_log = true;

        let provider = ProviderConfig {
            id: ProviderId::from("antigravity"),
            name: "Antigravity".to_string(),
            icon: "antigravity".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: true,
            options,
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        };

        let log_path = PathBuf::from("/tmp/nmd-logs/antigravity-12345.log");

        let req = ClientSpawnRequest {
            provider,
            cwd: PathBuf::from("/tmp/repo"),
            additional_dirs: vec![
                "/tmp/shared-lib".to_string(),
                "  ".to_string(),
                "/tmp/repo".to_string(),
                "/tmp/shared-lib".to_string(),
                "/tmp/docs".to_string(),
            ],
            env_overrides: BTreeMap::new(),
            unset_env: vec!["HTTP_PROXY".to_string(), "NODE_OPTIONS".to_string()],
            mcp_servers: Vec::new(),
            mcp_bridge_binary: None,
            debug_log_path: Some(log_path.clone()),
            discovered_models: Vec::new(),
            telemetry: None,
        };

        let (_cmd, args) = build_antigravity_launch_args(&req);

        assert!(
            args.windows(2)
                .any(|w| w[0] == "--log-file" && w[1] == log_path.to_string_lossy())
        );

        let add_dir_values: Vec<&str> = args
            .windows(2)
            .filter_map(|w| (w[0] == "--add-dir").then_some(w[1].as_str()))
            .collect();
        assert_eq!(add_dir_values, vec!["/tmp/shared-lib", "/tmp/docs"]);
    }
}
