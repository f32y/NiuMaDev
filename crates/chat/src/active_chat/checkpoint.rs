//! Non-blocking SQLite checkpoint scheduling, custom title application, memory estimation, and
//! metrics slot updates inside `SessionSupervisor`.

use std::collections::BTreeMap;
use std::mem::size_of;

use nmd_base::FieldUpdate;
use nmd_base::id::ChatId;
use nmd_chat_core::PersistencePlan;
use nmd_protocol::chat::{
    BackgroundTask, ChatTurnMetrics, ContextUsage, PlanStep, TranscriptItem, TurnCheckpointRecord,
    ViewSlotDelta,
};
use nmd_storage::records::ChatRecordUpdate;
use nmd_storage::{DbWrite, TranscriptStorageTarget};
use tokio::sync::oneshot;

use crate::active_chat::ChatHandle;
use crate::active_chat::external_sync::{
    read_external_disk_watermark, stamp_external_import_watermark,
};
use crate::active_chat::supervisor::{
    BgCheckpointRequest, CheckpointWriteOutcome, ExplicitCheckpointRequest, InFlightCheckpoint,
    SessionSupervisor,
};
use crate::external_sessions::jsonl::FileWatermark;
use crate::metrics_tracker::{MetricsUpdate, write_cached_turn_metrics};
use crate::subagent_coordinator::{
    DirtySubagentPersist, FailedSubagentPersist, persist_dirty_subagents,
};
use crate::time::now_ms;

impl SessionSupervisor {
    pub(super) fn handle_apply_custom_title(&mut self, custom_title: Option<String>) -> String {
        self.config.custom_title = custom_title;
        let effective = self.effective_title().to_string();

        if self.publisher.slots().title != effective {
            self.publisher
                .replace_slot(ViewSlotDelta::Title(effective.clone()));
            self.summary_dirty = true;
            self.publisher.flush();
        }

        self.commit_state_change(true);

        if !self.conn.closed
            && !effective.is_empty()
            && let Some(client) = self.conn.client.clone()
        {
            let external_chat_id = self.conn.external_chat_id.clone();
            let target_title = effective.clone();

            tokio::spawn(async move {
                client.rename_session(external_chat_id, target_title).await;
            });
        }

        effective
    }

    pub(super) fn queue_background_checkpoint(
        &mut self,
        skip_if_closed: bool,
        schedule_followup: bool,
    ) {
        self.checkpoint.pending_bg_checkpoint = Some(match self.checkpoint.pending_bg_checkpoint {
            Some(prev) => BgCheckpointRequest {
                skip_if_closed: prev.skip_if_closed && skip_if_closed,
                schedule_followup: prev.schedule_followup || schedule_followup,
            },
            None => BgCheckpointRequest {
                skip_if_closed,
                schedule_followup,
            },
        });

        self.maybe_start_next_checkpoint();
    }

    pub(super) fn request_explicit_checkpoint(
        &mut self,
        skip_if_closed: bool,
        schedule_followup: bool,
        reply: oneshot::Sender<()>,
    ) {
        match self.checkpoint.pending_explicit_checkpoint.as_mut() {
            Some(existing) => {
                existing.skip_if_closed &= skip_if_closed;
                existing.schedule_followup |= schedule_followup;
                existing.waiters.push(reply);
            }
            None => {
                self.checkpoint.pending_explicit_checkpoint = Some(ExplicitCheckpointRequest {
                    skip_if_closed,
                    schedule_followup,
                    waiters: vec![reply],
                });
            }
        }

        self.maybe_start_next_checkpoint();
    }

    pub(super) fn maybe_start_next_checkpoint(&mut self) {
        if self.checkpoint.rewinding {
            return;
        }

        let has_async_watermark = self
            .checkpoint
            .in_flight_checkpoints
            .iter()
            .any(|ckpt| ckpt.async_watermark);

        if has_async_watermark {
            return;
        }

        let allow_external_sync = self.should_sync_external_watermark();

        if allow_external_sync && !self.checkpoint.in_flight_checkpoints.is_empty() {
            return;
        }

        let explicit = self.checkpoint.pending_explicit_checkpoint.take();
        let bg = self.checkpoint.pending_bg_checkpoint.take();

        let (skip_if_closed, schedule_followup, waiters) = match (explicit, bg) {
            (Some(exp), Some(bg)) => (
                exp.skip_if_closed && bg.skip_if_closed,
                exp.schedule_followup || bg.schedule_followup,
                exp.waiters,
            ),
            (Some(exp), None) => (exp.skip_if_closed, exp.schedule_followup, exp.waiters),
            (None, Some(bg)) => (bg.skip_if_closed, bg.schedule_followup, Vec::new()),
            (None, None) => return,
        };

        if skip_if_closed && self.conn.closed {
            for waiter in waiters {
                let _ = waiter.send(());
            }

            return;
        }

        let chat_id = self.chat_id.clone();
        let transcript_plan = self.publisher.take_persistence_plan();
        let dirty_subagents = self.subagent.subagents.take_dirty_for_persist();
        let auto_title = self.config.auto_title.clone();
        let usage = self.publisher.slots().usage;
        let plan = self.publisher.slots().plan.clone();
        let turn_checkpoints = self.checkpoint.turn_checkpoints.clone();
        let last_turn_metrics = self.turn.metrics_tracker.last_settled_metrics().cloned();

        if !allow_external_sync {
            let (tx, rx) = oneshot::channel();
            let checkpoint_now = now_ms();

            self.db.write_detached(move |db| {
                let outcome = apply_checkpoint_write(
                    db,
                    &chat_id,
                    transcript_plan,
                    dirty_subagents,
                    auto_title,
                    usage,
                    plan,
                    turn_checkpoints,
                    last_turn_metrics.as_ref(),
                    false,
                    None,
                    checkpoint_now,
                );
                let _ = tx.send(outcome);

                Ok(())
            });

            self.checkpoint
                .in_flight_checkpoints
                .push_back(InFlightCheckpoint {
                    future: Box::pin(async move {
                        let (failed_transcript_plan, failed_subagents, has_external_file) =
                            rx.await.unwrap_or((None, Vec::new(), false));

                        CheckpointWriteOutcome {
                            failed_transcript_plan,
                            failed_subagents,
                            has_external_file,
                            schedule_followup,
                        }
                    }),
                    waiters,
                    async_watermark: false,
                });

            return;
        }

        self.note_local_external_activity();
        let db = self.db.clone();

        self.checkpoint
            .in_flight_checkpoints
            .push_back(InFlightCheckpoint {
                future: Box::pin(async move {
                    let checkpoint_now = now_ms();
                    let external_disk_watermark = read_external_disk_watermark(&db, &chat_id).await;
                    let chat_id_write = chat_id.clone();

                    let (failed_transcript_plan, failed_subagents, has_external_file) = db
                        .write(move |db| {
                            Ok(apply_checkpoint_write(
                                db,
                                &chat_id_write,
                                transcript_plan,
                                dirty_subagents,
                                auto_title,
                                usage,
                                plan,
                                turn_checkpoints,
                                last_turn_metrics.as_ref(),
                                true,
                                external_disk_watermark,
                                checkpoint_now,
                            ))
                        })
                        .await
                        .unwrap_or((None, Vec::new(), false));

                    CheckpointWriteOutcome {
                        failed_transcript_plan,
                        failed_subagents,
                        has_external_file,
                        schedule_followup,
                    }
                }),
                waiters,
                async_watermark: true,
            });
    }

    pub(super) fn handle_checkpoint_finished(&mut self, outcome: CheckpointWriteOutcome) {
        let waiters = self
            .checkpoint
            .in_flight_checkpoints
            .pop_front()
            .map(|ckpt| ckpt.waiters)
            .unwrap_or_default();

        if let Some(failed_plan) = outcome.failed_transcript_plan {
            self.publisher.restore_failed_persistence_plan(failed_plan);
        }

        if !outcome.failed_subagents.is_empty() {
            self.subagent
                .subagents
                .restore_dirty_after_persist_failure(outcome.failed_subagents);
        }

        if outcome.schedule_followup
            && outcome.has_external_file
            && self.should_sync_external_watermark()
        {
            self.schedule_external_watermark();
        }

        self.publisher.release_idle_broadcast();
        self.sync_status(true);

        for waiter in waiters {
            let _ = waiter.send(());
        }

        if self.checkpoint.in_flight_checkpoints.is_empty()
            && let Some(rewind) = self.checkpoint.pending_rewind.take()
        {
            self.begin_rewind(rewind);
        } else {
            self.maybe_start_next_checkpoint();
        }
    }

    pub(super) fn estimate_memory_bytes(&self) -> usize {
        let opt_cap = |value: &Option<String>| value.as_ref().map_or(0, String::capacity);

        let items_bytes: usize = self
            .publisher
            .items()
            .iter()
            .map(TranscriptItem::estimated_bytes)
            .sum();

        let bg_tasks_bytes: usize = self
            .subagent
            .background_tasks
            .values()
            .filter_map(|slot| slot.task.as_ref())
            .map(|task| {
                size_of::<BackgroundTask>()
                    + task.group_id.capacity()
                    + task.label.capacity()
                    + opt_cap(&task.command)
                    + opt_cap(&task.cwd)
                    + opt_cap(&task.progress)
                    + opt_cap(&task.summary)
                    + opt_cap(&task.error)
                    + opt_cap(&task.output_preview)
                    + opt_cap(&task.output_file)
            })
            .sum();

        let slots_plan_bytes: usize = self
            .publisher
            .slots()
            .plan
            .iter()
            .map(|step| size_of::<PlanStep>() + step.content.capacity())
            .sum();

        let strings = self.cwd.capacity()
            + self.config.auto_title.capacity()
            + opt_cap(&self.config.custom_title)
            + opt_cap(&self.turn.pending_handoff_text)
            + opt_cap(&self.turn.handoff_in_flight);

        size_of::<ChatHandle>()
            + size_of::<SessionSupervisor>()
            + items_bytes
            + self.publisher.delta_log_bytes()
            + bg_tasks_bytes
            + slots_plan_bytes
            + strings
    }
}

pub(super) fn apply_metrics_update(
    sup: &mut SessionSupervisor,
    update: MetricsUpdate,
    flush_immediately: &mut bool,
) {
    if let MetricsUpdate::EmitNow(metrics) = update {
        sup.publisher
            .replace_slot(ViewSlotDelta::TurnMetrics(metrics));
        *flush_immediately = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_checkpoint_write(
    db: &mut DbWrite<'_>,
    chat_id: &ChatId,
    transcript_plan: PersistencePlan,
    dirty_subagents: Vec<DirtySubagentPersist>,
    auto_title: String,
    usage: Option<ContextUsage>,
    plan: Vec<PlanStep>,
    turn_checkpoints: BTreeMap<u32, TurnCheckpointRecord>,
    last_turn_metrics: Option<&ChatTurnMetrics>,
    allow_external_sync: bool,
    external_disk_watermark: Option<FileWatermark>,
    checkpoint_now: u64,
) -> (Option<PersistencePlan>, Vec<FailedSubagentPersist>, bool) {
    let has_activity_changes = !transcript_plan.is_no_change() || !dirty_subagents.is_empty();

    let transcript_failed = db
        .apply_persistence_plan(TranscriptStorageTarget::Main(chat_id), &transcript_plan)
        .is_err();

    let failed_subagents = if dirty_subagents.is_empty() {
        Vec::new()
    } else {
        persist_dirty_subagents(db, chat_id, dirty_subagents)
    };

    let existing_meta = db
        .read()
        .get_chat(chat_id)
        .ok()
        .flatten()
        .map(|record| record.backend_meta)
        .unwrap_or_default();
    let mut next_meta = existing_meta.clone();
    next_meta.turn_checkpoints = turn_checkpoints;
    write_cached_turn_metrics(&mut next_meta, last_turn_metrics);

    let has_external_file = allow_external_sync
        && stamp_external_import_watermark(&mut next_meta, external_disk_watermark, checkpoint_now);

    let patch = ChatRecordUpdate {
        title: (!auto_title.is_empty()).then_some(auto_title),
        usage: FieldUpdate::from_option(usage),
        plan: Some(plan),
        backend_meta: (next_meta != existing_meta).then_some(next_meta),
        updated_at_ms: has_activity_changes.then_some(checkpoint_now),
        last_activity_at_ms: if has_activity_changes {
            FieldUpdate::Set(checkpoint_now)
        } else {
            FieldUpdate::Unchanged
        },
        ..ChatRecordUpdate::default()
    };
    let _ = db.update_chat(chat_id, &patch);

    (
        transcript_failed.then_some(transcript_plan),
        failed_subagents,
        has_external_file,
    )
}
