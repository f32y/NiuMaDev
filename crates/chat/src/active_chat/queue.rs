//! Turn execution lifecycle, reactive settle, prompt queue editing, reordering, and steering
//! owned by `SessionSupervisor`.

use std::sync::Arc;

use gpui_tokio::spawn_blocking;
use nmd_base::error::DomainErrorCode;
use nmd_base::id::{ExternalChatId, TranscriptItemId};
use nmd_protocol::chat::{
    ArtifactStatus, AsyncQuestionAnswer, BackgroundTaskStatus, BlobRef, ChatPhase, FileReference,
    NoticeItem, NoticeLevel, NoticeType, QueuePauseReason, QueuedPromptItem, SubagentStatus,
    TranscriptItem, TurnOutcome, UserMessageItem, ViewSlotDelta, derive_last_model_activity_at_ms,
};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::active_chat::background_tasks::settle_pending_artifact_reviews;
use crate::active_chat::inline_images::{is_duplicate_error_text, load_prompt_images};
use crate::active_chat::supervisor::{
    AsyncQuestionSourceOwned, InternalEvent, PendingTurnDispatch, PendingTurnFinish,
    SessionSupervisor, SettleBackgroundWorkPolicy, SettleCheckpointPolicy, SettleDomainEventPolicy,
    SettleInteractionPolicy, SettleQueuePolicy, SettleTurnPolicy,
};
use crate::agent_client::{
    PromptOutcome, PromptStopReason, PromptSubmission, SharedAgentClient, SteerOutcome,
    is_nameable_prompt_text,
};
use crate::error::ChatError;
use crate::metrics_tracker::MetricsUpdate;
use crate::prompt_queue::PromptQueue;
use crate::time::now_ms;

pub(super) enum SteerRpcContext {
    Queued {
        item: QueuedPromptItem,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    Fresh {
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
    AsyncQuestion {
        request_id: String,
        source_message_id: String,
        reply_message: String,
        replies: Vec<AsyncQuestionAnswer>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    },
}

fn validate_prompt_non_empty(
    text: &str,
    attachments: &[BlobRef],
    references: &[FileReference],
) -> Result<(), ChatError> {
    if text.trim().is_empty() && attachments.is_empty() && references.is_empty() {
        return Err(ChatError::invalid_request("Prompt cannot be empty"));
    }
    Ok(())
}

fn require_live_client(sup: &SessionSupervisor) -> Result<SharedAgentClient, ChatError> {
    if sup.conn.closed {
        return Err(ChatError::not_ready("Chat is closed"));
    }

    sup.conn
        .client
        .clone()
        .ok_or_else(|| ChatError::not_ready("Chat client is hibernated"))
}

fn begin_cancel_for_steer(
    sup: &mut SessionSupervisor,
    item: QueuedPromptItem,
    sync_queue: bool,
) -> ExternalChatId {
    sup.cancel_blocking_pending_interactions();
    sup.turn.pending_steer = Some(item);
    sup.publisher
        .replace_slot(ViewSlotDelta::Phase(ChatPhase::Cancelling));
    sup.summary_dirty = true;

    if sync_queue {
        sup.sync_queue_slots();
    }

    sup.publisher.flush();
    sup.commit_state_change(true);

    sup.conn.external_chat_id.clone()
}

impl SessionSupervisor {
    pub(super) fn handle_submit_prompt(
        &mut self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        async_question: Option<AsyncQuestionSourceOwned>,
        correlation_id: Option<String>,
    ) -> Result<(), ChatError> {
        validate_prompt_non_empty(&text, &attachments, &references)?;

        if self.conn.closed {
            return Err(ChatError::not_ready("Chat is closed"));
        }
        if self.conn.client.is_none() {
            return Err(ChatError::not_ready("Chat client is hibernated"));
        }
        if self.checkpoint.rewinding {
            return Err(ChatError::busy("Cannot submit prompt while rewinding"));
        }

        let busy = self.publisher.slots().phase.is_working();

        if busy {
            let refs_opt = (!references.is_empty()).then_some(references);
            let item_id = Uuid::new_v4().to_string();

            self.queue.enqueue_item(QueuedPromptItem {
                id: item_id.clone(),
                text,
                async_question_message_id: async_question
                    .as_ref()
                    .map(|source| source.message_id.clone()),
                async_question_replies: async_question
                    .as_ref()
                    .map(|source| source.replies.clone())
                    .filter(|list| !list.is_empty()),
                attachments,
                references: refs_opt,
                created_at_ms: now_ms(),
                editing: None,
            })?;

            if let Some(correlation_id) = correlation_id {
                self.turn
                    .queued_correlation_ids
                    .insert(item_id, correlation_id);
            }

            // Reserve the batch and clear its pending slot before publishing the queue.
            if let Some(source) = async_question {
                self.settle_async_question(source);
            }

            self.sync_queue_slots();
            self.publisher.flush();
            self.commit_state_change(true);

            Ok(())
        } else {
            let structured_replies = async_question
                .as_ref()
                .map(|source| source.replies.clone())
                .filter(|list| !list.is_empty());

            self.start_turn(
                text,
                attachments,
                references,
                async_question,
                structured_replies,
                correlation_id,
            )
        }
    }

    pub(super) fn start_turn(
        &mut self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        async_question: Option<AsyncQuestionSourceOwned>,
        async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
        correlation_id: Option<String>,
    ) -> Result<(), ChatError> {
        let Some(client) = self.conn.client.clone() else {
            return Err(ChatError::not_ready("Chat client is not running"));
        };

        self.cancel_reactive_and_background_timers();
        self.checkpoint.allow_local_watermark_sync = true;
        self.note_local_external_activity();
        let started_at_ms = now_ms();
        let prompt_attachments = attachments.clone();
        let raw_user_text = text.clone();

        self.turn.turn_gen = self.turn.turn_gen.saturating_add(1);
        let turn_gen = self.turn.turn_gen;
        self.turn.turn_in_flight = true;
        self.turn.active_turn_correlation_id = correlation_id;
        self.turn.turn_plan_updated = false;
        self.turn.waiting_for_background_work = false;
        self.turn.reactive_activity_epoch = self.turn.reactive_activity_epoch.saturating_add(1);

        if !self.publisher.slots().plan.is_empty() {
            self.publisher.replace_slot(ViewSlotDelta::Plan(Vec::new()));
        }
        if self.publisher.slots().turn_focus.is_some() {
            self.publisher.replace_slot(ViewSlotDelta::TurnFocus(None));
        }

        let turn = self.publisher.next_turn();
        let active_handoff = self.turn.pending_handoff_text.take();

        if active_handoff.is_some() {
            self.turn.handoff_in_flight = active_handoff.clone();
        }

        let submission_text = match active_handoff.as_deref() {
            Some(prefix) if !text.trim().is_empty() => format!("{prefix}\n\n{text}"),
            Some(prefix) => prefix.to_string(),
            None => text.clone(),
        };

        let structured_replies = async_question_replies.filter(|list| !list.is_empty());

        let title_prompt = (structured_replies.is_none()
            && self.config.custom_title.is_none()
            && self.config.auto_title.is_empty()
            && is_nameable_prompt_text(&text))
        .then(|| text.clone());

        let user_item = UserMessageItem {
            id: TranscriptItemId::from(Uuid::new_v4().to_string()),
            turn,
            text,
            text_bytes: None,
            text_omitted: false,
            attachments,
            references: (!references.is_empty()).then_some(references.clone()),
            async_question_replies: structured_replies.clone(),
            created_at_ms: started_at_ms,
        };

        self.publisher.finish_streaming_blocks();
        settle_pending_artifact_reviews(self, ArtifactStatus::Dismissed);
        self.publisher
            .push_item(TranscriptItem::UserMessage(Box::new(user_item)));
        self.turn.active_turn_started_at_ms = Some(started_at_ms);

        if let MetricsUpdate::EmitNow(metrics) =
            self.turn.metrics_tracker.begin_turn(turn, started_at_ms)
        {
            self.publisher
                .replace_slot(ViewSlotDelta::TurnMetrics(metrics));
        }

        self.publisher
            .replace_slot(ViewSlotDelta::ActiveTurnStartedAtMs(Some(started_at_ms)));
        self.publisher
            .replace_slot(ViewSlotDelta::Phase(ChatPhase::Prompting));
        self.publisher.replace_slot(ViewSlotDelta::LastError(None));
        self.summary_dirty = true;

        if let Some(source) = async_question {
            self.settle_async_question(source);
        }

        self.publisher.flush();

        if self.has_active_background_work() {
            self.ensure_background_poller();
        }

        let dispatch = PendingTurnDispatch {
            turn_gen,
            client,
            external_chat_id: self.conn.external_chat_id.clone(),
            raw_user_text,
            submission_text,
            attachments: prompt_attachments,
            references,
            title_prompt,
            async_question_replies: structured_replies,
            started_at_ms,
            prompt_injector: self.turn.prompt_injector.clone(),
        };

        if self.config.config_in_flight {
            self.config.pending_turn_dispatch = Some(dispatch);
        } else {
            self.spawn_turn_dispatch(dispatch);
        }

        self.commit_state_change(true);
        self.queue_background_checkpoint(true, true);

        Ok(())
    }

    pub(super) fn spawn_turn_dispatch(&mut self, dispatch: PendingTurnDispatch) {
        let chat_id = self.chat_id.clone();
        let workspace_id = self.workspace_id.clone();
        let blobs = Arc::clone(&self.blobs);
        let internal_tx = self.internal_tx.clone();

        let handle = tokio::spawn(async move {
            let injected_prefix = if let Some(injector) = dispatch.prompt_injector {
                injector
                    .prepare_prompt_prefix(&chat_id, &workspace_id, &dispatch.raw_user_text)
                    .await
            } else {
                None
            };

            let submission_text = match injected_prefix.as_deref().map(str::trim) {
                Some(prefix)
                    if !prefix.is_empty() && !dispatch.submission_text.trim().is_empty() =>
                {
                    format!("{prefix}\n\n{}", dispatch.submission_text)
                }
                Some(prefix) if !prefix.is_empty() => prefix.to_string(),
                _ => dispatch.submission_text,
            };

            let images = if dispatch.attachments.is_empty() {
                Vec::new()
            } else {
                let attachments = dispatch.attachments;
                spawn_blocking(move || load_prompt_images(&blobs, &attachments))
                    .await
                    .unwrap_or_default()
            };

            let submission = PromptSubmission {
                text: submission_text,
                images,
                references: dispatch.references,
                title_prompt: dispatch.title_prompt,
                async_question_replies: dispatch.async_question_replies,
            };

            let result = dispatch
                .client
                .send_prompt(dispatch.external_chat_id, submission)
                .await;

            let _ = internal_tx.send(InternalEvent::TurnRpcFinished {
                turn_gen: dispatch.turn_gen,
                result,
                started_at_ms: dispatch.started_at_ms,
            });
        });

        self.active_turn_handle = Some(handle);
    }

    pub(super) async fn handle_turn_rpc_finished(
        &mut self,
        turn_gen: u64,
        result: Result<PromptOutcome, ChatError>,
        started_at_ms: u64,
    ) {
        if turn_gen != self.turn.turn_gen || self.conn.closed || self.conn.tearing_down {
            return;
        }

        self.active_turn_handle = None;

        // Ensure every `ClientEvent` enqueued before `send_prompt` resolved is processed
        // before finalizing streaming blocks, pushing `TurnStatus`, or starting queued work.
        self.drain_client_events_inline().await;

        let pending = PendingTurnFinish {
            turn_gen,
            result,
            started_at_ms,
        };

        if self.turn.in_flight_steers > 0 {
            self.turn.pending_turn_finish = Some(pending);
            return;
        }

        self.complete_turn_finish(pending);
    }

    pub(super) fn complete_turn_finish(&mut self, pending: PendingTurnFinish) {
        if pending.turn_gen != self.turn.turn_gen || self.conn.closed || self.conn.tearing_down {
            return;
        }

        let ended_at_ms = now_ms();

        let PendingTurnFinish {
            turn_gen: _,
            result,
            started_at_ms,
        } = pending;

        self.turn.turn_in_flight = false;
        self.publisher.finish_streaming_blocks();
        self.cancel_blocking_pending_interactions();
        let turn = self.publisher.turn_counter();
        let was_cancelling = self.publisher.slots().phase == ChatPhase::Cancelling;

        if let Ok(outcome) = &result
            && !matches!(outcome.stop_reason, PromptStopReason::Cancelled)
            && !was_cancelling
            && self.turn.pending_steer.is_none()
            && self.session_policy().awaits_background_work_after_turn
            && self.has_awaited_background_work()
        {
            if let Some(usage) = outcome.usage {
                self.publisher
                    .replace_slot(ViewSlotDelta::Usage(Some(usage)));
            }

            self.turn.waiting_for_background_work = true;
            self.turn.reactive_activity_epoch = self.turn.reactive_activity_epoch.saturating_add(1);
            self.sync_metrics_external_wait(ended_at_ms);

            let next_model_activity = derive_last_model_activity_at_ms(self.publisher.items());
            self.publisher
                .replace_slot(ViewSlotDelta::LastModelActivityAtMs(next_model_activity));
            self.publisher
                .replace_slot(ViewSlotDelta::Phase(ChatPhase::Prompting));
            self.summary_dirty = true;
            self.publisher.flush();
            self.start_background_poller();
            self.commit_state_change(true);
            self.queue_background_checkpoint(false, true);

            return;
        }

        self.turn.waiting_for_background_work = false;

        let (turn_outcome, next_phase, pause_reason) = match result {
            Ok(outcome) => {
                if let Some(usage) = outcome.usage {
                    self.publisher
                        .replace_slot(ViewSlotDelta::Usage(Some(usage)));
                }

                if matches!(outcome.stop_reason, PromptStopReason::Cancelled) || was_cancelling {
                    (
                        TurnOutcome::Cancelled,
                        ChatPhase::Ready,
                        Some(QueuePauseReason::Cancelled),
                    )
                } else {
                    (TurnOutcome::Completed, ChatPhase::Ready, None)
                }
            }
            Err(error) => {
                let is_auth_required = error.code() == DomainErrorCode::AuthRequired;

                let phase = if is_auth_required {
                    ChatPhase::AuthRequired
                } else {
                    ChatPhase::Error
                };

                let error_message = error.user_message();
                self.publisher
                    .replace_slot(ViewSlotDelta::LastError(Some(error_message.clone())));

                let duplicate_assistant_seq = self.publisher.items().last().and_then(|last| {
                    if let TranscriptItem::AssistantMessage(msg) = last
                        && msg.turn == turn
                        && msg.images.as_ref().is_none_or(Vec::is_empty)
                        && is_duplicate_error_text(&msg.text, &error_message)
                    {
                        Some(self.publisher.end_seq().saturating_sub(1))
                    } else {
                        None
                    }
                });

                if is_auth_required {
                    if let Some(abs_seq) = duplicate_assistant_seq {
                        self.publisher.truncate_from_abs(abs_seq);
                    }
                } else {
                    let notice = TranscriptItem::Notice(Box::new(NoticeItem {
                        id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                        turn,
                        level: NoticeLevel::Error,
                        notice_type: NoticeType::General,
                        message: error_message,
                        created_at_ms: ended_at_ms,
                    }));

                    if let Some(abs_seq) = duplicate_assistant_seq {
                        self.publisher.replace_item(abs_seq, notice);
                    } else {
                        self.publisher.push_item(notice);
                    }
                }

                (TurnOutcome::Error, phase, Some(QueuePauseReason::Error))
            }
        };

        let background_work = if turn_outcome == TurnOutcome::Cancelled {
            SettleBackgroundWorkPolicy::Settle {
                bg_status: BackgroundTaskStatus::Stopped,
                subagent_status: SubagentStatus::Stopped,
                only_non_background_subagents: self
                    .session_policy()
                    .cancel_turn_stops_only_non_background_work,
            }
        } else {
            SettleBackgroundWorkPolicy::Keep
        };

        let emit_attention =
            turn_outcome != TurnOutcome::Cancelled && next_phase != ChatPhase::AuthRequired;

        self.settle_turn(
            turn_outcome,
            SettleTurnPolicy {
                target_phase: Some(next_phase),
                interactions: SettleInteractionPolicy::CancelBlocking,
                background_work,
                abort_in_flight_tasks: false,
                bump_turn_gen: false,
                clear_client: false,
                push_turn_status: true,
                explicit_started_at_ms: Some(started_at_ms),
                ended_at_ms,
                queue: SettleQueuePolicy::DrainOrPause(pause_reason),
                domain_event: SettleDomainEventPolicy::TurnSettled { emit_attention },
                notify_prompt_injector: true,
                checkpoint: SettleCheckpointPolicy::Explicit {
                    schedule_followup: true,
                },
                await_post_settle: false,
            },
        );
    }

    pub(super) fn try_settle_reactive_turn(&mut self, expected_epoch: u64) {
        if self.turn.reactive_activity_epoch != expected_epoch
            || self.reactive_settle_plan(0).is_none()
        {
            return;
        }

        self.settle_turn(
            TurnOutcome::Completed,
            SettleTurnPolicy {
                target_phase: Some(ChatPhase::Ready),
                interactions: SettleInteractionPolicy::CancelBlocking,
                background_work: SettleBackgroundWorkPolicy::Keep,
                abort_in_flight_tasks: false,
                bump_turn_gen: false,
                clear_client: false,
                push_turn_status: true,
                explicit_started_at_ms: None,
                ended_at_ms: now_ms(),
                queue: SettleQueuePolicy::DrainOrPause(None),
                domain_event: SettleDomainEventPolicy::TurnSettled {
                    emit_attention: true,
                },
                notify_prompt_injector: true,
                checkpoint: SettleCheckpointPolicy::Explicit {
                    schedule_followup: true,
                },
                await_post_settle: false,
            },
        );
    }

    pub(super) fn handle_dispatch_next_queued(&mut self, turn_gen: u64, item: QueuedPromptItem) {
        if turn_gen != self.turn.turn_gen || !self.is_ready_for_turn() {
            self.turn.queued_correlation_ids.remove(&item.id);
            self.release_queued_item_reservation(&item);
            return;
        }

        let _ = self.start_queued_item(item);
    }

    pub(super) fn handle_cancel_turn(&mut self, reply: oneshot::Sender<Result<(), ChatError>>) {
        self.cancel_reactive_and_background_timers();

        let Some(client) = self.conn.client.clone() else {
            let _ = reply.send(Err(ChatError::not_ready("Chat client is not running")));
            return;
        };

        let phase = self.publisher.slots().phase;

        if !matches!(phase, ChatPhase::Prompting | ChatPhase::AwaitingPermission) {
            let _ = reply.send(Ok(()));
            return;
        }

        self.cancel_blocking_pending_interactions();
        let external_chat_id = self.conn.external_chat_id.clone();
        self.note_local_external_activity();

        if self.turn.waiting_for_background_work && !self.turn.turn_in_flight {
            let post_settle = self.settle_turn(
                TurnOutcome::Cancelled,
                SettleTurnPolicy {
                    target_phase: Some(ChatPhase::Ready),
                    interactions: SettleInteractionPolicy::CancelBlocking,
                    background_work: SettleBackgroundWorkPolicy::Settle {
                        bg_status: BackgroundTaskStatus::Stopped,
                        subagent_status: SubagentStatus::Stopped,
                        only_non_background_subagents: false,
                    },
                    abort_in_flight_tasks: false,
                    bump_turn_gen: false,
                    clear_client: false,
                    push_turn_status: true,
                    explicit_started_at_ms: None,
                    ended_at_ms: now_ms(),
                    queue: SettleQueuePolicy::PauseRequeueSteer(QueuePauseReason::Cancelled),
                    domain_event: SettleDomainEventPolicy::TurnSettled {
                        emit_attention: false,
                    },
                    notify_prompt_injector: true,
                    checkpoint: SettleCheckpointPolicy::Explicit {
                        schedule_followup: true,
                    },
                    await_post_settle: true,
                },
            );

            tokio::spawn(async move {
                if let Some(done_rx) = post_settle {
                    let _ = done_rx.await;
                }

                let res = client.cancel_turn(external_chat_id).await;
                let _ = reply.send(res);
            });
        } else {
            self.publisher
                .replace_slot(ViewSlotDelta::Phase(ChatPhase::Cancelling));
            self.summary_dirty = true;
            self.publisher.flush();
            self.commit_state_change(true);

            tokio::spawn(async move {
                let res = client.cancel_turn(external_chat_id).await;
                let _ = reply.send(res);
            });
        }
    }

    pub(super) fn start_queued_item(&mut self, item: QueuedPromptItem) -> Result<(), ChatError> {
        let async_question_message_id = item.async_question_message_id.clone();
        let correlation_id = self.turn.queued_correlation_ids.remove(&item.id);

        let result = self.start_turn(
            item.text,
            item.attachments,
            item.references.unwrap_or_default(),
            None,
            item.async_question_replies,
            correlation_id,
        );

        if result.is_err()
            && let Some(id) = async_question_message_id.as_deref()
        {
            self.release_async_question_reservation(id);
        }

        result
    }

    fn fallback_submit_queued_item(&mut self, item: QueuedPromptItem) -> Result<(), ChatError> {
        let async_question_message_id = item.async_question_message_id.clone();
        let correlation_id = self.turn.queued_correlation_ids.remove(&item.id);

        let result = self.handle_submit_prompt(
            item.text,
            item.attachments,
            item.references.unwrap_or_default(),
            item.async_question_message_id
                .map(|message_id| AsyncQuestionSourceOwned {
                    message_id,
                    pending_request_id: None,
                    replies: item.async_question_replies.unwrap_or_default(),
                }),
            correlation_id,
        );

        if result.is_err()
            && let Some(id) = async_question_message_id.as_deref()
        {
            self.release_async_question_reservation(id);
        }

        result
    }

    fn mutate_queue_and_drain(
        &mut self,
        allow_drain: bool,
        mutate: impl FnOnce(&mut PromptQueue) -> bool,
    ) -> (bool, Option<QueuedPromptItem>) {
        if !mutate(&mut self.queue) {
            return (false, None);
        }

        // Only an explicit removal or replacement releases the reservation. Draining the next
        // item below keeps it reserved until the reply appears in the transcript.
        let prev_reply_ids: Vec<String> = self
            .publisher
            .slots()
            .queued_prompts
            .as_ref()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.async_question_message_id.clone())
                    .collect()
            })
            .unwrap_or_default();

        for id in &prev_reply_ids {
            self.release_async_question_reservation(id);
        }

        let popped = if allow_drain && self.is_ready_for_turn() {
            self.queue.pop_next()
        } else {
            None
        };

        self.sync_queue_slots();
        self.publisher.flush();
        self.commit_state_change(true);

        (true, popped)
    }

    pub(super) fn handle_remove_queued_prompt(&mut self, id: &str) -> bool {
        let (removed, next) = self.mutate_queue_and_drain(true, |q| q.remove(id));

        if removed {
            self.turn.queued_correlation_ids.remove(id);
        }
        if let Some(item) = next {
            let _ = self.start_queued_item(item);
        }

        removed
    }

    pub(super) fn handle_pause_queue(&mut self) {
        self.mutate_queue_and_drain(false, |q| {
            if q.is_empty() {
                return false;
            }
            q.pause(QueuePauseReason::Manual);
            true
        });
    }

    pub(super) fn handle_clear_queue(&mut self) {
        let (cleared, _) = self.mutate_queue_and_drain(false, |q| {
            if q.is_empty() && q.paused_reason().is_none() {
                return false;
            }
            q.clear();
            true
        });

        if cleared {
            let steer_id = self.turn.pending_steer.as_ref().map(|item| item.id.clone());
            self.turn
                .queued_correlation_ids
                .retain(|id, _| steer_id.as_deref() == Some(id.as_str()));
        }
    }

    pub(super) fn handle_set_queued_prompt_editing(
        &mut self,
        id: &str,
        editing: bool,
    ) -> Result<bool, ChatError> {
        let (updated, next) = self.mutate_queue_and_drain(!editing, |q| q.set_editing(id, editing));
        if let Some(item) = next {
            self.start_queued_item(item)?;
        }
        Ok(updated)
    }

    pub(super) fn handle_clear_queued_prompt_editing(&mut self) -> Result<bool, ChatError> {
        let editing_ids: Vec<String> = self
            .publisher
            .slots()
            .queued_prompts
            .as_ref()
            .map(|list| {
                list.iter()
                    .filter(|entry| entry.editing == Some(true))
                    .map(|entry| entry.id.clone())
                    .collect()
            })
            .unwrap_or_default();

        let mut cleared_any = false;

        for id in editing_ids {
            if self.handle_set_queued_prompt_editing(&id, false)? {
                cleared_any = true;
            }
        }

        Ok(cleared_any)
    }

    pub(super) fn handle_update_queued_prompt(
        &mut self,
        id: &str,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<bool, ChatError> {
        validate_prompt_non_empty(&text, &attachments, &references)?;
        let refs_opt = (!references.is_empty()).then_some(references);
        let (updated, next) =
            self.mutate_queue_and_drain(true, |q| q.update_item(id, text, attachments, refs_opt));

        if let Some(item) = next {
            self.start_queued_item(item)?;
        }

        Ok(updated)
    }

    pub(super) fn handle_move_queued_prompt(&mut self, id: &str, delta: isize) -> bool {
        self.mutate_queue_and_drain(false, |q| q.move_item(id, delta))
            .0
    }

    pub(super) fn handle_resume_queue(&mut self) -> Result<(), ChatError> {
        let (_, next) = self.mutate_queue_and_drain(true, |q| {
            q.resume();
            true
        });

        if let Some(item) = next {
            self.start_queued_item(item)?;
        }

        Ok(())
    }

    pub(super) fn handle_steer_queued_prompt(
        &mut self,
        id: &str,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        let client = match require_live_client(self) {
            Ok(client) => client,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        if self.queue.is_editing(id) {
            let _ = reply.send(Err(ChatError::busy(
                "Finish editing this queued prompt before sending it",
            )));
            return;
        }

        match self.publisher.slots().phase {
            ChatPhase::Ready | ChatPhase::Idle | ChatPhase::Error => {
                let Some(item) = self.queue.take(id) else {
                    let _ = reply.send(Ok(()));
                    return;
                };

                self.sync_queue_slots();
                self.publisher.flush();
                self.commit_state_change(true);
                let _ = reply.send(self.start_queued_item(item));
            }
            ChatPhase::Prompting | ChatPhase::AwaitingPermission => {
                if self.turn.pending_steer.is_some() {
                    let _ = reply.send(Err(ChatError::busy("Another prompt is already steering")));
                    return;
                }
                let Some(item) = self.queue.take(id) else {
                    let _ = reply.send(Ok(()));
                    return;
                };

                if self.turn.waiting_for_background_work && !self.turn.turn_in_flight {
                    self.abort_background_wait();
                    self.cancel_reactive_and_background_timers();
                    self.sync_queue_slots();
                    self.publisher.flush();
                    self.commit_state_change(true);
                    let _ = reply.send(self.start_queued_item(item));
                } else if self.can_try_native_steer() {
                    self.sync_queue_slots();
                    self.publisher.flush();
                    self.commit_state_change(true);

                    let text = item.text.clone();
                    let attachments = item.attachments.clone();
                    let references = item.references.clone().unwrap_or_default();
                    let async_question_replies = item.async_question_replies.clone();

                    self.start_native_steer(
                        text,
                        attachments,
                        references,
                        async_question_replies,
                        SteerRpcContext::Queued { item, reply },
                    );
                } else {
                    let external_chat_id = begin_cancel_for_steer(self, item, true);
                    self.dispatch_cancel_for_pending_steer(client, external_chat_id, reply);
                }
            }
            ChatPhase::Cancelling | ChatPhase::Starting | ChatPhase::Replaying => {
                let _ = reply.send(Err(ChatError::busy(
                    "Wait for the current transition to finish before steering",
                )));
            }
            ChatPhase::AuthRequired | ChatPhase::Closed => {
                let _ = reply.send(Err(ChatError::not_ready(
                    "Chat is not ready to send prompts",
                )));
            }
        }
    }

    pub(super) fn handle_steer_prompt(
        &mut self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        if let Err(err) = validate_prompt_non_empty(&text, &attachments, &references) {
            let _ = reply.send(Err(err));
            return;
        }

        if let Err(err) = require_live_client(self) {
            let _ = reply.send(Err(err));
            return;
        }

        if self.can_try_native_steer() {
            self.start_native_steer(
                text.clone(),
                attachments.clone(),
                references.clone(),
                None,
                SteerRpcContext::Fresh {
                    text,
                    attachments,
                    references,
                    reply,
                },
            );

            return;
        }

        let item = QueuedPromptItem {
            id: Uuid::new_v4().to_string(),
            text,
            async_question_message_id: None,
            async_question_replies: None,
            attachments,
            references: (!references.is_empty()).then_some(references),
            created_at_ms: now_ms(),
            editing: None,
        };

        self.begin_cancel_and_steer(item, reply);
    }

    pub(super) fn start_native_steer(
        &mut self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
        context: SteerRpcContext,
    ) {
        let Some(client) = self.conn.client.clone() else {
            self.finish_steer_with_outcome(
                context,
                Err(ChatError::not_ready("Chat client is hibernated")),
                None,
            );
            return;
        };

        if !self.turn.turn_in_flight || self.turn.pending_turn_finish.is_some() {
            self.finish_steer_with_outcome(context, Ok(SteerOutcome::NoActiveTurn), None);
            return;
        }

        if !self.can_try_native_steer() {
            self.finish_steer_with_outcome(context, Ok(SteerOutcome::Unsupported), None);
            return;
        }

        self.turn.in_flight_steers = self.turn.in_flight_steers.saturating_add(1);
        let turn_gen = self.turn.turn_gen;
        let turn = self.publisher.turn_counter();
        let external_chat_id = self.conn.external_chat_id.clone();
        let blobs = Arc::clone(&self.blobs);
        let internal_tx = self.internal_tx.clone();
        let created_at_ms = now_ms();

        tokio::spawn(async move {
            let images = if attachments.is_empty() {
                Vec::new()
            } else {
                spawn_blocking(move || load_prompt_images(&blobs, &attachments))
                    .await
                    .unwrap_or_default()
            };

            let submission = PromptSubmission {
                text,
                images,
                references,
                title_prompt: None,
                async_question_replies: async_question_replies.filter(|list| !list.is_empty()),
            };

            let result = client.steer_turn(external_chat_id, submission).await;

            let _ = internal_tx.send(InternalEvent::SteerRpcFinished {
                context,
                turn_gen,
                turn,
                client,
                created_at_ms,
                result,
            });
        });
    }

    pub(super) async fn handle_steer_rpc_finished(
        &mut self,
        context: SteerRpcContext,
        turn_gen: u64,
        turn: u32,
        client: SharedAgentClient,
        created_at_ms: u64,
        result: Result<SteerOutcome, ChatError>,
    ) {
        self.turn.in_flight_steers = self.turn.in_flight_steers.saturating_sub(1);

        self.finish_steer_with_outcome(
            context,
            result,
            Some((turn_gen, turn, client, created_at_ms)),
        );

        if self.turn.in_flight_steers == 0
            && let Some(pending_finish) = self.turn.pending_turn_finish.take()
        {
            self.drain_client_events_inline().await;
            self.complete_turn_finish(pending_finish);
        }
    }

    fn finish_steer_with_outcome(
        &mut self,
        context: SteerRpcContext,
        result: Result<SteerOutcome, ChatError>,
        rpc_meta: Option<(u64, u32, SharedAgentClient, u64)>,
    ) {
        match result {
            Ok(SteerOutcome::Steered) => {
                let Some((turn_gen, turn, client, created_at_ms)) = rpc_meta else {
                    return;
                };

                let still_active = self.turn.turn_in_flight
                    && self.turn.turn_gen == turn_gen
                    && self.publisher.turn_counter() == turn
                    && self
                        .conn
                        .client
                        .as_ref()
                        .is_some_and(|live| Arc::ptr_eq(live, &client));

                if !still_active {
                    let err = Err(ChatError::not_ready("Steered turn is no longer active"));

                    match context {
                        SteerRpcContext::Queued { item, reply } => {
                            self.queue.push_front(item);
                            self.sync_queue_slots();
                            self.publisher.flush();
                            self.commit_state_change(true);
                            let _ = reply.send(err);
                        }
                        SteerRpcContext::Fresh { reply, .. } => {
                            let _ = reply.send(err);
                        }
                        SteerRpcContext::AsyncQuestion {
                            request_id, reply, ..
                        } => {
                            self.handle_abort_async_question_submit(&request_id);
                            let _ = reply.send(err);
                        }
                    }

                    return;
                }

                let (text, attachments, references, async_question, async_question_replies, reply) =
                    match context {
                        SteerRpcContext::Queued { item, reply } => {
                            self.turn.queued_correlation_ids.remove(&item.id);

                            (
                                item.text,
                                item.attachments,
                                item.references,
                                None,
                                item.async_question_replies,
                                reply,
                            )
                        }
                        SteerRpcContext::Fresh {
                            text,
                            attachments,
                            references,
                            reply,
                        } => (
                            text,
                            attachments,
                            (!references.is_empty()).then_some(references),
                            None,
                            None,
                            reply,
                        ),
                        SteerRpcContext::AsyncQuestion {
                            request_id,
                            source_message_id,
                            reply_message,
                            replies,
                            reply,
                        } => (
                            reply_message,
                            Vec::new(),
                            None,
                            Some(AsyncQuestionSourceOwned {
                                message_id: source_message_id,
                                pending_request_id: Some(request_id),
                                replies: Vec::new(),
                            }),
                            (!replies.is_empty()).then_some(replies),
                            reply,
                        ),
                    };

                let item = Box::new(UserMessageItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn,
                    text,
                    text_bytes: None,
                    text_omitted: false,
                    attachments,
                    references,
                    async_question_replies: async_question_replies.filter(|list| !list.is_empty()),
                    created_at_ms,
                });

                self.publisher.finish_streaming_blocks();
                self.publisher.push_item(TranscriptItem::UserMessage(item));

                if let Some(source) = async_question {
                    self.settle_async_question(source);
                }

                self.publisher.flush();
                self.commit_state_change(true);
                self.queue_background_checkpoint(true, true);

                let _ = reply.send(Ok(()));
            }
            Ok(SteerOutcome::NoActiveTurn) => match context {
                SteerRpcContext::Queued { item, reply } => {
                    let _ = reply.send(self.fallback_submit_queued_item(item));
                }
                SteerRpcContext::Fresh {
                    text,
                    attachments,
                    references,
                    reply,
                } => {
                    let _ = reply.send(self.handle_submit_prompt(
                        text,
                        attachments,
                        references,
                        None,
                        None,
                    ));
                }
                SteerRpcContext::AsyncQuestion {
                    request_id,
                    source_message_id,
                    reply_message,
                    replies,
                    reply,
                } => {
                    let res = self.handle_submit_prompt(
                        reply_message,
                        Vec::new(),
                        Vec::new(),
                        Some(AsyncQuestionSourceOwned {
                            message_id: source_message_id,
                            pending_request_id: Some(request_id.clone()),
                            replies,
                        }),
                        None,
                    );

                    if res.is_err() {
                        self.handle_abort_async_question_submit(&request_id);
                    }

                    let _ = reply.send(res);
                }
            },
            Ok(SteerOutcome::Unsupported) => match context {
                SteerRpcContext::Queued { item, reply } => {
                    self.begin_cancel_and_steer(item, reply);
                }
                SteerRpcContext::Fresh {
                    text,
                    attachments,
                    references,
                    reply,
                } => {
                    let item = QueuedPromptItem {
                        id: Uuid::new_v4().to_string(),
                        text,
                        async_question_message_id: None,
                        async_question_replies: None,
                        attachments,
                        references: (!references.is_empty()).then_some(references),
                        created_at_ms: now_ms(),
                        editing: None,
                    };
                    self.begin_cancel_and_steer(item, reply);
                }
                SteerRpcContext::AsyncQuestion {
                    request_id,
                    source_message_id,
                    reply_message,
                    replies,
                    reply,
                } => {
                    let res = self.handle_submit_prompt(
                        reply_message,
                        Vec::new(),
                        Vec::new(),
                        Some(AsyncQuestionSourceOwned {
                            message_id: source_message_id,
                            pending_request_id: Some(request_id.clone()),
                            replies,
                        }),
                        None,
                    );

                    if res.is_err() {
                        self.handle_abort_async_question_submit(&request_id);
                    }

                    let _ = reply.send(res);
                }
            },
            Err(err) => match context {
                SteerRpcContext::Queued { item, reply } => {
                    self.queue.push_front(item);
                    self.sync_queue_slots();
                    self.publisher.flush();
                    self.commit_state_change(true);
                    let _ = reply.send(Err(err));
                }
                SteerRpcContext::Fresh { reply, .. } => {
                    let _ = reply.send(Err(err));
                }
                SteerRpcContext::AsyncQuestion {
                    request_id, reply, ..
                } => {
                    self.handle_abort_async_question_submit(&request_id);
                    let _ = reply.send(Err(err));
                }
            },
        }
    }

    fn begin_cancel_and_steer(
        &mut self,
        item: QueuedPromptItem,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        let client = match require_live_client(self) {
            Ok(client) => client,
            Err(err) => {
                self.turn.queued_correlation_ids.remove(&item.id);
                self.release_queued_item_reservation(&item);
                let _ = reply.send(Err(err));
                return;
            }
        };

        let phase = self.publisher.slots().phase;

        if matches!(phase, ChatPhase::Prompting | ChatPhase::AwaitingPermission)
            && self.turn.pending_steer.is_none()
        {
            if self.turn.waiting_for_background_work && !self.turn.turn_in_flight {
                self.abort_background_wait();
                self.cancel_reactive_and_background_timers();
                self.commit_state_change(true);
                let _ = reply.send(self.start_queued_item(item));
                return;
            }

            let external_chat_id = begin_cancel_for_steer(self, item, false);
            self.dispatch_cancel_for_pending_steer(client, external_chat_id, reply);
        } else {
            let _ = reply.send(self.fallback_submit_queued_item(item));
        }
    }

    fn dispatch_cancel_for_pending_steer(
        &self,
        client: SharedAgentClient,
        external_chat_id: ExternalChatId,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        let turn_gen = self.turn.turn_gen;
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let result = client.cancel_turn(external_chat_id).await;
            let _ = internal_tx.send(InternalEvent::CancelForSteerFinished {
                turn_gen,
                result,
                reply,
            });
        });
    }

    pub(super) fn handle_cancel_for_steer_finished(
        &mut self,
        turn_gen: u64,
        result: Result<(), ChatError>,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        if let Err(err) = result
            && turn_gen == self.turn.turn_gen
            && let Some(steered) = self.turn.pending_steer.take()
        {
            self.queue.push_front(steered);

            if self.publisher.slots().phase == ChatPhase::Cancelling
                && self.turn.active_turn_started_at_ms.is_some()
            {
                self.publisher
                    .replace_slot(ViewSlotDelta::Phase(ChatPhase::Prompting));
                self.summary_dirty = true;
            }

            self.sync_queue_slots();
            self.publisher.flush();
            self.commit_state_change(true);

            let _ = reply.send(Err(err));

            return;
        }

        let _ = reply.send(Ok(()));
    }
}
