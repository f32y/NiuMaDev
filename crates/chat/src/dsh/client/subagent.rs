//! DSH child subagent tree discovery, concurrent follow streams, and subagent history normalization.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use nmd_base::FieldPatch;
use nmd_base::id::SubagentId;
use nmd_protocol::chat::SubagentStatus;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::time::sleep;

use super::events::{
    DshAssistantStreamTracker, StreamedMessageCoverage, dsh_assistant_message_events,
    dsh_tool_call_started_event, dsh_tool_result_event, parse_dsh_tool_call_data,
};
use super::{
    ChildFollowEntry, DSH_SUBAGENT_DISCOVERY_DEBOUNCE, DshClientState,
    MAX_CONCURRENT_CHILD_FOLLOWS, MAX_DSH_SUBAGENT_DEPTH, MAX_DSH_SUBAGENTS, MAX_DSH_SUMMARY_CHARS,
};
use crate::agent_client::{
    ClientEvent, InlineImageSource, LoadedSubagentHistory, SubagentDelta, TranscriptEvent,
    TranscriptTarget, emit_transcript_event, extract_inline_image_from_block,
};
use crate::dsh::normalize::{
    extract_assistant_stream_record_updates, extract_dsh_assistant_usage_metrics,
    extract_dsh_session_title, parse_dsh_model_selection,
};
use crate::dsh::pool::DshSharedServer;
use crate::dsh::transport::DshStreamEvent;
use crate::normalize_common::truncate_chars;
use crate::time::now_ms;

pub(super) fn is_dsh_subagent_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();

    matches!(
        lower.as_str(),
        "subagent" | "subagent_fork" | "spawn_subagent"
    )
}

pub(super) fn map_dsh_session_status(raw: &str) -> Option<SubagentStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "running" | "active" | "in_progress" | "streaming" => Some(SubagentStatus::Running),
        "pending" | "queued" => Some(SubagentStatus::Pending),
        "idle" | "waiting" | "paused" => Some(SubagentStatus::Idle),
        "completed" | "done" | "finished" => Some(SubagentStatus::Completed),
        "failed" | "error" => Some(SubagentStatus::Failed),
        "stopped" | "cancelled" | "canceled" | "aborted" | "interrupted" => {
            Some(SubagentStatus::Stopped)
        }
        _ => None,
    }
}

pub(super) fn resolve_dsh_parent_subagent(
    guard: &DshClientState,
    child_sid: &str,
) -> Option<SubagentId> {
    let parent_sid = guard
        .child_sessions
        .get(child_sid)
        .and_then(|child| child.parent_session_id.as_deref())?;

    if guard.active_session_id.as_deref() == Some(parent_sid) {
        None
    } else {
        Some(SubagentId::from(parent_sid))
    }
}

pub(super) fn schedule_subagent_discovery(
    server: &Arc<DshSharedServer>,
    subscriber_id: u64,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    let mut guard = state.lock();

    if guard.closed || guard.active_session_id.is_none() {
        return;
    }

    if let Some(existing) = guard.discovery_task.take() {
        existing.abort();
    }

    let srv = Arc::clone(server);
    let st = Arc::clone(state);
    let tx = events_tx.clone();

    let handle = tokio::spawn(async move {
        sleep(DSH_SUBAGENT_DISCOVERY_DEBOUNCE).await;

        let root_session_id = {
            let guard = st.lock();

            if guard.closed {
                return;
            }

            guard.active_session_id.clone()
        };

        let Some(root_sid) = root_session_id else {
            return;
        };

        let Ok(response) = srv.call("session/list", json!({ "request": {} })).await else {
            return;
        };

        let items = response
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let discovered = discover_dsh_subagent_tree(&root_sid, &items);

        for entry in discovered {
            let child_id = entry.delta.subagent_id.as_str().to_string();
            let is_active = entry.delta.status.is_some_and(SubagentStatus::is_active);

            let should_follow = {
                let mut guard = st.lock();

                if guard.closed {
                    return;
                }

                let active_follow_count = guard
                    .child_sessions
                    .values()
                    .filter(|child| child.follow.is_some())
                    .count();

                let child = guard.child_sessions.entry(child_id.clone()).or_default();

                child.parent_session_id = Some(entry.parent_session_id.clone());

                is_active
                    && child.follow.is_none()
                    && active_follow_count < MAX_CONCURRENT_CHILD_FOLLOWS
            };

            srv.register_child_session(child_id.clone(), subscriber_id);

            let _ = tx.send(ClientEvent::SubagentUpserted(entry.delta));

            if should_follow {
                spawn_child_follow_stream(
                    Arc::clone(&srv),
                    subscriber_id,
                    Arc::clone(&st),
                    tx.clone(),
                    child_id,
                );
            }
        }
    });

    guard.discovery_task = Some(handle);
}

pub(super) struct DiscoveredDshSubagent {
    parent_session_id: String,
    delta: SubagentDelta,
}

pub(super) fn discover_dsh_subagent_tree(
    root_session_id: &str,
    items: &[Value],
) -> Vec<DiscoveredDshSubagent> {
    let mut children_by_parent: HashMap<String, Vec<&Map<String, Value>>> = HashMap::new();

    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };

        if obj.get("origin").and_then(Value::as_str) != Some("subagent") {
            continue;
        }

        let Some(parent_id) = obj
            .get("parentSessionId")
            .or_else(|| obj.get("parentId"))
            .or_else(|| obj.get("parent").and_then(|p| p.get("sessionId")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        children_by_parent
            .entry(parent_id.to_string())
            .or_default()
            .push(obj);
    }

    let mut out = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();

    visited.insert(root_session_id.to_string());
    queue.push_back((root_session_id.to_string(), 0));

    while let Some((current_parent, depth)) = queue.pop_front() {
        if depth >= MAX_DSH_SUBAGENT_DEPTH || out.len() >= MAX_DSH_SUBAGENTS {
            break;
        }

        let Some(children) = children_by_parent.get(&current_parent) else {
            continue;
        };

        for obj in children {
            if out.len() >= MAX_DSH_SUBAGENTS {
                break;
            }

            let Some(sid) = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            if !visited.insert(sid.to_string()) {
                continue;
            }

            let proj_values = obj
                .get("projections")
                .and_then(|p| p.get("values"))
                .and_then(Value::as_object);

            let label = proj_values
                .and_then(|vals| extract_dsh_session_title(&Value::Object(vals.clone())))
                .or_else(|| {
                    obj.get("title")
                        .or_else(|| obj.get("label"))
                        .or_else(|| obj.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string)
                });

            let model_sel = proj_values
                .and_then(|vals| vals.get("modelSelection"))
                .and_then(parse_dsh_model_selection);

            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .and_then(map_dsh_session_status)
                .or(Some(SubagentStatus::Completed));

            let is_terminal = status.is_some_and(SubagentStatus::is_terminal);
            let started_at_ms = obj.get("createdAt").and_then(Value::as_u64);

            let settled_at_ms = is_terminal.then(|| {
                obj.get("updatedAt")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(now_ms)
            });

            let parent_subagent_id = (current_parent != root_session_id)
                .then(|| SubagentId::from(current_parent.as_str()));

            out.push(DiscoveredDshSubagent {
                parent_session_id: current_parent.clone(),
                delta: SubagentDelta {
                    subagent_id: SubagentId::from(sid),
                    parent_subagent_id,
                    label,
                    agent_type: obj
                        .get("agentType")
                        .or_else(|| obj.get("role"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    model: model_sel.as_ref().map(|sel| sel.model.clone()),
                    effort: model_sel.and_then(|sel| sel.reasoning_effort),
                    status,
                    started_at_ms,
                    settled_at_ms,
                    current_operation: FieldPatch::clear_if(is_terminal),
                    can_stop: Some(status.is_some_and(SubagentStatus::is_active)),
                    has_transcript: Some(true),
                    ..SubagentDelta::default()
                },
            });

            queue.push_back((sid.to_string(), depth + 1));
        }
    }

    out
}

pub(super) fn spawn_child_follow_stream(
    server: Arc<DshSharedServer>,
    subscriber_id: u64,
    state: Arc<Mutex<DshClientState>>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    child_session_id: String,
) {
    {
        let mut guard = state.lock();

        let active_follow_count = guard
            .child_sessions
            .values()
            .filter(|child| child.follow.is_some())
            .count();

        if guard.closed
            || guard
                .child_sessions
                .get(&child_session_id)
                .is_some_and(|child| child.follow.is_some())
            || active_follow_count >= MAX_CONCURRENT_CHILD_FOLLOWS
        {
            return;
        }

        guard
            .child_sessions
            .entry(child_session_id.clone())
            .or_default()
            .follow = Some(ChildFollowEntry {
            stream: None,
            task: None,
        });
    }

    let sid_clone = child_session_id.clone();
    let srv = Arc::clone(&server);
    let st = Arc::clone(&state);

    let task = tokio::spawn(async move {
        struct ChildFollowCleanupGuard {
            state: Arc<Mutex<DshClientState>>,
            session_id: String,
        }

        impl Drop for ChildFollowCleanupGuard {
            fn drop(&mut self) {
                let removed = self
                    .state
                    .lock()
                    .child_sessions
                    .get_mut(&self.session_id)
                    .and_then(|child| child.follow.take());

                drop(removed);
            }
        }

        let _cleanup_guard = ChildFollowCleanupGuard {
            state: Arc::clone(&st),
            session_id: sid_clone.clone(),
        };

        let Ok((stream_handle, mut stream_rx)) = srv
            .open_stream(
                "session/follow",
                json!({
                    "request": {
                        "address": { "kind": "session", "sessionId": sid_clone },
                        "activate": false,
                        "assistantStream": true,
                        "maxMessages": 100,
                    }
                }),
            )
            .await
        else {
            return;
        };

        let rejected_handle = {
            let mut guard = st.lock();

            if guard.closed {
                Some(stream_handle)
            } else if let Some(entry) = guard
                .child_sessions
                .get_mut(&sid_clone)
                .and_then(|child| child.follow.as_mut())
            {
                entry.stream = Some(stream_handle);

                None
            } else {
                Some(stream_handle)
            }
        };

        if let Some(handle) = rejected_handle {
            handle.cancel();

            return;
        }

        let mut stream_tracker = DshAssistantStreamTracker::default();
        let mut child_tool_names: HashMap<String, String> = HashMap::new();

        let subagent_id = SubagentId::from(sid_clone.as_str());

        while let Some(ev) = stream_rx.recv().await {
            let parent_subagent_id = resolve_dsh_parent_subagent(&st.lock(), &sid_clone);

            match ev {
                DshStreamEvent::Item(frame) => match frame.get("type").and_then(Value::as_str) {
                    Some("snapshot") => {
                        stream_tracker.reset();

                        if let Some(records) = frame.get("records").and_then(Value::as_array) {
                            for entry in records {
                                if let Some(event) = entry.get("event").and_then(Value::as_object) {
                                    handle_child_session_event(
                                        &srv,
                                        subscriber_id,
                                        &st,
                                        &events_tx,
                                        &subagent_id,
                                        parent_subagent_id.clone(),
                                        event,
                                        &mut stream_tracker,
                                        &mut child_tool_names,
                                    );
                                }
                            }
                        }

                        if let Some(active_attempt) = frame
                            .get("assistantStream")
                            .and_then(|s| s.get("activeAttempt"))
                            .and_then(Value::as_object)
                            && let Some(active_stream) =
                                active_attempt.get("stream").and_then(Value::as_array)
                        {
                            let updates = extract_assistant_stream_record_updates(active_stream);

                            stream_tracker.adopt_snapshot_attempt(active_attempt, &updates);

                            let target = TranscriptTarget::Subagent {
                                subagent_id: &subagent_id,
                                parent_subagent_id: parent_subagent_id.as_ref(),
                            };

                            for update in updates {
                                match update {
                                    ClientEvent::AssistantTextDelta { delta } => {
                                        emit_transcript_event(
                                            &events_tx,
                                            target,
                                            TranscriptEvent::AssistantTextDelta(delta),
                                        );
                                    }
                                    ClientEvent::ThoughtTextDelta { delta } => {
                                        emit_transcript_event(
                                            &events_tx,
                                            target,
                                            TranscriptEvent::ThoughtTextDelta(delta),
                                        );
                                    }
                                    ClientEvent::AssistantImage(image) => {
                                        emit_transcript_event(
                                            &events_tx,
                                            target,
                                            TranscriptEvent::AssistantImage(image),
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    Some("assistant-stream") => {
                        if let Some(inner) = frame.get("frame").and_then(Value::as_object)
                            && let Some(event) = stream_tracker.accept_stream_frame(inner)
                        {
                            emit_transcript_event(
                                &events_tx,
                                TranscriptTarget::Subagent {
                                    subagent_id: &subagent_id,
                                    parent_subagent_id: parent_subagent_id.as_ref(),
                                },
                                event,
                            );
                        }
                    }
                    Some("event") => {
                        if let Some(event) = frame.get("event").and_then(Value::as_object) {
                            handle_child_session_event(
                                &srv,
                                subscriber_id,
                                &st,
                                &events_tx,
                                &subagent_id,
                                parent_subagent_id,
                                event,
                                &mut stream_tracker,
                                &mut child_tool_names,
                            );
                        }
                    }
                    _ => {}
                },
                DshStreamEvent::Error(_) | DshStreamEvent::End => break,
            }
        }
    });

    let should_abort = {
        let mut guard = state.lock();

        if guard.closed {
            true
        } else if let Some(entry) = guard
            .child_sessions
            .get_mut(&child_session_id)
            .and_then(|child| child.follow.as_mut())
        {
            entry.task = Some(task);

            return;
        } else {
            false
        }
    };

    if should_abort {
        task.abort();
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_child_session_event(
    server: &Arc<DshSharedServer>,
    subscriber_id: u64,
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    subagent_id: &SubagentId,
    parent_subagent_id: Option<SubagentId>,
    event: &Map<String, Value>,
    stream_tracker: &mut DshAssistantStreamTracker,
    tool_names: &mut HashMap<String, String>,
) {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let data = event.get("data");

    match event_type {
        "turn/start" => {
            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id: subagent_id.clone(),
                parent_subagent_id,
                status: Some(SubagentStatus::Running),
                can_stop: Some(true),
                has_transcript: Some(true),
                reopen: true,
                ..SubagentDelta::default()
            }));
        }
        "turn/end" => {
            let reason = data.and_then(|d| d.get("reason"));

            let kind = reason
                .and_then(|r| r.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("completed");

            let (status, error) = match kind {
                "aborted" | "interrupted" => (SubagentStatus::Stopped, None),
                "error" => {
                    let msg = reason
                        .and_then(|r| r.get("error"))
                        .and_then(|e| {
                            e.get("message")
                                .and_then(Value::as_str)
                                .or_else(|| e.as_str())
                        })
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string)
                        .or_else(|| Some("DSH subagent failed".to_string()));

                    (SubagentStatus::Failed, msg)
                }
                _ => (SubagentStatus::Completed, None),
            };

            let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                subagent_id: subagent_id.clone(),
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
        "user/message" => {
            if let Some((text, images)) = extract_dsh_user_message(data) {
                let _ = events_tx.send(ClientEvent::SubagentTranscript {
                    subagent_id: subagent_id.clone(),
                    parent_subagent_id,
                    event: TranscriptEvent::UserMessage {
                        text,
                        images,
                        created_at_ms: event.get("ts").and_then(Value::as_u64),
                    },
                });
            }
        }
        "assistant/message" => {
            let already_streamed = stream_tracker.take_streamed_coverage_for_message(event);

            let mut text_parts = Vec::new();

            let target = TranscriptTarget::Subagent {
                subagent_id,
                parent_subagent_id: parent_subagent_id.as_ref(),
            };

            dsh_assistant_message_events(
                data,
                already_streamed,
                |ev| emit_transcript_event(events_tx, target, ev),
                |text| text_parts.push(text.to_string()),
            );

            let tokens = data
                .and_then(extract_dsh_assistant_usage_metrics)
                .and_then(|sample| {
                    let total = sample
                        .total_input_tokens
                        .unwrap_or(0)
                        .saturating_add(sample.output_tokens.unwrap_or(0));

                    (total > 0).then_some(total)
                });

            let last_message = (!text_parts.is_empty())
                .then(|| truncate_chars(&text_parts.join("\n"), MAX_DSH_SUMMARY_CHARS));

            if tokens.is_some() || last_message.is_some() {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id: subagent_id.clone(),
                    parent_subagent_id,
                    tokens,
                    last_message,
                    ..SubagentDelta::default()
                }));
            }
        }
        "tool/call" => {
            if let Some(parsed) = parse_dsh_tool_call_data(data) {
                let is_subagent_tool = is_dsh_subagent_tool_name(&parsed.name);

                tool_names.insert(parsed.call_id.clone(), parsed.name.clone());
                state.lock().cache_tool_call(parsed.clone());

                emit_transcript_event(
                    events_tx,
                    TranscriptTarget::Subagent {
                        subagent_id,
                        parent_subagent_id: parent_subagent_id.as_ref(),
                    },
                    dsh_tool_call_started_event(parsed),
                );

                if is_subagent_tool {
                    schedule_subagent_discovery(server, subscriber_id, state, events_tx);
                }
            }
        }
        "tool/result" => {
            let is_replace = event
                .get("surfaceOp")
                .and_then(|op| op.get("op"))
                .and_then(Value::as_str)
                == Some("replace");

            if is_replace {
                return;
            }

            if let Some(ev) = dsh_tool_result_event(data, |cid| tool_names.get(cid).cloned()) {
                emit_transcript_event(
                    events_tx,
                    TranscriptTarget::Subagent {
                        subagent_id,
                        parent_subagent_id: parent_subagent_id.as_ref(),
                    },
                    ev,
                );
            }
        }
        _ => {}
    }
}

pub(super) fn handle_child_projection_update(
    state: &Arc<Mutex<DshClientState>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    session_id: &str,
    key: &str,
    value: &Value,
) {
    let parent_subagent_id = resolve_dsh_parent_subagent(&state.lock(), session_id);
    let subagent_id = SubagentId::from(session_id);

    match key {
        "modelSelection" => {
            if let Some(sel) = parse_dsh_model_selection(value) {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    model: Some(sel.model),
                    effort: sel.reasoning_effort,
                    ..SubagentDelta::default()
                }));
            }
        }
        "title" | "sessionTitle" | "summary" => {
            let mut map = Map::new();

            map.insert(key.to_string(), value.clone());

            if let Some(title) = extract_dsh_session_title(&Value::Object(map)) {
                let _ = events_tx.send(ClientEvent::SubagentUpserted(SubagentDelta {
                    subagent_id,
                    parent_subagent_id,
                    label: Some(title),
                    ..SubagentDelta::default()
                }));
            }
        }
        _ => {}
    }
}

pub(super) fn normalize_dsh_subagent_history(
    subagent_id: &SubagentId,
    records: &[Value],
    projections: Option<&Map<String, Value>>,
) -> Option<LoadedSubagentHistory> {
    let mut events = Vec::new();
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut last_assistant_text: Option<String> = None;

    for record in records {
        let event = record
            .get("event")
            .and_then(Value::as_object)
            .or_else(|| record.as_object());

        let Some(event) = event else {
            continue;
        };

        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        let data = event.get("data");

        match event_type {
            "user/message" => {
                if let Some((text, images)) = extract_dsh_user_message(data) {
                    events.push(TranscriptEvent::UserMessage {
                        text,
                        images,
                        created_at_ms: event.get("ts").and_then(Value::as_u64),
                    });
                }
            }
            "assistant/message" => {
                dsh_assistant_message_events(
                    data,
                    StreamedMessageCoverage::default(),
                    |ev| events.push(ev),
                    |text| last_assistant_text = Some(text.to_string()),
                );
            }
            "tool/call" => {
                if let Some(parsed) = parse_dsh_tool_call_data(data) {
                    tool_names.insert(parsed.call_id.clone(), parsed.name.clone());
                    events.push(dsh_tool_call_started_event(parsed));
                }
            }
            "tool/result" => {
                if let Some(ev) = dsh_tool_result_event(data, |cid| tool_names.get(cid).cloned()) {
                    events.push(ev);
                }
            }
            _ => {}
        }
    }

    let label =
        projections.and_then(|vals| extract_dsh_session_title(&Value::Object(vals.clone())));

    let model_sel = projections
        .and_then(|vals| vals.get("modelSelection"))
        .and_then(parse_dsh_model_selection);

    if events.is_empty() && label.is_none() && model_sel.is_none() {
        return None;
    }

    let summary_patch = Some(SubagentDelta {
        subagent_id: subagent_id.clone(),
        label,
        model: model_sel.as_ref().map(|sel| sel.model.clone()),
        effort: model_sel.and_then(|sel| sel.reasoning_effort),
        last_message: last_assistant_text
            .map(|text| truncate_chars(text.trim(), MAX_DSH_SUMMARY_CHARS)),
        has_transcript: Some(true),
        ..SubagentDelta::default()
    });

    Some(LoadedSubagentHistory {
        events,
        summary_patch,
        refresh_on_reopen: false,
    })
}

pub(super) fn extract_dsh_user_message(
    data: Option<&Value>,
) -> Option<(String, Vec<InlineImageSource>)> {
    let content = data?
        .get("message")
        .and_then(|m| m.get("content"))
        .or_else(|| data?.get("content"))?;

    match content {
        Value::String(text) => {
            let trimmed = text.trim();

            (!trimmed.is_empty()).then(|| (trimmed.to_string(), Vec::new()))
        }
        Value::Array(blocks) => {
            let mut texts = Vec::new();
            let mut images = Vec::new();

            for block in blocks {
                if let Some(img) = extract_inline_image_from_block(Some(block)) {
                    images.push(img);
                } else if let Some(text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                {
                    texts.push(text.to_string());
                }
            }

            (!texts.is_empty() || !images.is_empty()).then(|| (texts.join("\n"), images))
        }
        _ => None,
    }
}

#[cfg(test)]
mod subagent_tests {
    use serde_json::json;

    use super::super::events::handle_session_event;
    use super::super::*;
    use super::*;

    #[test]
    fn dsh_subagent_bfs_discovers_nested_descendants_and_normalizes_history() {
        let items = vec![
            json!({
                "sessionId": "root-1",
                "origin": "user"
            }),
            json!({
                "sessionId": "sub-1",
                "origin": "subagent",
                "parentSessionId": "root-1",
                "status": "running",
                "createdAt": 1000,
                "projections": {
                    "values": {
                        "title": "Code Searcher",
                        "modelSelection": { "provider": "deepseek", "model": "deepseek-reasoner" }
                    }
                }
            }),
            json!({
                "sessionId": "grandchild-1",
                "origin": "subagent",
                "parentSessionId": "sub-1",
                "status": "completed",
                "createdAt": 1200,
                "updatedAt": 2000,
                "title": "Leaf Reader"
            }),
            json!({
                "sessionId": "unrelated-sub",
                "origin": "subagent",
                "parentSessionId": "other-root",
                "status": "running"
            }),
        ];

        let discovered = discover_dsh_subagent_tree("root-1", &items);

        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].delta.subagent_id.as_str(), "sub-1");
        assert_eq!(discovered[0].delta.parent_subagent_id, None);
        assert_eq!(discovered[0].delta.label.as_deref(), Some("Code Searcher"));
        assert_eq!(
            discovered[0].delta.model.as_deref(),
            Some("deepseek-reasoner")
        );
        assert_eq!(discovered[0].delta.status, Some(SubagentStatus::Running));
        assert_eq!(discovered[0].delta.can_stop, Some(true));

        assert_eq!(discovered[1].delta.subagent_id.as_str(), "grandchild-1");
        assert_eq!(
            discovered[1]
                .delta
                .parent_subagent_id
                .as_ref()
                .map(SubagentId::as_str),
            Some("sub-1")
        );
        assert_eq!(discovered[1].delta.status, Some(SubagentStatus::Completed));

        let records = vec![
            json!({
                "type": "user/message",
                "ts": 1001,
                "data": { "message": { "content": "Search for handlers" } }
            }),
            json!({
                "type": "assistant/message",
                "data": {
                    "message": {
                        "content": [
                            { "type": "reasoning", "text": "Checking routes" },
                            { "type": "text", "text": "Found 3 handlers." }
                        ]
                    }
                }
            }),
        ];

        let mut projections = Map::new();

        projections.insert("title".to_string(), json!("Code Searcher"));

        let history = normalize_dsh_subagent_history(
            &SubagentId::from("sub-1"),
            &records,
            Some(&projections),
        )
        .expect("history normalized");

        assert_eq!(history.events.len(), 3);
        assert!(matches!(
            history.events[0],
            TranscriptEvent::UserMessage { .. }
        ));
        assert!(matches!(
            history.events[1],
            TranscriptEvent::ThoughtTextDelta(_)
        ));
        assert!(matches!(
            history.events[2],
            TranscriptEvent::AssistantTextDelta(_)
        ));
        assert_eq!(
            history
                .summary_patch
                .as_ref()
                .and_then(|p| p.last_message.as_deref()),
            Some("Found 3 handlers.")
        );
    }

    #[test]
    fn session_event_context_compacted_emits_only_for_completed_status() {
        let state = Arc::new(Mutex::new(DshClientState {
            initialized: true,
            closed: false,
            active_session_id: Some("sess-1".to_string()),
            config: DshConfigSnapshot {
                catalog: None,
                permission_catalog: None,
                permissions: None,
                plan: DshPlanProjection::default(),
                fallback_mode_id: DSH_DEFAULT_MODE_ID.to_string(),
                current_model_slug: None,
                current_effort: None,
                allow_bypass_permissions: false,
            },
            registered_commands: HashSet::new(),
            active_turn: None,
            last_turn_usage: None,
            context_used_tokens: None,
            context_window_tokens: None,
            cumulative_usage: None,
            stream_tracker: DshAssistantStreamTracker::default(),
            tool_calls_by_id: HashMap::new(),
            pending_waterfalls: PendingInteractionMap::new(),
            child_sessions: HashMap::new(),
            discovery_task: None,
        }));

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        let in_progress = json!({
            "type": "context/compacted",
            "seq": 1,
            "data": { "status": "in_progress" }
        });

        handle_session_event(
            &state,
            &events_tx,
            in_progress.as_object().expect("event obj"),
        );

        assert!(events_rx.try_recv().is_err());

        let completed = json!({
            "type": "context/compacted",
            "seq": 2,
            "data": { "status": "completed", "summary": "Context trimmed" }
        });

        handle_session_event(
            &state,
            &events_tx,
            completed.as_object().expect("event obj"),
        );

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::ContextCompacted { message: Some(ref msg) }) if msg == "Context trimmed"
        ));
    }

    #[test]
    fn assistant_stream_deduplicates_when_durable_message_precedes_end_frame() {
        let mut tracker = DshAssistantStreamTracker::default();

        let start = json!({
            "type": "start",
            "attemptId": "sess-1:1",
            "revision": 1,
            "startedAfterSeq": 10,
            "turn": 1,
            "step": 1
        });

        assert!(
            tracker
                .accept_stream_frame(start.as_object().unwrap())
                .is_none()
        );

        let thought_chunk = json!({
            "type": "chunk",
            "attemptId": "sess-1:1",
            "revision": 2,
            "index": 0,
            "time": 1000,
            "chunk": { "type": "reasoning-delta", "text": "Thinking..." }
        });

        assert!(matches!(
            tracker.accept_stream_frame(thought_chunk.as_object().unwrap()),
            Some(TranscriptEvent::ThoughtTextDelta(ref s)) if s == "Thinking..."
        ));

        let text_chunk = json!({
            "type": "chunk",
            "attemptId": "sess-1:1",
            "revision": 3,
            "index": 1,
            "time": 1001,
            "chunk": { "type": "text-delta", "text": "Answer." }
        });

        assert!(matches!(
            tracker.accept_stream_frame(text_chunk.as_object().unwrap()),
            Some(TranscriptEvent::AssistantTextDelta(ref s)) if s == "Answer."
        ));

        // Durable assistant/message arrives before the terminal end frame in DSH.
        let durable = json!({
            "type": "assistant/message",
            "seq": 11,
            "time": 1002,
            "surfaceOp": "append",
            "data": {
                "turn": 1,
                "step": 1,
                "message": {
                    "content": [
                        { "type": "reasoning", "text": "Thinking..." },
                        { "type": "text", "text": "Answer." }
                    ]
                }
            }
        });

        let coverage = tracker.take_streamed_coverage_for_message(durable.as_object().unwrap());

        assert!(coverage.thought);
        assert!(coverage.text);

        let mut emitted = Vec::new();
        let mut summary_texts = Vec::new();

        dsh_assistant_message_events(
            durable.get("data"),
            coverage,
            |ev| emitted.push(ev),
            |t| summary_texts.push(t.to_string()),
        );

        assert!(
            emitted.is_empty(),
            "streamed thought/text must not be emitted twice"
        );
        assert_eq!(summary_texts, vec!["Answer.".to_string()]);

        let end = json!({
            "type": "end",
            "attemptId": "sess-1:1",
            "revision": 4,
            "index": 2,
            "outcome": { "kind": "committed", "eventType": "assistant/message", "seq": 11 }
        });

        assert!(
            tracker
                .accept_stream_frame(end.as_object().unwrap())
                .is_none()
        );
    }

    #[test]
    fn assistant_stream_deduplicates_after_snapshot_reconnect_and_allows_unstreamed_messages() {
        let mut tracker = DshAssistantStreamTracker::default();

        let active_attempt = json!({
            "attemptId": "sess-1:2",
            "startedAfterSeq": 20,
            "turn": 2,
            "step": 1
        });

        let snapshot_updates = vec![
            ClientEvent::ThoughtTextDelta {
                delta: "Resumed thought".to_string(),
            },
            ClientEvent::AssistantTextDelta {
                delta: "Resumed answer".to_string(),
            },
        ];

        tracker.adopt_snapshot_attempt(active_attempt.as_object().unwrap(), &snapshot_updates);

        let durable = json!({
            "type": "assistant/message",
            "seq": 21,
            "surfaceOp": "append",
            "data": {
                "turn": 2,
                "step": 1,
                "message": {
                    "content": [
                        { "type": "reasoning", "text": "Resumed thought" },
                        { "type": "text", "text": "Resumed answer" }
                    ]
                }
            }
        });

        let coverage = tracker.take_streamed_coverage_for_message(durable.as_object().unwrap());

        assert!(coverage.thought && coverage.text);

        // A subsequent unstreamed durable message in another step must still emit.
        let unstreamed = json!({
            "type": "assistant/message",
            "seq": 22,
            "surfaceOp": "append",
            "data": {
                "turn": 2,
                "step": 2,
                "message": {
                    "content": [{ "type": "text", "text": "Non-streamed fallback" }]
                }
            }
        });

        let fallback_cov =
            tracker.take_streamed_coverage_for_message(unstreamed.as_object().unwrap());

        assert_eq!(fallback_cov, StreamedMessageCoverage::default());
    }

    #[test]
    fn assistant_stream_does_not_drop_message_when_attempt_streamed_zero_chunks() {
        let mut tracker = DshAssistantStreamTracker::default();

        let start = json!({
            "type": "start",
            "attemptId": "sess-1:3",
            "revision": 1,
            "startedAfterSeq": 30,
            "turn": 3,
            "step": 1
        });

        tracker.accept_stream_frame(start.as_object().unwrap());

        let durable = json!({
            "type": "assistant/message",
            "seq": 31,
            "surfaceOp": "append",
            "data": {
                "turn": 3,
                "step": 1,
                "message": {
                    "content": [{ "type": "text", "text": "Only in durable event" }]
                }
            }
        });

        let coverage = tracker.take_streamed_coverage_for_message(durable.as_object().unwrap());

        assert_eq!(coverage, StreamedMessageCoverage::default());
    }
}
