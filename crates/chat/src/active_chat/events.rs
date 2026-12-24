//! Client event stream pump, throttled metrics flushing, and `ClientEvent` reducer dispatch.

use std::mem;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_platform::blocking::spawn_blocking;
use nmd_protocol::chat::{
    AssistantMessageItem, AsyncQuestionAttachment, BackgroundTaskStatus, ChatPhase, NoticeItem,
    NoticeLevel, NoticeType, PermissionOptionType, SubagentStatus, TranscriptItem, TurnOutcome,
    ViewSlotPatch,
};
use nmd_storage::mcp::normalize_mcp_server_key;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;
use uuid::Uuid;

use super::background_tasks::{rebind_background_task, upsert_artifact, upsert_background_task};
use super::checkpoint::apply_metrics_update;
use super::config::{
    apply_client_full_access_overlay, config_options_have_native_full_access,
    extract_selected_model_and_thought,
};
use super::inline_images::{
    persist_inline_image, persist_inline_images, take_transcript_event_images,
};
use super::interactions::{PendingPermission, PendingQuestion, PendingQuestionChannel, PendingUrl};
use super::{ActiveChat, ChatCore, EventPump, REACTIVE_AFTER_TASK_SETTLE_MS, ReactiveSettleAction};
use crate::agent_client::{
    ClientEvent, InlineImageSource, PermissionDecision, TranscriptEvent, TurnCheckpointType,
    normalize_chat_title,
};
use crate::mcp_approvals::{find_native_mcp_allow_option_id, inject_client_mcp_permission_options};
use crate::metrics_tracker::MetricsUpdate;
use crate::time::now_ms;

impl ActiveChat {
    pub(super) async fn drain_pending_events(&self) {
        let sync_tx = self
            .tasks
            .lock()
            .pump
            .as_ref()
            .map(|pump| pump.sync_tx.clone());

        let Some(sync_tx) = sync_tx else {
            return;
        };

        let (ack_tx, ack_rx) = oneshot::channel();

        if sync_tx.send(ack_tx).is_ok() {
            let _ = ack_rx.await;
        }
    }

    pub(super) fn attach_event_stream(
        self: &Arc<Self>,
        mut rx: mpsc::UnboundedReceiver<ClientEvent>,
    ) {
        if let Ok(handle) = TokioHandle::try_current() {
            *self.tokio_handle.lock() = Some(handle);
        }

        let Some(runtime_handle) = self.resolve_tokio_handle() else {
            return;
        };

        let active = Arc::clone(self);

        let (sync_tx, mut sync_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();

        let task = runtime_handle.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    maybe_event = rx.recv() => {
                        match maybe_event {
                            Some(event) => active.handle_client_event(event).await,
                            None => break,
                        }
                    }

                    maybe_ack = sync_rx.recv() => {
                        let Some(ack) = maybe_ack else {
                            break;
                        };

                        while let Ok(event) = rx.try_recv() {
                            active.handle_client_event(event).await;
                        }

                        let _ = ack.send(());
                    }
                }
            }
        });

        self.tasks.lock().pump = Some(EventPump { task, sync_tx });
    }

    pub(super) async fn handle_client_event(self: &Arc<Self>, mut event: ClientEvent) {
        if self
            .external_sync
            .allow_local_watermark_sync
            .load(Ordering::Relaxed)
        {
            self.note_local_external_activity();
        }

        let mut flush_immediately = false;
        let mut schedule_coalesced_flush = false;
        let mut checkpoint_needed = false;
        let mut auto_title_persist: Option<(ChatId, String, Option<u64>)> = None;
        let mut reactive_settle_action = ReactiveSettleAction::None;
        let mut ensure_bg_poller = false;
        let mut cancel_bg_poller = false;

        let persisted_images = match &mut event {
            ClientEvent::AssistantImage(source) => {
                let blobs = Arc::clone(&self.blobs);
                let source = source.clone();

                let cwd =
                    matches!(source, InlineImageSource::LocalFile { .. }).then(|| self.cwd.clone());

                spawn_blocking(move || {
                    persist_inline_image(&blobs, &source, cwd.as_deref())
                        .into_iter()
                        .collect()
                })
                .await
                .unwrap_or_default()
            }
            ClientEvent::ToolCallUpdated(update) if !update.images.is_empty() => {
                let raw_images = mem::take(&mut update.images);

                let needs_cwd = raw_images
                    .iter()
                    .any(|src| matches!(src, InlineImageSource::LocalFile { .. }));

                let blobs = Arc::clone(&self.blobs);
                let cwd = needs_cwd.then(|| self.cwd.clone());

                spawn_blocking(move || persist_inline_images(&blobs, &raw_images, cwd.as_deref()))
                    .await
                    .unwrap_or_default()
            }
            ClientEvent::SubagentTranscript { event: inner, .. } => {
                let raw_images = take_transcript_event_images(inner);

                if raw_images.is_empty() {
                    Vec::new()
                } else {
                    let needs_cwd = raw_images
                        .iter()
                        .any(|src| matches!(src, InlineImageSource::LocalFile { .. }));

                    let blobs = Arc::clone(&self.blobs);
                    let cwd = needs_cwd.then(|| self.cwd.clone());

                    spawn_blocking(move || {
                        persist_inline_images(&blobs, &raw_images, cwd.as_deref())
                    })
                    .await
                    .unwrap_or_default()
                }
            }
            _ => Vec::new(),
        };

        let rehydrated_subagent_items = match &event {
            ClientEvent::SubagentUpserted(delta)
                if delta
                    .initial_prompt
                    .as_deref()
                    .is_some_and(|prompt| !prompt.trim().is_empty()) =>
            {
                self.rehydrate_subagent_items_if_needed(&delta.subagent_id, true)
                    .await
            }
            ClientEvent::SubagentTranscript { subagent_id, .. } => {
                self.rehydrate_subagent_items_if_needed(subagent_id, false)
                    .await
            }
            ClientEvent::SubagentRebound {
                from_subagent_id,
                to_subagent_id,
            } => {
                self.prepare_db_for_subagent_rebind(from_subagent_id, to_subagent_id)
                    .await;

                None
            }
            _ => None,
        };

        let mut pending_evicted_subagents = Vec::new();

        {
            let mut core = self.core.lock();

            if core.closed {
                return;
            }

            let now = now_ms();

            match event {
                ClientEvent::AssistantTextDelta { delta } => {
                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

                    let metrics_update = core.metrics_tracker.record_model_text_chunk(&delta, now);

                    apply_metrics_update(&mut core, metrics_update, &mut flush_immediately);

                    let outcome = core.publisher.apply_event(
                        TranscriptEvent::AssistantTextDelta(delta),
                        Vec::new(),
                        now,
                    );

                    flush_immediately |= outcome.flush_immediately;
                    schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                    checkpoint_needed |= outcome.checkpoint_needed;
                }
                ClientEvent::AssistantImage(source) => {
                    if !persisted_images.is_empty() {
                        reactive_settle_action =
                            core.note_reactive_model_activity(now, &mut flush_immediately);

                        let outcome = core.publisher.apply_event(
                            TranscriptEvent::AssistantImage(source),
                            persisted_images,
                            now,
                        );

                        flush_immediately |= outcome.flush_immediately;
                        schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                        checkpoint_needed |= outcome.checkpoint_needed;
                    }
                }
                ClientEvent::ThoughtTextDelta { delta } => {
                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

                    let metrics_update =
                        core.metrics_tracker.record_thought_text_chunk(&delta, now);

                    apply_metrics_update(&mut core, metrics_update, &mut flush_immediately);

                    let outcome = core.publisher.apply_event(
                        TranscriptEvent::ThoughtTextDelta(delta),
                        Vec::new(),
                        now,
                    );

                    flush_immediately |= outcome.flush_immediately;
                    schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                    checkpoint_needed |= outcome.checkpoint_needed;
                }
                ClientEvent::ToolInputDelta { delta } => {
                    let metrics_update = core.metrics_tracker.record_tool_input_chunk(&delta, now);

                    apply_metrics_update(&mut core, metrics_update, &mut flush_immediately);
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

                    apply_metrics_update(&mut core, metrics_update, &mut flush_immediately);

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

                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

                    flush_immediately |= outcome.flush_immediately;
                    schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                    checkpoint_needed |= outcome.checkpoint_needed;
                }
                ClientEvent::ToolCallUpdated(update) => {
                    let outcome = core.publisher.apply_event(
                        TranscriptEvent::ToolCallUpdated(update),
                        persisted_images,
                        now,
                    );

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

                    flush_immediately |= outcome.flush_immediately;
                    schedule_coalesced_flush |= outcome.schedule_coalesced_flush;
                    checkpoint_needed |= outcome.checkpoint_needed;
                }
                ClientEvent::PlanUpdated(steps) => {
                    core.turn_plan_updated = !steps.is_empty();

                    core.publisher.replace_slot(ViewSlotPatch::Plan(steps));

                    flush_immediately = true;
                }
                ClientEvent::ArtifactUpserted(artifact) => {
                    upsert_artifact(&mut core, artifact, now);

                    flush_immediately = true;
                    checkpoint_needed = true;
                }
                ClientEvent::CommandsUpdated(commands) => {
                    core.publisher
                        .replace_slot(ViewSlotPatch::Commands(commands));

                    flush_immediately = true;
                }
                ClientEvent::ConfigOptionsUpdated(mut options) => {
                    core.driver_has_native_full_access =
                        config_options_have_native_full_access(&options);

                    apply_client_full_access_overlay(&mut options, &mut core.full_access_active);

                    let (active_model, active_thought) =
                        extract_selected_model_and_thought(&options);

                    core.thought_level_tracker
                        .seed_if_absent(active_model.as_deref(), active_thought.as_deref());

                    core.publisher
                        .replace_slot(ViewSlotPatch::ConfigOptions(options));

                    flush_immediately = true;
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

                    for opt in &mut options {
                        if opt.id == "mode" || opt.category.as_deref() == Some("mode") {
                            opt.current_value = effective_mode.clone();
                        }
                    }

                    core.publisher
                        .replace_slot(ViewSlotPatch::ConfigOptions(options));

                    flush_immediately = true;
                }
                ClientEvent::SessionInfoUpdated {
                    title,
                    updated_at_ms,
                } => {
                    if let Some(raw_title) = title {
                        let normalized = normalize_chat_title(&raw_title);

                        if !normalized.is_empty() && core.auto_title != normalized {
                            core.auto_title = normalized.clone();

                            if core.custom_title.is_none()
                                && core.publisher.slots().title != normalized
                            {
                                core.publisher
                                    .replace_slot(ViewSlotPatch::Title(normalized.clone()));

                                flush_immediately = true;
                            }

                            auto_title_persist =
                                Some((self.chat_id.clone(), normalized, updated_at_ms));
                        }
                    }
                }
                ClientEvent::UsageUpdated(usage) => {
                    core.publisher
                        .replace_slot(ViewSlotPatch::Usage(Some(usage)));

                    schedule_coalesced_flush = true;
                }
                ClientEvent::ContextCompositionUpdated(composition) => {
                    core.publisher
                        .replace_slot(ViewSlotPatch::ContextComposition(composition));

                    schedule_coalesced_flush = true;
                }
                ClientEvent::SessionStatsUpdated(stats) => {
                    core.publisher
                        .replace_slot(ViewSlotPatch::SessionStats(Some(stats)));

                    schedule_coalesced_flush = true;
                }
                ClientEvent::TurnUsageMetrics(sample) => {
                    let metrics_update = core.metrics_tracker.record_usage_sample(&sample, now);

                    apply_metrics_update(&mut core, metrics_update, &mut flush_immediately);
                }
                ClientEvent::SubagentUpserted(delta) => {
                    let is_terminal = delta.status.is_some_and(SubagentStatus::is_terminal);
                    let main_turn = core.publisher.turn_counter();

                    let ChatCore {
                        publisher,
                        subagents,
                        ..
                    } = &mut *core;

                    subagents.upsert(delta, main_turn, now, publisher, rehydrated_subagent_items);

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action = core.note_background_work_updated();

                    if (core.turn_in_flight && core.has_active_background_work())
                        || (core.waiting_for_background_work
                            && !core.turn_in_flight
                            && core.has_awaited_background_work())
                    {
                        ensure_bg_poller = true;
                    }

                    flush_immediately = true;

                    if is_terminal {
                        checkpoint_needed = true;
                    }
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
                    } = &mut *core;

                    subagents.apply_transcript_event(
                        &subagent_id,
                        parent_subagent_id,
                        inner,
                        persisted_images,
                        main_turn,
                        now,
                        publisher,
                        rehydrated_subagent_items,
                    );

                    schedule_coalesced_flush = true;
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
                        } = &mut *core;

                        subagents.rebind(&from_subagent_id, &to_subagent_id, now, publisher)
                    };

                    core.rebind_pending_interaction_subagent(
                        &from_subagent_id,
                        &to_subagent_id,
                        resolved_label.as_deref(),
                    );

                    flush_immediately = true;
                    checkpoint_needed = true;
                }
                ClientEvent::BackgroundTaskUpserted(task) => {
                    upsert_background_task(&mut core, task, now);

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action = core.note_background_work_updated();

                    if (core.turn_in_flight && core.has_active_background_work())
                        || (core.waiting_for_background_work
                            && !core.turn_in_flight
                            && core.has_awaited_background_work())
                    {
                        ensure_bg_poller = true;
                    }

                    flush_immediately = true;
                }
                ClientEvent::BackgroundTaskRebound {
                    from_task_id,
                    to_task_id,
                } => {
                    rebind_background_task(&mut core, &from_task_id, &to_task_id);

                    core.sync_metrics_external_wait(now);

                    reactive_settle_action = core.note_background_work_updated();
                    flush_immediately = true;
                }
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
                    } else if !prompt.is_question
                        && let Some(mcp_target) = prompt.mcp_target.as_ref()
                        && let Some(native_allow_id) =
                            find_native_mcp_allow_option_id(&prompt.options)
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
                        } else {
                            prompt.options = inject_client_mcp_permission_options(prompt.options);

                            core.metrics_tracker.pause_generation(now);

                            core.pending_permissions.push(PendingPermission {
                                prompt,
                                mcp_native_allow_option_id: Some(native_allow_id),
                                responder,
                            });

                            core.sync_pending_slots();

                            reactive_settle_action = ReactiveSettleAction::Cancel;
                            flush_immediately = true;
                        }
                    } else {
                        core.metrics_tracker.pause_generation(now);

                        core.pending_permissions.push(PendingPermission {
                            prompt,
                            mcp_native_allow_option_id: None,
                            responder,
                        });

                        core.sync_pending_slots();

                        reactive_settle_action = ReactiveSettleAction::Cancel;
                        flush_immediately = true;
                    }
                }
                ClientEvent::QuestionRequested {
                    mut prompt,
                    responder,
                } => {
                    core.stamp_subagent_attribution(
                        prompt.subagent_id.as_ref(),
                        &mut prompt.subagent_label,
                    );

                    let blocks_turn = prompt.blocks_turn();

                    if blocks_turn {
                        core.metrics_tracker.pause_generation(now);

                        reactive_settle_action = ReactiveSettleAction::Cancel;
                    }

                    core.pending_questions.push(PendingQuestion {
                        prompt,
                        channel: PendingQuestionChannel::Blocking(responder),
                    });

                    core.sync_pending_slots();

                    flush_immediately = true;
                }
                ClientEvent::AsyncQuestionMessage {
                    message_id,
                    text,
                    prompt,
                } => {
                    reactive_settle_action =
                        core.note_reactive_model_activity(now, &mut flush_immediately);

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

                    let already_answered = core
                        .is_async_question_message_answered(&message_id, prompt.questions.len());

                    let already_pending = core.pending_questions.iter().any(|entry| {
                        entry.prompt.question_request_id == prompt.question_request_id
                    });

                    if !already_answered && !already_pending {
                        core.pending_questions.push(PendingQuestion {
                            prompt,
                            channel: PendingQuestionChannel::Async {
                                source_message_id: message_id,
                                submitting: false,
                            },
                        });

                        core.sync_pending_slots();
                    }

                    flush_immediately = true;
                    checkpoint_needed = true;
                }
                ClientEvent::AsyncQuestionsAnswered { question_item_ids } => {
                    core.record_answered_async_question_ids(&question_item_ids);

                    if core.prune_answered_async_questions() {
                        core.sync_pending_slots();

                        flush_immediately = true;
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

                    core.pending_urls.push(PendingUrl { prompt, responder });
                    core.sync_pending_slots();

                    reactive_settle_action = ReactiveSettleAction::Cancel;
                    flush_immediately = true;
                }
                ClientEvent::UrlCompleted { elicitation_id } => {
                    core.pending_urls
                        .retain(|entry| entry.prompt.elicitation_id != elicitation_id);

                    core.sync_metrics_external_wait(now);
                    core.sync_pending_slots();

                    if let Some((epoch, delay_ms)) =
                        core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
                    {
                        reactive_settle_action = ReactiveSettleAction::Schedule { epoch, delay_ms };
                    }

                    flush_immediately = true;
                }
                ClientEvent::TurnCheckpointRecorded { ty, id } => {
                    let turn = core.publisher.turn_counter();

                    if turn > 0 && !id.trim().is_empty() {
                        let entry = core.turn_checkpoints.entry(turn).or_default();

                        match ty {
                            TurnCheckpointType::UserMessage => {
                                if entry.user_message_id.is_none() {
                                    entry.user_message_id = Some(id);
                                    checkpoint_needed = true;
                                }
                            }
                            TurnCheckpointType::AssistantMessage => {
                                if entry.assistant_message_id.as_deref() != Some(id.as_str()) {
                                    entry.assistant_message_id = Some(id);
                                    checkpoint_needed = true;
                                }
                            }
                            TurnCheckpointType::RemoteTurn => {
                                if entry.remote_turn_id.is_none() {
                                    entry.remote_turn_id = Some(id);
                                    checkpoint_needed = true;
                                }
                            }
                        }
                    }
                }
                ClientEvent::ContextCompacted { message } => {
                    core.publisher.finish_streaming_blocks();

                    let turn = core.publisher.turn_counter().max(1);

                    let already_trailing_compacted = matches!(
                        core.publisher.items().last(),
                        Some(TranscriptItem::Notice(notice))
                            if notice.notice_type == NoticeType::ContextCompacted
                                && notice.turn == turn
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

                        flush_immediately = true;
                        checkpoint_needed = true;
                    }
                }
                ClientEvent::LiveRateLimit(event) => {
                    if let Some(quota_service) = core.quota_service.clone() {
                        quota_service.ingest_live_rate_limit(core.provider_id.clone(), event);
                    }
                }
                ClientEvent::Disconnected { reason } => {
                    core.turn_in_flight = false;
                    core.waiting_for_background_work = false;
                    core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

                    core.cancel_all_pending_interactions();
                    core.publisher.finish_streaming_blocks();

                    core.settle_active_background_work(
                        BackgroundTaskStatus::Stopped,
                        SubagentStatus::Unknown,
                        false,
                        now,
                    );

                    reactive_settle_action = ReactiveSettleAction::Cancel;
                    cancel_bg_poller = true;

                    if let MetricsUpdate::EmitNow(metrics) =
                        core.metrics_tracker.settle_turn(TurnOutcome::Error, now)
                    {
                        core.publisher
                            .replace_slot(ViewSlotPatch::TurnMetrics(metrics));
                    }

                    core.client = None;

                    self.is_live.store(false, Ordering::Release);

                    if core.publisher.slots().phase != ChatPhase::Closed {
                        let disconnect_turn = core.publisher.turn_counter();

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

                    flush_immediately = true;
                    checkpoint_needed = true;
                }
            }

            if flush_immediately {
                core.flush_scheduled = false;

                core.publisher.flush();
            } else if schedule_coalesced_flush && !core.flush_scheduled {
                let delay_ms = self.coalesce_ms.load(Ordering::Relaxed);

                if delay_ms == 0 {
                    core.publisher.flush();
                } else if let Some(runtime_handle) = self.resolve_tokio_handle() {
                    core.flush_scheduled = true;

                    let active = Arc::clone(self);

                    runtime_handle.spawn(async move {
                        sleep(Duration::from_millis(delay_ms)).await;

                        active.flush_now();
                    });
                } else {
                    core.publisher.flush();
                }
            }

            if !checkpoint_needed {
                pending_evicted_subagents = core.subagents.take_pending_evicted_persists();
            }
        }

        if cancel_bg_poller {
            self.cancel_background_work_poller();
        } else if ensure_bg_poller {
            self.ensure_background_work_poller();
        }

        match reactive_settle_action {
            ReactiveSettleAction::None => {}
            ReactiveSettleAction::Cancel => self.cancel_reactive_settle(),
            ReactiveSettleAction::Schedule { epoch, delay_ms } => {
                self.schedule_reactive_settle(epoch, delay_ms);
            }
        }

        if checkpoint_needed {
            self.checkpoint_to_storage().await;
        } else {
            self.flush_subagent_persists(pending_evicted_subagents)
                .await;

            if let Some((chat_id, title, updated_at_ms)) = auto_title_persist {
                let ts = updated_at_ms.unwrap_or_else(now_ms);

                let _ = self
                    .db
                    .write(move |db| db.update_chat_auto_title(&chat_id, &title, ts))
                    .await;
            }

            if self.is_external_sync_monitoring_enabled()
                && self
                    .external_sync
                    .allow_local_watermark_sync
                    .load(Ordering::Relaxed)
            {
                let idle_live_chat = {
                    let core = self.core.lock();

                    (!core.closed
                        && core.client.is_some()
                        && !core.publisher.slots().phase.is_working())
                    .then(|| self.chat_id.clone())
                };

                if let Some(chat_id) = idle_live_chat {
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
                        self.schedule_external_watermark_followup(chat_id);
                    }
                }
            }
        }
    }
}
