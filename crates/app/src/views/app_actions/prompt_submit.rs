//! Shared prompt submission, trust-check queueing, and failure rollback helpers reused by
//! `WorkspaceView` and `SideChatPane`.

use std::iter;

use gpui::{App, AsyncApp, Entity, SharedString, Task, WeakEntity};
use nmd_app_core::{
    PromptFailureInput, PromptFailureRollbackPlan, PromptSubmitInput, PromptSubmitPlan,
    PromptSurface, plan_prompt_failure_rollback, plan_prompt_submit,
};
use nmd_base::id::{ChatId, TranscriptItemId, WorkspaceId};
use nmd_chat_ui::ChatView;
use nmd_protocol::chat::{BlobRef, ChatPhase, FileReference};
use nmd_protocol::trust::WorkspaceTrustPrepareResult;
use nmd_storage::provider::ProviderConfig;

use super::super::ShellOverlayState;
use super::toast_bridge::emit_toast_async;
use crate::app_runtime::AppRuntime;
use crate::app_state::AppState;

/// Submitted user prompt payload shared between main and side chat pipelines.
#[derive(Clone, Debug)]
pub(crate) struct PromptPayload {
    pub(crate) text: String,
    pub(crate) attachments: Vec<BlobRef>,
    pub(crate) references: Vec<FileReference>,
    pub(crate) steer: bool,
}

impl PromptPayload {
    pub(crate) fn text_only(text: String) -> Self {
        Self {
            text,
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        }
    }
}

/// Active background workspace-trust check and any follow-up prompts submitted while it runs.
pub(crate) struct PendingTrustCheck {
    pub(crate) generation: u64,
    pub(crate) optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    pub(crate) followups: Vec<PromptPayload>,
    pub(crate) _task: Task<()>,
}

/// Combined submission plan and optional background trust check produced before dispatching a prompt.
pub(crate) struct PreparedPromptSubmit {
    pub(crate) is_live: bool,
    pub(crate) plan: PromptSubmitPlan,
    pub(crate) trust_task: Option<Task<WorkspaceTrustPrepareResult>>,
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

/// Evaluates liveness, spawns a workspace trust probe when needed, and plans prompt submission.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_prompt_submit(
    store: &Entity<AppState>,
    bridge: &AppRuntime,
    surface: PromptSurface,
    chat_id: &ChatId,
    workspace_id: &WorkspaceId,
    provider: &ProviderConfig,
    effective_phase: ChatPhase,
    has_pending_trust_check: bool,
    cx: &App,
) -> PreparedPromptSubmit {
    let is_live = bridge.is_chat_live(chat_id);
    let trust_task = (!is_live && !has_pending_trust_check)
        .then(|| spawn_workspace_trust_prep(store, workspace_id, provider, cx))
        .flatten();

    let plan = plan_prompt_submit(PromptSubmitInput {
        surface,
        is_live,
        effective_phase,
        has_pending_trust_check,
        should_prepare_workspace_trust: trust_task.is_some(),
    });

    PreparedPromptSubmit {
        is_live,
        plan,
        trust_task,
    }
}

/// Appends an optimistic user bubble to `pane` and returns a handle for later rollback if needed.
pub(crate) fn push_optimistic_user_message(
    pane: &Entity<ChatView>,
    payload: &PromptPayload,
    status_label: Option<SharedString>,
    cx: &mut App,
) -> (WeakEntity<ChatView>, TranscriptItemId) {
    let id = pane.update(cx, |pane, cx| {
        pane.push_optimistic_user_message_with_extras(
            payload.text.clone(),
            payload.attachments.clone(),
            payload.references.clone(),
            status_label,
            cx,
        )
    });

    (pane.downgrade(), id)
}

/// Yields the primary prompt (with its optimistic entry) followed by queued follow-up prompts.
pub(crate) fn iter_prompt_batch(
    primary: PromptPayload,
    optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    followups: Vec<PromptPayload>,
) -> impl Iterator<
    Item = (
        PromptPayload,
        Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    ),
> {
    iter::once((primary, optimistic_entry)).chain(followups.into_iter().map(|p| (p, None)))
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

/// Dispatches a prompt to `AppRuntime`, applying optimistic rollback and localized error toasts
/// on pre-stream failure while delegating surface-specific state updates to `on_failure`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn submit_prompt_to_runtime(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    surface: PromptSurface,
    chat_id: ChatId,
    workspace_id: WorkspaceId,
    provider: ProviderConfig,
    payload: PromptPayload,
    optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    had_content_before_submit: bool,
    cx: &mut App,
    on_failure: impl FnOnce(&PromptFailureRollbackPlan, String, &mut AsyncApp) + 'static,
) {
    let bridge = store.read(cx).runtime().clone();
    let overlays_weak = overlays.downgrade();

    bridge.submit_prompt(
        chat_id,
        workspace_id,
        provider,
        payload.text,
        payload.attachments,
        payload.references,
        payload.steer,
        cx,
        move |result, async_cx| {
            let Err(err) = result else {
                return;
            };

            let err_message = err.message.clone();

            let rollback = rollback_optimistic_and_plan_failure(
                optimistic_entry,
                surface,
                had_content_before_submit,
                err.is_auth_required,
                err.message,
                async_cx,
            );

            on_failure(&rollback, err_message, async_cx);

            if let Some(toast) = rollback.toast {
                emit_toast_async(&overlays_weak, toast, async_cx);
            }
        },
    );
}
