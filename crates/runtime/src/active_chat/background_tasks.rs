//! Background task registry indices, rebinding, artifact upserts, and review settlement.

use nmd_protocol::chat::{
    ArtifactItem, ArtifactKind, ArtifactStatus, BACKGROUND_TASK_SETTLED_ID_PREFIX, BackgroundTask,
    BackgroundTaskItem, BackgroundTaskStatus, TranscriptItem, ViewSlotPatch,
};
use nmd_protocol::id::{BackgroundTaskId, TranscriptItemId};

use super::ChatCore;
use crate::agent_client::ArtifactUpsertData;

impl ChatCore {
    pub(super) fn rebuild_background_task_indices(&mut self) {
        self.background_task_indices.clear();
        self.background_task_settled_indices.clear();
        self.artifact_indices.clear();

        for (index, item) in self.publisher.items().iter().enumerate() {
            match item {
                TranscriptItem::BackgroundTask(task) => {
                    if task.is_settlement_entry() {
                        self.background_task_settled_indices
                            .insert(task.task_id.clone(), index);
                    } else {
                        self.background_task_indices
                            .insert(task.task_id.clone(), index);
                    }
                }
                TranscriptItem::Artifact(artifact) => {
                    self.artifact_indices
                        .insert(artifact.artifact_id.clone(), index);
                }
                _ => {}
            }
        }
    }
}

pub(super) fn rebind_background_task(
    core: &mut ChatCore,
    from_task_id: &BackgroundTaskId,
    to_task_id: &BackgroundTaskId,
) {
    if from_task_id == to_task_id {
        return;
    }

    if let Some(mut task) = core.background_tasks.remove(from_task_id)
        && !core.background_tasks.contains_key(to_task_id)
    {
        task.task_id = to_task_id.clone();

        core.background_tasks.insert(to_task_id.clone(), task);
    }

    if let Some(index) = core.background_task_indices.remove(from_task_id)
        && !core.background_task_indices.contains_key(to_task_id)
    {
        if let Some(TranscriptItem::BackgroundTask(existing)) =
            core.publisher.items().get(index).cloned()
        {
            let mut rebound = *existing;

            rebound.id = TranscriptItemId::from(format!("bgtask-{}", to_task_id.as_str()));
            rebound.task_id = to_task_id.clone();

            core.publisher
                .replace_item(index, TranscriptItem::BackgroundTask(Box::new(rebound)));
        }

        core.background_task_indices
            .insert(to_task_id.clone(), index);
    }

    if let Some(index) = core.background_task_settled_indices.remove(from_task_id)
        && !core
            .background_task_settled_indices
            .contains_key(to_task_id)
    {
        if let Some(TranscriptItem::BackgroundTask(existing)) =
            core.publisher.items().get(index).cloned()
        {
            let mut rebound = *existing;

            rebound.id = TranscriptItemId::from(format!(
                "{BACKGROUND_TASK_SETTLED_ID_PREFIX}{}",
                to_task_id.as_str()
            ));

            rebound.task_id = to_task_id.clone();

            core.publisher
                .replace_item(index, TranscriptItem::BackgroundTask(Box::new(rebound)));
        }

        core.background_task_settled_indices
            .insert(to_task_id.clone(), index);
    }

    let list: Vec<BackgroundTask> = core.background_tasks.values().cloned().collect();

    core.publisher
        .replace_slot(ViewSlotPatch::BackgroundTasks(list));
}

pub(super) fn build_background_task_item(
    task: &BackgroundTask,
    id: TranscriptItemId,
    turn: u32,
    created_at_ms: u64,
) -> BackgroundTaskItem {
    BackgroundTaskItem {
        id,
        turn,
        task_id: task.task_id.clone(),
        group_id: task.group_id.clone(),
        task_kind: task.task_kind,
        label: task.label.clone(),
        command: task.command.clone(),
        cwd: task.cwd.clone(),
        status: task.status,
        started_at_ms: task.started_at_ms,
        settled_at_ms: task.settled_at_ms,
        duration_ms: task.duration_ms,
        exit_code: task.exit_code,
        progress: task.progress.clone(),
        summary: task.summary.clone(),
        error: task.error.clone(),
        output_preview: task.output_preview.clone(),
        output_file: task.output_file.clone(),
        resource_links: task.resource_links.clone(),
        parent_tool_call_id: task.parent_tool_call_id.clone(),
        parent_subagent_id: task.parent_subagent_id.clone(),
        can_stop: task.can_stop,
        has_output: task.has_output,
        created_at_ms,
    }
}

pub(super) fn upsert_background_task(core: &mut ChatCore, task: BackgroundTask, now: u64) {
    let task_id = task.task_id.clone();

    let is_settled = !matches!(
        task.status,
        BackgroundTaskStatus::Pending
            | BackgroundTaskStatus::Running
            | BackgroundTaskStatus::Stopping
    );

    core.background_tasks.insert(task_id.clone(), task.clone());

    let current_turn = task.turn.max(core.publisher.turn_counter());
    let start_id = TranscriptItemId::from(format!("bgtask-{}", task_id.as_str()));

    if let Some(&start_index) = core.background_task_indices.get(&task_id) {
        let (orig_turn, orig_created) = match core.publisher.items().get(start_index) {
            Some(TranscriptItem::BackgroundTask(existing)) => {
                (existing.turn, existing.created_at_ms)
            }
            _ => (current_turn, now),
        };

        let start_item = build_background_task_item(&task, start_id, orig_turn, orig_created);

        core.publisher.replace_item(
            start_index,
            TranscriptItem::BackgroundTask(Box::new(start_item)),
        );

        if is_settled {
            let has_intervening_items = start_index + 1 < core.publisher.items().len();
            let already_settled_idx = core.background_task_settled_indices.get(&task_id).copied();

            if already_settled_idx.is_some() || has_intervening_items {
                let settled_id = TranscriptItemId::from(format!(
                    "{BACKGROUND_TASK_SETTLED_ID_PREFIX}{}",
                    task_id.as_str()
                ));

                let settled_item = build_background_task_item(&task, settled_id, current_turn, now);

                if let Some(settled_index) = already_settled_idx {
                    core.publisher.replace_item(
                        settled_index,
                        TranscriptItem::BackgroundTask(Box::new(settled_item)),
                    );
                } else {
                    let settled_index = core
                        .publisher
                        .push_item(TranscriptItem::BackgroundTask(Box::new(settled_item)));

                    core.background_task_settled_indices
                        .insert(task_id, settled_index);
                }
            }
        }
    } else {
        let item = build_background_task_item(&task, start_id, current_turn, now);

        let index = core
            .publisher
            .push_item(TranscriptItem::BackgroundTask(Box::new(item)));

        core.background_task_indices.insert(task_id, index);
    }

    let list: Vec<BackgroundTask> = core.background_tasks.values().cloned().collect();

    core.publisher
        .replace_slot(ViewSlotPatch::BackgroundTasks(list));
}

pub(super) fn upsert_artifact(core: &mut ChatCore, data: ArtifactUpsertData, now: u64) {
    let artifact_id = data.artifact_id.clone();

    let item = ArtifactItem {
        id: TranscriptItemId::from(format!("artifact-{artifact_id}")),
        turn: core.publisher.turn_counter(),
        artifact_id: artifact_id.clone(),
        artifact_kind: data.artifact_kind,
        title: data.title,
        summary: data.summary,
        path: data.path,
        request_feedback: data.request_feedback,
        status: data.status,
        created_at_ms: now,
    };

    if let Some(&index) = core.artifact_indices.get(&artifact_id) {
        core.publisher
            .replace_item(index, TranscriptItem::Artifact(Box::new(item.clone())));
    } else {
        let index = core
            .publisher
            .push_item(TranscriptItem::Artifact(Box::new(item.clone())));

        core.artifact_indices.insert(artifact_id, index);
    }

    if item.artifact_kind == ArtifactKind::Plan {
        core.publisher
            .replace_slot(ViewSlotPatch::LatestPlanArtifact(Some(item)));
    }
}

/// Marks any earlier-turn `AwaitingReview` artifacts as `Dismissed` when a later user turn exists
/// in `items`.
pub fn dismiss_superseded_artifact_reviews(items: &mut [TranscriptItem]) {
    let Some(max_user_turn) = max_user_message_turn(items) else {
        return;
    };

    for item in items.iter_mut() {
        if let TranscriptItem::Artifact(artifact) = item
            && artifact.status == ArtifactStatus::AwaitingReview
            && artifact.turn < max_user_turn
        {
            artifact.status = ArtifactStatus::Dismissed;
        }
    }
}

pub(super) fn max_user_message_turn(items: &[TranscriptItem]) -> Option<u32> {
    items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::UserMessage(msg) => Some(msg.turn),
            _ => None,
        })
        .max()
}

pub(super) fn latest_plan_artifact_from_items(items: &[TranscriptItem]) -> Option<ArtifactItem> {
    items.iter().rev().find_map(|item| match item {
        TranscriptItem::Artifact(artifact) if artifact.artifact_kind == ArtifactKind::Plan => {
            Some((**artifact).clone())
        }
        _ => None,
    })
}

pub(super) fn settle_pending_artifact_reviews(core: &mut ChatCore, target_status: ArtifactStatus) {
    let pending_updates: Vec<(usize, ArtifactItem)> = core
        .publisher
        .items()
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            TranscriptItem::Artifact(artifact)
                if artifact.status == ArtifactStatus::AwaitingReview =>
            {
                let mut updated = (**artifact).clone();

                updated.status = target_status;

                Some((index, updated))
            }
            _ => None,
        })
        .collect();

    for (index, updated) in pending_updates {
        core.publisher
            .replace_item(index, TranscriptItem::Artifact(Box::new(updated)));
    }

    if let Some(latest) = core.publisher.slots().latest_plan_artifact.clone()
        && latest.status == ArtifactStatus::AwaitingReview
    {
        let mut updated = latest;

        updated.status = target_status;

        core.publisher
            .replace_slot(ViewSlotPatch::LatestPlanArtifact(Some(updated)));
    }
}
