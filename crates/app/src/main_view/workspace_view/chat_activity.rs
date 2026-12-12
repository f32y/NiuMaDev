//! Pure chat activity summary derivation from [`ViewSlots`].

use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTaskStatus, PermissionOptionKind, PlanStepStatus, ViewSlots,
    is_client_mcp_approval_option_id,
};

use crate::app_store::ChatActivitySummary;

pub(super) fn derive_chat_activity(
    slots: &ViewSlots,
    latest_preview: Option<String>,
    changed_files: usize,
) -> ChatActivitySummary {
    let active_subagent_count = slots
        .subagents
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|s| s.status.is_active())
        .count();

    let active_background_task_count = slots
        .background_tasks
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|t| {
            matches!(
                t.status,
                BackgroundTaskStatus::Pending
                    | BackgroundTaskStatus::Running
                    | BackgroundTaskStatus::Stopping
            )
        })
        .count();

    let plan_total = slots.plan.len();

    let plan_completed = slots
        .plan
        .iter()
        .filter(|step| step.status == PlanStepStatus::Completed)
        .count();

    let active_plan_step = slots
        .plan
        .iter()
        .find(|step| step.status == PlanStepStatus::InProgress)
        .map(|step| step.content.clone());

    let (
        plan_artifact_title,
        plan_artifact_summary,
        plan_artifact_path,
        plan_artifact_awaiting_review,
    ) = match &slots.latest_plan_artifact {
        Some(art) => (
            Some(art.title.clone()),
            art.summary.clone(),
            art.path.clone(),
            art.request_feedback && art.status == ArtifactStatus::AwaitingReview,
        ),
        None => (None, None, None, false),
    };

    let (
        pending_blocker_title,
        pending_blocker_detail,
        pending_permission_request_id,
        pending_approve_option_id,
        pending_deny_option_id,
    ) = if let Some(perm) = slots.pending_permissions.first() {
        let approve_opt = perm
            .options
            .iter()
            .find(|o| {
                o.kind == PermissionOptionKind::AllowOnce
                    && !is_client_mcp_approval_option_id(&o.option_id)
            })
            .or_else(|| {
                perm.options.iter().find(|o| {
                    o.kind == PermissionOptionKind::AllowAlways
                        && !is_client_mcp_approval_option_id(&o.option_id)
                })
            })
            .map(|o| o.option_id.clone());

        let deny_opt = perm
            .options
            .iter()
            .find(|o| {
                matches!(
                    o.kind,
                    PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways
                )
            })
            .map(|o| o.option_id.clone());

        (
            Some(perm.title.clone()),
            perm.raw_input_preview.clone(),
            Some(perm.permission_request_id.clone()),
            approve_opt,
            deny_opt,
        )
    } else if let Some(question) = slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
    {
        let title = question
            .message
            .clone()
            .or_else(|| question.questions.first().map(|q| q.prompt.clone()))
            .unwrap_or_else(|| "Question pending".to_string());

        (Some(title), None, None, None, None)
    } else if let Some(url) = slots
        .pending_url_elicitations
        .as_deref()
        .and_then(|list| list.first())
    {
        (
            Some(url.message.clone()),
            Some(url.display_host.clone()),
            None,
            None,
            None,
        )
    } else {
        (None, None, None, None, None)
    };

    ChatActivitySummary {
        active_subagent_count,
        active_background_task_count,
        has_unread: false,
        latest_preview,
        plan_completed,
        plan_total,
        active_plan_step,
        plan_artifact_title,
        plan_artifact_summary,
        plan_artifact_path,
        plan_artifact_awaiting_review,
        pending_blocker_title,
        pending_blocker_detail,
        pending_permission_request_id,
        pending_approve_option_id,
        pending_deny_option_id,
        changed_files,
    }
}

pub(super) fn first_pending_subagent_label(slots: &ViewSlots) -> Option<&str> {
    slots
        .pending_permissions
        .first()
        .and_then(|p| p.subagent_label.as_deref())
        .or_else(|| {
            slots
                .pending_questions
                .as_deref()
                .and_then(|list| list.first())
                .and_then(|q| q.subagent_label.as_deref())
        })
        .or_else(|| {
            slots
                .pending_url_elicitations
                .as_deref()
                .and_then(|list| list.first())
                .and_then(|u| u.subagent_label.as_deref())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
