//! Conversation turn rewind (chat-only and filesystem + chat checkpoint rollback).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use nmd_platform::blocking::spawn_blocking;
use nmd_protocol::chat::{
    BackgroundTask, ChatPhase, RewindScope, RewoundPromptDraft, TranscriptItem, ViewSlotPatch,
    derive_last_model_activity_at_ms,
};
use nmd_storage::mcp::McpServerConfig;

use super::background_tasks::latest_plan_artifact_from_items;
use super::checkpoint::apply_transcript_persistence_plan;
use super::config::{apply_client_full_access_overlay, config_options_have_native_full_access};
use super::{ActiveChat, ChatCore, RewindChatOutcome};
use crate::agent_client::RewindChatRequest;
use crate::error::ChatError;
use crate::external_sessions::jsonl::read_file_watermark;
use crate::metrics_tracker::MetricsUpdate;
use crate::time::now_ms;

impl ActiveChat {
    pub async fn rewind_to_turn(
        &self,
        target_turn: u32,
        scope: RewindScope,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<RewindChatOutcome, ChatError> {
        let (client, request, restored_prompt) = {
            let core = self.core.lock();

            if core.closed {
                return Err(ChatError::not_ready("Chat is closed"));
            }

            if core.publisher.slots().phase.is_working() {
                return Err(ChatError::busy("Cannot rewind while a turn is running"));
            }

            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is not running"));
            };

            let rewind_caps = core.capabilities.rewind_capabilities();

            if !rewind_caps.supports_scope(scope) {
                return Err(ChatError::invalid_request(
                    "Selected rewind mode is not supported by this provider",
                ));
            }

            let user_msg = core
                .publisher
                .items()
                .iter()
                .find_map(|item| match item {
                    TranscriptItem::UserMessage(msg) if msg.turn == target_turn => Some(msg),
                    _ => None,
                })
                .ok_or_else(|| {
                    ChatError::not_found(format!("Turn {target_turn} not found in chat"))
                })?;

            let restored_prompt = RewoundPromptDraft {
                text: user_msg.text.clone(),
                attachments: user_msg.attachments.clone(),
                references: user_msg.references.clone().unwrap_or_default(),
            };

            let turns_to_rollback = core
                .publisher
                .items()
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::UserMessage(msg) if msg.turn >= target_turn => Some(msg.turn),
                    _ => None,
                })
                .collect::<HashSet<_>>()
                .len();

            let target_cp = core.turn_checkpoints.get(&target_turn);

            let previous_assistant_message_id = core
                .turn_checkpoints
                .range(..target_turn)
                .rev()
                .find_map(|(_, cp)| cp.assistant_message_id.clone());

            let req = RewindChatRequest {
                external_chat_id: core.external_chat_id.clone(),
                cwd: self.cwd.clone(),
                additional_dirs,
                mcp_servers,
                scope,
                target_turn,
                turns_to_rollback,
                target_user_message_id: target_cp.and_then(|cp| cp.user_message_id.clone()),
                previous_assistant_message_id,
                target_remote_turn_id: target_cp.and_then(|cp| cp.remote_turn_id.clone()),
            };

            (client, req, restored_prompt)
        };

        let client_outcome = client.rewind_chat(request).await?;

        if scope.includes_conversation() {
            let (chat_id, has_external_file, monitoring_enabled) = {
                let _checkpoint_guard = self.checkpoint_lock.lock().await;

                let (chat_id, new_ext_id, transcript_plan, checkpoints) = {
                    let mut core = self.core.lock();

                    core.publisher.truncate_from_turn(target_turn);
                    core.rebuild_answered_async_questions();
                    core.rebuild_background_task_indices();

                    if core.prune_orphaned_async_questions() {
                        core.sync_pending_slots();
                    }

                    core.active_turn_started_at_ms = None;

                    let ChatCore {
                        publisher,
                        subagents,
                        ..
                    } = &mut *core;

                    subagents.truncate_from_turn(target_turn, publisher);

                    for slot in core.background_tasks.values_mut() {
                        if slot.task.as_ref().is_some_and(|t| t.turn >= target_turn) {
                            slot.task = None;
                        }
                    }

                    core.background_tasks.retain(|_, slot| {
                        slot.task.is_some()
                            || slot.start_index.is_some()
                            || slot.settled_index.is_some()
                    });

                    core.turn_checkpoints.retain(|&turn, _| turn < target_turn);

                    let bg_tasks: Vec<BackgroundTask> = core
                        .background_tasks
                        .values()
                        .filter_map(|slot| slot.task.clone())
                        .collect();

                    core.publisher
                        .replace_slot(ViewSlotPatch::BackgroundTasks(bg_tasks));

                    core.turn_plan_updated = false;

                    core.publisher.replace_slot(ViewSlotPatch::Plan(Vec::new()));

                    let remaining_plan_artifact =
                        latest_plan_artifact_from_items(core.publisher.items());

                    core.publisher
                        .replace_slot(ViewSlotPatch::LatestPlanArtifact(remaining_plan_artifact));

                    core.publisher.replace_slot(ViewSlotPatch::Usage(None));

                    core.publisher
                        .replace_slot(ViewSlotPatch::ContextComposition(None));

                    core.publisher
                        .replace_slot(ViewSlotPatch::SessionStats(None));

                    core.publisher.replace_slot(ViewSlotPatch::LastError(None));

                    core.publisher
                        .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));

                    let derived_activity = derive_last_model_activity_at_ms(core.publisher.items());

                    core.publisher
                        .replace_slot(ViewSlotPatch::LastModelActivityAtMs(derived_activity));

                    if core.publisher.items().is_empty()
                        && let MetricsUpdate::EmitNow(metrics) =
                            core.metrics_tracker.clear_settled_metrics()
                    {
                        core.publisher
                            .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
                    }

                    core.publisher
                        .replace_slot(ViewSlotPatch::Phase(ChatPhase::Ready));

                    if let Some(new_ext) = client_outcome.new_external_chat_id.clone() {
                        core.external_chat_id = new_ext;
                    }

                    if let Some(mut options) = client_outcome.config_options.clone()
                        && !options.is_empty()
                    {
                        core.driver_has_native_full_access =
                            config_options_have_native_full_access(&options);

                        apply_client_full_access_overlay(
                            &mut options,
                            &mut core.full_access_active,
                        );

                        core.publisher
                            .replace_slot(ViewSlotPatch::ConfigOptions(options));
                    }

                    if let Some(commands) = client_outcome.commands.clone()
                        && !commands.is_empty()
                    {
                        core.publisher
                            .replace_slot(ViewSlotPatch::Commands(commands));
                    }

                    core.flush_scheduled = false;

                    core.publisher.flush();

                    let transcript_plan = core.publisher.take_persistence_plan();

                    (
                        self.chat_id.clone(),
                        client_outcome.new_external_chat_id.clone(),
                        transcript_plan,
                        core.turn_checkpoints.clone(),
                    )
                };

                let monitoring_enabled = self.is_external_sync_monitoring_enabled();

                let external_disk_watermark = if monitoring_enabled {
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

                let (transcript_failed, has_external_file) = self
                    .db
                    .write(move |db| {
                        let transcript_failed =
                            apply_transcript_persistence_plan(db, &chat_id_write, &transcript_plan);

                        let mut has_external_file = false;

                        if let Ok(Some(mut record)) = db.read().get_chat(&chat_id_write) {
                            if let Some(new_ext) = new_ext_id {
                                record.external_chat_id = new_ext;
                            }

                            let rewind_now = now_ms();

                            record.backend_meta.turn_checkpoints = checkpoints;

                            if monitoring_enabled
                                && let Some(import_meta) =
                                    record.backend_meta.external_import.as_mut()
                            {
                                import_meta.last_local_write_at_ms = Some(rewind_now);

                                if import_meta.file_path.is_some() {
                                    if let Some(disk) = external_disk_watermark {
                                        import_meta.synced_mtime_ms = Some(disk.mtime_ms);
                                        import_meta.synced_size_bytes = Some(disk.size_bytes);
                                        import_meta.dismissed_mtime_ms = None;
                                        import_meta.dismissed_size_bytes = None;
                                    }

                                    has_external_file = true;
                                }
                            }

                            let has_remaining_items = db
                                .read()
                                .get_transcript_tail(&chat_id_write, 1)
                                .map(|tail| tail.total_items > 0)
                                .unwrap_or(false);

                            record.usage = None;
                            record.plan = Vec::new();
                            record.updated_at_ms = rewind_now;
                            record.last_activity_at_ms = has_remaining_items.then_some(rewind_now);

                            let _ = db.upsert_chat(&record);
                        }

                        Ok((transcript_failed, has_external_file))
                    })
                    .await
                    .unwrap_or((true, false));

                if transcript_failed {
                    self.core.lock().publisher.mark_full_replace_needed();
                }

                (chat_id, has_external_file, monitoring_enabled)
            };

            self.external_sync
                .allow_local_watermark_sync
                .store(true, Ordering::Relaxed);

            if monitoring_enabled {
                self.note_local_external_activity();

                if has_external_file {
                    self.schedule_external_watermark_followup(chat_id);
                }
            }
        }

        Ok(RewindChatOutcome {
            scope,
            target_turn,
            restored_prompt: scope.includes_conversation().then_some(restored_prompt),
            files_changed: client_outcome.files_changed,
            insertions: client_outcome.insertions,
            deletions: client_outcome.deletions,
        })
    }
}
