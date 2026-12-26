//! `ClientEvent` dispatch decomposed by domain (transcript, session metadata, subagents/background
//! tasks, and interactive prompts) and driven inline by `SessionSupervisorActor`.

use std::mem;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui_tokio::spawn_blocking;
use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_protocol::chat::{
    AssistantMessageItem, AsyncQuestionAttachment, BackgroundTaskStatus, BlobRef, ChatPhase,
    NoticeItem, NoticeLevel, NoticeType, PermissionOptionType, SubagentStatus, TranscriptItem,
    TurnOutcome, ViewSlotPatch,
};
use nmd_storage::mcp::normalize_mcp_server_key;
use uuid::Uuid;

use super::background_tasks::{rebind_background_task, upsert_artifact, upsert_background_task};
use super::checkpoint::apply_metrics_update;
use super::config::extract_selected_model_and_thought;
use super::inline_images::{persist_inline_images, take_transcript_event_images};
use super::interactions::{PendingPermission, PendingQuestion, PendingQuestionChannel, PendingUrl};
use super::supervisor::{SupervisorCmd, SupervisorLocal};
use super::{ActiveChat, ChatCore, REACTIVE_AFTER_TASK_SETTLE_MS, ReactiveSettleAction};
use crate::agent_client::{
    ClientEvent, InlineImageSource, PermissionDecision, TranscriptEvent, TurnCheckpointType,
    normalize_chat_title,
};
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
    cancel_bg_poller: bool,
}

impl EventEffects {
    fn merge_reducer_outcome(&mut self, outcome: ReducerOutcome) {
        self.flush_immediately |= outcome.flush_immediately;
        self.schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
        self.checkpoint_needed |= outcome.checkpoint_needed;
    }
}

impl ActiveChat {
    pub(super) async fn drain_pending_events(&self) {
        let _ = self
            .request_supervisor(|reply| SupervisorCmd::DrainEvents { reply })
            .await;
    }

    pub(super) async fn handle_client_event(
        self: &Arc<Self>,
        mut event: ClientEvent,
        local: &mut SupervisorLocal,
    ) {
        if self
            .external_sync
            .allow_local_watermark_sync
            .load(Ordering::Relaxed)
        {
            self.note_local_external_activity();
        }

        let persisted_images = self.persist_event_images(&mut event).await;
        let subagent_rehydration = self.prepare_subagent_event_rehydration(&event).await;

        let mut effects = EventEffects::default();
        let mut pending_evicted_subagents = Vec::new();
        let mut schedule_flush_delay_ms: Option<u64> = None;

        {
            let mut core = self.lock_core_mut();

            if core.closed {
                return;
            }

            let now = now_ms();

            dispatch_client_event(
                &mut core,
                &self.chat_id,
                event,
                persisted_images,
                subagent_rehydration,
                now,
                &mut effects,
            );

            if effects.flush_immediately {
                core.flush_scheduled = false;
                core.publisher.flush();
            } else if effects.schedule_coalesced_flush && !core.flush_scheduled {
                let delay_ms = self.coalesce_ms.load(Ordering::Relaxed);

                if delay_ms == 0 {
                    core.publisher.flush();
                } else {
                    core.flush_scheduled = true;
                    schedule_flush_delay_ms = Some(delay_ms);
                }
            }

            if !effects.checkpoint_needed {
                pending_evicted_subagents = core.subagents.take_pending_evicted_persists();
            }
        }

        if effects.flush_immediately {
            local.cancel_flush();
        } else if let Some(delay_ms) = schedule_flush_delay_ms {
            local.schedule_flush(delay_ms);
        }

        if effects.cancel_bg_poller {
            local.cancel_background_poller();
        } else if effects.ensure_bg_poller {
            local.ensure_background_poller();
        }

        match effects.reactive_settle_action {
            ReactiveSettleAction::None => {}
            ReactiveSettleAction::Cancel => local.cancel_reactive_settle(),
            ReactiveSettleAction::Schedule { epoch, delay_ms } => {
                local.schedule_reactive_settle(epoch, delay_ms);
            }
        }

        if effects.checkpoint_needed {
            self.execute_checkpoint_inline(false, true, local).await;
        } else {
            self.flush_subagent_persists(pending_evicted_subagents)
                .await;

            if let Some((chat_id, title, updated_at_ms)) = effects.auto_title_persist {
                let ts = updated_at_ms.unwrap_or_else(now_ms);
                let _ = self
                    .db
                    .write(move |db| db.update_chat_auto_title(&chat_id, &title, ts))
                    .await;
            }

            self.maybe_schedule_idle_watermark_followup(local).await;
        }
    }

    async fn persist_event_images(&self, event: &mut ClientEvent) -> Vec<BlobRef> {
        let raw_images = match event {
            ClientEvent::AssistantImage(source) => vec![source.clone()],
            ClientEvent::ToolCallUpdated(update) if !update.images.is_empty() => {
                mem::take(&mut update.images)
            }
            ClientEvent::SubagentTranscript { event: inner, .. } => {
                take_transcript_event_images(inner)
            }
            _ => Vec::new(),
        };

        if raw_images.is_empty() {
            return Vec::new();
        }

        let needs_cwd = raw_images
            .iter()
            .any(|src| matches!(src, InlineImageSource::LocalFile { .. }));
        let blobs = Arc::clone(&self.blobs);
        let cwd = needs_cwd.then(|| self.cwd.clone());

        spawn_blocking(move || persist_inline_images(&blobs, &raw_images, cwd.as_deref()))
            .await
            .unwrap_or_default()
    }

    async fn prepare_subagent_event_rehydration(&self, event: &ClientEvent) -> SubagentRehydration {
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
            ClientEvent::SubagentTranscript { subagent_id, .. } => {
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

    async fn maybe_schedule_idle_watermark_followup(&self, local: &mut SupervisorLocal) {
        if !self.should_sync_external_watermark() {
            return;
        }

        let idle_live_chat = {
            let snap = self.status_rx.borrow();
            (!snap.closed && snap.is_live && !snap.phase.is_working()).then(|| self.chat_id.clone())
        };

        let Some(chat_id) = idle_live_chat else {
            return;
        };

        let chat_id_read = chat_id.clone();

        let has_external_file = self
            .db
            .read(move |db| {
                Ok(db
                    .get_chat(&chat_id_read)?
                    .and_then(|record| record.backend_meta.external_import)
                    .and_then(|meta| meta.file_path)
                    .is_some())
            })
            .await
            .unwrap_or(false);

        if has_external_file {
            local.schedule_external_watermark(chat_id);
        }
    }
}

fn dispatch_client_event(
    core: &mut ChatCore,
    chat_id: &ChatId,
    event: ClientEvent,
    persisted_images: Vec<BlobRef>,
    subagent_rehydration: SubagentRehydration,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::AssistantTextDelta { .. }
        | ClientEvent::AssistantImage(_)
        | ClientEvent::ThoughtTextDelta { .. }
        | ClientEvent::ToolInputDelta { .. }
        | ClientEvent::ToolCallStarted { .. }
        | ClientEvent::ToolCallUpdated(_)
        | ClientEvent::ContextCompacted { .. } => {
            apply_transcript_event(core, event, persisted_images, now, effects);
        }
        ClientEvent::PlanUpdated(_)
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
            apply_session_meta_event(core, chat_id, event, now, effects);
        }
        ClientEvent::SubagentUpserted(_)
        | ClientEvent::SubagentTranscript { .. }
        | ClientEvent::SubagentRebound { .. }
        | ClientEvent::BackgroundTaskUpserted(_)
        | ClientEvent::BackgroundTaskRebound { .. } => {
            apply_subagent_and_bg_event(
                core,
                event,
                persisted_images,
                subagent_rehydration,
                now,
                effects,
            );
        }
        ClientEvent::PermissionRequested { .. }
        | ClientEvent::QuestionRequested { .. }
        | ClientEvent::AsyncQuestionMessage { .. }
        | ClientEvent::AsyncQuestionsAnswered { .. }
        | ClientEvent::UrlRequested { .. }
        | ClientEvent::UrlCompleted { .. } => {
            apply_interaction_event(core, event, now, effects);
        }
        ClientEvent::Disconnected { reason } => {
            apply_disconnect_event(core, reason, now, effects);
        }
    }
}

fn apply_transcript_event(
    core: &mut ChatCore,
    event: ClientEvent,
    persisted_images: Vec<BlobRef>,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::AssistantTextDelta { delta } => {
            effects.reactive_settle_action =
                core.note_reactive_model_activity(now, &mut effects.flush_immediately);
            let metrics_update = core.metrics_tracker.record_model_text_chunk(&delta, now);
            apply_metrics_update(core, metrics_update, &mut effects.flush_immediately);

            let outcome = core.publisher.apply_event(
                TranscriptEvent::AssistantTextDelta(delta),
                Vec::new(),
                now,
            );
            effects.merge_reducer_outcome(outcome);
        }
        ClientEvent::AssistantImage(source) => {
            if !persisted_images.is_empty() {
                effects.reactive_settle_action =
                    core.note_reactive_model_activity(now, &mut effects.flush_immediately);

                let outcome = core.publisher.apply_event(
                    TranscriptEvent::AssistantImage(source),
                    persisted_images,
                    now,
                );
                effects.merge_reducer_outcome(outcome);
            }
        }
        ClientEvent::ThoughtTextDelta { delta } => {
            effects.reactive_settle_action =
                core.note_reactive_model_activity(now, &mut effects.flush_immediately);
            let metrics_update = core.metrics_tracker.record_thought_text_chunk(&delta, now);
            apply_metrics_update(core, metrics_update, &mut effects.flush_immediately);

            let outcome = core.publisher.apply_event(
                TranscriptEvent::ThoughtTextDelta(delta),
                Vec::new(),
                now,
            );
            effects.merge_reducer_outcome(outcome);
        }
        ClientEvent::ToolInputDelta { delta } => {
            let metrics_update = core.metrics_tracker.record_tool_input_chunk(&delta, now);
            apply_metrics_update(core, metrics_update, &mut effects.flush_immediately);
        }
        ClientEvent::ToolCallStarted {
            tool_call_id,
            name,
            title,
            tool_kind,
            status,
            locations,
            input_text,
        } => {
            let metrics_update = core.metrics_tracker.record_tool_call_activity(now);
            apply_metrics_update(core, metrics_update, &mut effects.flush_immediately);

            let outcome = core.publisher.apply_event(
                TranscriptEvent::ToolCallStarted {
                    tool_call_id,
                    name,
                    title,
                    tool_kind,
                    status,
                    locations,
                    input_text,
                },
                Vec::new(),
                now,
            );

            core.sync_metrics_external_wait(now);
            effects.reactive_settle_action =
                core.note_reactive_model_activity(now, &mut effects.flush_immediately);
            effects.merge_reducer_outcome(outcome);
        }
        ClientEvent::ToolCallUpdated(update) => {
            let outcome = core.publisher.apply_event(
                TranscriptEvent::ToolCallUpdated(update),
                persisted_images,
                now,
            );

            core.sync_metrics_external_wait(now);
            effects.reactive_settle_action =
                core.note_reactive_model_activity(now, &mut effects.flush_immediately);
            effects.merge_reducer_outcome(outcome);
        }
        ClientEvent::ContextCompacted { message } => {
            core.publisher.finish_streaming_blocks();
            let turn = core.publisher.turn_counter().max(1);

            let already_trailing_compacted = matches!(
                core.publisher.items().last(),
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

                core.publisher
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
        _ => {}
    }
}

fn apply_session_meta_event(
    core: &mut ChatCore,
    chat_id: &ChatId,
    event: ClientEvent,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::PlanUpdated(steps) => {
            core.turn_plan_updated = !steps.is_empty();
            core.publisher.replace_slot(ViewSlotPatch::Plan(steps));
            effects.flush_immediately = true;
        }
        ClientEvent::ArtifactUpserted(artifact) => {
            upsert_artifact(core, artifact, now);
            effects.flush_immediately = true;
            effects.checkpoint_needed = true;
        }
        ClientEvent::CommandsUpdated(commands) => {
            core.publisher
                .replace_slot(ViewSlotPatch::Commands(commands));
            effects.flush_immediately = true;
        }
        ClientEvent::ConfigOptionsUpdated(options) => {
            core.set_config_options(options);
            let (active_model, active_thought) =
                extract_selected_model_and_thought(&core.publisher.slots().config_options);
            core.thought_level_tracker
                .seed_if_absent(active_model.as_deref(), active_thought.as_deref());
            effects.flush_immediately = true;
        }
        ClientEvent::ModeChanged { mode_id } => {
            if mode_id == "plan" {
                core.full_access_active = false;
            }

            let effective_mode = if core.full_access_active {
                "full-access".to_string()
            } else {
                mode_id
            };

            core.last_mode_id = Some(effective_mode.clone());
            let mut options = core.publisher.slots().config_options.clone();

            for opt in options.iter_mut().filter(|opt| opt.is_mode()) {
                opt.current_value = effective_mode.clone();
            }

            core.publisher
                .replace_slot(ViewSlotPatch::ConfigOptions(options));
            effects.flush_immediately = true;
        }
        ClientEvent::SessionInfoUpdated {
            title: Some(raw_title),
            updated_at_ms,
        } => {
            let normalized = normalize_chat_title(&raw_title);

            if !normalized.is_empty() && core.auto_title != normalized {
                core.auto_title = normalized.clone();

                if core.custom_title.is_none() && core.publisher.slots().title != normalized {
                    core.publisher
                        .replace_slot(ViewSlotPatch::Title(normalized.clone()));
                    effects.flush_immediately = true;
                }

                effects.auto_title_persist = Some((chat_id.clone(), normalized, updated_at_ms));
            }
        }
        ClientEvent::SessionInfoUpdated { title: None, .. } => {}
        ClientEvent::UsageUpdated(usage) => {
            core.publisher
                .replace_slot(ViewSlotPatch::Usage(Some(usage)));
            effects.schedule_coalesced_flush = true;
        }
        ClientEvent::ContextCompositionUpdated(composition) => {
            core.publisher
                .replace_slot(ViewSlotPatch::ContextComposition(composition));
            effects.schedule_coalesced_flush = true;
        }
        ClientEvent::SessionStatsUpdated(stats) => {
            core.publisher
                .replace_slot(ViewSlotPatch::SessionStats(Some(stats)));
            effects.schedule_coalesced_flush = true;
        }
        ClientEvent::TurnUsageMetrics(sample) => {
            let metrics_update = core.metrics_tracker.record_usage_sample(&sample, now);
            apply_metrics_update(core, metrics_update, &mut effects.flush_immediately);
        }
        ClientEvent::TurnCheckpointRecorded { ty, id } => {
            let turn = core.publisher.turn_counter();

            if turn > 0 && !id.trim().is_empty() {
                let entry = core.turn_checkpoints.entry(turn).or_default();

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
    core: &mut ChatCore,
    event: ClientEvent,
    persisted_images: Vec<BlobRef>,
    subagent_rehydration: SubagentRehydration,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::SubagentUpserted(delta) => {
            let is_terminal = delta.status.is_some_and(SubagentStatus::is_terminal);
            let main_turn = core.publisher.turn_counter();

            let ChatCore {
                publisher,
                subagents,
                ..
            } = core;
            subagents.upsert(delta, main_turn, now, publisher, subagent_rehydration);

            core.sync_metrics_external_wait(now);
            effects.reactive_settle_action = core.note_background_work_updated();
            effects.ensure_bg_poller |= core.should_poll_background_work();
            effects.flush_immediately = true;
            effects.checkpoint_needed |= is_terminal;
        }
        ClientEvent::SubagentTranscript {
            subagent_id,
            parent_subagent_id,
            event: inner,
        } => {
            let main_turn = core.publisher.turn_counter();

            let ChatCore {
                publisher,
                subagents,
                ..
            } = core;

            subagents.apply_transcript_event(
                &subagent_id,
                parent_subagent_id,
                inner,
                persisted_images,
                main_turn,
                now,
                publisher,
                subagent_rehydration,
            );

            effects.schedule_coalesced_flush = true;
        }
        ClientEvent::SubagentRebound {
            from_subagent_id,
            to_subagent_id,
        } => {
            let resolved_label = {
                let ChatCore {
                    publisher,
                    subagents,
                    ..
                } = core;
                subagents.rebind(&from_subagent_id, &to_subagent_id, now, publisher)
            };

            core.rebind_pending_interaction_subagent(
                &from_subagent_id,
                &to_subagent_id,
                resolved_label.as_deref(),
            );

            effects.flush_immediately = true;
            effects.checkpoint_needed = true;
        }
        ClientEvent::BackgroundTaskUpserted(task) => {
            upsert_background_task(core, task, now);
            core.sync_metrics_external_wait(now);
            effects.reactive_settle_action = core.note_background_work_updated();
            effects.ensure_bg_poller |= core.should_poll_background_work();
            effects.flush_immediately = true;
        }
        ClientEvent::BackgroundTaskRebound {
            from_task_id,
            to_task_id,
        } => {
            rebind_background_task(core, &from_task_id, &to_task_id);
            core.sync_metrics_external_wait(now);
            effects.reactive_settle_action = core.note_background_work_updated();
            effects.flush_immediately = true;
        }
        _ => {}
    }
}

fn apply_interaction_event(
    core: &mut ChatCore,
    event: ClientEvent,
    now: u64,
    effects: &mut EventEffects,
) {
    match event {
        ClientEvent::PermissionRequested {
            mut prompt,
            responder,
        } => {
            core.stamp_subagent_attribution(
                prompt.subagent_id.as_ref(),
                &mut prompt.subagent_label,
            );

            if core.full_access_active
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

                let already_allowed = core.should_auto_allow_all_mcp()
                    || server_key.as_deref().is_some_and(|key| {
                        core.session_allowed_mcp_servers.contains(key)
                            || core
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

            core.metrics_tracker.pause_generation(now);

            core.interactions.permissions.push(PendingPermission {
                prompt,
                mcp_native_allow_option_id,
                responder,
            });

            core.sync_pending_slots();
            effects.reactive_settle_action = ReactiveSettleAction::Cancel;
            effects.flush_immediately = true;
        }
        ClientEvent::QuestionRequested {
            mut prompt,
            responder,
        } => {
            core.stamp_subagent_attribution(
                prompt.subagent_id.as_ref(),
                &mut prompt.subagent_label,
            );

            if prompt.blocks_turn() {
                core.metrics_tracker.pause_generation(now);
                effects.reactive_settle_action = ReactiveSettleAction::Cancel;
            }

            core.interactions.questions.push(PendingQuestion {
                prompt,
                channel: PendingQuestionChannel::Blocking(responder),
            });
            core.sync_pending_slots();
            effects.flush_immediately = true;
        }
        ClientEvent::AsyncQuestionMessage {
            message_id,
            text,
            prompt,
        } => {
            effects.reactive_settle_action =
                core.note_reactive_model_activity(now, &mut effects.flush_immediately);
            core.publisher.finish_streaming_blocks();
            let turn = core.publisher.turn_counter().max(1);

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
            core.publisher
                .push_item(TranscriptItem::AssistantMessage(Box::new(item)));

            let already_answered =
                core.is_async_question_message_answered(&message_id, prompt.questions.len());

            let already_pending = core
                .interactions
                .questions
                .iter()
                .any(|entry| entry.prompt.question_request_id == prompt.question_request_id);

            if !already_answered && !already_pending {
                core.interactions.questions.push(PendingQuestion {
                    prompt,
                    channel: PendingQuestionChannel::Async {
                        source_message_id: message_id,
                        submitting: false,
                    },
                });

                core.sync_pending_slots();
            }

            effects.flush_immediately = true;
            effects.checkpoint_needed = true;
        }
        ClientEvent::AsyncQuestionsAnswered { question_item_ids } => {
            core.record_answered_async_question_ids(&question_item_ids);
            if core.prune_answered_async_questions() {
                core.sync_pending_slots();
                effects.flush_immediately = true;
            }
        }
        ClientEvent::UrlRequested {
            mut prompt,
            responder,
        } => {
            core.stamp_subagent_attribution(
                prompt.subagent_id.as_ref(),
                &mut prompt.subagent_label,
            );
            core.metrics_tracker.pause_generation(now);

            core.interactions
                .urls
                .push(PendingUrl { prompt, responder });
            core.sync_pending_slots();
            effects.reactive_settle_action = ReactiveSettleAction::Cancel;
            effects.flush_immediately = true;
        }
        ClientEvent::UrlCompleted { elicitation_id } => {
            core.interactions
                .urls
                .retain(|entry| entry.prompt.elicitation_id != elicitation_id);
            core.sync_metrics_external_wait(now);
            core.sync_pending_slots();

            if let Some((epoch, delay_ms)) =
                core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
            {
                effects.reactive_settle_action = ReactiveSettleAction::Schedule { epoch, delay_ms };
            }

            effects.flush_immediately = true;
        }
        _ => {}
    }
}

fn apply_disconnect_event(
    core: &mut ChatCore,
    reason: String,
    now: u64,
    effects: &mut EventEffects,
) {
    core.reset_active_turn_for_stop(
        BackgroundTaskStatus::Stopped,
        SubagentStatus::Unknown,
        TurnOutcome::Error,
        now,
    );

    effects.reactive_settle_action = ReactiveSettleAction::Cancel;
    effects.cancel_bg_poller = true;
    core.client = None;

    if !core.tearing_down {
        let disconnect_turn = core.publisher.turn_counter().max(1);
        core.publisher
            .replace_slot(ViewSlotPatch::LastError(Some(reason.clone())));

        core.publisher
            .push_item(TranscriptItem::Notice(Box::new(NoticeItem {
                id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                turn: disconnect_turn,
                level: NoticeLevel::Error,
                notice_type: NoticeType::General,
                message: reason,
                created_at_ms: now_ms(),
            })));

        core.publisher
            .replace_slot(ViewSlotPatch::Phase(ChatPhase::Error));
    }

    effects.flush_immediately = true;
    effects.checkpoint_needed = true;
}
