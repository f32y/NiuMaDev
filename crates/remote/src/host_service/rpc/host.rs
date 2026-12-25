//! Workspace and provider lookup helpers for host RPC handlers.

use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_remote_core::protocol::{RemoteError, RemoteErrorCode};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::WorkspaceConfig;

use crate::host_service::RemoteHostService;

impl RemoteHostService {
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
