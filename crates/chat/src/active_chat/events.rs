//! `ClientEvent` dispatch decomposed by domain (transcript, session metadata, subagents/background
//! tasks, and interactive prompts) and driven inline by `SessionSupervisor`.

use std::sync::Arc;

use gpui_tokio::spawn_blocking;
use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
use nmd_protocol::chat::{
    AssistantMessageItem, AsyncQuestionAttachment, BackgroundTaskStatus, BlobRef, ChatPhase,
    NoticeItem, NoticeLevel, NoticeType, PermissionOptionType, QueuePauseReason, SubagentStatus,
    TranscriptItem, TurnOutcome, ViewSlotPatch,
};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::mcp::normalize_mcp_server_key;
use uuid::Uuid;

use super::background_tasks::{rebind_background_task, upsert_artifact, upsert_background_task};
use super::checkpoint::apply_metrics_update;
use super::config::extract_selected_model_and_thought;
use super::domain_events::{SessionDomainEvent, question_attention_body};
use super::inline_images::{persist_inline_images, take_transcript_event_images};
use super::interactions::{PendingPermission, PendingQuestion, PendingQuestionChannel, PendingUrl};
use super::supervisor::{
    InternalEvent, SessionSupervisor, SettleBackgroundWorkPolicy, SettleCheckpointPolicy,
    SettleDomainEventPolicy, SettleInteractionPolicy, SettleQueuePolicy, SettleTurnPolicy,
};
use super::{REACTIVE_AFTER_TASK_SETTLE_MS, ReactiveSettleAction};
use crate::agent_client::{
    ClientEvent, InlineImageSource, PermissionDecision, TranscriptEvent, TranscriptTarget,
    TurnCheckpointType, normalize_chat_title,
};
use crate::host_events::HostAttentionType;
use crate::mcp_approvals::{find_native_mcp_allow_option_id, inject_client_mcp_permission_options};
use crate::subagent_coordinator::SubagentRehydration;
use crate::time::now_ms;
use crate::transcript_reducer::ReducerOutcome;

#[derive(Default)]
struct EventEffects {
    flush_immediately: bool,
    schedule_coalesced_flush: bool,
    checkpoint_needed: bool,
    auto_title_persist: Option<(ChatId, String, Option<u64>)>,
    reactive_settle_action: ReactiveSettleAction,
    ensure_bg_poller: bool,
}

impl EventEffects {
    fn merge_reducer_outcome(&mut self, outcome: ReducerOutcome) {
        self.flush_immediately |= outcome.flush_immediately;
        self.schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
        self.checkpoint_needed |= outcome.checkpoint_needed;
    }
}

impl SessionSupervisor {
    pub(super) async fn drain_client_events_inline(&mut self) {
        while let Some(event) = self.client_rx.as_mut().and_then(|rx| rx.try_recv().ok()) {
            self.handle_client_event(event).await;
        }
    }

    pub(super) async fn handle_client_event(&mut self, mut event: ClientEvent) {
        if self.checkpoint.allow_local_watermark_sync {
            self.note_local_external_activity();
        }

        if let ClientEvent::Disconnected { reason } = event {
            if !self.conn.closed {
                self.apply_disconnect_event(reason, now_ms());
            }
            return;
        }

        let persisted_images = persist_event_images(&self.blobs, &self.cwd, &mut event).await;
        let subagent_rehydration = self.prepare_subagent_event_rehydration(&event).await;

        if self.conn.closed {
            return;
        }

        let mut effects = EventEffects::default();
        let now = now_ms();

        dispatch_client_event(
            self,
            event,
            persisted_images,
            subagent_rehydration,
            now,
            &mut effects,
        );

        let mut flushed_now = false;

        if effects.flush_immediately {
            self.cancel_flush();
            self.publisher.flush();
            flushed_now = true;
        } else if effects.schedule_coalesced_flush && self.flush_timer.is_none() {
            if self.coalesce_ms == 0 {
                self.publisher.flush();
                flushed_now = true;
            } else {
                self.schedule_flush(self.coalesce_ms);
            }
        }

        if effects.ensure_bg_poller {
            self.ensure_background_poller();
        }

        self.apply_reactive_settle_action(effects.reactive_settle_action);
        self.commit_state_change(flushed_now);

        if effects.checkpoint_needed {
            self.queue_background_checkpoint(false, true);
        } else {
            let pending_evicted = self.subagent.subagents.take_pending_evicted_persists();
            self.spawn_flush_subagent_persists(pending_evicted);

            if let Some((chat_id, title, updated_at_ms)) = effects.auto_title_persist {
                let ts = updated_at_ms.unwrap_or_else(now_ms);
                let _ = self
                    .db
                    .write(move |db| db.update_chat_auto_title(&chat_id, &title, ts))
                    .await;
                self.emit_summary_changed();
            }

            self.maybe_schedule_idle_watermark_followup();
        }
    }

    async fn prepare_subagent_event_rehydration(
        &mut self,
        event: &ClientEvent,
    ) -> SubagentRehydration {
        match event {
            ClientEvent::SubagentUpserted(delta)
                if delta
                    .initial_prompt
                    .as_deref()
                    .is_some_and(|prompt| !prompt.trim().is_empty()) =>
            {
                self.rehydrate_subagent_window_if_needed(&delta.subagent_id, true)
                    .await
            }
            ClientEvent::Transcript {
                target: TranscriptTarget::Subagent { subagent_id, .. },
                ..
            } => {
                self.rehydrate_subagent_window_if_needed(subagent_id, false)
                    .await
            }
            ClientEvent::SubagentRebound {
                from_subagent_id,
                to_subagent_id,
            } => {
                self.prepare_db_for_subagent_rebind(from_subagent_id, to_subagent_id)
                    .await;
                SubagentRehydration::NotNeeded
            }
            _ => SubagentRehydration::NotNeeded,
        }
    }

    fn maybe_schedule_idle_watermark_followup(&self) {
        if !self.should_sync_external_watermark()
            || self.watermark_followup.is_some()
            || self.conn.closed
            || self.conn.client.is_none()
            || self.publisher.slots().phase.is_working()
        {
            return;
        }

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let has_external_file = db
                .read(move |db| {
                    Ok(db
                        .get_chat(&chat_id)?
                        .and_then(|record| record.backend_meta.external_import)
                        .and_then(|meta| meta.file_path)
                        .is_some())
                })
                .await
                .unwrap_or(false);

            if has_external_file {
                let _ = internal_tx.send(InternalEvent::ScheduleExternalWatermarkIfIdle);
            }
        });
    }
}

async fn persist_event_images(
    blobs: &Arc<BlobStore>,
    cwd: &str,
    event: &mut ClientEvent,
) -> Vec<BlobRef> {
    let raw_images = match event {
        ClientEvent::Transcript { event: inner, .. } => take_transcript_event_images(inner),
        _ => Vec::new(),
    };

    if raw_images.is_empty() {
        return Vec::new();
    }

    let needs_cwd = raw_images
        .iter()
        .any(|src| matches!(src, InlineImageSource::LocalFile { .. }));
    let blobs = Arc::clone(blobs);
    let cwd = needs_cwd.then(|| cwd.to_owned());

    spawn_blocking(move || persist_inline_images(&blobs, &raw_images, cwd.as_deref()))
        .await
        .unwrap_or_default()
}

fn dispatch_client_event(
    sup: &mut SessionSupervisor,
    event: ClientEvent,
    persisted_images: Vec<BlobRef>,
    subagent_rehydration: SubagentRehydration,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::Transcript {
            target: TranscriptTarget::Main,
            event,
        } => {
            apply_transcript_event(sup, event, persisted_images, now, effects);
        }
        ClientEvent::Transcript {
            target:
                TranscriptTarget::Subagent {
                    subagent_id,
                    parent_subagent_id,
                },
            event,
        } => {
            apply_subagent_transcript_event(
                sup,
                subagent_id,
                parent_subagent_id,
                event,
                persisted_images,
                subagent_rehydration,
                now,
                effects,
            );
        }
        ClientEvent::ToolInputDelta { delta } => {
            let metrics_update = sup
                .turn
                .metrics_tracker
                .record_tool_input_chunk(&delta, now);
            apply_metrics_update(sup, metrics_update, &mut effects.flush_immediately);
        }
        ClientEvent::ContextCompacted { message } => {
            apply_context_compacted(sup, message, now, effects);
        }
        ClientEvent::PlanUpdated(_)
        | ClientEvent::TurnFocusUpdated { .. }
        | ClientEvent::ArtifactUpserted(_)
        | ClientEvent::CommandsUpdated(_)
        | ClientEvent::ConfigOptionsUpdated(_)
        | ClientEvent::ModeChanged { .. }
        | ClientEvent::SessionInfoUpdated { .. }
        | ClientEvent::UsageUpdated(_)
        | ClientEvent::ContextCompositionUpdated(_)
        | ClientEvent::SessionStatsUpdated(_)
        | ClientEvent::TurnUsageMetrics(_)
        | ClientEvent::TurnCheckpointRecorded { .. } => {
            apply_session_meta_event(sup, event, now, effects);
        }
        ClientEvent::SubagentUpserted(_)
        | ClientEvent::SubagentRebound { .. }
        | ClientEvent::BackgroundTaskUpserted(_)
        | ClientEvent::BackgroundTaskRebound { .. } => {
            apply_subagent_and_bg_event(sup, event, subagent_rehydration, now, effects);
        }
        ClientEvent::PermissionRequested { .. }
        | ClientEvent::QuestionRequested { .. }
        | ClientEvent::AsyncQuestionMessage { .. }
        | ClientEvent::AsyncQuestionsAnswered { .. }
        | ClientEvent::UrlRequested { .. }
        | ClientEvent::UrlCompleted { .. } => {
            apply_interaction_event(sup, event, now, effects);
        }
        ClientEvent::Disconnected { .. } => {}
    }
}

fn apply_transcript_event(
    sup: &mut SessionSupervisor,
    event: TranscriptEvent,
    persisted_images: Vec<BlobRef>,
    now: u64,
    effects: &mut EventEffects,
) {
    if matches!(
        event,
        TranscriptEvent::UserMessage { .. } | TranscriptEvent::Notice { .. }
    ) {
        return;
    }

    if matches!(event, TranscriptEvent::AssistantImage(_)) && persisted_images.is_empty() {
        return;
    }

    let is_tool = matches!(
        event,
        TranscriptEvent::ToolCallStarted { .. } | TranscriptEvent::ToolCallUpdated(_)
    );

    match &event {
        TranscriptEvent::AssistantTextDelta(delta) => {
            effects.reactive_settle_action =
                sup.note_reactive_model_activity(now, &mut effects.flush_immediately);
            let metrics_update = sup.turn.metrics_tracker.record_model_text_chunk(delta, now);
            apply_metrics_update(sup, metrics_update, &mut effects.flush_immediately);
        }
        TranscriptEvent::AssistantImage(_) => {
            effects.reactive_settle_action =
                sup.note_reactive_model_activity(now, &mut effects.flush_immediately);
        }
        TranscriptEvent::ThoughtTextDelta(delta) => {
            effects.reactive_settle_action =
                sup.note_reactive_model_activity(now, &mut effects.flush_immediately);
            let metrics_update = sup
                .turn
                .metrics_tracker
                .record_thought_text_chunk(delta, now);
            apply_metrics_update(sup, metrics_update, &mut effects.flush_immediately);
        }
        TranscriptEvent::ToolCallStarted { .. } => {
            let metrics_update = sup.turn.metrics_tracker.record_tool_call_activity(now);
            apply_metrics_update(sup, metrics_update, &mut effects.flush_immediately);
        }
        TranscriptEvent::ToolCallUpdated(_)
        | TranscriptEvent::UserMessage { .. }
        | TranscriptEvent::Notice { .. } => {}
    }

    let outcome = sup.publisher.apply_event(event, persisted_images, now);

    if is_tool {
        sup.sync_metrics_external_wait(now);
        effects.reactive_settle_action =
            sup.note_reactive_model_activity(now, &mut effects.flush_immediately);
    }

    effects.merge_reducer_outcome(outcome);
}

fn apply_context_compacted(
    sup: &mut SessionSupervisor,
    message: Option<String>,
    now: u64,
    effects: &mut EventEffects,
) {
    sup.publisher.finish_streaming_blocks();
    let turn = sup.publisher.turn_counter().max(1);

    let already_trailing_compacted = matches!(
        sup.publisher.items().last(),
        Some(TranscriptItem::Notice(notice))
            if notice.notice_type == NoticeType::ContextCompacted && notice.turn == turn
    );

    if !already_trailing_compacted {
        let text = message
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .unwrap_or("Conversation compacted")
            .to_string();

        sup.publisher
            .push_item(TranscriptItem::Notice(Box::new(NoticeItem {
                id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                turn,
                level: NoticeLevel::Info,
                notice_type: NoticeType::ContextCompacted,
                message: text,
                created_at_ms: now,
            })));

        effects.flush_immediately = true;
        effects.checkpoint_needed = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_subagent_transcript_event(
    sup: &mut SessionSupervisor,
    subagent_id: SubagentId,
    parent_subagent_id: Option<SubagentId>,
    event: TranscriptEvent,
    persisted_images: Vec<BlobRef>,
    subagent_rehydration: SubagentRehydration,
    now: u64,
    effects: &mut EventEffects,
) {
    let main_turn = sup.publisher.turn_counter();
    let is_new_subagent = sup.subagent.subagents.get_summary(&subagent_id).is_none();

    sup.subagent.subagents.apply_transcript_event(
        &subagent_id,
        parent_subagent_id,
        event,
        persisted_images,
        main_turn,
        now,
        &mut sup.publisher,
        subagent_rehydration,
    );

    if is_new_subagent {
        sup.summary_dirty = true;
    }

    effects.schedule_coalesced_flush = true;
}

fn apply_session_meta_event(
    sup: &mut SessionSupervisor,
    event: ClientEvent,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::PlanUpdated(steps) => {
            sup.turn.turn_plan_updated = !steps.is_empty();
            sup.publisher.replace_slot(ViewSlotPatch::Plan(steps));
            sup.summary_dirty = true;
            effects.flush_immediately = true;
        }
        ClientEvent::TurnFocusUpdated { label } => {
            let normalized = label
                .map(|raw| raw.trim().to_string())
                .filter(|text| !text.is_empty());
            sup.publisher
                .replace_slot(ViewSlotPatch::TurnFocus(normalized));
            effects.flush_immediately = true;
        }
        ClientEvent::ArtifactUpserted(artifact) => {
            upsert_artifact(sup, artifact, now);
            effects.flush_immediately = true;
            effects.checkpoint_needed = true;
        }
        ClientEvent::CommandsUpdated(commands) => {
            sup.publisher
                .replace_slot(ViewSlotPatch::Commands(commands));
            effects.flush_immediately = true;
        }
        ClientEvent::ConfigOptionsUpdated(options) => {
            sup.set_config_options(options);
            let (active_model, active_thought) =
                extract_selected_model_and_thought(&sup.publisher.slots().config_options);
            sup.config
                .thought_level_tracker
                .seed_if_absent(active_model.as_deref(), active_thought.as_deref());
            effects.flush_immediately = true;
        }
        ClientEvent::ModeChanged { mode_id } => {
            sup.apply_mode_changed(mode_id);
            effects.flush_immediately = true;
        }
        ClientEvent::SessionInfoUpdated {
            title: Some(raw_title),
            updated_at_ms,
        } => {
            let normalized = normalize_chat_title(&raw_title);

            if !normalized.is_empty() && sup.config.auto_title != normalized {
                sup.config.auto_title = normalized.clone();

                if sup.config.custom_title.is_none() && sup.publisher.slots().title != normalized {
                    sup.publisher
                        .replace_slot(ViewSlotPatch::Title(normalized.clone()));
                    sup.summary_dirty = true;
                    effects.flush_immediately = true;
                }

                effects.auto_title_persist = Some((sup.chat_id.clone(), normalized, updated_at_ms));
            }
        }
        ClientEvent::SessionInfoUpdated { title: None, .. } => {}
        ClientEvent::UsageUpdated(usage) => {
            sup.publisher
                .replace_slot(ViewSlotPatch::Usage(Some(usage)));
            effects.schedule_coalesced_flush = true;
        }
        ClientEvent::ContextCompositionUpdated(composition) => {
            sup.publisher
                .replace_slot(ViewSlotPatch::ContextComposition(composition));
            effects.schedule_coalesced_flush = true;
        }
        ClientEvent::SessionStatsUpdated(stats) => {
            sup.publisher
                .replace_slot(ViewSlotPatch::SessionStats(Some(stats)));
            effects.schedule_coalesced_flush = true;
        }
        ClientEvent::TurnUsageMetrics(sample) => {
            let metrics_update = sup.turn.metrics_tracker.record_usage_sample(&sample, now);
            apply_metrics_update(sup, metrics_update, &mut effects.flush_immediately);
        }
        ClientEvent::TurnCheckpointRecorded { ty, id } => {
            let turn = sup.publisher.turn_counter();

            if turn > 0 && !id.trim().is_empty() {
                let entry = sup.checkpoint.turn_checkpoints.entry(turn).or_default();

                let changed = match ty {
                    TurnCheckpointType::UserMessage if entry.user_message_id.is_none() => {
                        entry.user_message_id = Some(id);
                        true
                    }
                    TurnCheckpointType::AssistantMessage
                        if entry.assistant_message_id.as_deref() != Some(id.as_str()) =>
                    {
                        entry.assistant_message_id = Some(id);
                        true
                    }
                    TurnCheckpointType::RemoteTurn if entry.remote_turn_id.is_none() => {
                        entry.remote_turn_id = Some(id);
                        true
                    }
                    _ => false,
                };

                effects.checkpoint_needed |= changed;
            }
        }
        _ => {}
    }
}

fn apply_subagent_and_bg_event(
    sup: &mut SessionSupervisor,
    event: ClientEvent,
    subagent_rehydration: SubagentRehydration,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::SubagentUpserted(delta) => {
            let is_terminal = delta.status.is_some_and(SubagentStatus::is_terminal);

            let prev_terminal = sup
                .subagent
                .subagents
                .get_summary(&delta.subagent_id)
                .is_some_and(|summary| summary.status.is_terminal());

            let main_turn = sup.publisher.turn_counter();

            let summary = sup.subagent.subagents.upsert(
                delta,
                main_turn,
                now,
                &mut sup.publisher,
                subagent_rehydration,
            );

            sup.summary_dirty = true;

            if !prev_terminal && summary.status.is_terminal() {
                sup.push_domain_event(SessionDomainEvent::SubagentSettled {
                    subagent_id: summary.subagent_id,
                    status: summary.status,
                });
            }

            sup.sync_metrics_external_wait(now);
            effects.reactive_settle_action = sup.note_background_work_updated();
            effects.ensure_bg_poller |= sup.should_poll_background_work();
            effects.flush_immediately = true;
            effects.checkpoint_needed |= is_terminal;
        }
        ClientEvent::SubagentRebound {
            from_subagent_id,
            to_subagent_id,
        } => {
            let resolved_label = sup.subagent.subagents.rebind(
                &from_subagent_id,
                &to_subagent_id,
                now,
                &mut sup.publisher,
            );

            sup.summary_dirty = true;

            sup.rebind_pending_interaction_subagent(
                &from_subagent_id,
                &to_subagent_id,
                resolved_label.as_deref(),
            );

            effects.flush_immediately = true;
            effects.checkpoint_needed = true;
        }
        ClientEvent::BackgroundTaskUpserted(task) => {
            upsert_background_task(sup, task, now);
            sup.sync_metrics_external_wait(now);
            effects.reactive_settle_action = sup.note_background_work_updated();
            effects.ensure_bg_poller |= sup.should_poll_background_work();
            effects.flush_immediately = true;
        }
        ClientEvent::BackgroundTaskRebound {
            from_task_id,
            to_task_id,
        } => {
            rebind_background_task(sup, &from_task_id, &to_task_id);
            sup.sync_metrics_external_wait(now);
            effects.reactive_settle_action = sup.note_background_work_updated();
            effects.flush_immediately = true;
        }
        _ => {}
    }
}

fn apply_interaction_event(
    sup: &mut SessionSupervisor,
    event: ClientEvent,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::PermissionRequested {
            mut prompt,
            responder,
        } => {
            sup.stamp_subagent_attribution(prompt.subagent_id.as_ref(), &mut prompt.subagent_label);

            if sup.config.full_access_active
                && let Some(allow_opt) = prompt
                    .options
                    .iter()
                    .find(|opt| opt.option_type == PermissionOptionType::AllowAlways)
                    .or_else(|| {
                        prompt
                            .options
                            .iter()
                            .find(|opt| opt.option_type == PermissionOptionType::AllowOnce)
                    })
            {
                let _ = responder.send(PermissionDecision::Selected {
                    option_id: allow_opt.option_id.clone(),
                });
                return;
            }

            let mut mcp_native_allow_option_id = None;

            if !prompt.is_question
                && let Some(mcp_target) = prompt.mcp_target.as_ref()
                && let Some(native_allow_id) = find_native_mcp_allow_option_id(&prompt.options)
            {
                let server_key = normalize_mcp_server_key(&mcp_target.server_name);

                let already_allowed = sup.should_auto_allow_all_mcp()
                    || server_key.as_deref().is_some_and(|key| {
                        sup.interaction.session_allowed_mcp_servers.contains(key)
                            || sup
                                .interaction
                                .mcp_approvals
                                .as_ref()
                                .is_some_and(|store| store.lock().is_always_allowed(key))
                    });

                if already_allowed {
                    let _ = responder.send(PermissionDecision::Selected {
                        option_id: native_allow_id,
                    });
                    return;
                }

                prompt.options = inject_client_mcp_permission_options(prompt.options);
                mcp_native_allow_option_id = Some(native_allow_id);
            }

            sup.turn.metrics_tracker.pause_generation(now);

            let attention_ty = if prompt.is_question {
                HostAttentionType::QuestionAsked
            } else {
                HostAttentionType::ApprovalNeeded
            };

            let attention_body = prompt.title.clone();

            sup.interaction
                .interactions
                .permissions
                .push(PendingPermission {
                    prompt,
                    mcp_native_allow_option_id,
                    responder,
                });

            sup.sync_pending_slots();

            sup.push_domain_event(SessionDomainEvent::InteractionRequested {
                ty: attention_ty,
                title_suffix: "Approval needed",
                body: attention_body,
            });

            effects.reactive_settle_action = ReactiveSettleAction::Cancel;
            effects.flush_immediately = true;
        }
        ClientEvent::QuestionRequested {
            mut prompt,
            responder,
        } => {
            sup.stamp_subagent_attribution(prompt.subagent_id.as_ref(), &mut prompt.subagent_label);

            if prompt.blocks_turn() {
                sup.turn.metrics_tracker.pause_generation(now);
                effects.reactive_settle_action = ReactiveSettleAction::Cancel;
            }

            let attention_body = question_attention_body(&prompt);

            sup.interaction
                .interactions
                .questions
                .push(PendingQuestion {
                    prompt,
                    channel: PendingQuestionChannel::Blocking(responder),
                });

            sup.sync_pending_slots();

            sup.push_domain_event(SessionDomainEvent::InteractionRequested {
                ty: HostAttentionType::QuestionAsked,
                title_suffix: "Question",
                body: attention_body,
            });

            effects.flush_immediately = true;
        }
        ClientEvent::AsyncQuestionMessage {
            message_id,
            text,
            prompt,
        } => {
            effects.reactive_settle_action =
                sup.note_reactive_model_activity(now, &mut effects.flush_immediately);
            sup.publisher.finish_streaming_blocks();
            let turn = sup.publisher.turn_counter().max(1);

            let item = AssistantMessageItem {
                id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                turn,
                text,
                images: None,
                async_questions: Some(AsyncQuestionAttachment {
                    message_id: message_id.clone(),
                    questions: prompt.questions.clone(),
                }),
                streaming: false,
                created_at_ms: now,
            };
            sup.publisher
                .push_item(TranscriptItem::AssistantMessage(Box::new(item)));

            let already_answered =
                sup.is_async_question_message_answered(&message_id, prompt.questions.len());

            let already_pending = sup
                .interaction
                .interactions
                .questions
                .iter()
                .any(|entry| entry.prompt.question_request_id == prompt.question_request_id);

            if !already_answered && !already_pending {
                let attention_body = question_attention_body(&prompt);

                sup.interaction
                    .interactions
                    .questions
                    .push(PendingQuestion {
                        prompt,
                        channel: PendingQuestionChannel::Async {
                            source_message_id: message_id,
                            submitting: false,
                        },
                    });

                sup.sync_pending_slots();

                sup.push_domain_event(SessionDomainEvent::InteractionRequested {
                    ty: HostAttentionType::QuestionAsked,
                    title_suffix: "Question",
                    body: attention_body,
                });
            }

            effects.flush_immediately = true;
            effects.checkpoint_needed = true;
        }
        ClientEvent::AsyncQuestionsAnswered { question_item_ids } => {
            sup.record_answered_async_question_ids(&question_item_ids);
            if sup.prune_answered_async_questions() {
                sup.sync_pending_slots();
                effects.flush_immediately = true;
            }
        }
        ClientEvent::UrlRequested {
            mut prompt,
            responder,
        } => {
            sup.stamp_subagent_attribution(prompt.subagent_id.as_ref(), &mut prompt.subagent_label);
            sup.turn.metrics_tracker.pause_generation(now);

            let attention_body = prompt.message.clone();

            sup.interaction
                .interactions
                .urls
                .push(PendingUrl { prompt, responder });
            sup.sync_pending_slots();

            sup.push_domain_event(SessionDomainEvent::InteractionRequested {
                ty: HostAttentionType::QuestionAsked,
                title_suffix: "Action required",
                body: attention_body,
            });

            effects.reactive_settle_action = ReactiveSettleAction::Cancel;
            effects.flush_immediately = true;
        }
        ClientEvent::UrlCompleted { elicitation_id } => {
            sup.interaction
                .interactions
                .urls
                .retain(|entry| entry.prompt.elicitation_id != elicitation_id);
            sup.sync_metrics_external_wait(now);
            sup.sync_pending_slots();

            if let Some((epoch, delay_ms)) = sup.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
            {
                effects.reactive_settle_action = ReactiveSettleAction::Schedule { epoch, delay_ms };
            }

            effects.flush_immediately = true;
        }
        _ => {}
    }
}

impl SessionSupervisor {
    fn apply_disconnect_event(&mut self, reason: String, now: u64) {
        let prev_phase = self.publisher.slots().phase;

        let was_in_turn = self.has_active_turn() || prev_phase.is_active_turn();

        let (target_phase, push_turn_status, domain_event, notify_prompt_injector) =
            if self.conn.tearing_down {
                (None, false, SettleDomainEventPolicy::None, false)
            } else {
                self.publisher.finish_streaming_blocks();
                let disconnect_turn = self.publisher.turn_counter().max(1);
                self.publisher
                    .replace_slot(ViewSlotPatch::LastError(Some(reason.clone())));

                self.publisher
                    .push_item(TranscriptItem::Notice(Box::new(NoticeItem {
                        id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                        turn: disconnect_turn,
                        level: NoticeLevel::Error,
                        notice_type: NoticeType::General,
                        message: reason.clone(),
                        created_at_ms: now,
                    })));

                if was_in_turn {
                    (
                        Some(ChatPhase::Error),
                        true,
                        SettleDomainEventPolicy::TurnSettled {
                            emit_attention: true,
                        },
                        true,
                    )
                } else {
                    let event = if prev_phase != ChatPhase::Error {
                        SettleDomainEventPolicy::ErrorEntered {
                            message: Some(reason),
                        }
                    } else {
                        SettleDomainEventPolicy::None
                    };

                    (Some(ChatPhase::Error), false, event, false)
                }
            };

        self.settle_turn(
            TurnOutcome::Error,
            SettleTurnPolicy {
                target_phase,
                interactions: SettleInteractionPolicy::CancelAll,
                background_work: SettleBackgroundWorkPolicy::Settle {
                    bg_status: BackgroundTaskStatus::Stopped,
                    subagent_status: SubagentStatus::Unknown,
                    only_non_background_subagents: false,
                },
                abort_in_flight_tasks: true,
                bump_turn_gen: true,
                clear_client: true,
                push_turn_status,
                explicit_started_at_ms: None,
                ended_at_ms: now,
                queue: SettleQueuePolicy::PauseRequeueSteer(QueuePauseReason::Error),
                domain_event,
                notify_prompt_injector,
                checkpoint: SettleCheckpointPolicy::Explicit {
                    schedule_followup: true,
                },
                await_post_settle: false,
            },
        );
    }
}
