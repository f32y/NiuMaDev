//! Shared prompt submission and failure rollback helpers reused by `WorkspaceView`
//! and `SideChatPane`.

use gpui::{App, AsyncApp, Entity, Task, WeakEntity};
use nmd_app_core::{
    PromptFailureInput, PromptFailureRollbackPlan, PromptSurface, plan_prompt_failure_rollback,
};
use nmd_base::id::{TranscriptItemId, WorkspaceId};
use nmd_chat_ui::ChatView;
use nmd_protocol::chat::{BlobRef, FileReference};
use nmd_protocol::trust::WorkspaceTrustPrepareResult;
use nmd_storage::provider::ProviderConfig;

use crate::app_state::AppState;

/// Submitted user prompt payload shared between main and side chat pipelines.
#[derive(Clone, Debug)]
pub(crate) struct PromptPayload {
    pub(crate) text: String,
    pub(crate) attachments: Vec<BlobRef>,
    pub(crate) references: Vec<FileReference>,
    pub(crate) steer: bool,
}

/// Spawns off-thread repository script trust inspection when applicable for `workspace_id`.
pub(crate) fn spawn_workspace_trust_prep(
    store: &Entity<AppState>,
    workspace_id: &WorkspaceId,
    provider: &ProviderConfig,
    cx: &App,
) -> Option<Task<WorkspaceTrustPrepareResult>> {
    let (bridge, workspace, auto_pre_trust) = {
        let s = store.read(cx);
        (
            s.runtime().clone(),
            s.workspace_by_id(workspace_id)?.clone(),
            s.preferences().auto_pre_trust_workspaces,
        )
    };

    if !bridge.should_prepare_workspace_trust(&workspace, provider, auto_pre_trust) {
        return None;
    }

    let provider = provider.clone();

    Some(cx.background_executor().spawn(async move {
        bridge
            .prepare_workspace_trust(&workspace, &provider, auto_pre_trust)
            .await
    }))
}

/// Rolls back an optimistic user message on `optimistic_entry` and computes the unified
/// failure rollback plan.
pub(crate) fn rollback_optimistic_and_plan_failure(
    optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    surface: PromptSurface,
    had_content_before_submit: bool,
    is_auth_required: bool,
    error_message: String,
    async_cx: &mut AsyncApp,
) -> PromptFailureRollbackPlan {
    let mut pane_empty_after_rollback = !had_content_before_submit;

    if let Some((pane_weak, optimistic_id)) = optimistic_entry
        && let Ok(is_empty) = pane_weak.update(async_cx, |pane, cx| {
            pane.rollback_optimistic_user_message(&optimistic_id, cx);
            pane.items().is_empty() && pane.latest_activity_at_ms().is_none()
        })
    {
        pane_empty_after_rollback = is_empty;
    }

    plan_prompt_failure_rollback(PromptFailureInput {
        surface,
        is_auth_required,
        error_message,
        had_content_before_submit,
        pane_empty_after_rollback,
    })
}
