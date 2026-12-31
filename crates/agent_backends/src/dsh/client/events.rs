//! DSH server message pump, follow snapshots, live stream frames, waterfall requests, and turn errors.

use std::collections::VecDeque;
use std::sync::Arc;

use nmd_agent_core::agent_client::{
    ClientEvent, PermissionDecision, PromptOutcome, PromptStopReason, QuestionDecision,
    SubagentDelta, ToolCallUpdateData, TranscriptEvent, TranscriptTarget, emit_transcript_event,
    extract_inline_image_from_block,
};
use nmd_agent_core::client_lifecycle::settle_disconnect;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::interaction_bridge::bridge_cancellable_interaction_async;
use nmd_agent_core::json_serde::{
    default_on_error, lenient_opt_u64, lenient_u64, non_empty_trimmed, parse_map_ref,
    parse_value_ref,
};
use nmd_agent_core::time::now_ms;
use nmd_base::FieldUpdate;
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::{BackgroundTaskId, SubagentId, ToolCallId};
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskStatus, BackgroundTaskType, ContextUsage, SubagentStatus,
    ToolCallStatus,
};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::dsh::client::subagent::{
    handle_child_projection_update, is_dsh_subagent_tool_name, resolve_dsh_parent_subagent,
    schedule_subagent_discovery,
};
use crate::dsh::client::{DshClientState, MAX_STREAMED_MESSAGE_SEQS, fetch_and_cache_dsh_commands};
use crate::dsh::normalize::{
    DshJobOutputFieldDto, DshNormalizedWaterfall, ParsedDshToolCall, build_dsh_approval_outcome,
    build_dsh_config_options, build_dsh_user_question_outcome,
    extract_assistant_stream_record_updates, extract_dsh_assistant_event_usage_metrics,
    extract_dsh_job_output, extract_dsh_session_title, extract_dsh_tool_result_call_id,
    extract_dsh_tool_result_update, is_dsh_auth_error, map_dsh_job_task_type,
    normalize_dsh_context_composition, normalize_dsh_context_pressure, normalize_dsh_job_view,
    normalize_dsh_session_stats, normalize_dsh_todos_to_plan, normalize_dsh_token_usage,
    normalize_dsh_tool_call, normalize_dsh_waterfall_request, resolve_effective_dsh_mode_id,
};
use crate::dsh::pool::{DshServerMessage, DshSharedServer};
use crate::dsh::transport::DshRpcError;

pub(super) fn spawn_server_message_pump(
    server: Arc<DshSharedServer>,
    subscriber_id: u64,
    state: Arc<Mutex<DshClientState>>,
    mut server_rx: mpsc::UnboundedReceiver<DshServerMessage>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(message) = server_rx.recv().await {
            match message {
                DshServerMessage::ProjectionUpdated {
                    session_id,
                    key,
                    value,
                    ..
                } => {
                    let is_child = {
                        let guard = state.lock();
                        if guard.session.closed {
                            continue;
                        }
                        guard.session.active_session_id.as_deref() != Some(session_id.as_str())
                    };

                    if is_child {
                        handle_child_projection_update(
                            &state,
                            &events_tx,
                            &session_id,
                            &key,
                            &value,
                        );

                        continue;
                    }

                    let (config_changed, options, mode_id) = {
                        let mut guard = state.lock();

                        if guard.session.closed {
                            continue;
                        }

                        let changed = guard.apply_projection_key(&key, &value);
                        let opts = changed.then(|| build_dsh_config_options(&guard.config));
                        let mode = (changed && matches!(key.as_str(), "permissions" | "plan"))
                            .then(|| resolve_effective_dsh_mode_id(&guard.config));
                        (changed, opts, mode)
                    };

                    if config_changed {
                        if let Some(opts) = options {
                            let _ = events_tx.send(ClientEvent::ConfigOptionsUpdated(opts));
                        }
                        if let Some(mode) = mode_id {
                            let _ = events_tx.send(ClientEvent::ModeChanged { mode_id: mode });
                        }

                        continue;
                    }

                    if key == "contextPressure"
                        && let Some(pressure) = normalize_dsh_context_pressure(&value)
                    {
                        let usage = {
                            let mut guard = state.lock();
                            guard.context_used_tokens = Some(pressure.used_tokens);
                            guard.context_window_tokens = Some(pressure.window_tokens);
                            guard.refresh_context_usage()
                        };

                        if let Some(usage) = usage {
                            let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
                        }
                    } else if key == "contextBreakdown" {
                        let context_window = state.lock().context_window_tokens;

                        if let Some(comp) =
                            normalize_dsh_context_composition(&value, context_window)
                        {
                            let _ =
                                events_tx.send(ClientEvent::ContextCompositionUpdated(Some(comp)));
                        }
                    } else if key == "tokenUsage" {
                        let (breakdown, sample) = normalize_dsh_token_usage(&value);

                        if let Some(breakdown) = breakdown {
                            let usage = {
                                let mut guard = state.lock();
                                guard.cumulative_usage = Some(breakdown);
                                guard.refresh_context_usage()
                            };

                            if let Some(usage) = usage {
                                let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
                            }
                        }

                        if let Some(sample) = sample {
                            let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
                        }
                    } else if key == "sessionStats" {
                        let (stats, sample) = normalize_dsh_session_stats(&value);

                        if let Some(stats) = stats {
                            let _ = events_tx.send(ClientEvent::SessionStatsUpdated(stats));
                        }
                        if let Some(sample) = sample {
                            let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
                        }
                    } else if key == "todos" {
                        let steps = normalize_dsh_todos_to_plan(&value);
                        let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
                    } else if matches!(key.as_str(), "sessionTitle" | "title") {
                        let mut map = Map::new();
                        map.insert(key, value);

                        if let Some(title) = extract_dsh_session_title(&Value::Object(map)) {
                            let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                                title: Some(title),
                                updated_at_ms: None,
                            });
                        }
                    }
                }
                DshServerMessage::SessionStatusUpdated { session_id, status } => {
                    let (is_main, is_known_child, parent_subagent_id) = {
                        let guard = state.lock();
                        let is_main =
                            guard.session.active_session_id.as_deref() == Some(session_id.as_str());
                        let is_known_child = guard.child_sessions.contains_key(&session_id);
                        let parent = resolve_dsh_parent_subagent(&guard, &session_id);
                        (is_main, is_known_child, parent)
                    };

                    if is_main {
                        continue;
                    }

                    if is_known_child {
                        if let Some(mapped) = SubagentStatus::parse_known(&status) {
                            let is_terminal = mapped.is_terminal();

                            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                                subagent_id: SubagentId::from(session_id.as_str()),
                                parent_subagent_id,
                                status: Some(mapped),
                                settled_at_ms: is_terminal.then(now_ms),
                                current_operation: FieldUpdate::clear_if(is_terminal),
                                can_stop: Some(mapped.is_active()),
                                has_transcript: Some(true),
                                ..SubagentDelta::default()
                            }));
                        }
                    } else if status.eq_ignore_ascii_case("running") {
                        schedule_subagent_discovery(&server, subscriber_id, &state, &events_tx);
                    }
                }
                DshServerMessage::JobsUpdated { jobs } => {
                    let tasks: Vec<BackgroundTask> =
                        jobs.iter().filter_map(normalize_dsh_job_view).collect();

                    if !tasks.is_empty() {
                        {
                            let mut guard = state.lock();
                            for task in &tasks {
                                guard.record_known_job_id(task.task_id.as_str());
                            }
                        }

                        for task in tasks {
                            let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(task));
                        }
                    }
                }
                DshServerMessage::ModelCatalogUpdated(catalog) => {
                    let options = {
                        let mut guard = state.lock();
                        guard.config.catalog = Some(catalog);
                        build_dsh_config_options(&guard.config)
                    };

                    let _ = events_tx.send(ClientEvent::ConfigOptionsUpdated(options));
                }
                DshServerMessage::PermissionCatalogUpdated(catalog) => {
                    let options = {
                        let mut guard = state.lock();
                        guard.config.permission_catalog = Some(catalog);
                        build_dsh_config_options(&guard.config)
                    };

                    let _ = events_tx.send(ClientEvent::ConfigOptionsUpdated(options));
                }
                DshServerMessage::CommandsChanged => {
                    let sid = state.lock().session.active_session_id.clone();

                    if let Some(session_id) = sid {
                        let srv = Arc::clone(&server);
                        let st = Arc::clone(&state);
                        let tx = events_tx.clone();

                        tokio::spawn(async move {
                            let commands =
                                fetch_and_cache_dsh_commands(&srv, &st, &session_id).await;
                            let _ = tx.send(ClientEvent::CommandsUpdated(commands));
                        });
                    }
                }
                DshServerMessage::SessionError {
                    session_id,
                    message,
                } => {
                    let child_parent = {
                        let guard = state.lock();
                        (guard.session.active_session_id.as_deref() != Some(session_id.as_str())
                            && guard.child_sessions.contains_key(&session_id))
                        .then(|| resolve_dsh_parent_subagent(&guard, &session_id))
                    };

                    if let Some(parent_subagent_id) = child_parent {
                        let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                            subagent_id: SubagentId::from(session_id.as_str()),
                            parent_subagent_id,
                            status: Some(SubagentStatus::Failed),
                            settled_at_ms: Some(now_ms()),
                            current_operation: FieldUpdate::Clear,
                            error: Some(message),
                            can_stop: Some(false),
                            has_transcript: Some(true),
                            ..SubagentDelta::default()
                        }));
                    } else {
                        tracing::warn!(message, "DSH session reported error event");
                    }
                }
                DshServerMessage::WaterfallRequest {
                    agent_id,
                    event,
                    event_id,
                    request,
                } => {
                    handle_waterfall_request(
                        &server, &state, &events_tx, &agent_id, &event, event_id, &request,
                    );
                }
                DshServerMessage::WaterfallCancelled { event_id } => {
                    state.lock().session.pending_interactions.cancel(&event_id);
                }
                DshServerMessage::ServerClosed { reason } => {
                    let (active_turn, should_emit) = state.lock().session.prepare_disconnect();
                    settle_disconnect(active_turn, should_emit, reason, &events_tx);
                    break;
                }
            }
        }
    })
}

pub(super) fn handle_waterfall_request(
    server: &Arc<DshSharedServer>,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    agent_id: &str,
    event: &str,
    event_id: String,
    request: &Value,
) {
    let (cached_tool, attributed_subagent) = {
        let guard = state.lock();
        let cached = request
            .get("callId")
            .and_then(Value::as_str)
            .and_then(|cid| guard.tool_calls_by_id.get(cid).cloned());
        let subagent = (!agent_id.is_empty()
            && guard.session.active_session_id.as_deref() != Some(agent_id))
        .then(|| SubagentId::from(agent_id));

        (cached, subagent)
    };

    match normalize_dsh_waterfall_request(event, &event_id, request, cached_tool.as_ref()) {
        DshNormalizedWaterfall::Approval(mut prompt) => {
            prompt.subagent_id = attributed_subagent;
            let srv = Arc::clone(server);
            let reply_id = event_id.clone();

            bridge_cancellable_interaction_async(
                state,
                |guard| &mut guard.session.pending_interactions,
                event_id,
                events_tx,
                |responder| ClientEvent::PermissionRequested { prompt, responder },
                PermissionDecision::Cancelled,
                move |decision| async move {
                    srv.send_waterfall_result(&reply_id, build_dsh_approval_outcome(decision))
                        .await;
                },
            );
        }
        DshNormalizedWaterfall::UserQuestions { mut prompt, specs } => {
            prompt.subagent_id = attributed_subagent;
            let srv = Arc::clone(server);
            let reply_id = event_id.clone();

            bridge_cancellable_interaction_async(
                state,
                |guard| &mut guard.session.pending_interactions,
                event_id,
                events_tx,
                |responder| ClientEvent::QuestionRequested { prompt, responder },
                QuestionDecision::Cancelled,
                move |decision| async move {
                    let outcome = build_dsh_user_question_outcome(decision, &specs);
                    srv.send_waterfall_result(&reply_id, outcome).await;
                },
            );
        }
        DshNormalizedWaterfall::Unsupported => {
            let srv = Arc::clone(server);
            tokio::spawn(async move {
                srv.send_waterfall_result(&event_id, json!({ "kind": "next" }))
                    .await;
            });
        }
    }
}

pub(super) fn apply_follow_snapshot(
    server: &Arc<DshSharedServer>,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    session_id: &str,
    snapshot: &Value,
) {
    let mut merged = server
        .get_session_projections(session_id)
        .unwrap_or_default();

    if let Some(snap_proj) = snapshot
        .get("projections")
        .and_then(|p| p.get("values"))
        .and_then(Value::as_object)
    {
        for (k, v) in snap_proj {
            merged.insert(k.clone(), v.clone());
        }
    }

    let (
        title,
        usage,
        composition,
        session_stats,
        token_usage_metrics,
        session_stats_metrics,
        plan,
    ) = {
        let mut guard = state.lock();
        guard.stream_tracker.reset();

        for (key, value) in &merged {
            guard.apply_projection_key(key, value);
        }

        if let Some(records) = snapshot.get("records").and_then(Value::as_array) {
            for entry in records {
                if let Some(event) = entry.get("event")
                    && event.get("type").and_then(Value::as_str) == Some("tool/call")
                    && let Some(parsed) = parse_dsh_tool_call_data(event.get("data"))
                {
                    guard.cache_tool_call(parsed);
                }
            }
        }

        let pressure = merged
            .get("contextPressure")
            .and_then(normalize_dsh_context_pressure);
        let (cumulative, token_usage_metrics) = merged
            .get("tokenUsage")
            .map(normalize_dsh_token_usage)
            .unwrap_or((None, None));

        if let Some(p) = pressure {
            guard.context_used_tokens = Some(p.used_tokens);
            guard.context_window_tokens = Some(p.window_tokens);
        }
        if let Some(c) = cumulative {
            guard.cumulative_usage = Some(c);
        }

        let usage = guard.refresh_context_usage();

        let composition = merged
            .get("contextBreakdown")
            .and_then(|val| normalize_dsh_context_composition(val, guard.context_window_tokens));
        let (session_stats, session_stats_metrics) = merged
            .get("sessionStats")
            .map(normalize_dsh_session_stats)
            .unwrap_or((None, None));
        let plan = merged.get("todos").map(normalize_dsh_todos_to_plan);
        let title = extract_dsh_session_title(&Value::Object(merged));

        (
            title,
            usage,
            composition,
            session_stats,
            token_usage_metrics,
            session_stats_metrics,
            plan,
        )
    };

    if let Some(title) = title {
        let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
            title: Some(title),
            updated_at_ms: None,
        });
    }

    if let Some(u) = usage {
        let _ = events_tx.send(ClientEvent::UsageUpdated(u));
    }
    if let Some(comp) = composition {
        let _ = events_tx.send(ClientEvent::ContextCompositionUpdated(Some(comp)));
    }
    if let Some(stats) = session_stats {
        let _ = events_tx.send(ClientEvent::SessionStatsUpdated(stats));
    }
    if let Some(sample) = token_usage_metrics {
        let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
    }
    if let Some(sample) = session_stats_metrics {
        let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
    }

    if let Some(steps) = plan
        && !steps.is_empty()
    {
        let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
    }

    if let Some((active_attempt, updates)) = extract_snapshot_active_attempt(snapshot) {
        state
            .lock()
            .stream_tracker
            .adopt_snapshot_attempt(active_attempt, &updates);
        emit_dsh_stream_updates(events_tx, &TranscriptTarget::Main, updates);
    }

    let snapshot_tasks: Vec<BackgroundTask> = server
        .get_session_jobs(session_id)
        .iter()
        .filter_map(normalize_dsh_job_view)
        .collect();

    if !snapshot_tasks.is_empty() {
        {
            let mut guard = state.lock();
            for task in &snapshot_tasks {
                guard.record_known_job_id(task.task_id.as_str());
            }
        }

        for task in snapshot_tasks {
            let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(task));
        }
    }
}

pub(super) fn handle_live_follow_frame(
    server: &Arc<DshSharedServer>,
    subscriber_id: u64,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    frame: &Value,
) {
    match frame.get("type").and_then(Value::as_str) {
        Some("assistant-stream") => {
            if let Some(inner) = frame.get("frame").and_then(Value::as_object) {
                handle_assistant_stream_frame(state, events_tx, inner);
            }
        }
        Some("event") => {
            if let Some(event) = frame.get("event").and_then(Value::as_object) {
                let trigger_discovery = handle_session_event(state, events_tx, event);
                if trigger_discovery {
                    schedule_subagent_discovery(server, subscriber_id, state, events_tx);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn extract_dsh_session_id(response: &Value, method: &str) -> Result<String, ChatError> {
    response
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ChatError::internal(format!("DSH {method} missing sessionId")))
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshAttemptMetaDto {
    attempt_id: Option<String>,
    started_after_seq: Option<i64>,
    turn: Option<i64>,
    step: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshStreamChunkDeltaDto {
    #[serde(rename = "type")]
    chunk_type: Option<String>,
    text: Option<String>,
    arguments_delta: Option<String>,
    name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshStreamEndOutcomeDto {
    kind: Option<String>,
    event_type: Option<String>,
    seq: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshStreamFrameDto {
    #[serde(rename = "type")]
    frame_type: Option<String>,
    #[serde(flatten)]
    meta: DshAttemptMetaDto,
    #[serde(deserialize_with = "default_on_error")]
    chunk: Option<DshStreamChunkDeltaDto>,
    #[serde(deserialize_with = "default_on_error")]
    outcome: Option<DshStreamEndOutcomeDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshToolCallDataDto {
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshJobEventDto {
    #[serde(alias = "job_id", deserialize_with = "non_empty_trimmed")]
    job_id: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    label: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    command: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    cwd: Option<String>,
    #[serde(deserialize_with = "lenient_u64")]
    started_at: u64,
    #[serde(deserialize_with = "lenient_opt_u64")]
    finished_at: Option<u64>,
    #[serde(alias = "exit_code", deserialize_with = "default_on_error")]
    exit_code: Option<i32>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    detail: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    error: Option<String>,
    #[serde(alias = "output_preview", deserialize_with = "non_empty_trimmed")]
    output_preview: Option<String>,
    #[serde(alias = "output_file", deserialize_with = "non_empty_trimmed")]
    output_file: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    output: Option<DshJobOutputFieldDto>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DshCompactionEventDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    status: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    message: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    summary: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DshErrorFieldDto {
    Object {
        #[serde(default)]
        message: Option<String>,
    },
    Text(String),
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DshTurnEndReasonDto {
    kind: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    error: Option<DshErrorFieldDto>,
}

#[derive(Clone, Debug, Default)]
struct ActiveDshStreamAttempt {
    attempt_id: Option<String>,
    started_after_seq: Option<i64>,
    turn: Option<i64>,
    step: Option<i64>,
    coverage: StreamedMessageCoverage,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct StreamedMessageCoverage {
    pub(super) text: bool,
    pub(super) thought: bool,
    pub(super) images: bool,
}

impl StreamedMessageCoverage {
    fn any(self) -> bool {
        self.text || self.thought || self.images
    }
}

/// Tracks transient DSH `assistant-stream` attempts so durable `assistant/message` events
/// (which DSH commits and enqueues *before* emitting the terminal `assistant-stream` `end` frame)
/// do not duplicate already-streamed reasoning or text deltas.
#[derive(Clone, Debug, Default)]
pub(super) struct DshAssistantStreamTracker {
    active_attempt: Option<ActiveDshStreamAttempt>,
    committed_seqs: VecDeque<(i64, StreamedMessageCoverage)>,
}

impl DshAssistantStreamTracker {
    pub(super) fn reset(&mut self) {
        self.active_attempt = None;
    }

    pub(super) fn adopt_snapshot_attempt(
        &mut self,
        active_attempt: &Map<String, Value>,
        updates: &[TranscriptEvent],
    ) {
        let mut coverage = StreamedMessageCoverage::default();

        for update in updates {
            match update {
                TranscriptEvent::AssistantTextDelta(_) => coverage.text = true,
                TranscriptEvent::ThoughtTextDelta(_) => coverage.thought = true,
                TranscriptEvent::AssistantImage(_) => coverage.images = true,
                _ => {}
            }
        }

        let meta = parse_map_ref::<DshAttemptMetaDto>(active_attempt).unwrap_or_default();

        self.active_attempt = Some(ActiveDshStreamAttempt {
            attempt_id: meta.attempt_id,
            started_after_seq: meta.started_after_seq,
            turn: meta.turn,
            step: meta.step,
            coverage,
        });
    }

    pub(super) fn accept_stream_frame(
        &mut self,
        frame: &Map<String, Value>,
    ) -> Option<TranscriptEvent> {
        let dto: DshStreamFrameDto = parse_map_ref(frame)?;
        let frame_attempt_id = dto.meta.attempt_id;

        match dto.frame_type.as_deref() {
            Some("start") => {
                self.active_attempt = Some(ActiveDshStreamAttempt {
                    attempt_id: frame_attempt_id,
                    started_after_seq: dto.meta.started_after_seq,
                    turn: dto.meta.turn,
                    step: dto.meta.step,
                    coverage: StreamedMessageCoverage::default(),
                });

                None
            }
            Some("chunk") => {
                let chunk = dto.chunk?;
                let delta = chunk.text.filter(|val| !val.is_empty())?;

                let event = match chunk.chunk_type.as_deref() {
                    Some("text-delta") => TranscriptEvent::AssistantTextDelta(delta),
                    Some("reasoning-delta") => TranscriptEvent::ThoughtTextDelta(delta),
                    _ => return None,
                };

                let attempt = match self.active_attempt.as_mut() {
                    Some(existing)
                        if existing.attempt_id.is_none()
                            || frame_attempt_id.is_none()
                            || existing.attempt_id == frame_attempt_id =>
                    {
                        existing
                    }
                    _ => self.active_attempt.insert(ActiveDshStreamAttempt {
                        attempt_id: frame_attempt_id,
                        ..ActiveDshStreamAttempt::default()
                    }),
                };

                match &event {
                    TranscriptEvent::AssistantTextDelta(_) => attempt.coverage.text = true,
                    TranscriptEvent::ThoughtTextDelta(_) => attempt.coverage.thought = true,
                    _ => {}
                }

                Some(event)
            }
            Some("end") => {
                let ended = match self.active_attempt.as_ref() {
                    Some(existing)
                        if existing.attempt_id.is_none()
                            || frame_attempt_id.is_none()
                            || existing.attempt_id == frame_attempt_id =>
                    {
                        self.active_attempt.take()
                    }
                    _ => None,
                };

                if let Some(outcome) = dto.outcome
                    && outcome.kind.as_deref() == Some("committed")
                    && outcome.event_type.as_deref() == Some("assistant/message")
                    && let Some(seq) = outcome.seq
                    && let Some(attempt) = ended
                    && attempt.coverage.any()
                {
                    self.record_committed_seq(seq, attempt.coverage);
                }

                None
            }
            _ => None,
        }
    }

    pub(super) fn take_streamed_coverage_for_message(
        &mut self,
        event: &Map<String, Value>,
    ) -> StreamedMessageCoverage {
        let seq = event.get("seq").and_then(Value::as_i64);

        if let Some(seq) = seq
            && let Some((_, coverage)) = self
                .committed_seqs
                .iter()
                .rev()
                .find(|(recorded_seq, _)| *recorded_seq == seq)
                .copied()
        {
            return coverage;
        }

        let is_append = event
            .get("surfaceOp")
            .is_none_or(|op| op.as_str() == Some("append"));

        if !is_append {
            return StreamedMessageCoverage::default();
        }

        let data = event.get("data");
        let event_turn = data.and_then(|d| d.get("turn")).and_then(Value::as_i64);
        let event_step = data.and_then(|d| d.get("step")).and_then(Value::as_i64);

        let matches_active = self.active_attempt.as_ref().is_some_and(|attempt| {
            attempt
                .started_after_seq
                .is_none_or(|after| seq.is_some_and(|s| s > after))
                && attempt
                    .turn
                    .is_none_or(|t| event_turn.is_none_or(|et| t == et))
                && attempt
                    .step
                    .is_none_or(|s| event_step.is_none_or(|es| s == es))
        });

        if !matches_active {
            return StreamedMessageCoverage::default();
        }
        let Some(attempt) = self.active_attempt.take() else {
            return StreamedMessageCoverage::default();
        };

        if let Some(seq) = seq
            && attempt.coverage.any()
        {
            self.record_committed_seq(seq, attempt.coverage);
        }

        attempt.coverage
    }

    fn record_committed_seq(&mut self, seq: i64, coverage: StreamedMessageCoverage) {
        if let Some((_, existing)) = self
            .committed_seqs
            .iter_mut()
            .find(|(recorded_seq, _)| *recorded_seq == seq)
        {
            existing.text |= coverage.text;
            existing.thought |= coverage.thought;
            existing.images |= coverage.images;
            return;
        }

        self.committed_seqs.push_back((seq, coverage));

        while self.committed_seqs.len() > MAX_STREAMED_MESSAGE_SEQS {
            self.committed_seqs.pop_front();
        }
    }
}

pub(super) fn extract_snapshot_active_attempt(
    snapshot: &Value,
) -> Option<(&Map<String, Value>, Vec<TranscriptEvent>)> {
    let active_attempt = snapshot
        .get("assistantStream")
        .and_then(|s| s.get("activeAttempt"))
        .and_then(Value::as_object)?;
    let active_stream = active_attempt.get("stream").and_then(Value::as_array)?;
    Some((
        active_attempt,
        extract_assistant_stream_record_updates(active_stream),
    ))
}

pub(super) fn emit_dsh_stream_updates(
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    target: &TranscriptTarget,
    updates: Vec<TranscriptEvent>,
) {
    for update in updates {
        emit_transcript_event(events_tx, target, update);
    }
}

pub(super) fn is_replace_surface_op(event: &Map<String, Value>) -> bool {
    event
        .get("surfaceOp")
        .and_then(|op| op.get("op"))
        .and_then(Value::as_str)
        == Some("replace")
}

pub(super) fn dsh_assistant_message_events(
    data: Option<&Value>,
    already_streamed: StreamedMessageCoverage,
    mut on_event: impl FnMut(TranscriptEvent),
    mut on_text: impl FnMut(&str),
) {
    let Some(content) = data
        .and_then(|d| d.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };

    for block in content {
        let Some(obj) = block.as_object() else {
            continue;
        };

        let block_type = obj.get("type").and_then(Value::as_str);

        if let Some(image) = extract_inline_image_from_block(Some(block)) {
            if !already_streamed.images {
                on_event(TranscriptEvent::AssistantImage(image));
            }
        } else if let Some(text) = obj
            .get("text")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            if block_type == Some("text") {
                on_text(text);
            }

            if block_type == Some("reasoning") && !already_streamed.thought {
                on_event(TranscriptEvent::ThoughtTextDelta(text.to_string()));
            } else if block_type == Some("text") && !already_streamed.text {
                on_event(TranscriptEvent::AssistantTextDelta(text.to_string()));
            }
        }
    }
}

pub(super) fn parse_dsh_tool_call_data(data: Option<&Value>) -> Option<ParsedDshToolCall> {
    let dto = data.and_then(parse_value_ref::<DshToolCallDataDto>)?;
    let call_id = dto.call_id?;
    let name = dto.name?;

    Some(normalize_dsh_tool_call(
        &call_id,
        &name,
        dto.arguments.as_deref().unwrap_or(""),
    ))
}

pub(super) fn dsh_tool_call_started_event(parsed: ParsedDshToolCall) -> TranscriptEvent {
    TranscriptEvent::ToolCallStarted {
        tool_call_id: ToolCallId::from(parsed.call_id),
        name: parsed.name,
        title: parsed.title,
        tool_kind: parsed.tool_type,
        status: ToolCallStatus::InProgress,
        locations: parsed.locations,
        input_text: parsed.input_text,
        normalized: parsed.normalized,
    }
}

pub(super) fn dsh_tool_result_event(
    data: Option<&Value>,
    lookup_name: impl FnOnce(&str) -> Option<String>,
) -> Option<TranscriptEvent> {
    let data_val = data?;
    let cached_name = extract_dsh_tool_result_call_id(data_val).and_then(|cid| lookup_name(&cid));
    let patch = extract_dsh_tool_result_update(data_val, cached_name.as_deref())?;

    Some(TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
        tool_call_id: ToolCallId::from(patch.tool_call_id),
        name: cached_name,
        status: Some(patch.status),
        diffs: patch.diffs,
        images: patch.images,
        output_text: patch.output_text,
        exit_code: patch.exit_code,
        ..ToolCallUpdateData::default()
    }))
}

pub(super) fn handle_assistant_stream_frame(
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    frame: &Map<String, Value>,
) {
    let event = state.lock().stream_tracker.accept_stream_frame(frame);

    if let Some(event) = event {
        emit_transcript_event(events_tx, &TranscriptTarget::Main, event);
        return;
    }

    // Mirror DSH's `isTokenDelta` for `tool-call-delta` frames so tool-only steps record
    // first-token timing accurately for TTFT and fallback decode duration.
    if let Some(dto) = parse_map_ref::<DshStreamFrameDto>(frame)
        && dto.frame_type.as_deref() == Some("chunk")
        && let Some(chunk) = dto.chunk
        && chunk.chunk_type.as_deref() == Some("tool-call-delta")
        && let Some(delta) = chunk
            .arguments_delta
            .filter(|val| !val.is_empty())
            .or_else(|| chunk.name.filter(|val| !val.is_empty()))
    {
        let _ = events_tx.send(ClientEvent::ToolInputDelta { delta });
    }
}

pub(super) fn handle_session_event(
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    event: &Map<String, Value>,
) -> bool {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let data = event.get("data");

    match event_type {
        "turn/start" => {
            if let Some(turn_num) = data.and_then(|d| d.get("turn")).and_then(Value::as_i64) {
                let mut guard = state.lock();

                if let Some(meta) = guard.session.active_turn.meta_mut()
                    && meta.bound_turn.is_none()
                {
                    meta.bound_turn = Some(turn_num);
                }
            }
        }
        "turn/end" => {
            let turn_num = data.and_then(|d| d.get("turn")).and_then(Value::as_i64);
            let reason = data.and_then(|d| d.get("reason"));

            let (finished, usage) = {
                let mut guard = state.lock();
                let matches_turn = guard.session.active_turn.meta().is_some_and(|meta| {
                    meta.bound_turn.is_none() || turn_num.is_none() || meta.bound_turn == turn_num
                });

                if !matches_turn {
                    return false;
                }

                guard.session.pending_interactions.cancel_all();

                (guard.session.active_turn.take(), guard.last_turn_usage)
            };

            if let Some(turn) = finished {
                let result = map_turn_end_reason(reason, usage);
                turn.finish(result);
            }
        }
        "assistant/message" => {
            let already_streamed = state
                .lock()
                .stream_tracker
                .take_streamed_coverage_for_message(event);

            dsh_assistant_message_events(
                data,
                already_streamed,
                |ev| emit_transcript_event(events_tx, &TranscriptTarget::Main, ev),
                |_| {},
            );

            if let Some(sample) = extract_dsh_assistant_event_usage_metrics(event) {
                let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
            }
        }
        "tool/call" => {
            if let Some(parsed) = parse_dsh_tool_call_data(data) {
                let is_subagent_tool = is_dsh_subagent_tool_name(&parsed.name);
                state.lock().cache_tool_call(parsed.clone());

                if !is_subagent_tool {
                    emit_transcript_event(
                        events_tx,
                        &TranscriptTarget::Main,
                        dsh_tool_call_started_event(parsed),
                    );
                }

                return is_subagent_tool;
            }
        }
        "tool/result" => {
            if is_replace_surface_op(event) {
                return false;
            }

            let call_id = data.and_then(extract_dsh_tool_result_call_id);

            let (cached_name, forward_job_id) = call_id
                .as_deref()
                .and_then(|cid| {
                    let guard = state.lock();
                    let tc = guard.tool_calls_by_id.get(cid)?;

                    let known_job = tc
                        .name
                        .eq_ignore_ascii_case("job_output")
                        .then(|| {
                            tc.target_job_id
                                .as_ref()
                                .filter(|id| guard.known_job_ids.contains(id.as_str()))
                                .cloned()
                        })
                        .flatten();

                    Some((tc.name.clone(), known_job))
                })
                .map_or((None, None), |(name, job_id)| (Some(name), job_id));

            let is_subagent_tool = cached_name
                .as_deref()
                .is_some_and(is_dsh_subagent_tool_name);

            if let Some(ev) = dsh_tool_result_event(data, |_| cached_name) {
                if is_subagent_tool {
                    let is_failed = matches!(
                        &ev,
                        TranscriptEvent::ToolCallUpdated(update)
                            if update.status == Some(ToolCallStatus::Failed)
                    );

                    if is_failed {
                        if let Some(parsed) = call_id
                            .as_deref()
                            .and_then(|cid| state.lock().tool_calls_by_id.get(cid).cloned())
                        {
                            emit_transcript_event(
                                events_tx,
                                &TranscriptTarget::Main,
                                dsh_tool_call_started_event(parsed),
                            );
                        }

                        emit_transcript_event(events_tx, &TranscriptTarget::Main, ev);
                    }

                    return true;
                }

                // Forward `job_output` stdout/stderr onto the matching background task so inline
                // background task disclosures display captured output without creating ghost rows.
                if let Some(job_id) = forward_job_id
                    && let TranscriptEvent::ToolCallUpdated(ref update) = ev
                    && let Some(output_text) = update
                        .output_text
                        .as_deref()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                {
                    let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(BackgroundTask {
                        task_id: BackgroundTaskId::from(job_id),
                        status: BackgroundTaskStatus::Unknown,
                        output_preview: Some(truncate_chars_plain(output_text, 4096)),
                        has_output: Some(true),
                        ..BackgroundTask::default()
                    }));
                }

                emit_transcript_event(events_tx, &TranscriptTarget::Main, ev);
            } else if is_subagent_tool {
                return true;
            }
        }
        "todo/write" => {
            if let Some(todos) = data.and_then(|d| d.get("todos")) {
                let steps = normalize_dsh_todos_to_plan(todos);
                let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
            }
        }
        "job/registered" | "job/settled" => {
            if let Some(dto) = data.and_then(parse_value_ref::<DshJobEventDto>)
                && let Some(job_id) = dto.job_id.filter(|v| !v.trim().is_empty())
            {
                state.lock().record_known_job_id(&job_id);

                let status = if event_type == "job/registered" {
                    BackgroundTaskStatus::Running
                } else {
                    match dto.status.as_deref() {
                        Some("completed") => BackgroundTaskStatus::Completed,
                        Some("killed") => BackgroundTaskStatus::Stopped,
                        Some("failed") => BackgroundTaskStatus::Failed,
                        _ => BackgroundTaskStatus::Unknown,
                    }
                };

                let is_active = status == BackgroundTaskStatus::Running;

                let (summary, error) = if status == BackgroundTaskStatus::Failed {
                    (None, dto.error.or(dto.detail))
                } else {
                    (dto.detail, dto.error)
                };

                let task_type = match map_dsh_job_task_type(dto.kind.as_deref()) {
                    BackgroundTaskType::Unknown if event_type == "job/registered" => {
                        BackgroundTaskType::Command
                    }
                    other => other,
                };

                let extracted =
                    extract_dsh_job_output(dto.output_preview, dto.output_file, dto.output);

                let task = BackgroundTask {
                    task_id: BackgroundTaskId::from(job_id),
                    group_id: "default".to_string(),
                    task_type,
                    label: dto
                        .label
                        .or_else(|| dto.command.clone())
                        .unwrap_or_else(|| "Background job".to_string()),
                    command: dto.command,
                    cwd: dto.cwd,
                    status,
                    started_at_ms: dto.started_at,
                    settled_at_ms: dto.finished_at,
                    exit_code: dto.exit_code,
                    summary,
                    error,
                    output_preview: extracted.preview,
                    output_file: extracted.output_file,
                    can_stop: Some(is_active),
                    has_output: Some(is_active || extracted.has_bytes),
                    ..BackgroundTask::default()
                };
                let _ = events_tx.send(ClientEvent::BackgroundTaskUpserted(task));
            }
        }
        "context/compacted"
        | "context/compact"
        | "session/compacted"
        | "compaction/completed"
        | "compaction" => {
            let dto = data
                .and_then(parse_value_ref::<DshCompactionEventDto>)
                .unwrap_or_default();

            let status_completed = dto.status.as_deref().is_none_or(|status| {
                matches!(
                    status.to_ascii_lowercase().as_str(),
                    "completed" | "done" | "finished" | "succeeded" | "ok"
                )
            });

            if status_completed {
                let message = dto.message.or(dto.summary).or(dto.text);
                let _ = events_tx.send(ClientEvent::ContextCompacted { message });
            }
        }
        _ => {}
    }

    false
}

pub(super) fn fail_active_turn(state: &Arc<Mutex<DshClientState>>, error: ChatError) {
    if let Some(turn) = state.lock().session.active_turn.take() {
        turn.finish_error(error);
    }
}

pub(super) fn map_turn_end_reason(
    reason: Option<&Value>,
    usage: Option<ContextUsage>,
) -> Result<PromptOutcome, ChatError> {
    let dto = reason
        .and_then(parse_value_ref::<DshTurnEndReasonDto>)
        .unwrap_or_default();
    let kind = dto.kind.as_deref().unwrap_or("completed");

    match kind {
        "completed" | "forked" | "blocked" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::EndTurn,
            usage,
        }),
        "aborted" | "interrupted" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Cancelled,
            usage,
        }),
        "max-tokens" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::MaxTokens,
            usage,
        }),
        "error" => {
            let msg = dto
                .error
                .and_then(|err| match err {
                    DshErrorFieldDto::Object { message } => message,
                    DshErrorFieldDto::Text(text) => Some(text),
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "DeepSeek Harness turn failed".to_string());

            if is_dsh_auth_error(&msg) {
                Err(ChatError::auth_required(msg))
            } else {
                Err(ChatError::internal(msg))
            }
        }
        _ => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Other,
            usage,
        }),
    }
}

pub(super) fn map_prompt_rpc_error(error: DshRpcError) -> ChatError {
    if error.code == "session/attachment-invalid" {
        return ChatError::invalid_request(error.message);
    }
    if is_dsh_auth_error(&error.message) {
        return ChatError::auth_required(error.message);
    }

    error.to_chat_error()
}
