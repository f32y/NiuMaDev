//! Codex server message pump, main/child thread notification routing, approvals, and turn settlement.

use std::sync::Arc;

use nmd_agent_core::agent_client::{
    ClientEvent, LiveRateLimitEvent, PermissionDecision, PromptOutcome, PromptStopReason,
    QuestionDecision, SubagentDelta, ToolCallUpdateData, TranscriptEvent, TranscriptTarget,
    TurnCheckpointType, UrlDecision, emit_transcript_event, extract_inline_images_from_value,
    normalize_chat_title,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::interaction_bridge::bridge_cancellable_interaction;
use nmd_agent_core::json_rpc::{JsonRpcId, JsonRpcResponder};
use nmd_agent_core::time::now_ms;
use nmd_base::FieldPatch;
use nmd_base::id::{SubagentId, ToolCallId};
use nmd_protocol::chat::{SubagentStatus, ToolCallStatus, ToolCallType};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::{CodexClientState, CodexCompactionSource, MAX_COMMAND_OUTPUT_TAIL_BYTES};
use crate::codex::normalize::{
    CodexNormalizedServerRequest, build_codex_approval_response, build_codex_mcp_question_response,
    build_codex_mcp_url_response, build_codex_user_input_response, extract_codex_context_usage,
    extract_codex_parent_thread_id, extract_codex_subagent_total_tokens,
    extract_codex_turn_usage_metrics, extract_codex_user_message_answered_ids,
    extract_reasoning_item_text, is_codex_auth_error, is_codex_subagent_item_type,
    normalize_codex_collab_subagent_deltas, normalize_codex_item_completed_event,
    normalize_codex_item_started_event, normalize_codex_plan_steps, normalize_codex_server_request,
    parse_codex_async_question_message,
};
use crate::codex::pool::{CodexServerMessage, CodexSharedServer};
use crate::codex::title::CodexTitleGenerator;

pub(super) fn spawn_message_pump(
    server: Arc<CodexSharedServer>,
    state: Arc<Mutex<CodexClientState>>,
    title_gen: Arc<CodexTitleGenerator>,
    mut server_rx: mpsc::UnboundedReceiver<CodexServerMessage>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(message) = server_rx.recv().await {
            match message {
                CodexServerMessage::Notification {
                    method,
                    params,
                    thread_id,
                } => {
                    if title_gen.route_notification(thread_id.as_deref(), &method, &params) {
                        continue;
                    }

                    handle_notification(
                        &server,
                        &state,
                        &events_tx,
                        &method,
                        &params,
                        thread_id.as_deref(),
                    );
                }
                CodexServerMessage::ServerRequest {
                    id,
                    method,
                    params,
                    thread_id,
                    responder,
                } => {
                    if title_gen.is_ephemeral_thread(thread_id.as_deref()) {
                        let _ = responder
                            .respond_error(-32601, "not supported during title generation");
                        continue;
                    }

                    handle_server_request(
                        &state,
                        &events_tx,
                        id,
                        &method,
                        &params,
                        thread_id.as_deref(),
                        responder,
                    );
                }
                CodexServerMessage::ServerClosed { reason } => {
                    title_gen.close();

                    let should_emit = {
                        let mut guard = state.lock();

                        if let Some(mut turn) = guard.active_turn.take()
                            && let Some(tx) = turn.done_tx.take()
                        {
                            let _ = tx.send(Err(ChatError::not_ready(reason.clone())));
                        }

                        guard.pending_server_requests.cancel_all();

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

pub(super) fn append_command_output_tail(entry: &mut String, delta: &str) -> String {
    entry.push_str(delta);

    if entry.len() > MAX_COMMAND_OUTPUT_TAIL_BYTES {
        let mut cut = entry.len() - MAX_COMMAND_OUTPUT_TAIL_BYTES;
        while !entry.is_char_boundary(cut) {
            cut += 1;
        }
        entry.drain(..cut);
    }

    entry.clone()
}

/// Handles `item/*` notifications shared between the main thread and child subagent threads.
/// Returns `true` when the method was consumed.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_codex_item_notification(
    server: &Arc<CodexSharedServer>,
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    target: TranscriptTarget<'_>,
    host_thread_id: Option<&str>,
    method: &str,
    params: &Value,
) -> bool {
    let child_tid = match target {
        TranscriptTarget::Main => None,
        TranscriptTarget::Subagent { subagent_id, .. } => Some(subagent_id.as_str()),
    };

    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                {
                    let mut guard = state.lock();

                    if let Some(tid) = child_tid {
                        if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                            guard
                                .child_threads
                                .entry(tid.to_string())
                                .or_default()
                                .streamed_agent_items
                                .insert(item_id.to_string());
                        }
                    } else {
                        guard.last_compaction = None;
                        if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                            guard.streamed_agent_items.insert(item_id.to_string());
                        }
                    }
                }

                emit_transcript_event(
                    events_tx,
                    target,
                    TranscriptEvent::AssistantTextDelta(delta.to_string()),
                );
            }

            true
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                {
                    let mut guard = state.lock();

                    if let Some(tid) = child_tid {
                        if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                            guard
                                .child_threads
                                .entry(tid.to_string())
                                .or_default()
                                .streamed_reasoning_items
                                .insert(item_id.to_string());
                        }
                    } else {
                        guard.last_compaction = None;
                        if let Some(item_id) = params.get("itemId").and_then(Value::as_str) {
                            guard.streamed_reasoning_items.insert(item_id.to_string());
                        }
                    }
                }

                emit_transcript_event(
                    events_tx,
                    target,
                    TranscriptEvent::ThoughtTextDelta(delta.to_string()),
                );
            }

            true
        }
        "item/commandExecution/outputDelta" => {
            if let (Some(item_id), Some(delta)) = (
                params.get("itemId").and_then(Value::as_str),
                params.get("delta").and_then(Value::as_str),
            ) && !delta.is_empty()
            {
                let updated_tail = {
                    let mut guard = state.lock();

                    let entry = if let Some(tid) = child_tid {
                        guard
                            .child_threads
                            .entry(tid.to_string())
                            .or_default()
                            .command_output_tails
                            .entry(item_id.to_string())
                            .or_default()
                    } else {
                        guard
                            .command_output_tails
                            .entry(item_id.to_string())
                            .or_default()
                    };

                    append_command_output_tail(entry, delta)
                };

                emit_transcript_event(
                    events_tx,
                    target,
                    TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                        tool_call_id: ToolCallId::from(item_id),
                        name: Some("commandExecution".to_string()),
                        tool_type: Some(ToolCallType::Execute),
                        status: Some(ToolCallStatus::InProgress),
                        output_text: Some(updated_tail),
                        ..ToolCallUpdateData::default()
                    }),
                );
            }

            true
        }
        "item/started" => {
            if let Some(item) = params.get("item").and_then(Value::as_object) {
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

                if is_codex_subagent_item_type(item_type) {
                    emit_codex_collab_deltas(
                        server,
                        state,
                        events_tx,
                        item,
                        false,
                        host_thread_id,
                        child_tid.map(SubagentId::from),
                    );
                } else if let Some(event) = normalize_codex_item_started_event(item) {
                    if child_tid.is_none() {
                        state.lock().last_compaction = None;
                    }
                    emit_transcript_event(events_tx, target, event);
                }
            }

            true
        }
        "item/completed" => {
            let Some(item) = params.get("item").and_then(Value::as_object) else {
                return true;
            };

            let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

            if is_codex_subagent_item_type(item_type) {
                emit_codex_collab_deltas(
                    server,
                    state,
                    events_tx,
                    item,
                    true,
                    host_thread_id,
                    child_tid.map(SubagentId::from),
                );

                return true;
            }

            match item_type {
                "contextCompaction" | "context_compaction" | "compaction"
                    if child_tid.is_none() =>
                {
                    emit_codex_compaction_once(
                        state,
                        events_tx,
                        extract_codex_compaction_turn_id(params),
                        CodexCompactionSource::ItemCompleted,
                        extract_codex_compaction_message(item),
                    );
                }
                "agentMessage" => {
                    if child_tid.is_none()
                        && let Some((msg_id, text, prompt)) =
                            parse_codex_async_question_message(item)
                    {
                        let is_new = {
                            let mut guard = state.lock();
                            guard.last_compaction = None;
                            guard.seen_async_question_items.insert(msg_id.clone())
                        };

                        if is_new {
                            let _ = events_tx.send(ClientEvent::AsyncQuestionMessage {
                                message_id: msg_id,
                                text,
                                prompt,
                            });
                        }

                        return true;
                    }

                    let already_streamed = {
                        let mut guard = state.lock();

                        if let Some(tid) = child_tid {
                            guard
                                .child_threads
                                .get(tid)
                                .is_some_and(|child| child.streamed_agent_items.contains(item_id))
                        } else {
                            guard.last_compaction = None;
                            guard.streamed_agent_items.contains(item_id)
                        }
                    };

                    if !already_streamed
                        && let Some(text) = item.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        emit_transcript_event(
                            events_tx,
                            target,
                            TranscriptEvent::AssistantTextDelta(text.to_string()),
                        );
                    }

                    for image in extract_inline_images_from_value(item.get("content")) {
                        emit_transcript_event(
                            events_tx,
                            target,
                            TranscriptEvent::AssistantImage(image),
                        );
                    }
                }
                "userMessage" if child_tid.is_none() => {
                    let answered_ids = extract_codex_user_message_answered_ids(item);

                    if !answered_ids.is_empty() {
                        let _ = events_tx.send(ClientEvent::AsyncQuestionsAnswered {
                            question_item_ids: answered_ids,
                        });
                    }
                }
                "reasoning" => {
                    let already_streamed = {
                        let mut guard = state.lock();

                        if let Some(tid) = child_tid {
                            guard.child_threads.get(tid).is_some_and(|child| {
                                child.streamed_reasoning_items.contains(item_id)
                            })
                        } else {
                            guard.last_compaction = None;
                            guard.streamed_reasoning_items.contains(item_id)
                        }
                    };

                    if !already_streamed {
                        let text = extract_reasoning_item_text(item);

                        if !text.is_empty() {
                            emit_transcript_event(
                                events_tx,
                                target,
                                TranscriptEvent::ThoughtTextDelta(text),
                            );
                        }
                    }
                }
                _ => {
                    let buffered = {
                        let mut guard = state.lock();

                        if let Some(tid) = child_tid {
                            guard
                                .child_threads
                                .get_mut(tid)
                                .and_then(|child| child.command_output_tails.remove(item_id))
                        } else {
                            guard.last_compaction = None;
                            guard.command_output_tails.remove(item_id)
                        }
                    };

                    if let Some(event) = normalize_codex_item_completed_event(item, buffered) {
                        emit_transcript_event(events_tx, target, event);
                    }
                }
            }

            true
        }
        _ => false,
    }
}

pub(super) fn resolve_child_parent_subagent(
    guard: &CodexClientState,
    child_thread_id: &str,
) -> Option<SubagentId> {
    let parent_tid = guard
        .child_threads
        .get(child_thread_id)
        .and_then(|child| child.parent_thread_id.as_deref())?;

    if guard.active_thread_id.as_deref() == Some(parent_tid) {
        None
    } else {
        Some(SubagentId::from(parent_tid))
    }
}

pub(super) fn handle_notification(
    server: &Arc<CodexSharedServer>,
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    method: &str,
    params: &Value,
    incoming_thread_id: Option<&str>,
) {
    let (active_thread_id, is_child_thread) = {
        let guard = state.lock();
        let is_child = incoming_thread_id
            .is_some_and(|tid| !tid.is_empty() && guard.active_thread_id.as_deref() != Some(tid));
        (guard.active_thread_id.clone(), is_child)
    };

    if is_child_thread && let Some(child_tid) = incoming_thread_id {
        handle_child_thread_notification(server, state, events_tx, child_tid, method, params);
        return;
    }
    if handle_codex_item_notification(
        server,
        state,
        events_tx,
        TranscriptTarget::Main,
        active_thread_id.as_deref(),
        method,
        params,
    ) {
        return;
    }

    match method {
        "account/rateLimits/updated" => {
            if let Some(rate_limits) = params.get("rateLimits").cloned()
                && let Some(telemetry) = state.lock().telemetry.clone()
            {
                let account = server.cached_account();
                telemetry.record_live_rate_limit(LiveRateLimitEvent::Codex {
                    rate_limits,
                    account,
                });
            }
        }
        "thread/compacted" => {
            let turn_id = extract_codex_compaction_turn_id(params);
            let message = params
                .as_object()
                .and_then(extract_codex_compaction_message);

            emit_codex_compaction_once(
                state,
                events_tx,
                turn_id,
                CodexCompactionSource::ThreadCompacted,
                message,
            );
        }
        "turn/started" => {
            let turn_id = params
                .get("turn")
                .and_then(|val| val.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);

            if let Some(ref tid) = turn_id {
                let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
                    ty: TurnCheckpointType::RemoteTurn,
                    id: tid.clone(),
                });
            }

            let interrupt_target = {
                let mut guard = state.lock();
                guard.last_compaction = None;

                if let Some(turn) = guard.active_turn.as_mut() {
                    if turn.turn_id.is_none()
                        && let Some(ref tid) = turn_id
                    {
                        turn.turn_id = Some(tid.clone());
                        let _ = turn.turn_id_tx.send(Some(tid.clone()));
                    }

                    if turn.cancel_requested
                        && !turn.interrupt_sent
                        && let Some(tid) = turn.turn_id.clone()
                    {
                        turn.interrupt_sent = true;
                        Some((turn.thread_id.clone(), tid))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some((thread_id, tid)) = interrupt_target {
                let shared_server = Arc::clone(server);

                tokio::spawn(async move {
                    let _ = shared_server
                        .request(
                            "turn/interrupt",
                            json!({ "threadId": thread_id, "turnId": tid }),
                        )
                        .await;
                });
            }
        }
        "turn/completed" => {
            if let Some(turn_obj) = params.get("turn").and_then(Value::as_object) {
                settle_turn_from_status(state, turn_obj);
            }
        }
        "error" => {
            let will_retry = params
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if !will_retry {
                let message = params
                    .get("error")
                    .and_then(|err| {
                        err.get("message")
                            .and_then(Value::as_str)
                            .or_else(|| err.as_str())
                    })
                    .or_else(|| params.get("message").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .unwrap_or("Codex turn failed");
                settle_turn_with_error(state, message);
            }
        }
        "turn/plan/updated" => {
            let steps = normalize_codex_plan_steps(params.get("plan"));
            let _ = events_tx.send(ClientEvent::PlanUpdated(steps));
        }
        "thread/tokenUsage/updated" => {
            let token_usage = params.get("tokenUsage");

            if let Some(usage) = token_usage.and_then(extract_codex_context_usage) {
                state.lock().last_turn_usage = Some(usage);
                let _ = events_tx.send(ClientEvent::UsageUpdated(usage));
            }
            if let Some(sample) = token_usage.and_then(extract_codex_turn_usage_metrics) {
                let _ = events_tx.send(ClientEvent::TurnUsageMetrics(sample));
            }
        }
        "thread/name/updated" => {
            if let Some(name) = params
                .get("threadName")
                .or_else(|| params.get("name"))
                .and_then(Value::as_str)
                .map(normalize_chat_title)
                .filter(|val| !val.is_empty())
            {
                let _ = events_tx.send(ClientEvent::SessionInfoUpdated {
                    title: Some(name),
                    updated_at_ms: None,
                });
            }
        }
        "serverRequest/resolved" => {
            if let Some(req_id) = params.get("requestId").and_then(JsonRpcId::from_value) {
                state.lock().pending_server_requests.cancel(&req_id);
            }
        }
        _ => {}
    }
}

pub(super) fn extract_codex_compaction_turn_id(params: &Value) -> Option<String> {
    params
        .get("turnId")
        .or_else(|| params.get("turn_id"))
        .or_else(|| params.get("turn").and_then(|turn| turn.get("id")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

pub(super) fn extract_codex_compaction_message(obj: &Map<String, Value>) -> Option<String> {
    obj.get("message")
        .or_else(|| obj.get("summary"))
        .or_else(|| obj.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

pub(super) fn emit_codex_compaction_once(
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    turn_id: Option<String>,
    source: CodexCompactionSource,
    message: Option<String>,
) {
    let should_emit = {
        let mut guard = state.lock();

        let effective_turn = turn_id.or_else(|| {
            guard
                .active_turn
                .as_ref()
                .and_then(|turn| turn.turn_id.clone())
        });

        let duplicate = guard
            .last_compaction
            .as_ref()
            .is_some_and(|(prev_turn, prev_source)| {
                *prev_source != source
                    && match (prev_turn.as_deref(), effective_turn.as_deref()) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    }
            });

        if duplicate {
            guard.last_compaction = None;
            false
        } else {
            guard.last_compaction = Some((effective_turn, source));
            true
        }
    };

    if should_emit {
        let _ = events_tx.send(ClientEvent::ContextCompacted { message });
    }
}

pub(super) fn emit_codex_collab_deltas(
    server: &Arc<CodexSharedServer>,
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    item: &Map<String, Value>,
    phase_completed: bool,
    host_thread_id: Option<&str>,
    parent_subagent_id: Option<SubagentId>,
) {
    let deltas = normalize_codex_collab_subagent_deltas(item, phase_completed, parent_subagent_id);

    for delta in deltas {
        if let Some(host_tid) = host_thread_id
            && delta.subagent_id.as_str() != host_tid
        {
            state
                .lock()
                .child_threads
                .entry(delta.subagent_id.as_str().to_string())
                .or_default()
                .parent_thread_id
                .get_or_insert_with(|| host_tid.to_string());

            server.register_child_thread(
                delta.subagent_id.as_str().to_string(),
                host_tid.to_string(),
            );
        }

        let _ = events_tx.send(ClientEvent::SubagentUpserted(delta));
    }
}

pub(super) fn handle_child_thread_notification(
    server: &Arc<CodexSharedServer>,
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    child_tid: &str,
    method: &str,
    params: &Value,
) {
    let subagent_id = SubagentId::from(child_tid);

    let (parent_subagent_id, child_parent_to_register) = {
        let mut guard = state.lock();

        let register = if let Some(parent_tid) = extract_codex_parent_thread_id(params)
            && parent_tid != child_tid
        {
            guard
                .child_threads
                .entry(child_tid.to_string())
                .or_default()
                .parent_thread_id = Some(parent_tid.clone());
            Some((child_tid.to_string(), parent_tid))
        } else {
            None
        };

        (resolve_child_parent_subagent(&guard, child_tid), register)
    };

    if let Some((child_id, parent_tid)) = child_parent_to_register {
        server.register_child_thread(child_id, parent_tid);
    }
    if handle_codex_item_notification(
        server,
        state,
        events_tx,
        TranscriptTarget::Subagent {
            subagent_id: &subagent_id,
            parent_subagent_id: parent_subagent_id.as_ref(),
        },
        Some(child_tid),
        method,
        params,
    ) {
        return;
    }

    match method {
        "thread/started" => {
            let thread_obj = params.get("thread").and_then(Value::as_object);

            let label = thread_obj
                .and_then(|obj| obj.get("name").or_else(|| obj.get("agentNickname")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let agent_type = thread_obj
                .and_then(|obj| obj.get("agentRole"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let model = thread_obj
                .and_then(|obj| obj.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let effort = thread_obj
                .and_then(|obj| obj.get("reasoningEffort"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id,
                parent_subagent_id,
                label,
                agent_type,
                model,
                effort,
                status: Some(SubagentStatus::Running),
                started_at_ms: Some(now_ms()),
                can_stop: Some(true),
                has_transcript: Some(true),
                ..SubagentDelta::default()
            }));
        }
        "turn/started" => {
            if let Some(turn_id) = params
                .get("turn")
                .and_then(|val| val.get("id"))
                .and_then(Value::as_str)
                .or_else(|| params.get("turnId").and_then(Value::as_str))
            {
                let mut guard = state.lock();
                let child = guard
                    .child_threads
                    .entry(child_tid.to_string())
                    .or_default();
                child.active_turn_id = Some(turn_id.to_string());
                child.streamed_agent_items.clear();
                child.streamed_reasoning_items.clear();
            }

            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id,
                parent_subagent_id,
                status: Some(SubagentStatus::Running),
                can_stop: Some(true),
                has_transcript: Some(true),
                reopen: true,
                ..SubagentDelta::default()
            }));
        }
        "turn/completed" => {
            if let Some(child) = state.lock().child_threads.get_mut(child_tid) {
                child.active_turn_id = None;
            }

            let turn_obj = params.get("turn").and_then(Value::as_object);
            let raw_status = turn_obj
                .and_then(|obj| obj.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("completed");

            let (status, error) = match raw_status {
                "interrupted" => (SubagentStatus::Stopped, None),
                "failed" => {
                    let message = turn_obj
                        .and_then(|obj| obj.get("error"))
                        .and_then(|err| {
                            err.get("message")
                                .and_then(Value::as_str)
                                .or_else(|| err.as_str())
                        })
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string)
                        .or_else(|| Some("Codex subagent failed".to_string()));

                    (SubagentStatus::Failed, message)
                }
                _ => (SubagentStatus::Completed, None),
            };

            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id,
                parent_subagent_id,
                status: Some(status),
                settled_at_ms: Some(now_ms()),
                current_operation: FieldPatch::Clear,
                error,
                can_stop: Some(false),
                has_transcript: Some(true),
                ..SubagentDelta::default()
            }));
        }
        "thread/tokenUsage/updated" => {
            if let Some(total) = params
                .get("tokenUsage")
                .and_then(extract_codex_subagent_total_tokens)
            {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    tokens: Some(total),
                    ..SubagentDelta::default()
                }));
            }
        }
        "thread/name/updated" => {
            if let Some(name) = params
                .get("name")
                .or_else(|| params.get("threadName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    label: Some(name.to_string()),
                    ..SubagentDelta::default()
                }));
            }
        }
        "error" => {
            let will_retry = params
                .get("willRetry")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if !will_retry {
                if let Some(child) = state.lock().child_threads.get_mut(child_tid) {
                    child.active_turn_id = None;
                }

                let message = params
                    .get("error")
                    .and_then(|err| {
                        err.get("message")
                            .and_then(Value::as_str)
                            .or_else(|| err.as_str())
                    })
                    .or_else(|| params.get("message").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .unwrap_or("Codex subagent failed");

                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    status: Some(SubagentStatus::Failed),
                    settled_at_ms: Some(now_ms()),
                    current_operation: FieldPatch::Clear,
                    error: Some(message.to_string()),
                    can_stop: Some(false),
                    ..SubagentDelta::default()
                }));
            }
        }
        "serverRequest/resolved" => {
            if let Some(req_id) = params.get("requestId").and_then(JsonRpcId::from_value) {
                state.lock().pending_server_requests.cancel(&req_id);
            }
        }
        _ => {}
    }
}

pub(super) fn handle_server_request(
    state: &Arc<Mutex<CodexClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    id: JsonRpcId,
    method: &str,
    params: &Value,
    incoming_thread_id: Option<&str>,
    responder: JsonRpcResponder,
) {
    let attributed_subagent = incoming_thread_id.and_then(|tid| {
        let guard = state.lock();
        (!tid.is_empty() && guard.active_thread_id.as_deref() != Some(tid))
            .then(|| SubagentId::from(tid))
    });

    match normalize_codex_server_request(method, params) {
        CodexNormalizedServerRequest::Permission {
            mut prompt,
            decision_map,
            ty,
        } => {
            prompt.subagent_id = attributed_subagent;

            bridge_cancellable_interaction(
                state,
                |guard| &mut guard.pending_server_requests,
                id,
                events_tx,
                |responder| ClientEvent::PermissionRequested { prompt, responder },
                PermissionDecision::Cancelled,
                move |decision| {
                    let payload = build_codex_approval_response(decision, &decision_map, &ty);
                    let _ = responder.respond_ok(payload);
                },
            );
        }
        CodexNormalizedServerRequest::UserInput {
            mut prompt,
            question_ids,
        } => {
            prompt.subagent_id = attributed_subagent;

            bridge_cancellable_interaction(
                state,
                |guard| &mut guard.pending_server_requests,
                id,
                events_tx,
                |responder| ClientEvent::QuestionRequested { prompt, responder },
                QuestionDecision::Cancelled,
                move |decision| {
                    let payload = build_codex_user_input_response(decision, &question_ids);
                    let _ = responder.respond_ok(payload);
                },
            );
        }
        CodexNormalizedServerRequest::McpElicitationForm(mut prompt) => {
            prompt.subagent_id = attributed_subagent;

            bridge_cancellable_interaction(
                state,
                |guard| &mut guard.pending_server_requests,
                id,
                events_tx,
                |responder| ClientEvent::QuestionRequested { prompt, responder },
                QuestionDecision::Cancelled,
                move |decision| {
                    let payload = build_codex_mcp_question_response(decision);
                    let _ = responder.respond_ok(payload);
                },
            );
        }
        CodexNormalizedServerRequest::McpElicitationUrl(mut prompt) => {
            prompt.subagent_id = attributed_subagent;

            bridge_cancellable_interaction(
                state,
                |guard| &mut guard.pending_server_requests,
                id,
                events_tx,
                |responder| ClientEvent::UrlRequested { prompt, responder },
                UrlDecision::Cancelled,
                move |decision| {
                    let payload = build_codex_mcp_url_response(decision);
                    let _ = responder.respond_ok(payload);
                },
            );
        }
        CodexNormalizedServerRequest::Unsupported => {
            let _ =
                responder.respond_error(-32601, &format!("Unsupported server request '{method}'"));
        }
    }
}

pub(super) fn settle_turn_with_error(state: &Arc<Mutex<CodexClientState>>, message: &str) {
    let finished = state.lock().active_turn.take();

    let Some(mut turn) = finished else {
        return;
    };
    let Some(done_tx) = turn.done_tx.take() else {
        return;
    };

    let err = if is_codex_auth_error(message) {
        ChatError::auth_required(message)
    } else {
        ChatError::internal(message)
    };

    let _ = done_tx.send(Err(err));
}

pub(super) fn settle_turn_from_status(
    state: &Arc<Mutex<CodexClientState>>,
    turn_obj: &Map<String, Value>,
) {
    let status = turn_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");

    let (finished, usage) = {
        let mut guard = state.lock();
        (guard.active_turn.take(), guard.last_turn_usage)
    };

    let Some(mut turn) = finished else {
        return;
    };
    let Some(done_tx) = turn.done_tx.take() else {
        return;
    };

    let result = match status {
        "completed" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::EndTurn,
            usage,
        }),
        "interrupted" => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Cancelled,
            usage,
        }),
        "failed" => {
            let message = turn_obj
                .get("error")
                .and_then(|err| {
                    err.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| err.as_str())
                })
                .unwrap_or("Codex turn failed");

            if is_codex_auth_error(message) {
                Err(ChatError::auth_required(message))
            } else {
                Err(ChatError::internal(message))
            }
        }
        _ => Ok(PromptOutcome {
            stop_reason: PromptStopReason::Other,
            usage,
        }),
    };

    let _ = done_tx.send(result);
}

pub(super) fn extract_response_thread_id(response: &Value) -> Result<String, ChatError> {
    response
        .get("thread")
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .or_else(|| response.get("threadId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ChatError::internal("Codex server response missing thread.id"))
}

pub(super) fn map_codex_error(error: ChatError) -> ChatError {
    let message = error.user_message();

    if is_codex_auth_error(&message) {
        ChatError::auth_required(message)
    } else {
        error
    }
}

pub(super) fn is_codex_method_unavailable(error: &ChatError) -> bool {
    let lower = error.to_string().to_ascii_lowercase();
    lower.contains("method not found")
        || lower.contains("unknown variant")
        || lower.contains("unknown method")
        || lower.contains("-32601")
        || (lower.contains("-32600") && lower.contains("thread/revert"))
}

pub(super) fn map_codex_resume_error(thread_id: &str, error: ChatError) -> ChatError {
    let message = error.to_string();
    let lower = message.to_ascii_lowercase();

    if lower.contains("not found")
        || lower.contains("no rollout")
        || lower.contains("unknown thread")
        || lower.contains("does not exist")
    {
        return ChatError::not_found(format!(
            "Codex thread '{thread_id}' could not be found: {message}"
        ));
    }

    map_codex_error(error)
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    fn test_state() -> Arc<Mutex<CodexClientState>> {
        Arc::new(Mutex::new(CodexClientState {
            initialized: true,
            closed: false,
            active_thread_id: Some("thread-1".to_string()),
            active_cwd: String::new(),
            active_workspace_roots: Vec::new(),
            config: CodexConfigSnapshot {
                mode_id: CODEX_DEFAULT_MODE_ID.to_string(),
                models: Vec::new(),
                current_model: None,
                current_effort: None,
                allow_bypass_permissions: false,
            },
            next_turn_seq: 0,
            active_turn: None,
            last_turn_usage: None,
            last_compaction: None,
            streamed_agent_items: HashSet::new(),
            streamed_reasoning_items: HashSet::new(),
            seen_async_question_items: HashSet::new(),
            command_output_tails: HashMap::new(),
            skills_by_name: Arc::new(HashMap::new()),
            pending_server_requests: PendingInteractionMap::new(),
            child_threads: HashMap::new(),
            telemetry: None,
        }))
    }

    #[test]
    fn codex_compaction_deduplicates_item_and_thread_notifications_for_same_turn() {
        let state = test_state();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        emit_codex_compaction_once(
            &state,
            &events_tx,
            Some("turn-1".to_string()),
            CodexCompactionSource::ItemCompleted,
            None,
        );

        emit_codex_compaction_once(
            &state,
            &events_tx,
            Some("turn-1".to_string()),
            CodexCompactionSource::ThreadCompacted,
            None,
        );

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompacted { message: None })
        ));
        assert!(events_rx.try_recv().is_err());

        // Reverse order on the next turn also deduplicates.
        emit_codex_compaction_once(
            &state,
            &events_tx,
            Some("turn-2".to_string()),
            CodexCompactionSource::ThreadCompacted,
            Some("Compacted".to_string()),
        );

        emit_codex_compaction_once(
            &state,
            &events_tx,
            Some("turn-2".to_string()),
            CodexCompactionSource::ItemCompleted,
            None,
        );

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompacted { message: Some(ref msg) }) if msg == "Compacted"
        ));
        assert!(events_rx.try_recv().is_err());
    }
}
