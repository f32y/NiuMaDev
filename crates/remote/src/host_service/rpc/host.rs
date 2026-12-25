//! Host info, workspace lookup, provider quota, and feed snapshot RPC handlers.

use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_remote_core::protocol::{
    RemoteCommand, RemoteError, RemoteErrorCode, RemoteHostConfigPatch,
};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;
use serde::Serialize;
use serde_json::Value;

use super::{chat_err, to_json_value};
use crate::host_service::{RemoteHostService, now_ms};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PingResponse {
    ok: bool,
    at_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HostRenameResponse {
    host_name: String,
}

impl RemoteHostService {
    pub(super) async fn dispatch_host_rpc(
        &self,
        command: RemoteCommand,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::Ping => to_json_value(PingResponse {
                ok: true,
                at_ms: now_ms(),
            }),
            RemoteCommand::HostInfo => to_json_value(self.build_host_info().await),
            RemoteCommand::HostRename { name } => {
                let status = self
                    .update_config(RemoteHostConfigPatch {
                        device_name: Some(name),
                        ..RemoteHostConfigPatch::default()
                    })
                    .await
                    .map_err(|err| {
                        RemoteError::new(RemoteErrorCode::BadRequest, err.to_string())
                    })?;

                to_json_value(HostRenameResponse {
                    host_name: status.device_name,
                })
            }
            RemoteCommand::WorkspaceList => to_json_value(self.list_remote_workspaces().await),
            RemoteCommand::WorkspaceSearchFiles {
                workspace_id,
                query,
                limit,
            } => {
                let workspace = self.resolve_workspace(&workspace_id).await?;
                let max_results = limit.unwrap_or(25).clamp(1, 100) as usize;
                let result = rt
                    .file_index()
                    .search(&workspace, &query, max_results)
                    .await;

                to_json_value(result.files)
            }
            RemoteCommand::ProviderList => to_json_value(self.list_remote_providers().await),
            RemoteCommand::ProviderGetQuotas => to_json_value(rt.get_provider_quotas()),
            RemoteCommand::ProviderRefreshQuota { provider_id, force } => {
                let quotas = rt
                    .refresh_provider_quota(provider_id, force)
                    .await
                    .map_err(chat_err)?;
                to_json_value(quotas)
            }
            RemoteCommand::FeedSnapshot => to_json_value(self.build_feed_snapshot().await),
            _ => unreachable!("non-host command routed to dispatch_host_rpc"),
        }
    }

    pub(super) async fn resolve_workspace(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<WorkspaceConfig, RemoteError> {
        let id = workspace_id.clone();

        self.inner
            .runtime
            .db()
            .read(move |db| db.get_workspace(&id))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Workspace not found"))
    }

    pub(super) async fn resolve_provider_by_id(
        &self,
        provider_id: &ProviderId,
    ) -> Result<ProviderConfig, RemoteError> {
        let id = provider_id.clone();

        self.inner
            .runtime
            .db()
            .read(move |db| db.get_provider_redacted(&id))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Provider not found"))
    }
}
