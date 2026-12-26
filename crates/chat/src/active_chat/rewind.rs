//! Conversation turn rewind (chat-only and filesystem + chat checkpoint rollback).

use std::collections::{BTreeMap, HashSet};

use nmd_base::id::{ChatId, ExternalChatId};
use nmd_chat_core::{PagePrependRequest, PersistencePlan};
use nmd_protocol::chat::{
    ArtifactStatus, ChatPhase, RewindScope, RewoundPromptDraft, TranscriptItem,
    TurnCheckpointRecord, ViewSlotPatch, derive_last_model_activity_at_ms,
};
use nmd_storage::TranscriptStorageTarget;
use nmd_storage::mcp::McpServerConfig;

use super::background_tasks::latest_plan_artifact_from_items;
use super::external_sync::stamp_external_import_watermark;
use super::{ActiveChat, ChatCore, MAX_HYDRATED_TRANSCRIPT_ITEMS, RewindChatOutcome};
use crate::agent_client::{
    RewindChatOutcome as ClientRewindOutcome, RewindChatRequest, SharedAgentClient,
};
use crate::diff_builder::ensure_items_diffs_precomputed;
use crate::error::ChatError;
use crate::metrics_tracker::MetricsUpdate;
use crate::time::now_ms;
use crate::transcript_reducer::TruncateFromTurnOutcome;

type RewindMutationPayload = (
    ChatId,
    Option<ExternalChatId>,
    PersistencePlan,
    BTreeMap<u32, TurnCheckpointRecord>,
);

impl ActiveChat {
    pub async fn rewind_to_turn(
        &self,
        target_turn: u32,
        scope: RewindScope,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Result<RewindChatOutcome, ChatError> {
        enum RewindPrep {
            Ready {
                client: SharedAgentClient,
                request: RewindChatRequest,
                restored_prompt: RewoundPromptDraft,
            },
            NeedsDbLookup {
                window_first_seq: usize,
                in_window_prompt: Option<RewoundPromptDraft>,
                in_window_turns: HashSet<u32>,
            },
        }

        let prep = {
            let core = self.core.lock();
            validate_rewind_preconditions(&core, scope)?;

            let needs_db_lookup = core.publisher.has_older_items()
                && core
                    .publisher
                    .items()
                    .first()
                    .is_none_or(|first| first.turn() >= target_turn);

            let in_window_prompt = find_user_prompt_for_turn(core.publisher.items(), target_turn);
            let in_window_turns = collect_user_turns_from(core.publisher.items(), target_turn);

            if needs_db_lookup {
                RewindPrep::NeedsDbLookup {
                    window_first_seq: core.publisher.first_seq(),
                    in_window_prompt,
                    in_window_turns,
                }
            } else {
                let restored_prompt = in_window_prompt.ok_or_else(|| {
                    ChatError::not_found(format!("Turn {target_turn} not found in chat"))
                })?;
                let client = core
                    .client
                    .clone()
                    .ok_or_else(|| ChatError::not_ready("Chat client is not running"))?;

                let request = build_rewind_request(
                    &core,
                    &self.cwd,
                    additional_dirs.clone(),
                    mcp_servers.clone(),
                    scope,
                    target_turn,
                    in_window_turns.len(),
                );

                RewindPrep::Ready {
                    client,
                    request,
                    restored_prompt,
                }
            }
        };

        let (client, request, restored_prompt) = match prep {
            RewindPrep::Ready {
                client,
                request,
                restored_prompt,
            } => (client, request, restored_prompt),
            RewindPrep::NeedsDbLookup {
                window_first_seq,
                in_window_prompt,
                mut in_window_turns,
            } => {
                let chat_id_lookup = self.chat_id.clone();

                let (db_prompt, db_turns) = self
                    .db
                    .read(move |db| {
                        let Some(first_seq_for_turn) =
                            db.find_first_seq_for_turn(&chat_id_lookup, target_turn)?
                        else {
                            return Ok((None, HashSet::new()));
                        };

                        if first_seq_for_turn >= window_first_seq {
                            return Ok((None, HashSet::new()));
                        }

                        let span = window_first_seq.saturating_sub(first_seq_for_turn).max(1);

                        let page = db.load_transcript_page(
                            TranscriptStorageTarget::Main(&chat_id_lookup),
                            Some(window_first_seq as i64),
                            span,
                        )?;

                        let prompt = find_user_prompt_for_turn(&page.items, target_turn);
                        let turns = collect_user_turns_from(&page.items, target_turn);

                        Ok((prompt, turns))
                    })
                    .await?;

                let restored_prompt = db_prompt.or(in_window_prompt).ok_or_else(|| {
                    ChatError::not_found(format!("Turn {target_turn} not found in chat"))
                })?;

                in_window_turns.extend(db_turns);
                let turns_to_rollback = in_window_turns.len();

                let core = self.core.lock();
                validate_rewind_preconditions(&core, scope)?;
                let client = core
                    .client
                    .clone()
                    .ok_or_else(|| ChatError::not_ready("Chat client is not running"))?;

                let request = build_rewind_request(
                    &core,
                    &self.cwd,
                    additional_dirs,
                    mcp_servers,
                    scope,
                    target_turn,
                    turns_to_rollback,
                );

                (client, request, restored_prompt)
            }
        };

        let client_outcome = client.rewind_chat(request).await?;

        if scope.includes_conversation() {
            let (chat_id, has_external_file, monitoring_enabled) = {
                let _persistence_lease = self.acquire_persistence_lease().await;

                let (chat_id, new_ext_id, transcript_plan, checkpoints) = loop {
                    let cross_boundary = {
                        let mut core = self.lock_core_mut();

                        match core.publisher.truncate_from_turn(target_turn) {
                            TruncateFromTurnOutcome::Truncated(_) => {
                                break finish_rewind_core_mutation(
                                    &mut core,
                                    &self.chat_id,
                                    target_turn,
                                    &client_outcome,
                                );
                            }
                            TruncateFromTurnOutcome::CrossesWindowStart => {
                                (core.publisher.revision(), core.publisher.epoch())
                            }
                        }
                    };

                    let (expected_revision, expected_epoch) = cross_boundary;
                    let chat_id_lookup = self.chat_id.clone();

                    let (resolved_cut_seq, remaining_tail) = self
                        .db
                        .read(move |db| {
                            let cut_seq =
                                db.find_first_seq_for_turn(&chat_id_lookup, target_turn)?;

                            let remaining_tail = match cut_seq {
                                Some(seq) if seq > 0 => Some(db.load_transcript_page(
                                    TranscriptStorageTarget::Main(&chat_id_lookup),
                                    Some(seq as i64),
                                    MAX_HYDRATED_TRANSCRIPT_ITEMS,
                                )?),
                                _ => None,
                            };

                            Ok((cut_seq, remaining_tail))
                        })
                        .await?;

                    let mut core = self.lock_core_mut();

                    if core.publisher.revision() != expected_revision
                        || core.publisher.epoch() != expected_epoch
                    {
                        continue;
                    }

                    let local_match_abs = core
                        .publisher
                        .items()
                        .iter()
                        .position(|item| item.turn() >= target_turn)
                        .map(|local_idx| core.publisher.local_to_abs_seq(local_idx));

                    let cut_seq = match (resolved_cut_seq, local_match_abs) {
                        (Some(db_seq), Some(local_seq)) => Some(db_seq.min(local_seq)),
                        (Some(db_seq), None) => Some(db_seq),
                        (None, Some(local_seq)) => Some(local_seq),
                        (None, None) => None,
                    };

                    if let Some(abs_seq) = cut_seq {
                        core.publisher.truncate_from_abs(abs_seq);

                        if core.publisher.items().is_empty() && core.publisher.has_older_items() {
                            if let Some(mut page) = remaining_tail {
                                ensure_items_diffs_precomputed(&mut page.items);

                                let req = PagePrependRequest {
                                    stream: core.publisher.stream().clone(),
                                    request_epoch: core.publisher.epoch(),
                                    expected_before_seq: abs_seq,
                                    start_seq: page.cursor_start_index(),
                                    has_more_before: page.has_more_before,
                                    total_items: abs_seq,
                                    items: page.items,
                                };
                                let _ = core.publisher.prepend_persisted_page(req);
                            }

                            if core.publisher.items().is_empty() && core.publisher.has_older_items()
                            {
                                core.publisher
                                    .ensure_min_turn_counter(target_turn.saturating_sub(1));
                            }
                        }
                    }

                    break finish_rewind_core_mutation(
                        &mut core,
                        &self.chat_id,
                        target_turn,
                        &client_outcome,
                    );
                };

                let monitoring_enabled = self.is_external_sync_monitoring_enabled();

                let external_disk_watermark = if monitoring_enabled {
                    self.read_external_disk_watermark().await
                } else {
                    None
                };

                let chat_id_write = chat_id.clone();

                let (failed_transcript_plan, has_external_file) = self
                    .db
                    .write(move |db| {
                        let transcript_failed = db
                            .apply_persistence_plan(
                                TranscriptStorageTarget::Main(&chat_id_write),
                                &transcript_plan,
                            )
                            .is_err();

                        let mut has_external_file = false;

                        if let Ok(Some(mut record)) = db.read().get_chat(&chat_id_write) {
                            if let Some(new_ext) = new_ext_id {
                                record.external_chat_id = new_ext;
                            }

                            let rewind_now = now_ms();
                            record.backend_meta.turn_checkpoints = checkpoints;

                            if monitoring_enabled {
                                has_external_file = stamp_external_import_watermark(
                                    &mut record.backend_meta,
                                    external_disk_watermark,
                                    rewind_now,
                                );
                            }

                            let has_remaining_items = db
                                .read()
                                .load_transcript_page(
                                    TranscriptStorageTarget::Main(&chat_id_write),
                                    None,
                                    1,
                                )
                                .map(|tail| tail.total_items > 0)
                                .unwrap_or(false);

                            record.usage = None;
                            record.plan = Vec::new();
                            record.updated_at_ms = rewind_now;
                            record.last_activity_at_ms = has_remaining_items.then_some(rewind_now);
                            let _ = db.upsert_chat(&record);
                        }

                        Ok((
                            transcript_failed.then_some(transcript_plan),
                            has_external_file,
                        ))
                    })
                    .await
                    .unwrap_or((None, false));

                if let Some(failed_plan) = failed_transcript_plan {
                    self.lock_core_mut()
                        .publisher
                        .restore_failed_persistence_plan(failed_plan);
                }

                (chat_id, has_external_file, monitoring_enabled)
            };

            self.set_allow_local_external_watermark_sync(true);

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

fn validate_rewind_preconditions(core: &ChatCore, scope: RewindScope) -> Result<(), ChatError> {
    if core.closed {
        return Err(ChatError::not_ready("Chat is closed"));
    }
    if core.publisher.slots().phase.is_working() {
        return Err(ChatError::busy("Cannot rewind while a turn is running"));
    }
    if core.client.is_none() {
        return Err(ChatError::not_ready("Chat client is not running"));
    }
    if !core
        .capabilities
        .rewind_capabilities()
        .supports_scope(scope)
    {
        return Err(ChatError::invalid_request(
            "Selected rewind mode is not supported by this provider",
        ));
    }

    Ok(())
}

fn find_user_prompt_for_turn(
    items: &[TranscriptItem],
    target_turn: u32,
) -> Option<RewoundPromptDraft> {
    items.iter().find_map(|item| match item {
        TranscriptItem::UserMessage(msg) if msg.turn == target_turn => Some(RewoundPromptDraft {
            text: msg.text.clone(),
            attachments: msg.attachments.clone(),
            references: msg.references.clone().unwrap_or_default(),
        }),
        _ => None,
    })
}

fn collect_user_turns_from(items: &[TranscriptItem], target_turn: u32) -> HashSet<u32> {
    items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::UserMessage(msg) if msg.turn >= target_turn => Some(msg.turn),
            _ => None,
        })
        .collect()
}

fn build_rewind_request(
    core: &ChatCore,
    cwd: &str,
    additional_dirs: Vec<String>,
    mcp_servers: Vec<McpServerConfig>,
    scope: RewindScope,
    target_turn: u32,
    turns_to_rollback: usize,
) -> RewindChatRequest {
    let target_cp = core.turn_checkpoints.get(&target_turn);

    let previous_assistant_message_id = core
        .turn_checkpoints
        .range(..target_turn)
        .rev()
        .find_map(|(_, cp)| cp.assistant_message_id.clone());

    RewindChatRequest {
        external_chat_id: core.external_chat_id.clone(),
        cwd: cwd.to_string(),
        additional_dirs,
        mcp_servers,
        scope,
        target_turn,
        turns_to_rollback,
        target_user_message_id: target_cp.and_then(|cp| cp.user_message_id.clone()),
        previous_assistant_message_id,
        target_remote_turn_id: target_cp.and_then(|cp| cp.remote_turn_id.clone()),
    }
}

fn finish_rewind_core_mutation(
    core: &mut ChatCore,
    chat_id: &ChatId,
    target_turn: u32,
    client_outcome: &ClientRewindOutcome,
) -> RewindMutationPayload {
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
    } = core;
    subagents.truncate_from_turn(target_turn, publisher);

    for slot in core.background_tasks.values_mut() {
        if slot.task.as_ref().is_some_and(|t| t.turn >= target_turn) {
            slot.task = None;
        }
    }

    core.background_tasks.retain(|_, slot| {
        slot.task.is_some() || slot.start_index.is_some() || slot.settled_index.is_some()
    });

    core.turn_checkpoints.retain(|&turn, _| turn < target_turn);
    core.sync_background_tasks_slot();
    core.turn_plan_updated = false;
    core.publisher.replace_slot(ViewSlotPatch::Plan(Vec::new()));

    let remaining_plan_artifact = latest_plan_artifact_from_items(core.publisher.items());
    core.last_notified_review_artifact = remaining_plan_artifact
        .as_ref()
        .filter(|art| art.request_feedback && art.status == ArtifactStatus::AwaitingReview)
        .map(|art| art.artifact_id.clone());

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

    if core.publisher.total_items() == 0
        && let MetricsUpdate::EmitNow(metrics) = core.metrics_tracker.clear_settled_metrics()
    {
        core.publisher
            .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
    }

    core.publisher
        .replace_slot(ViewSlotPatch::Phase(ChatPhase::Ready));
    core.summary_dirty = true;

    if let Some(new_ext) = client_outcome.new_external_chat_id.clone() {
        core.external_chat_id = new_ext;
    }

    if let Some(options) = client_outcome.config_options.clone()
        && !options.is_empty()
    {
        core.set_config_options(options);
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
        chat_id.clone(),
        client_outcome.new_external_chat_id.clone(),
        transcript_plan,
        core.turn_checkpoints.clone(),
    )
}
