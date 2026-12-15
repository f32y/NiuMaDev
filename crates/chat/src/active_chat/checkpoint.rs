//! Background storage checkpointing, custom title application, and metrics snapshot persistence.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use nmd_base::FieldPatch;
use nmd_base::id::ChatId;
use nmd_platform::blocking::spawn_blocking;
use nmd_protocol::chat::ViewSlotPatch;
use nmd_storage::DbWrite;
use nmd_storage::records::ChatRecordPatch;
use tokio::runtime::Handle as TokioHandle;

use super::{ActiveChat, ChatCore};
use crate::agent_client::normalize_chat_title;
use crate::external_sessions::jsonl::read_file_watermark;
use crate::metrics_tracker::{MetricsUpdate, write_cached_turn_metrics};
use crate::subagent_coordinator::persist_dirty_subagents;
use crate::time::now_ms;
use crate::view_publisher::TranscriptPersistencePlan;

impl ActiveChat {
    /// Applies a user-authored custom title override (`Some`) or clears it (`None`) to restore
    /// the latest harness auto title, syncing the resulting visible title to the live harness.
    /// Returns the resulting effective display title.
    pub fn apply_custom_title(&self, custom_title: Option<&str>) -> String {
        let normalized_custom = custom_title
            .map(normalize_chat_title)
            .filter(|value| !value.is_empty());

        let (effective, rename_target) = {
            let mut core = self.core.lock();

            core.custom_title = normalized_custom;

            let effective = core.effective_title().to_string();

            if core.publisher.slots().title != effective {
                core.publisher
                    .replace_slot(ViewSlotPatch::Title(effective.clone()));

                core.publisher.flush();
            }

            let target = (!core.closed && !effective.is_empty())
                .then(|| {
                    core.client
                        .clone()
                        .map(|client| (client, core.external_chat_id.clone(), effective.clone()))
                })
                .flatten();

            (effective, target)
        };

        if let Some((client, external_chat_id, target_title)) = rename_target
            && let Some(handle) = self
                .tokio_handle
                .lock()
                .clone()
                .or_else(|| TokioHandle::try_current().ok())
        {
            handle.spawn(async move {
                client.rename_session(external_chat_id, target_title).await;
            });
        }

        effective
    }

    pub(super) fn schedule_background_checkpoint(self: &Arc<Self>) {
        let Some(handle) = self.resolve_tokio_handle() else {
            return;
        };

        let active = Arc::clone(self);

        let task = handle.spawn(async move {
            active.checkpoint_to_storage_inner(true, true).await;
        });

        self.tasks.lock().background_checkpoint = Some(task);
    }

    pub async fn checkpoint_to_storage(&self) {
        self.checkpoint_to_storage_inner(false, true).await;
    }

    pub(super) async fn checkpoint_to_storage_inner(
        &self,
        skip_if_closed: bool,
        schedule_followup: bool,
    ) {
        let (chat_id, has_external_file) = {
            let _checkpoint_guard = self.checkpoint_lock.lock().await;

            let (
                chat_id,
                transcript_plan,
                dirty_subagents,
                auto_title,
                usage,
                plan,
                turn_checkpoints,
                last_turn_metrics,
            ) = {
                let mut core = self.core.lock();

                if skip_if_closed && core.closed {
                    return;
                }

                let transcript_plan = core.publisher.take_persistence_plan();
                let dirty_subagents = core.subagents.take_dirty_for_persist();

                (
                    self.chat_id.clone(),
                    transcript_plan,
                    dirty_subagents,
                    core.auto_title.clone(),
                    core.publisher.slots().usage,
                    core.publisher.slots().plan.clone(),
                    core.turn_checkpoints.clone(),
                    core.metrics_tracker.last_settled_metrics().cloned(),
                )
            };

            let checkpoint_now = now_ms();
            let monitoring_enabled = self.is_external_sync_monitoring_enabled();

            let allow_external_sync = monitoring_enabled
                && self
                    .external_sync
                    .allow_local_watermark_sync
                    .load(Ordering::Relaxed);

            if allow_external_sync {
                self.note_local_external_activity();
            }

            let external_disk_watermark = if allow_external_sync {
                let chat_id_read = chat_id.clone();

                let file_path = self
                    .db
                    .read(move |db| {
                        Ok(db
                            .get_chat(&chat_id_read)?
                            .and_then(|record| record.backend_meta.external_import)
                            .and_then(|meta| meta.file_path))
                    })
                    .await
                    .ok()
                    .flatten();

                match file_path {
                    Some(path) => {
                        let path_buf = PathBuf::from(path);

                        spawn_blocking(move || read_file_watermark(&path_buf))
                            .await
                            .unwrap_or(None)
                    }
                    None => None,
                }
            } else {
                None
            };

            let chat_id_write = chat_id.clone();

            let write_result = self
                .db
                .write(move |db| {
                    let transcript_failed =
                        apply_transcript_persistence_plan(db, &chat_id_write, &transcript_plan);

                    let failed_subagents = if dirty_subagents.is_empty() {
                        Vec::new()
                    } else {
                        persist_dirty_subagents(db, &chat_id_write, &dirty_subagents)
                    };

                    let existing_meta = db
                        .read()
                        .get_chat(&chat_id_write)
                        .ok()
                        .flatten()
                        .map(|record| record.backend_meta)
                        .unwrap_or_default();

                    let mut next_meta = existing_meta.clone();

                    next_meta.turn_checkpoints = turn_checkpoints;

                    write_cached_turn_metrics(&mut next_meta, last_turn_metrics.as_ref());

                    let has_external_file = if allow_external_sync
                        && let Some(import_meta) = next_meta.external_import.as_mut()
                    {
                        import_meta.last_local_write_at_ms = Some(checkpoint_now);

                        if import_meta.file_path.is_some() {
                            if let Some(disk) = external_disk_watermark {
                                import_meta.synced_mtime_ms = Some(disk.mtime_ms);
                                import_meta.synced_size_bytes = Some(disk.size_bytes);
                                import_meta.dismissed_mtime_ms = None;
                                import_meta.dismissed_size_bytes = None;
                            }

                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };

                    let backend_meta = (next_meta != existing_meta).then_some(next_meta);

                    let has_activity_changes =
                        !matches!(transcript_plan, TranscriptPersistencePlan::NoChange)
                            || !dirty_subagents.is_empty();

                    let patch = ChatRecordPatch {
                        title: (!auto_title.is_empty()).then_some(auto_title),
                        usage: FieldPatch::from_option(usage),
                        plan: Some(plan),
                        backend_meta,
                        updated_at_ms: has_activity_changes.then_some(checkpoint_now),
                        last_activity_at_ms: if has_activity_changes {
                            FieldPatch::Set(checkpoint_now)
                        } else {
                            FieldPatch::Unchanged
                        },
                        ..ChatRecordPatch::default()
                    };

                    let _ = db.update_chat(&chat_id_write, &patch);

                    Ok((transcript_failed, failed_subagents, has_external_file))
                })
                .await;

            let (transcript_failed, failed_subagents, has_external_file) = match write_result {
                Ok(outcome) => outcome,
                Err(_) => (true, Vec::new(), false),
            };

            if transcript_failed || !failed_subagents.is_empty() {
                let mut core = self.core.lock();

                if transcript_failed {
                    core.publisher.mark_full_replace_needed();
                }

                if !failed_subagents.is_empty() {
                    core.subagents
                        .restore_dirty_after_persist_failure(&failed_subagents);
                }
            }

            (chat_id, has_external_file)
        };

        if schedule_followup && has_external_file {
            self.schedule_external_watermark_followup(chat_id);
        }
    }
}

pub(super) fn apply_transcript_persistence_plan(
    db: &mut DbWrite<'_>,
    chat_id: &ChatId,
    plan: &TranscriptPersistencePlan,
) -> bool {
    match plan {
        TranscriptPersistencePlan::NoChange => false,
        TranscriptPersistencePlan::FullReplace(items) => {
            db.replace_transcript(chat_id, items).is_err()
        }
        TranscriptPersistencePlan::Incremental {
            truncate_from_seq,
            upserts,
        } => db
            .apply_transcript_delta(chat_id, *truncate_from_seq, upserts)
            .is_err(),
    }
}

pub(super) fn apply_metrics_update(
    core: &mut ChatCore,
    update: MetricsUpdate,
    flush_immediately: &mut bool,
) {
    match update {
        MetricsUpdate::None => {}
        MetricsUpdate::EmitNow(metrics) => {
            core.publisher
                .replace_slot(ViewSlotPatch::TurnMetrics(metrics));

            *flush_immediately = true;
        }
    }
}
