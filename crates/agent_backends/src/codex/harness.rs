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

use crate::codex::archive::CodexArchive;
use crate::codex::client::CodexClient;
use crate::codex::config::CodexConfigOps;
use crate::codex::descriptor::{CODEX_DESCRIPTOR, CODEX_TEMPLATES, codex_capabilities};
use crate::codex::normalize::codex_models_to_discovered;
use crate::codex::pool::{
    CodexPoolKey, CodexProcessPool, CodexServerConnector, ProcessCodexConnector,
};
use crate::codex::workspace::CodexWorkspaceIntegration;
use crate::shared::probe_helpers::{MODEL_DISCOVERY_TIMEOUT, NativeCliProbe};

const CODEX_PROBE: NativeCliProbe = NativeCliProbe {
    ty: HarnessType::Codex,
    config_ops: &CodexConfigOps,
    tolerate_probe_failure: codex_capabilities().tolerates_version_probe_failure,
};

pub(crate) struct CodexHarness {
    pub(super) pool: Arc<CodexProcessPool>,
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
        Self { pool }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_pool(pool: Arc<CodexProcessPool>) -> Self {
        Self { pool }
    }
}

fn codex_pool_key_from_request(request: &ClientSpawnRequest) -> Result<CodexPoolKey, ChatError> {
    if request.provider.ty() != HarnessType::Codex {
        return Err(ChatError::invalid_request(
            "Expected Codex provider options",
        ));
    }

    Ok(CodexPoolKey::from_provider(
        &request.provider,
        request.env_overrides.clone(),
        request.unset_env.clone(),
    ))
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
        &CODEX_PROBE
    }

    fn quota(&self) -> Option<&dyn HarnessQuota> {
        Some(self)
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
