//! Non-blocking conversation turn rewind (chat-only and filesystem + chat checkpoint rollback)
//! coordinated by `SessionSupervisor` via `checkpoint.rewinding`.

use std::collections::{BTreeMap, HashSet};

use nmd_base::id::{ChatId, ExternalChatId};
use nmd_chat_core::{PagePrependRequest, PersistencePlan};
use nmd_protocol::chat::{
    ArtifactStatus, ChatPhase, RewindScope, RewoundPromptDraft, TranscriptItem,
    TurnCheckpointRecord, ViewSlotPatch, derive_last_model_activity_at_ms,
};
use nmd_storage::TranscriptStorageTarget;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::records::TranscriptPage;
use tokio::sync::oneshot;

use crate::active_chat::background_tasks::latest_plan_artifact_from_items;
use crate::active_chat::external_sync::{
    read_external_disk_watermark, stamp_external_import_watermark,
};
use crate::active_chat::supervisor::{InternalEvent, PendingRewindCmd, SessionSupervisor};
use crate::active_chat::{MAX_HYDRATED_TRANSCRIPT_ITEMS, RewindChatOutcome};
use crate::agent_client::{RewindChatOutcome as ClientRewindOutcome, RewindChatRequest};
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

pub(super) struct RewindLookupOutcome {
    pub(super) target_turn: u32,
    pub(super) scope: RewindScope,
    pub(super) additional_dirs: Vec<String>,
    pub(super) mcp_servers: Vec<McpServerConfig>,
    pub(super) in_window_prompt: Option<RewoundPromptDraft>,
    pub(super) in_window_turns: HashSet<u32>,
    pub(super) db_result: Result<(Option<RewoundPromptDraft>, HashSet<u32>), ChatError>,
    pub(super) reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
}

pub(super) struct RewindRpcOutcome {
    pub(super) target_turn: u32,
    pub(super) scope: RewindScope,
    pub(super) restored_prompt: RewoundPromptDraft,
    pub(super) result: Result<ClientRewindOutcome, ChatError>,
    pub(super) reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
}

pub(super) struct RewindBoundaryOutcome {
    pub(super) target_turn: u32,
    pub(super) scope: RewindScope,
    pub(super) restored_prompt: RewoundPromptDraft,
    pub(super) client_outcome: ClientRewindOutcome,
    pub(super) expected_revision: u64,
    pub(super) expected_epoch: u64,
    pub(super) db_result: Result<(Option<usize>, Option<TranscriptPage>), ChatError>,
    pub(super) reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
}

pub(super) struct RewindPersistOutcome {
    pub(super) failed_transcript_plan: Option<PersistencePlan>,
    pub(super) has_external_file: bool,
    pub(super) monitoring_enabled: bool,
    pub(super) outcome: RewindChatOutcome,
    pub(super) reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
}

impl SessionSupervisor {
    pub(super) fn handle_rewind_to_turn(&mut self, cmd: PendingRewindCmd) {
        if self.checkpoint.rewinding || self.checkpoint.pending_rewind.is_some() {
            let _ = cmd.reply.send(Err(ChatError::busy(
                "Another rewind is already in progress",
            )));
            return;
        }

        if let Err(err) = validate_rewind_preconditions(self, cmd.scope) {
            let _ = cmd.reply.send(Err(err));
            return;
        }

        if !self.checkpoint.in_flight_checkpoints.is_empty() {
            self.checkpoint.pending_rewind = Some(cmd);
            return;
        }

        self.begin_rewind(cmd);
    }

    pub(super) fn begin_rewind(&mut self, cmd: PendingRewindCmd) {
        let PendingRewindCmd {
            target_turn,
            scope,
            additional_dirs,
            mcp_servers,
            reply,
        } = cmd;

        if let Err(err) = validate_rewind_preconditions(self, scope) {
            let _ = reply.send(Err(err));
            self.maybe_start_next_checkpoint();
            return;
        }

        self.checkpoint.rewinding = true;

        let needs_db_lookup = self.publisher.has_older_items()
            && self
                .publisher
                .items()
                .first()
                .is_none_or(|first| first.turn() >= target_turn);

        let in_window_prompt = find_user_prompt_for_turn(self.publisher.items(), target_turn);
        let in_window_turns = collect_user_turns_from(self.publisher.items(), target_turn);

        if needs_db_lookup {
            let window_first_seq = self.publisher.first_seq();
            let db = self.db.clone();
            let chat_id_lookup = self.chat_id.clone();
            let internal_tx = self.internal_tx.clone();

            tokio::spawn(async move {
                let db_result = db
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
                    .await
                    .map_err(ChatError::from);

                let _ = internal_tx.send(InternalEvent::RewindLookupFinished(Box::new(
                    RewindLookupOutcome {
                        target_turn,
                        scope,
                        additional_dirs,
                        mcp_servers,
                        in_window_prompt,
                        in_window_turns,
                        db_result,
                        reply,
                    },
                )));
            });

            return;
        }

        let Some(restored_prompt) = in_window_prompt else {
            self.finish_rewind_cleanup();
            let _ = reply.send(Err(ChatError::not_found(format!(
                "Turn {target_turn} not found in chat"
            ))));
            return;
        };

        self.spawn_rewind_rpc(
            target_turn,
            scope,
            additional_dirs,
            mcp_servers,
            in_window_turns.len(),
            restored_prompt,
            reply,
        );
    }

    pub(super) fn handle_rewind_lookup_finished(&mut self, outcome: RewindLookupOutcome) {
        let RewindLookupOutcome {
            target_turn,
            scope,
            additional_dirs,
            mcp_servers,
            in_window_prompt,
            mut in_window_turns,
            db_result,
            reply,
        } = outcome;

        let (db_prompt, db_turns) = match db_result {
            Ok(pair) => pair,
            Err(err) => {
                self.finish_rewind_cleanup();
                let _ = reply.send(Err(err));
                return;
            }
        };

        let Some(restored_prompt) = db_prompt.or(in_window_prompt) else {
            self.finish_rewind_cleanup();
            let _ = reply.send(Err(ChatError::not_found(format!(
                "Turn {target_turn} not found in chat"
            ))));
            return;
        };

        if let Err(err) = validate_rewind_preconditions(self, scope) {
            self.finish_rewind_cleanup();
            let _ = reply.send(Err(err));
            return;
        }

        in_window_turns.extend(db_turns);

        self.spawn_rewind_rpc(
            target_turn,
            scope,
            additional_dirs,
            mcp_servers,
            in_window_turns.len(),
            restored_prompt,
            reply,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_rewind_rpc(
        &mut self,
        target_turn: u32,
        scope: RewindScope,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
        turns_to_rollback: usize,
        restored_prompt: RewoundPromptDraft,
        reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
    ) {
        let Some(client) = self.conn.client.clone() else {
            self.finish_rewind_cleanup();
            let _ = reply.send(Err(ChatError::not_ready("Chat client is not running")));
            return;
        };

        let request = build_rewind_request(
            self,
            additional_dirs,
            mcp_servers,
            scope,
            target_turn,
            turns_to_rollback,
        );

        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let result = client.rewind_chat(request).await;

            let _ = internal_tx.send(InternalEvent::RewindRpcFinished(Box::new(
                RewindRpcOutcome {
                    target_turn,
                    scope,
                    restored_prompt,
                    result,
                    reply,
                },
            )));
        });
    }

    pub(super) fn handle_rewind_rpc_finished(&mut self, outcome: RewindRpcOutcome) {
        let RewindRpcOutcome {
            target_turn,
            scope,
            restored_prompt,
            result,
            reply,
        } = outcome;

        let client_outcome = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                self.finish_rewind_cleanup();
                let _ = reply.send(Err(err));
                return;
            }
        };

        if !scope.includes_conversation() {
            self.finish_rewind_cleanup();

            let _ = reply.send(Ok(RewindChatOutcome {
                scope,
                target_turn,
                restored_prompt: None,
                files_changed: client_outcome.files_changed,
                insertions: client_outcome.insertions,
                deletions: client_outcome.deletions,
            }));

            return;
        }

        self.apply_conversation_rewind_or_load_boundary(
            target_turn,
            scope,
            restored_prompt,
            client_outcome,
            reply,
        );
    }

    fn apply_conversation_rewind_or_load_boundary(
        &mut self,
        target_turn: u32,
        scope: RewindScope,
        restored_prompt: RewoundPromptDraft,
        client_outcome: ClientRewindOutcome,
        reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
    ) {
        match self.publisher.truncate_from_turn(target_turn) {
            TruncateFromTurnOutcome::Truncated(_) => {
                let payload = finish_rewind_core_mutation(self, target_turn, &client_outcome);

                self.spawn_rewind_persist(
                    target_turn,
                    scope,
                    restored_prompt,
                    client_outcome,
                    payload,
                    reply,
                );
            }
            TruncateFromTurnOutcome::CrossesWindowStart => {
                let expected_revision = self.publisher.revision();
                let expected_epoch = self.publisher.epoch();
                let db = self.db.clone();
                let chat_id_lookup = self.chat_id.clone();
                let internal_tx = self.internal_tx.clone();

                tokio::spawn(async move {
                    let db_result = db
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
                        .await
                        .map_err(ChatError::from);

                    let _ = internal_tx.send(InternalEvent::RewindBoundaryLoaded(Box::new(
                        RewindBoundaryOutcome {
                            target_turn,
                            scope,
                            restored_prompt,
                            client_outcome,
                            expected_revision,
                            expected_epoch,
                            db_result,
                            reply,
                        },
                    )));
                });
            }
        }
    }

    pub(super) fn handle_rewind_boundary_loaded(&mut self, outcome: RewindBoundaryOutcome) {
        let RewindBoundaryOutcome {
            target_turn,
            scope,
            restored_prompt,
            client_outcome,
            expected_revision,
            expected_epoch,
            db_result,
            reply,
        } = outcome;

        let (resolved_cut_seq, remaining_tail) = match db_result {
            Ok(pair) => pair,
            Err(err) => {
                self.finish_rewind_cleanup();
                let _ = reply.send(Err(err));
                return;
            }
        };

        if self.publisher.revision() != expected_revision
            || self.publisher.epoch() != expected_epoch
        {
            self.apply_conversation_rewind_or_load_boundary(
                target_turn,
                scope,
                restored_prompt,
                client_outcome,
                reply,
            );

            return;
        }

        let local_match_abs = self
            .publisher
            .items()
            .iter()
            .position(|item| item.turn() >= target_turn)
            .map(|local_idx| self.publisher.local_to_abs_seq(local_idx));

        let cut_seq = match (resolved_cut_seq, local_match_abs) {
            (Some(db_seq), Some(local_seq)) => Some(db_seq.min(local_seq)),
            (Some(db_seq), None) => Some(db_seq),
            (None, Some(local_seq)) => Some(local_seq),
            (None, None) => None,
        };

        if let Some(abs_seq) = cut_seq {
            self.publisher.truncate_from_abs(abs_seq);

            if self.publisher.items().is_empty() && self.publisher.has_older_items() {
                if let Some(mut page) = remaining_tail {
                    ensure_items_diffs_precomputed(&mut page.items);

                    let req = PagePrependRequest {
                        stream: self.publisher.stream().clone(),
                        request_epoch: self.publisher.epoch(),
                        expected_before_seq: abs_seq,
                        start_seq: page.cursor_start_index(),
                        has_more_before: page.has_more_before,
                        total_items: abs_seq,
                        items: page.items,
                    };
                    let _ = self.publisher.prepend_persisted_page(req);
                }

                if self.publisher.items().is_empty() && self.publisher.has_older_items() {
                    self.publisher
                        .ensure_min_turn_counter(target_turn.saturating_sub(1));
                }
            }
        }

        let payload = finish_rewind_core_mutation(self, target_turn, &client_outcome);

        self.spawn_rewind_persist(
            target_turn,
            scope,
            restored_prompt,
            client_outcome,
            payload,
            reply,
        );
    }

    fn spawn_rewind_persist(
        &mut self,
        target_turn: u32,
        scope: RewindScope,
        restored_prompt: RewoundPromptDraft,
        client_outcome: ClientRewindOutcome,
        payload: RewindMutationPayload,
        reply: oneshot::Sender<Result<RewindChatOutcome, ChatError>>,
    ) {
        let (chat_id, new_ext_id, transcript_plan, checkpoints) = payload;
        let monitoring_enabled = self.checkpoint.external_sync_monitoring;
        let db = self.db.clone();
        let internal_tx = self.internal_tx.clone();

        let outcome = RewindChatOutcome {
            scope,
            target_turn,
            restored_prompt: Some(restored_prompt),
            files_changed: client_outcome.files_changed,
            insertions: client_outcome.insertions,
            deletions: client_outcome.deletions,
        };

        tokio::spawn(async move {
            let external_disk_watermark = if monitoring_enabled {
                read_external_disk_watermark(&db, &chat_id).await
            } else {
                None
            };

            let chat_id_write = chat_id.clone();

            let (failed_transcript_plan, has_external_file) = db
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

            let _ = internal_tx.send(InternalEvent::RewindPersistFinished(Box::new(
                RewindPersistOutcome {
                    failed_transcript_plan,
                    has_external_file,
                    monitoring_enabled,
                    outcome,
                    reply,
                },
            )));
        });
    }

    pub(super) fn handle_rewind_persist_finished(&mut self, outcome: RewindPersistOutcome) {
        let RewindPersistOutcome {
            failed_transcript_plan,
            has_external_file,
            monitoring_enabled,
            outcome,
            reply,
        } = outcome;

        if let Some(failed_plan) = failed_transcript_plan {
            self.publisher.restore_failed_persistence_plan(failed_plan);
        }

        self.checkpoint.allow_local_watermark_sync = true;

        if monitoring_enabled {
            self.note_local_external_activity();
            if has_external_file {
                self.schedule_external_watermark();
            }
        }

        self.finish_rewind_cleanup();
        let _ = reply.send(Ok(outcome));
    }

    fn finish_rewind_cleanup(&mut self) {
        self.checkpoint.rewinding = false;
        self.commit_state_change(true);
        self.maybe_start_next_checkpoint();
    }
}

fn validate_rewind_preconditions(
    sup: &SessionSupervisor,
    scope: RewindScope,
) -> Result<(), ChatError> {
    if sup.conn.closed {
        return Err(ChatError::not_ready("Chat is closed"));
    }
    if sup.publisher.slots().phase.is_working() {
        return Err(ChatError::busy("Cannot rewind while a turn is running"));
    }
    if sup.conn.client.is_none() {
        return Err(ChatError::not_ready("Chat client is not running"));
    }
    if !sup
        .conn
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
    sup: &SessionSupervisor,
    additional_dirs: Vec<String>,
    mcp_servers: Vec<McpServerConfig>,
    scope: RewindScope,
    target_turn: u32,
    turns_to_rollback: usize,
) -> RewindChatRequest {
    let target_cp = sup.checkpoint.turn_checkpoints.get(&target_turn);

    let previous_assistant_message_id = sup
        .checkpoint
        .turn_checkpoints
        .range(..target_turn)
        .rev()
        .find_map(|(_, cp)| cp.assistant_message_id.clone());

    RewindChatRequest {
        external_chat_id: sup.conn.external_chat_id.clone(),
        cwd: sup.cwd.clone(),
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
    sup: &mut SessionSupervisor,
    target_turn: u32,
    client_outcome: &ClientRewindOutcome,
) -> RewindMutationPayload {
    sup.rebuild_answered_async_questions();
    sup.rebuild_background_task_indices();

    if sup.prune_orphaned_async_questions() {
        sup.sync_pending_slots();
    }

    sup.turn.active_turn_started_at_ms = None;
    sup.subagent
        .subagents
        .truncate_from_turn(target_turn, &mut sup.publisher);

    for slot in sup.subagent.background_tasks.values_mut() {
        if slot.task.as_ref().is_some_and(|t| t.turn >= target_turn) {
            slot.task = None;
        }
    }

    sup.subagent.background_tasks.retain(|_, slot| {
        slot.task.is_some() || slot.start_index.is_some() || slot.settled_index.is_some()
    });

    sup.checkpoint
        .turn_checkpoints
        .retain(|&turn, _| turn < target_turn);
    sup.sync_background_tasks_slot();
    sup.turn.turn_plan_updated = false;
    sup.publisher.replace_slot(ViewSlotPatch::Plan(Vec::new()));
    sup.publisher.replace_slot(ViewSlotPatch::TurnFocus(None));

    let remaining_plan_artifact = latest_plan_artifact_from_items(sup.publisher.items());
    sup.checkpoint.last_notified_review_artifact = remaining_plan_artifact
        .as_ref()
        .filter(|art| art.request_feedback && art.status == ArtifactStatus::AwaitingReview)
        .map(|art| art.artifact_id.clone());

    sup.publisher
        .replace_slot(ViewSlotPatch::LatestPlanArtifact(remaining_plan_artifact));
    sup.publisher.replace_slot(ViewSlotPatch::Usage(None));
    sup.publisher
        .replace_slot(ViewSlotPatch::ContextComposition(None));
    sup.publisher
        .replace_slot(ViewSlotPatch::SessionStats(None));
    sup.publisher.replace_slot(ViewSlotPatch::LastError(None));
    sup.publisher
        .replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(None));

    let derived_activity = derive_last_model_activity_at_ms(sup.publisher.items());
    sup.publisher
        .replace_slot(ViewSlotPatch::LastModelActivityAtMs(derived_activity));

    if sup.publisher.total_items() == 0
        && let MetricsUpdate::EmitNow(metrics) = sup.turn.metrics_tracker.clear_settled_metrics()
    {
        sup.publisher
            .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
    }

    sup.publisher
        .replace_slot(ViewSlotPatch::Phase(ChatPhase::Ready));
    sup.summary_dirty = true;

    if let Some(new_ext) = client_outcome.new_external_chat_id.clone() {
        sup.conn.external_chat_id = new_ext;
    }

    if let Some(options) = client_outcome.config_options.clone()
        && !options.is_empty()
    {
        sup.set_config_options(options);
    }

    if let Some(commands) = client_outcome.commands.clone()
        && !commands.is_empty()
    {
        sup.publisher
            .replace_slot(ViewSlotPatch::Commands(commands));
    }

    sup.cancel_flush();
    sup.publisher.flush();
    sup.commit_state_change(true);
    let transcript_plan = sup.publisher.take_persistence_plan();

    (
        sup.chat_id.clone(),
        client_outcome.new_external_chat_id.clone(),
        transcript_plan,
        sup.checkpoint.turn_checkpoints.clone(),
    )
}
