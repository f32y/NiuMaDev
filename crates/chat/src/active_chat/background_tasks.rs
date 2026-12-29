//! Background task registry indices, rebinding, artifact upserts, and review settlement.

use std::collections::HashMap;

use nmd_base::id::{BackgroundTaskId, TranscriptItemId};
use nmd_protocol::chat::{
    ArtifactItem, ArtifactStatus, ArtifactType, BACKGROUND_TASK_SETTLED_ID_PREFIX, BackgroundTask,
    BackgroundTaskItem, TranscriptItem, ViewSlotPatch,
};

use crate::active_chat::BackgroundTaskSlot;
use crate::active_chat::domain_events::SessionDomainEvent;
use crate::active_chat::supervisor::SessionSupervisor;
use crate::agent_client::ArtifactUpsertData;

pub(super) fn scan_transcript_indices(
    first_seq: usize,
    items: &[TranscriptItem],
    background_tasks: &mut HashMap<BackgroundTaskId, BackgroundTaskSlot>,
    artifact_indices: &mut HashMap<String, usize>,
) -> Option<ArtifactItem> {
    let mut latest_plan_artifact = None;

    for (local_index, item) in items.iter().enumerate() {
        let abs_seq = first_seq.saturating_add(local_index);

        match item {
            TranscriptItem::BackgroundTask(task) => {
                let slot = background_tasks.entry(task.task_id.clone()).or_default();

                if task.is_settlement_entry() {
                    slot.settled_index = Some(abs_seq);
                } else {
                    slot.start_index = Some(abs_seq);
                }
            }
            TranscriptItem::Artifact(artifact) => {
                artifact_indices.insert(artifact.artifact_id.clone(), abs_seq);
                if artifact.artifact_type == ArtifactType::Plan {
                    latest_plan_artifact = Some((**artifact).clone());
                }
            }
            _ => {}
        }
    }

    latest_plan_artifact
}

impl SessionSupervisor {
    pub(super) fn sync_background_tasks_slot(&mut self) {
        let list: Vec<BackgroundTask> = self
            .subagent
            .background_tasks
            .values()
            .filter_map(|slot| slot.task.clone())
            .collect();
        self.publisher
            .replace_slot(ViewSlotPatch::BackgroundTasks(list));
        self.summary_dirty = true;
    }

    pub(super) fn rebuild_background_task_indices(&mut self) {
        for slot in self.subagent.background_tasks.values_mut() {
            slot.start_index = None;
            slot.settled_index = None;
        }

        self.subagent.artifact_indices.clear();

        scan_transcript_indices(
            self.publisher.first_seq(),
            self.publisher.items(),
            &mut self.subagent.background_tasks,
            &mut self.subagent.artifact_indices,
        );

        self.subagent.background_tasks.retain(|_, slot| {
            slot.task.is_some() || slot.start_index.is_some() || slot.settled_index.is_some()
        });
    }
}

fn rebind_task_transcript_entry(
    sup: &mut SessionSupervisor,
    abs_seq: usize,
    to_task_id: &BackgroundTaskId,
    item_id: TranscriptItemId,
) {
    if let Some(TranscriptItem::BackgroundTask(existing)) = sup.publisher.get_abs(abs_seq).cloned()
    {
        let mut rebound = *existing;
        rebound.id = item_id;
        rebound.task_id = to_task_id.clone();
        sup.publisher
            .replace_item(abs_seq, TranscriptItem::BackgroundTask(Box::new(rebound)));
    }
}

pub(super) fn rebind_background_task(
    sup: &mut SessionSupervisor,
    from_task_id: &BackgroundTaskId,
    to_task_id: &BackgroundTaskId,
) {
    if from_task_id == to_task_id {
        return;
    }

    if let Some(mut slot) = sup.subagent.background_tasks.remove(from_task_id) {
        let mut rebind_start = None;
        let mut rebind_settled = None;

        {
            let target = sup
                .subagent
                .background_tasks
                .entry(to_task_id.clone())
                .or_default();

            if target.task.is_none()
                && let Some(mut task) = slot.task.take()
            {
                task.task_id = to_task_id.clone();
                target.task = Some(task);
            }

            if target.start_index.is_none()
                && let Some(index) = slot.start_index
            {
                target.start_index = Some(index);
                rebind_start = Some(index);
            }

            if target.settled_index.is_none()
                && let Some(index) = slot.settled_index
            {
                target.settled_index = Some(index);
                rebind_settled = Some(index);
            }
        }

        if let Some(index) = rebind_start {
            rebind_task_transcript_entry(
                sup,
                index,
                to_task_id,
                TranscriptItemId::from(format!("bgtask-{}", to_task_id.as_str())),
            );
        }

        if let Some(index) = rebind_settled {
            rebind_task_transcript_entry(
                sup,
                index,
                to_task_id,
                TranscriptItemId::from(format!(
                    "{BACKGROUND_TASK_SETTLED_ID_PREFIX}{}",
                    to_task_id.as_str()
                )),
            );
        }
    }

    sup.sync_background_tasks_slot();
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
        task_type: task.task_type,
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

pub(super) fn upsert_background_task(sup: &mut SessionSupervisor, task: BackgroundTask, now: u64) {
    let task_id = task.task_id.clone();
    let start_id = TranscriptItemId::from(format!("bgtask-{}", task_id.as_str()));

    let (task, start_index_opt, settled_index_opt) = {
        let slot = sup
            .subagent
            .background_tasks
            .entry(task_id.clone())
            .or_default();

        let mut merged = match slot.task.take() {
            Some(prev) => task.merge_with_previous(prev),
            None => task,
        };

        if merged.started_at_ms == 0 {
            merged.started_at_ms = now;
        }

        slot.task = Some(merged.clone());

        (merged, slot.start_index, slot.settled_index)
    };

    let is_settled = !task.status.is_active();
    let current_turn = task.turn.max(sup.publisher.turn_counter());

    if let Some(start_seq) = start_index_opt {
        let (orig_turn, orig_created) = match sup.publisher.get_abs(start_seq) {
            Some(TranscriptItem::BackgroundTask(existing)) => {
                (existing.turn, existing.created_at_ms)
            }
            _ => (current_turn, now),
        };

        let start_item = build_background_task_item(&task, start_id, orig_turn, orig_created);
        sup.publisher.replace_item(
            start_seq,
            TranscriptItem::BackgroundTask(Box::new(start_item)),
        );

        if is_settled {
            let has_intervening_items = start_seq.saturating_add(1) < sup.publisher.end_seq();

            if settled_index_opt.is_some() || has_intervening_items {
                let settled_id = TranscriptItemId::from(format!(
                    "{BACKGROUND_TASK_SETTLED_ID_PREFIX}{}",
                    task_id.as_str()
                ));
                let settled_item = build_background_task_item(&task, settled_id, current_turn, now);

                if let Some(settled_seq) = settled_index_opt {
                    sup.publisher.replace_item(
                        settled_seq,
                        TranscriptItem::BackgroundTask(Box::new(settled_item)),
                    );
                } else {
                    let settled_seq = sup
                        .publisher
                        .push_item(TranscriptItem::BackgroundTask(Box::new(settled_item)));
                    if let Some(slot) = sup.subagent.background_tasks.get_mut(&task_id) {
                        slot.settled_index = Some(settled_seq);
                    }
                }
            }
        }
    } else {
        let item = build_background_task_item(&task, start_id, current_turn, now);
        let index = sup
            .publisher
            .push_item(TranscriptItem::BackgroundTask(Box::new(item)));

        if let Some(slot) = sup.subagent.background_tasks.get_mut(&task_id) {
            slot.start_index = Some(index);
        }
    }

    sup.sync_background_tasks_slot();
}

pub(super) fn upsert_artifact(sup: &mut SessionSupervisor, data: ArtifactUpsertData, now: u64) {
    let artifact_id = data.artifact_id.clone();

    let item = ArtifactItem {
        id: TranscriptItemId::from(format!("artifact-{artifact_id}")),
        turn: sup.publisher.turn_counter(),
        artifact_id: artifact_id.clone(),
        artifact_type: data.artifact_type,
        title: data.title,
        summary: data.summary,
        path: data.path,
        request_feedback: data.request_feedback,
        status: data.status,
        created_at_ms: now,
    };

    if let Some(&index) = sup.subagent.artifact_indices.get(&artifact_id) {
        sup.publisher
            .replace_item(index, TranscriptItem::Artifact(Box::new(item.clone())));
    } else {
        let index = sup
            .publisher
            .push_item(TranscriptItem::Artifact(Box::new(item.clone())));
        sup.subagent.artifact_indices.insert(artifact_id, index);
    }

    if item.artifact_type == ArtifactType::Plan {
        if item.request_feedback && item.status == ArtifactStatus::AwaitingReview {
            if sup.checkpoint.last_notified_review_artifact.as_deref()
                != Some(item.artifact_id.as_str())
            {
                sup.checkpoint.last_notified_review_artifact = Some(item.artifact_id.clone());
                sup.push_domain_event(SessionDomainEvent::ArtifactReviewRequested {
                    artifact_id: item.artifact_id.clone(),
                    title: item.title.clone(),
                });
            }
        } else {
            sup.checkpoint.last_notified_review_artifact = None;
        }

        sup.publisher
            .replace_slot(ViewSlotPatch::LatestPlanArtifact(Some(item)));
        sup.summary_dirty = true;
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
        TranscriptItem::Artifact(artifact) if artifact.artifact_type == ArtifactType::Plan => {
            Some((**artifact).clone())
        }
        _ => None,
    })
}

pub(super) fn settle_pending_artifact_reviews(
    sup: &mut SessionSupervisor,
    target_status: ArtifactStatus,
) {
    let first_seq = sup.publisher.first_seq();

    let pending_updates: Vec<(usize, ArtifactItem)> = sup
        .publisher
        .items()
        .iter()
        .enumerate()
        .filter_map(|(local_index, item)| match item {
            TranscriptItem::Artifact(artifact)
                if artifact.status == ArtifactStatus::AwaitingReview =>
            {
                let mut updated = (**artifact).clone();
                updated.status = target_status;
                Some((first_seq.saturating_add(local_index), updated))
            }
            _ => None,
        })
        .collect();

    for (abs_seq, updated) in pending_updates {
        sup.publisher
            .replace_item(abs_seq, TranscriptItem::Artifact(Box::new(updated)));
    }

    if let Some(latest) = sup.publisher.slots().latest_plan_artifact.clone()
        && latest.status == ArtifactStatus::AwaitingReview
    {
        let mut updated = latest;
        updated.status = target_status;

        if target_status != ArtifactStatus::AwaitingReview {
            sup.checkpoint.last_notified_review_artifact = None;
        }

        sup.publisher
            .replace_slot(ViewSlotPatch::LatestPlanArtifact(Some(updated)));
        sup.summary_dirty = true;
    }
}
