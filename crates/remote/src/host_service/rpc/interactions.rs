//! Queue reordering and artifact review RPC helpers.

use nmd_base::id::ChatId;
use nmd_protocol::chat::ArtifactStatus;
use nmd_remote_core::protocol::{ArtifactReviewAction, RemoteError};
use serde_json::{Value, json};

use crate::host_service::RemoteHostService;
use crate::host_service::rpc::{chat_err, ok_response};

impl RemoteHostService {
    pub(super) async fn rpc_queue_reorder(
        &self,
        chat_id: &ChatId,
        item_id: &str,
        target_index: u32,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;

        let current_idx = rt
            .chat_slots(chat_id)
            .and_then(|slots| slots.queued_prompts)
            .and_then(|list| list.iter().position(|entry| entry.id == item_id))
            .unwrap_or(target_index as usize);
        let delta = target_index as isize - current_idx as isize;
        let moved = rt
            .move_queued_prompt(chat_id, item_id, delta)
            .await
            .map_err(chat_err)?;

        Ok(json!({ "moved": moved }))
    }

    pub(super) async fn rpc_artifact_review(
        &self,
        chat_id: ChatId,
        artifact_id: String,
        action: ArtifactReviewAction,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;
        self.ensure_chat_live(&chat_id).await?;

        let target_status = match action {
            ArtifactReviewAction::Approve => ArtifactStatus::Approved,
            ArtifactReviewAction::Dismiss => ArtifactStatus::Dismissed,
        };

        let _ = rt
            .set_artifact_status(&chat_id, &artifact_id, target_status)
            .await;

        let title = rt
            .chat_slots(&chat_id)
            .and_then(|slots| slots.latest_plan_artifact)
            .filter(|art| art.artifact_id == artifact_id)
            .map(|art| art.title)
            .unwrap_or(artifact_id);

        let prompt = match action {
            ArtifactReviewAction::Approve => format!("Proceed with {title}"),
            ArtifactReviewAction::Dismiss => format!("Dismiss plan {title}"),
        };

        rt.submit_prompt(&chat_id, prompt, Vec::new(), Vec::new())
            .await
            .map_err(chat_err)?;

        ok_response()
    }
}
