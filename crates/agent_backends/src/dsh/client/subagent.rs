//! DSH child subagent tree discovery, concurrent follow streams, and subagent history normalization.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use nmd_agent_core::agent_client::{
    ClientEvent, InlineImageSource, LoadedSubagentHistory, SubagentDelta, TranscriptEvent,
    TranscriptTarget, emit_transcript_event, extract_inline_image_from_block,
};
use nmd_agent_core::time::now_ms;
use nmd_agent_core::utils::{extract_str_any, extract_str_ref_any};
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::SubagentId;
use nmd_protocol::chat::SubagentStatus;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::time::sleep;

use crate::dsh::client::events::{
    DshAssistantStreamTracker, dsh_assistant_message_events, dsh_tool_call_started_event,
    dsh_tool_result_event, emit_dsh_stream_updates, extract_snapshot_active_attempt,
    is_replace_surface_op, parse_dsh_tool_call_data,
};
use crate::dsh::client::{
    ChildFollowEntry, DSH_SUBAGENT_DISCOVERY_DEBOUNCE, DshClientState,
    MAX_CONCURRENT_CHILD_FOLLOWS, MAX_DSH_SUBAGENT_DEPTH, MAX_DSH_SUBAGENTS, MAX_DSH_SUMMARY_CHARS,
};
use crate::dsh::normalize::{
    ParsedDshToolCall, extract_dsh_assistant_usage_metrics, extract_dsh_session_title,
    parse_dsh_model_selection,
};
use crate::dsh::pool::DshSharedServer;
use crate::dsh::transport::DshStreamEvent;

pub(super) fn is_dsh_subagent_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "subagent" | "subagent_fork" | "spawn_subagent"
    )
}

pub(super) fn resolve_dsh_parent_subagent(
    guard: &DshClientState,
    child_sid: &str,
) -> Option<SubagentId> {
    let parent_sid = guard
        .child_sessions
        .get(child_sid)
        .and_then(|child| child.parent_session_id.as_deref())?;

    if guard.session.active_session_id.as_deref() == Some(parent_sid) {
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

    if guard.session.closed || guard.session.active_session_id.is_none() {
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
            if guard.session.closed {
                return;
            }
            guard.session.active_session_id.clone()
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

                if guard.session.closed {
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
            let Some(sid) = extract_str_ref_any(obj, &["sessionId"]) else {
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
                .or_else(|| extract_str_any(obj, &["title", "label", "name"]));

            let model_sel = proj_values
                .and_then(|vals| vals.get("modelSelection"))
                .and_then(parse_dsh_model_selection);

            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .and_then(SubagentStatus::parse_known)
                .unwrap_or(SubagentStatus::Completed);

            let parent_subagent_id = (current_parent != root_session_id)
                .then(|| SubagentId::from(current_parent.as_str()));

            let base = SubagentDelta::new(sid)
                .with_parent(parent_subagent_id)
                .with_label(label)
                .with_agent_type(
                    obj.get("agentType")
                        .or_else(|| obj.get("role"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                )
                .with_model(model_sel.as_ref().map(|sel| sel.model.clone()))
                .with_effort(model_sel.and_then(|sel| sel.reasoning_effort))
                .with_started_at(obj.get("createdAt").and_then(Value::as_u64))
                .with_has_transcript(true);

            let delta = if status.is_terminal() {
                let settled_at = obj
                    .get("updatedAt")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(now_ms);
                base.settle(status, settled_at)
            } else {
                base.with_status(status).with_can_stop(status.is_active())
            };

            out.push(DiscoveredDshSubagent {
                parent_session_id: current_parent.clone(),
                delta,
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

        if guard.session.closed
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

            if guard.session.closed {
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

                        if let Some((active_attempt, updates)) =
                            extract_snapshot_active_attempt(&frame)
                        {
                            stream_tracker.adopt_snapshot_attempt(active_attempt, &updates);
                            let target = TranscriptTarget::Subagent {
                                subagent_id: subagent_id.clone(),
                                parent_subagent_id: parent_subagent_id.clone(),
                            };
                            emit_dsh_stream_updates(&events_tx, &target, updates);
                        }
                    }
                    Some("assistant-stream") => {
                        if let Some(inner) = frame.get("frame").and_then(Value::as_object)
                            && let Some(event) = stream_tracker.accept_stream_frame(inner)
                        {
                            let target = TranscriptTarget::Subagent {
                                subagent_id: subagent_id.clone(),
                                parent_subagent_id: parent_subagent_id.clone(),
                            };
                            emit_transcript_event(&events_tx, &target, event);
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

        if guard.session.closed {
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
            let _ = events_tx.send(ClientEvent::SubagentUpserted(
                SubagentDelta::new(subagent_id.clone())
                    .with_parent(parent_subagent_id)
                    .with_status(SubagentStatus::Running)
                    .with_can_stop(true)
                    .with_has_transcript(true)
                    .with_reopen(true),
            ));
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

            let _ = events_tx.send(ClientEvent::SubagentUpserted(
                SubagentDelta::new(subagent_id.clone())
                    .with_parent(parent_subagent_id)
                    .settle(status, now_ms())
                    .with_error(error)
                    .with_has_transcript(true),
            ));
        }
        "user/message" | "assistant/message" | "tool/call" | "tool/result" => {
            let target = TranscriptTarget::Subagent {
                subagent_id: subagent_id.clone(),
                parent_subagent_id: parent_subagent_id.clone(),
            };
            let mut text_parts = Vec::new();
            let mut trigger_discovery = false;

            process_dsh_child_transcript_event(
                event,
                Some(stream_tracker),
                tool_names,
                true,
                |ev| emit_transcript_event(events_tx, &target, ev),
                |text| text_parts.push(text.to_string()),
                |parsed| {
                    trigger_discovery |= is_dsh_subagent_tool_name(&parsed.name);
                    state.lock().cache_tool_call(parsed.clone());
                },
            );

            if event_type == "assistant/message" {
                let tokens =
                    data.and_then(extract_dsh_assistant_usage_metrics)
                        .and_then(|sample| {
                            let total = sample
                                .total_input_tokens
                                .unwrap_or(0)
                                .saturating_add(sample.output_tokens.unwrap_or(0));
                            (total > 0).then_some(total)
                        });

                let last_message = (!text_parts.is_empty())
                    .then(|| truncate_chars_plain(&text_parts.join("\n"), MAX_DSH_SUMMARY_CHARS));

                if tokens.is_some() || last_message.is_some() {
                    let _ = events_tx.send(ClientEvent::SubagentUpserted(
                        SubagentDelta::new(subagent_id.clone())
                            .with_parent(parent_subagent_id)
                            .with_tokens(tokens)
                            .with_last_message(last_message),
                    ));
                }
            }

            if trigger_discovery {
                schedule_subagent_discovery(server, subscriber_id, state, events_tx);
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
    let base = SubagentDelta::new(session_id).with_parent(parent_subagent_id);

    let delta = match key {
        "modelSelection" => parse_dsh_model_selection(value).map(|sel| {
            base.with_model(Some(sel.model))
                .with_effort(sel.reasoning_effort)
        }),
        "title" | "sessionTitle" | "summary" => {
            let mut map = Map::new();
            map.insert(key.to_string(), value.clone());
            extract_dsh_session_title(&Value::Object(map)).map(|title| base.with_label(Some(title)))
        }
        _ => None,
    };

    if let Some(delta) = delta {
        let _ = events_tx.send(ClientEvent::SubagentUpserted(delta));
    }
}

fn process_dsh_child_transcript_event(
    event: &Map<String, Value>,
    stream_tracker: Option<&mut DshAssistantStreamTracker>,
    tool_names: &mut HashMap<String, String>,
    skip_replace_results: bool,
    mut on_event: impl FnMut(TranscriptEvent),
    on_assistant_text: impl FnMut(&str),
    mut on_tool_call: impl FnMut(&ParsedDshToolCall),
) {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    let data = event.get("data");

    match event_type {
        "user/message" => {
            if let Some((text, images)) = extract_dsh_user_message(data) {
                on_event(TranscriptEvent::UserMessage {
                    text,
                    images,
                    async_question_replies: None,
                    created_at_ms: event.get("ts").and_then(Value::as_u64),
                });
            }
        }
        "assistant/message" => {
            let already_streamed = stream_tracker
                .map(|tracker| tracker.take_streamed_coverage_for_message(event))
                .unwrap_or_default();
            dsh_assistant_message_events(data, already_streamed, on_event, on_assistant_text);
        }
        "tool/call" => {
            if let Some(parsed) = parse_dsh_tool_call_data(data) {
                let is_subagent_tool = is_dsh_subagent_tool_name(&parsed.name);
                tool_names.insert(parsed.call_id.clone(), parsed.name.clone());
                on_tool_call(&parsed);
                if !is_subagent_tool {
                    on_event(dsh_tool_call_started_event(parsed));
                }
            }
        }
        "tool/result" => {
            if skip_replace_results && is_replace_surface_op(event) {
                return;
            }

            let mut is_subagent_tool = false;

            if let Some(ev) = dsh_tool_result_event(data, |cid| {
                let name = tool_names.get(cid).cloned();
                is_subagent_tool = name.as_deref().is_some_and(is_dsh_subagent_tool_name);
                name
            }) && !is_subagent_tool
            {
                on_event(ev);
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
        let Some(event) = record
            .get("event")
            .and_then(Value::as_object)
            .or_else(|| record.as_object())
        else {
            continue;
        };

        process_dsh_child_transcript_event(
            event,
            None,
            &mut tool_names,
            false,
            |ev| events.push(ev),
            |text| last_assistant_text = Some(text.to_string()),
            |_| {},
        );
    }

    let label =
        projections.and_then(|vals| extract_dsh_session_title(&Value::Object(vals.clone())));
    let model_sel = projections
        .and_then(|vals| vals.get("modelSelection"))
        .and_then(parse_dsh_model_selection);

    if events.is_empty() && label.is_none() && model_sel.is_none() {
        return None;
    }

    let summary_patch = Some(
        SubagentDelta::new(subagent_id.clone())
            .with_label(label)
            .with_model(model_sel.as_ref().map(|sel| sel.model.clone()))
            .with_effort(model_sel.and_then(|sel| sel.reasoning_effort))
            .with_last_message(
                last_assistant_text
                    .map(|text| truncate_chars_plain(text.trim(), MAX_DSH_SUMMARY_CHARS)),
            )
            .with_has_transcript(true),
    );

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

    use super::super::events::StreamedMessageCoverage;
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
            TranscriptEvent::ThoughtTextDelta("Resumed thought".to_string()),
            TranscriptEvent::AssistantTextDelta("Resumed answer".to_string()),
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
    fn dsh_suppresses_subagent_spawn_tool_calls_but_preserves_failures() {
        use nmd_protocol::chat::ToolCallStatus;

        use super::super::events::handle_session_event;

        let state = Arc::new(Mutex::new(DshClientState::new_for_test()));
        let (tx, mut rx) = mpsc::unbounded_channel();

        // 1. Successful `subagent` spawn emits no ToolCallStarted/ToolCallUpdated and triggers discovery.
        let spawn_call = json!({
            "type": "tool/call",
            "data": {
                "callId": "call-sub-1",
                "name": "subagent",
                "arguments": "{\"prompt\":\"audit\"}"
            }
        });

        assert!(handle_session_event(
            &state,
            &tx,
            spawn_call.as_object().unwrap()
        ));
        assert!(rx.try_recv().is_err());

        let spawn_ok = json!({
            "type": "tool/result",
            "data": {
                "message": {
                    "toolCallId": "call-sub-1",
                    "content": [{
                        "type": "tool-result",
                        "toolCallId": "call-sub-1",
                        "isError": false,
                        "content": [{ "type": "text", "text": "spawned child-1" }]
                    }]
                }
            }
        });

        assert!(handle_session_event(
            &state,
            &tx,
            spawn_ok.as_object().unwrap()
        ));
        assert!(rx.try_recv().is_err());

        // 2. Failed `spawn_subagent` re-emits start + failed update so errors remain visible.
        let fail_call = json!({
            "type": "tool/call",
            "data": {
                "callId": "call-sub-fail",
                "name": "spawn_subagent",
                "arguments": "{\"prompt\":\"fail\"}"
            }
        });

        assert!(handle_session_event(
            &state,
            &tx,
            fail_call.as_object().unwrap()
        ));
        assert!(rx.try_recv().is_err());

        let fail_result = json!({
            "type": "tool/result",
            "data": {
                "message": {
                    "toolCallId": "call-sub-fail",
                    "content": [{
                        "type": "tool-result",
                        "toolCallId": "call-sub-fail",
                        "isError": true,
                        "content": [{ "type": "text", "text": "spawn rejected" }]
                    }]
                }
            }
        });

        assert!(handle_session_event(
            &state,
            &tx,
            fail_result.as_object().unwrap()
        ));
        assert!(matches!(
            rx.try_recv().expect("re-emitted start"),
            ClientEvent::Transcript {
                event: TranscriptEvent::ToolCallStarted { name, .. },
                ..
            } if name == "spawn_subagent"
        ));
        assert!(matches!(
            rx.try_recv().expect("re-emitted failure"),
            ClientEvent::Transcript {
                event: TranscriptEvent::ToolCallUpdated(update),
                ..
            } if update.status == Some(ToolCallStatus::Failed)
        ));

        // 3. Regular tools still emit normally.
        let bash_call = json!({
            "type": "tool/call",
            "data": {
                "callId": "call-bash-1",
                "name": "bash",
                "arguments": "{\"command\":\"ls\"}"
            }
        });

        assert!(!handle_session_event(
            &state,
            &tx,
            bash_call.as_object().unwrap()
        ));
        assert!(matches!(
            rx.try_recv().expect("regular tool"),
            ClientEvent::Transcript {
                event: TranscriptEvent::ToolCallStarted { name, .. },
                ..
            } if name == "bash"
        ));
    }

    #[test]
    fn dsh_job_output_extraction_forwarding_and_string_tool_results() {
        use nmd_protocol::chat::ToolCallType;

        use super::super::events::handle_session_event;
        use crate::dsh::normalize::{
            extract_dsh_tool_result_update, normalize_dsh_job_view, normalize_dsh_tool_call,
        };

        // 1. `normalize_dsh_job_view` extracts command, cwd, exit_code, output preview, and file.
        let view_task = normalize_dsh_job_view(&json!({
            "id": "job-7",
            "kind": "bash",
            "status": "completed",
            "label": "Run tests",
            "command": "cargo test",
            "cwd": "/repo",
            "exitCode": 0,
            "startedAt": 1000,
            "finishedAt": 2500,
            "output": { "total": 128, "tail": "test result: ok.", "outputFile": "/tmp/job-7.log" }
        }))
        .expect("normalized job view");

        assert_eq!(view_task.command.as_deref(), Some("cargo test"));
        assert_eq!(view_task.exit_code, Some(0));
        assert_eq!(
            view_task.output_preview.as_deref(),
            Some("test result: ok.")
        );
        assert_eq!(view_task.output_file.as_deref(), Some("/tmp/job-7.log"));

        // 2. `job_output` classifies as Other (expandable) and forwards output to known jobs.
        let parsed_job_out =
            normalize_dsh_tool_call("call-jo-1", "job_output", "{\"jobId\":\"job-7\"}");
        assert_eq!(parsed_job_out.tool_type, ToolCallType::Other);
        assert_eq!(parsed_job_out.target_job_id.as_deref(), Some("job-7"));

        let state = Arc::new(Mutex::new(DshClientState::new_for_test()));
        let (tx, mut rx) = mpsc::unbounded_channel();

        let registered = json!({
            "type": "job/registered",
            "data": { "jobId": "job-7", "label": "Run tests", "startedAt": 1000 }
        });
        handle_session_event(&state, &tx, registered.as_object().unwrap());
        assert!(matches!(
            rx.try_recv().expect("job registered"),
            ClientEvent::BackgroundTaskUpserted(task) if task.task_id.as_str() == "job-7"
        ));

        let jo_call = json!({
            "type": "tool/call",
            "data": {
                "callId": "call-jo-1",
                "name": "job_output",
                "arguments": "{\"jobId\":\"job-7\"}"
            }
        });
        handle_session_event(&state, &tx, jo_call.as_object().unwrap());
        let _ = rx.try_recv().expect("job_output started");

        // String `content` inside `tool-result` plus forwarding to background task.
        let jo_res = json!({
            "type": "tool/result",
            "data": {
                "message": {
                    "toolCallId": "call-jo-1",
                    "content": [{
                        "type": "tool-result",
                        "toolCallId": "call-jo-1",
                        "content": "live stdout from job-7"
                    }]
                }
            }
        });
        handle_session_event(&state, &tx, jo_res.as_object().unwrap());

        assert!(matches!(
            rx.try_recv().expect("forwarded bg output"),
            ClientEvent::BackgroundTaskUpserted(task)
                if task.task_id.as_str() == "job-7"
                    && task.output_preview.as_deref() == Some("live stdout from job-7")
        ));
        assert!(matches!(
            rx.try_recv().expect("job_output tool update"),
            ClientEvent::Transcript {
                event: TranscriptEvent::ToolCallUpdated(update),
                ..
            } if update.output_text.as_deref() == Some("live stdout from job-7")
        ));

        // 3. `extract_dsh_tool_result_update` handles `{ output: { type: "text", value } }` and error text.
        let patch = extract_dsh_tool_result_update(
            &json!({
                "message": {
                    "toolCallId": "call-alt",
                    "content": [{
                        "type": "tool-result",
                        "toolCallId": "call-alt",
                        "output": { "type": "text", "value": "alt output text" }
                    }]
                }
            }),
            Some("bash"),
        )
        .expect("alt patch");
        assert_eq!(patch.output_text.as_deref(), Some("alt output text"));
    }
}
