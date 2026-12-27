//! `Harness` and `HarnessRuntime` implementation for Codex.

use std::sync::Arc;

use nmd_agent_core::agent_client::{BoxFuture, ClientEvent, ClientIdentity, SharedAgentClient};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    ClientSpawnRequest, Harness, HarnessCapabilities, HarnessConfigOps, HarnessDescriptor,
    HarnessProbe, HarnessQuota, HarnessRuntime, HarnessSessionArchive, HarnessTemplate,
    HarnessWorkspaceIntegration,
};
use nmd_base::id::ProviderId;
use nmd_protocol::provider::{DiscoveredProviderModel, HarnessType};
use nmd_storage::provider::HarnessOptions;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::archive::CodexArchive;
use super::client::CodexClient;
use super::config::CodexConfigOps;
use super::descriptor::{CODEX_DESCRIPTOR, CODEX_TEMPLATES, codex_capabilities};
use super::normalize::codex_models_to_discovered;
use super::pool::{CodexPoolKey, CodexProcessPool, CodexServerConnector, ProcessCodexConnector};
use super::probe::CodexProbe;
use super::quota::CodexQuota;
use super::workspace::CodexWorkspaceIntegration;
use crate::shared::probe_helpers::MODEL_DISCOVERY_TIMEOUT;

pub(crate) struct CodexHarness {
    pool: Arc<CodexProcessPool>,
    quota: CodexQuota,
}

impl CodexHarness {
    pub(crate) fn new(client_identity: ClientIdentity) -> Self {
        Self::with_connector(Arc::new(ProcessCodexConnector), client_identity)
    }

    pub(crate) fn with_connector(
        connector: Arc<dyn CodexServerConnector>,
        client_identity: ClientIdentity,
    ) -> Self {
        let pool = CodexProcessPool::with_client_identity(connector, client_identity);
        let quota = CodexQuota::new(Arc::clone(&pool));

        Self { pool, quota }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_pool(pool: Arc<CodexProcessPool>) -> Self {
        let quota = CodexQuota::new(Arc::clone(&pool));
        Self { pool, quota }
    }
}

fn codex_pool_key_from_request(request: &ClientSpawnRequest) -> Result<CodexPoolKey, ChatError> {
    if request.provider.ty() != HarnessType::Codex {
        return Err(ChatError::invalid_request(
            "Expected Codex provider options",
        ));
    }

    let opts = &request.provider.options;

    Ok(CodexPoolKey {
        provider_id: request.provider.id.clone(),
        binary_path: opts.command.clone(),
        home_path: opts.config_dir.clone(),
        allow_bypass_permissions: true,
        extra_args: opts.args.clone(),
        env_overrides: request.env_overrides.clone(),
        unset_env: request.unset_env.clone(),
        debug_log: opts.debug_log,
    })
}

impl Harness for CodexHarness {
    fn ty(&self) -> HarnessType {
        HarnessType::Codex
    }

    fn descriptor(&self) -> &'static HarnessDescriptor {
        &CODEX_DESCRIPTOR
    }

    fn capabilities(&self) -> HarnessCapabilities {
        codex_capabilities()
    }

    fn templates(&self) -> &'static [HarnessTemplate] {
        CODEX_TEMPLATES
    }

    fn default_options(&self, _preset: Option<&str>) -> HarnessOptions {
        HarnessOptions::default_for(HarnessType::Codex)
    }

    fn config_ops(&self) -> &dyn HarnessConfigOps {
        &CodexConfigOps
    }

    fn runtime(&self) -> &dyn HarnessRuntime {
        self
    }

    fn probe(&self) -> &dyn HarnessProbe {
        &CodexProbe
    }

    fn quota(&self) -> Option<&dyn HarnessQuota> {
        Some(&self.quota)
    }

    fn archive(&self) -> Option<&dyn HarnessSessionArchive> {
        Some(&CodexArchive)
    }

    fn workspace(&self) -> Option<&dyn HarnessWorkspaceIntegration> {
        Some(&CodexWorkspaceIntegration)
    }
}

impl HarnessRuntime for CodexHarness {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        Box::pin(async move {
            let key = codex_pool_key_from_request(&request)?;
            let server = self
                .pool
                .acquire_with_debug_log(key, request.debug_log_path);
            let (client, events_rx) = CodexClient::new_with_telemetry(server, request.telemetry);
            Ok((client as SharedAgentClient, events_rx))
        })
    }

    fn discover_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
        Box::pin(async move {
            let key = codex_pool_key_from_request(&request)?;
            let server = self
                .pool
                .acquire_with_debug_log(key, request.debug_log_path);
            let catalog = timeout(MODEL_DISCOVERY_TIMEOUT, server.ensure_ready())
                .await
                .map_err(|_| ChatError::internal("Timed out discovering Codex models"))??;

            if catalog.requires_auth {
                return Err(ChatError::auth_required("Codex account is not signed in."));
            }

            Ok(codex_models_to_discovered(&catalog.models))
        })
    }

    fn invalidate_pool<'a>(&'a self, provider_id: Option<&'a ProviderId>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.pool.invalidate(provider_id).await;
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.pool.shutdown().await;
        })
    }
}
