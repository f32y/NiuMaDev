//! `Harness` and `HarnessRuntime` implementation for DeepSeek Harness (DSH).

use std::sync::Arc;

use nmd_agent_core::agent_client::{BoxFuture, ClientEvent, SharedAgentClient};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::harness::{
    ClientSpawnRequest, Harness, HarnessCapabilities, HarnessConfigOps, HarnessDescriptor,
    HarnessProbe, HarnessRuntime, HarnessTemplate,
};
use nmd_base::id::ProviderId;
use nmd_protocol::provider::{DiscoveredProviderModel, HarnessType};
use nmd_storage::provider::HarnessOptions;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::dsh::client::DshClient;
use crate::dsh::config::DshConfigOps;
use crate::dsh::descriptor::{DSH_DESCRIPTOR, DSH_TEMPLATES, dsh_capabilities};
use crate::dsh::normalize::{
    DshCustomEndpointPatch, build_dsh_custom_endpoint_patch,
    compute_dsh_custom_endpoint_fingerprint, compute_dsh_mcp_fingerprint,
    dsh_catalog_to_discovered,
};
use crate::dsh::pool::{DshPoolKey, DshProcessPool, DshServerConnector, ProcessDshConnector};
use crate::dsh::probe::DshProbe;
use crate::shared::probe_helpers::MODEL_DISCOVERY_TIMEOUT;

pub(crate) struct DshHarness {
    pool: Arc<DshProcessPool>,
}

impl DshHarness {
    pub(crate) fn new() -> Self {
        Self::with_connector(Arc::new(ProcessDshConnector))
    }

    pub(crate) fn with_connector(connector: Arc<dyn DshServerConnector>) -> Self {
        Self {
            pool: DshProcessPool::new(connector),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_pool(pool: Arc<DshProcessPool>) -> Self {
        Self { pool }
    }
}

fn build_dsh_pool_key(
    request: &ClientSpawnRequest,
) -> Result<(DshPoolKey, Option<DshCustomEndpointPatch>), ChatError> {
    if request.provider.ty() != HarnessType::Dsh {
        return Err(ChatError::invalid_request(
            "Expected DeepSeek provider options",
        ));
    }

    let opts = &request.provider.options;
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
        binary_path: opts.command.clone(),
        home_path: opts.config_dir.clone(),
        allow_bypass_permissions: true,
        extra_args: opts.args.clone(),
        env_overrides: request.env_overrides.clone(),
        unset_env: request.unset_env.clone(),
        mcp_fingerprint,
        custom_endpoint_fingerprint,
        debug_log: opts.debug_log,
    };

    Ok((key, custom_endpoint))
}

impl Harness for DshHarness {
    fn ty(&self) -> HarnessType {
        HarnessType::Dsh
    }

    fn descriptor(&self) -> &'static HarnessDescriptor {
        &DSH_DESCRIPTOR
    }

    fn capabilities(&self) -> HarnessCapabilities {
        dsh_capabilities()
    }

    fn templates(&self) -> &'static [HarnessTemplate] {
        DSH_TEMPLATES
    }

    fn default_options(&self, _preset: Option<&str>) -> HarnessOptions {
        HarnessOptions::default_for(HarnessType::Dsh)
    }

    fn config_ops(&self) -> &dyn HarnessConfigOps {
        &DshConfigOps
    }

    fn runtime(&self) -> &dyn HarnessRuntime {
        self
    }

    fn probe(&self) -> &dyn HarnessProbe {
        &DshProbe
    }
}

impl HarnessRuntime for DshHarness {
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        Box::pin(async move {
            let (key, custom_endpoint) = build_dsh_pool_key(&request)?;

            let server = self.pool.acquire_with_options(
                key,
                request.mcp_servers,
                custom_endpoint,
                request.debug_log_path,
            );
            let (client, events_rx) = DshClient::new(server);
            Ok((client as SharedAgentClient, events_rx))
        })
    }

    fn discover_models(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
        Box::pin(async move {
            let (key, custom_endpoint) = build_dsh_pool_key(&request)?;

            let server = self.pool.acquire_with_options(
                key,
                request.mcp_servers,
                custom_endpoint,
                request.debug_log_path,
            );

            let catalog = timeout(MODEL_DISCOVERY_TIMEOUT, server.ensure_ready())
                .await
                .map_err(|_| ChatError::internal("Timed out discovering DeepSeek models"))??;

            Ok(catalog
                .models
                .as_ref()
                .map(dsh_catalog_to_discovered)
                .unwrap_or_default())
        })
    }

    fn on_external_models_discovered<'a>(
        &'a self,
        provider_id: &'a ProviderId,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.pool.invalidate(Some(provider_id)).await;
        })
    }

    fn shared_mcp_grant_scope(&self, provider_id: &ProviderId) -> Option<String> {
        Some(format!("dsh:{}", provider_id.as_str()))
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use nmd_protocol::provider::DiscoveredProviderModel;
    use nmd_storage::provider::{ProviderApiConfig, ProviderConfig};

    use super::*;

    fn sample_dsh_request(models: Vec<DiscoveredProviderModel>) -> ClientSpawnRequest {
        let mut options = HarnessOptions::default_for(HarnessType::Dsh);
        options.set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
            "https://custom-dsh.example/v1",
            "sk-dsh-1",
        )));

        let provider = ProviderConfig {
            id: ProviderId::from("dsh-custom"),
            name: "DSH Custom".to_string(),
            icon: "deepseek".to_string(),
            accent_color: None,
            enabled: true,
            is_builtin: false,
            options,
            env: Vec::new(),
            models: None,
            prompt_cache_ttl: None,
            sort_order: 0,
        };

        ClientSpawnRequest {
            provider,
            cwd: PathBuf::from("/tmp/repo"),
            additional_dirs: Vec::new(),
            env_overrides: BTreeMap::from([
                (
                    "DSH_BASE_URL".to_string(),
                    "https://custom-dsh.example/v1".to_string(),
                ),
                ("DEEPSEEK_API_KEY".to_string(), "sk-dsh-1".to_string()),
            ]),
            unset_env: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_bridge_binary: None,
            debug_log_path: None,
            discovered_models: models,
            telemetry: None,
        }
    }

    #[test]
    fn build_dsh_pool_key_includes_custom_endpoint_fingerprint() {
        let req_a = sample_dsh_request(vec![DiscoveredProviderModel {
            slug: "model-a".to_string(),
            name: "Model A".to_string(),
            description: None,
            is_default: Some(true),
            options: None,
        }]);

        let req_b = sample_dsh_request(vec![DiscoveredProviderModel {
            slug: "model-b".to_string(),
            name: "Model B".to_string(),
            description: None,
            is_default: Some(true),
            options: None,
        }]);

        let (key_a, patch_a) = build_dsh_pool_key(&req_a).expect("key a");
        let (key_b, patch_b) = build_dsh_pool_key(&req_b).expect("key b");

        assert!(patch_a.is_some());
        assert!(patch_b.is_some());
        assert_ne!(
            key_a.custom_endpoint_fingerprint,
            key_b.custom_endpoint_fingerprint
        );
        assert_ne!(key_a, key_b);
    }
}
