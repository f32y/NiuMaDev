//! DSH server message pump, follow snapshots, live stream frames, waterfall requests, and turn errors.

use std::sync::Arc;

use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ContextUsage, SlashCommandKind,
    SubagentStatus, ToolCallStatus,
};
use nmd_protocol::id::{BackgroundTaskId, SubagentId, ToolCallId};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::DshClientState;
use super::subagent::{
    handle_child_projection_update, is_dsh_subagent_tool_name, map_dsh_session_status,
    resolve_dsh_parent_subagent, schedule_subagent_discovery,
};
use crate::agent_client::{
    ClientEvent, PermissionDecision, PromptOutcome, PromptStopReason, QuestionDecision,
    SubagentDelta, ToolCallUpdateData, TranscriptEvent, TranscriptTarget, emit_transcript_event,
    extract_inline_image_from_block,
};
use crate::dsh::normalize::{
    DshNormalizedWaterfall, ParsedDshToolCall, build_dsh_approval_outcome,
    build_dsh_config_options, build_dsh_user_question_outcome,
    extract_assistant_stream_record_updates, extract_dsh_assistant_usage_metrics,
    extract_dsh_session_title, extract_dsh_tool_result_call_id, extract_dsh_tool_result_patch,
    is_dsh_auth_error, normalize_dsh_commands_and_skills, normalize_dsh_context_pressure,
    normalize_dsh_job_view, normalize_dsh_todos_to_plan, normalize_dsh_tool_call,
    normalize_dsh_waterfall_request, resolve_effective_dsh_mode_id,
};
use crate::dsh::pool::{DshServerMessage, DshSharedServer};
use crate::dsh::transport::DshRpcError;
use crate::error::RuntimeError;
use crate::interaction_bridge::bridge_cancellable_interaction_async;
use crate::time::now_ms;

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

                        if guard.closed {
                            continue;
                        }

                        guard.active_session_id.as_deref() != Some(session_id.as_str())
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

                        if guard.closed {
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
                        && let Some(usage) = normalize_dsh_context_pressure(&value)
                    {
                        state.lock().last_turn_usage = Some(usage);

                        let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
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
                            guard.active_session_id.as_deref() == Some(session_id.as_str());

                        let is_known_child = guard.known_child_sessions.contains(&session_id);
                        let parent = resolve_dsh_parent_subagent(&guard, &session_id);

                        (is_main, is_known_child, parent)
                    };

                    if is_main {
                        continue;
                    }

                    if is_known_child {
                        if let Some(mapped) = map_dsh_session_status(&status) {
                            let is_terminal = mapped.is_terminal();

                            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                                subagent_id: SubagentId::from(session_id.as_str()),
                                parent_subagent_id,
                                status: Some(mapped),
                                settled_at_ms: is_terminal.then(now_ms),
                                current_operation: is_terminal.then_some(None),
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
                    for job in &jobs {
                        if let Some(task) = normalize_dsh_job_view(job) {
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
                    let sid = state.lock().active_session_id.clone();

                    if let Some(session_id) = sid {
                        let srv = Arc::clone(&server);
                        let st = Arc::clone(&state);
                        let tx = events_tx.clone();

                        tokio::spawn(async move {
                            let cmds_val = srv
                                .call("commands/list", json!({ "agentId": session_id }))
                                .await
                                .ok();

                            let skills_val = srv
                                .call(
                                    "skills/list",
                                    json!({ "request": { "sessionId": session_id } }),
                                )
                                .await
                                .ok();

                            let commands = normalize_dsh_commands_and_skills(
                                cmds_val.as_ref(),
                                skills_val.as_ref(),
                            );

                            {
                                let mut guard = st.lock();

                                guard.registered_commands.clear();

                                for cmd in &commands {
                                    if cmd.kind == SlashCommandKind::Command {
                                        guard
                                            .registered_commands
                                            .insert(cmd.name.to_ascii_lowercase());
                                    }
                                }
                            }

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

                        (guard.active_session_id.as_deref() != Some(session_id.as_str())
                            && guard.known_child_sessions.contains(&session_id))
                        .then(|| resolve_dsh_parent_subagent(&guard, &session_id))
                    };

                    if let Some(parent_subagent_id) = child_parent {
                        let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                            subagent_id: SubagentId::from(session_id.as_str()),
                            parent_subagent_id,
                            status: Some(SubagentStatus::Failed),
                            settled_at_ms: Some(now_ms()),
                            current_operation: Some(None),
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
                    state.lock().pending_waterfalls.cancel(&event_id);
                }
                DshServerMessage::ServerClosed { reason } => {
                    let should_emit = {
                        let mut guard = state.lock();

                        if let Some(mut turn) = guard.active_turn.take()
                            && let Some(tx) = turn.done_tx.take()
                        {
                            let _ = tx.send(Err(RuntimeError::not_ready(reason.clone())));
                        }

                        guard.pending_waterfalls.cancel_all();

                        !guard.closed
                    };

                    if should_emit {
                        let _ = events_tx.send(ClientEvent::Disconnected { reason });
                    }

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
            && guard.active_session_id.as_deref() != Some(agent_id))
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
                |guard| &mut guard.pending_waterfalls,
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
                |guard| &mut guard.pending_waterfalls,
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

    let (title, usage, plan) = {
        let mut guard = state.lock();

        for (key, value) in &merged {
            guard.apply_projection_key(key, value);
        }

        if let Some(records) = snapshot.get("records").and_then(Value::as_array) {
            for entry in records {
                if let Some(event) = entry.get("event")
                    && event.get("type").and_then(Value::as_str) == Some("tool/call")
                    && let Some(data) = event.get("data").and_then(Value::as_object)
                    && let (Some(cid), Some(name)) = (
                        data.get("callId").and_then(Value::as_str),
                        data.get("name").and_then(Value::as_str),
                    )
                {
                    let raw_args = data.get("arguments").and_then(Value::as_str).unwrap_or("");

                    guard.cache_tool_call(normalize_dsh_tool_call(cid, name, raw_args));
                }
            }
        }

        let usage = merged
            .get("contextPressure")
            .and_then(normalize_dsh_context_pressure);

        let plan = merged.get("todos").map(normalize_dsh_todos_to_plan);
        let title = extract_dsh_session_title(&Value::Object(merged));

        if let Some(u) = usage {
            guard.last_turn_usage = Some(u);
        }

        (title, usage, plan)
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

    if let Some(steps) = plan
        && !steps.is_empty()
    {
        let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
    }

    if let Some(active_stream) = snapshot
        .get("assistantStream")
        .and_then(|s| s.get("activeAttempt"))
        .and_then(|a| a.get("stream"))
        .and_then(Value::as_array)
    {
        for update in extract_assistant_stream_record_updates(active_stream) {
            let _ = events_tx.send(update);
        }
    }

    for job in server.get_session_jobs(session_id) {
        if let Some(task) = normalize_dsh_job_view(&job) {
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

pub(super) fn extract_dsh_session_id(
    response: &Value,
    method: &str,
) -> Result<String, RuntimeError> {
    response
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .ok_or_else(|| RuntimeError::internal(format!("DSH {method} missing sessionId")))
}

pub(super) fn parse_dsh_stream_frame(
    frame: &Map<String, Value>,
    on_committed_seq: impl FnOnce(i64),
) -> Option<TranscriptEvent> {
    match frame.get("type").and_then(Value::as_str) {
        Some("chunk") => {
            let chunk = frame.get("chunk").and_then(Value::as_object)?;

            let delta = chunk
                .get("text")
                .and_then(Value::as_str)
                .filter(|val| !val.is_empty())?;

            match chunk.get("type").and_then(Value::as_str) {
                Some("text-delta") => Some(TranscriptEvent::AssistantTextDelta(delta.to_string())),
                Some("reasoning-delta") => {
                    Some(TranscriptEvent::ThoughtTextDelta(delta.to_string()))
                }
                _ => None,
            }
        }
        Some("end") => {
            if let Some(outcome) = frame.get("outcome").and_then(Value::as_object)
                && outcome.get("kind").and_then(Value::as_str) == Some("committed")
                && outcome.get("eventType").and_then(Value::as_str) == Some("assistant/message")
                && let Some(seq) = outcome.get("seq").and_then(Value::as_i64)
            {
                on_committed_seq(seq);
            }

            None
        }
        _ => None,
    }
}

pub(super) fn dsh_assistant_message_events(
    data: Option<&Value>,
    emit_transcript: bool,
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
            if emit_transcript {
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

            if emit_transcript {
                if block_type == Some("reasoning") {
                    on_event(TranscriptEvent::ThoughtTextDelta(text.to_string()));
                } else if block_type == Some("text") {
                    on_event(TranscriptEvent::AssistantTextDelta(text.to_string()));
                }
            }
        }
    }
}

pub(super) fn parse_dsh_tool_call_data(data: Option<&Value>) -> Option<ParsedDshToolCall> {
    let obj = data?.as_object()?;
    let call_id = obj.get("callId").and_then(Value::as_str)?;
    let name = obj.get("name").and_then(Value::as_str)?;
    let raw_args = obj.get("arguments").and_then(Value::as_str).unwrap_or("");

    Some(normalize_dsh_tool_call(call_id, name, raw_args))
}

pub(super) fn dsh_tool_call_started_event(parsed: ParsedDshToolCall) -> TranscriptEvent {
    TranscriptEvent::ToolCallStarted {
        tool_call_id: ToolCallId::from(parsed.call_id),
        name: parsed.name,
        title: parsed.title,
        tool_kind: parsed.tool_kind,
        status: ToolCallStatus::InProgress,
        locations: parsed.locations,
        input_text: parsed.input_text,
    }
}

pub(super) fn dsh_tool_result_event(
    data: Option<&Value>,
    lookup_name: impl FnOnce(&str) -> Option<String>,
) -> Option<TranscriptEvent> {
    let data_val = data?;
    let cached_name = extract_dsh_tool_result_call_id(data_val).and_then(|cid| lookup_name(&cid));
    let patch = extract_dsh_tool_result_patch(data_val, cached_name.as_deref())?;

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
    if let Some(event) = parse_dsh_stream_frame(frame, |seq| state.lock().record_streamed_seq(seq))
    {
        emit_transcript_event(events_tx, TranscriptTarget::Main, event);
    }
}

pub(super) fn handle_session_event(
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    event: &Map<String, Value>,
) -> bool {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let seq = event.get("seq").and_then(Value::as_i64).unwrap_or(0);
    let data = event.get("data");

    match event_type {
        "turn/start" => {
            if let Some(turn_num) = data.and_then(|d| d.get("turn")).and_then(Value::as_i64) {
                let mut guard = state.lock();

                if let Some(turn) = guard.active_turn.as_mut()
                    && turn.bound_turn.is_none()
                {
                    turn.bound_turn = Some(turn_num);
                }
            }
        }
        "turn/end" => {
            let turn_num = data.and_then(|d| d.get("turn")).and_then(Value::as_i64);
            let reason = data.and_then(|d| d.get("reason"));

            let (finished, usage) = {
                let mut guard = state.lock();

                let matches_turn = guard.active_turn.as_ref().is_some_and(|turn| {
                    turn.bound_turn.is_none() || turn_num.is_none() || turn.bound_turn == turn_num
                });

                if !matches_turn {
                    return false;
                }

                guard.pending_waterfalls.cancel_all();

                (guard.active_turn.take(), guard.last_turn_usage)
            };

            if let Some(mut turn) = finished
                && let Some(tx) = turn.done_tx.take()
            {
                let result = map_turn_end_reason(reason, usage);
                let _ = tx.send(result);
            }
        }
        "assistant/message" => {
            let already_streamed = state.lock().streamed_message_seqs.contains(&seq);

            dsh_assistant_message_events(
                data,
                !already_streamed,
                |ev| emit_transcript_event(events_tx, TranscriptTarget::Main, ev),
                |_| {},
            );

            if let Some(sample) = data.and_then(extract_dsh_assistant_usage_metrics) {
                let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
            }
        }
        "tool/call" => {
            if let Some(parsed) = parse_dsh_tool_call_data(data) {
                let is_subagent_tool = is_dsh_subagent_tool_name(&parsed.name);

                state.lock().cache_tool_call(parsed.clone());

                emit_transcript_event(
                    events_tx,
                    TranscriptTarget::Main,
                    dsh_tool_call_started_event(parsed),
                );

                return is_subagent_tool;
            }
        }
        "tool/result" => {
            let is_replace = event
                .get("surfaceOp")
                .and_then(|op| op.get("op"))
                .and_then(Value::as_str)
                == Some("replace");

            if is_replace {
                return false;
            }

            if let Some(ev) = dsh_tool_result_event(data, |cid| {
                state
                    .lock()
                    .tool_calls_by_id
                    .get(cid)
                    .map(|tc| tc.name.clone())
            }) {
                emit_transcript_event(events_tx, TranscriptTarget::Main, ev);
            }
        }
        "todo/write" => {
            if let Some(todos) = data.and_then(|d| d.get("todos")) {
                let steps = normalize_dsh_todos_to_plan(todos);
                let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
            }
        }
        "job/registered" | "job/settled" => {
            if let Some(obj) = data.and_then(Value::as_object)
                && let Some(job_id) = obj
                    .get("jobId")
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
            {
                let status = if event_type == "job/registered" {
                    BackgroundTaskStatus::Running
                } else {
                    match obj.get("status").and_then(Value::as_str) {
                        Some("completed") => BackgroundTaskStatus::Completed,
                        Some("killed") => BackgroundTaskStatus::Stopped,
                        Some("failed") => BackgroundTaskStatus::Failed,
                        _ => BackgroundTaskStatus::Unknown,
                    }
                };

                let is_active = status == BackgroundTaskStatus::Running;

                let task = BackgroundTask {
                    task_id: BackgroundTaskId::from(job_id),
                    group_id: "default".to_string(),
                    task_kind: BackgroundTaskKind::Command,
                    label: obj
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("Background job")
                        .to_string(),
                    status,
                    started_at_ms: obj.get("startedAt").and_then(Value::as_u64).unwrap_or(0),
                    settled_at_ms: obj.get("finishedAt").and_then(Value::as_u64),
                    summary: obj
                        .get("detail")
                        .and_then(Value::as_str)
                        .filter(|_| status != BackgroundTaskStatus::Failed)
                        .map(str::to_string),
                    error: obj
                        .get("detail")
                        .and_then(Value::as_str)
                        .filter(|_| status == BackgroundTaskStatus::Failed)
                        .map(str::to_string),
                    can_stop: Some(is_active),
                    has_output: Some(true),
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
            let status_completed = data
                .and_then(|d| d.get("status"))
                .and_then(Value::as_str)
                .map(str::trim)
                .is_none_or(|status| {
                    matches!(
                        status.to_ascii_lowercase().as_str(),
                        "completed" | "done" | "finished" | "succeeded" | "ok"
                    )
                });

            if status_completed {
                let message = data
                    .and_then(|d| {
                        d.get("message")
                            .or_else(|| d.get("summary"))
                            .or_else(|| d.get("text"))
                    })
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .map(str::to_string);

                let _ = events_tx.send(ClientEvent::ContextCompacted { message });
            }
        }
        _ => {}
    }

    false
}

pub(super) fn fail_active_turn(state: &Arc<Mutex<DshClientState>>, error: RuntimeError) {
    let finished = state.lock().active_turn.take();

    if let Some(mut turn) = finished
        && let Some(tx) = turn.done_tx.take()
    {
        let _ = tx.send(Err(error));
    }
}

pub(super) fn map_turn_end_reason(
    reason: Option<&Value>,
    usage: Option<ContextUsage>,
) -> Result<PromptOutcome, RuntimeError> {
    let kind = reason
        .and_then(|r| r.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("completed");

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
            let msg = reason
                .and_then(|r| r.get("error"))
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("DeepSeek Harness turn failed");

            if is_dsh_auth_error(msg) {
                Err(RuntimeError::auth_required(msg))
            } else {
                Err(RuntimeError::internal(msg))
            }
        }
        _ => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Other,
            usage,
        }),
    }
}

pub(super) fn map_prompt_rpc_error(error: DshRpcError) -> RuntimeError {
    if error.code == "session/attachment-invalid" {
        return RuntimeError::invalid_request(error.message);
    }

    if is_dsh_auth_error(&error.message) {
        return RuntimeError::auth_required(error.message);
    }

    error.to_runtime_error()
}
