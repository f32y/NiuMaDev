//! Codex subagent/collab thread normalization and thread history replay helpers.

use nmd_protocol::FieldPatch;
use nmd_protocol::chat::SubagentStatus;
use nmd_protocol::id::SubagentId;
use serde_json::{Map, Value};

use super::{
    MAX_RAW_INPUT_PREVIEW_CHARS, normalize_codex_item_completed_event,
    normalize_codex_item_started_event,
};
use crate::agent_client::{
    LoadedSubagentHistory, SubagentDelta, TranscriptEvent, extract_inline_images_from_value,
};
use crate::normalize_common::truncate_chars;
use crate::time::now_ms;

pub fn extract_codex_thread_id(params: &Value) -> Option<String> {
    let obj = params.as_object()?;

    for key in ["threadId", "thread_id", "conversationId"] {
        if let Some(id) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(id.to_string());
        }
    }

    obj.get("thread")
        .and_then(Value::as_object)
        .and_then(|thread| thread.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

pub fn extract_codex_parent_thread_id(params: &Value) -> Option<String> {
    let obj = params.as_object()?;

    for key in ["parentThreadId", "parent_thread_id"] {
        if let Some(id) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(id.to_string());
        }
    }

    let thread = obj.get("thread").and_then(Value::as_object)?;

    for key in ["parentThreadId", "parent_thread_id"] {
        if let Some(id) = thread
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(id.to_string());
        }
    }

    let source = thread.get("source").and_then(Value::as_object)?;

    let sub_agent = source
        .get("subAgent")
        .or_else(|| source.get("sub_agent"))
        .and_then(Value::as_object)?;

    let spawn = sub_agent
        .get("thread_spawn")
        .or_else(|| sub_agent.get("threadSpawn"))
        .and_then(Value::as_object)?;

    for key in ["parent_thread_id", "parentThreadId"] {
        if let Some(id) = spawn
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(id.to_string());
        }
    }

    None
}

pub fn extract_codex_subagent_total_tokens(token_usage: &Value) -> Option<u64> {
    let obj = token_usage.as_object()?;

    for section in ["total", "last"] {
        if let Some(total) = obj
            .get(section)
            .and_then(Value::as_object)
            .and_then(|entry| entry.get("totalTokens"))
            .and_then(Value::as_u64)
            .filter(|&val| val > 0)
        {
            return Some(total);
        }
    }

    None
}

pub fn is_codex_subagent_item_type(item_type: &str) -> bool {
    matches!(item_type, "collabAgentToolCall" | "subAgentActivity")
}

pub fn map_codex_subagent_status(raw: &str) -> Option<SubagentStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pendinginit" | "pending_init" | "pending" => Some(SubagentStatus::Pending),
        "inprogress" | "in_progress" | "running" | "active" => Some(SubagentStatus::Running),
        "idle" | "waiting" | "paused" => Some(SubagentStatus::Idle),
        "completed" | "done" | "succeeded" => Some(SubagentStatus::Completed),
        "failed" | "errored" | "error" => Some(SubagentStatus::Failed),
        "stopped" | "shutdown" | "interrupted" | "cancelled" | "canceled" | "declined"
        | "closed" => Some(SubagentStatus::Stopped),
        _ => None,
    }
}

pub fn normalize_codex_collab_subagent_deltas(
    item: &Map<String, Value>,
    phase_completed: bool,
    parent_subagent_id: Option<SubagentId>,
) -> Vec<SubagentDelta> {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

    if !is_codex_subagent_item_type(item_type) {
        return Vec::new();
    }

    let tool_name = item
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    let agents_states = item.get("agentsStates").and_then(Value::as_object);

    let mut receiver_ids: Vec<String> = Vec::new();

    if let Some(single) = item.get("agentThreadId").and_then(Value::as_str) {
        push_unique_non_empty(&mut receiver_ids, single);
    }

    if let Some(receivers) = item.get("receiverThreadIds").and_then(Value::as_array) {
        for entry in receivers {
            if let Some(id) = entry.as_str() {
                push_unique_non_empty(&mut receiver_ids, id);
            }
        }
    }

    if let Some(states) = agents_states {
        for key in states.keys() {
            push_unique_non_empty(&mut receiver_ids, key);
        }
    }

    if receiver_ids.is_empty()
        && item_type == "subAgentActivity"
        && let Some(fallback) = item.get("id").and_then(Value::as_str)
    {
        push_unique_non_empty(&mut receiver_ids, fallback);
    }

    if receiver_ids.is_empty() {
        return Vec::new();
    }

    let item_nickname = item
        .get("agentNickname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let item_role = item
        .get("agentRole")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let item_model = item
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let item_effort = item
        .get("reasoningEffort")
        .or_else(|| item.get("effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let prompt = item
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let item_status = item
        .get("status")
        .and_then(Value::as_str)
        .and_then(map_codex_subagent_status);

    let is_reopen = matches!(tool_name, "sendInput" | "resumeAgent");
    let is_close = tool_name == "closeAgent";
    let is_spawn = tool_name == "spawnAgent";
    let now = now_ms();

    receiver_ids
        .into_iter()
        .map(|tid| {
            let state_obj = agents_states
                .and_then(|map| map.get(&tid))
                .and_then(Value::as_object);

            let state_status = state_obj
                .and_then(|obj| obj.get("status"))
                .and_then(Value::as_str)
                .and_then(map_codex_subagent_status);

            let status = if is_close && phase_completed {
                Some(SubagentStatus::Stopped)
            } else if let Some(per_agent) = state_status {
                Some(per_agent)
            } else if !phase_completed {
                Some(SubagentStatus::Running)
            } else if is_spawn {
                match item_status {
                    Some(SubagentStatus::Failed) => Some(SubagentStatus::Failed),
                    Some(SubagentStatus::Stopped) => Some(SubagentStatus::Stopped),
                    _ => Some(SubagentStatus::Running),
                }
            } else {
                item_status
            };

            let is_terminal = status.is_some_and(SubagentStatus::is_terminal);

            let state_nickname = state_obj
                .and_then(|obj| {
                    obj.get("agentNickname")
                        .or_else(|| obj.get("nickname"))
                        .or_else(|| obj.get("name"))
                })
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let state_role = state_obj
                .and_then(|obj| obj.get("agentRole").or_else(|| obj.get("role")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let state_model = state_obj
                .and_then(|obj| obj.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let state_effort = state_obj
                .and_then(|obj| obj.get("reasoningEffort").or_else(|| obj.get("effort")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let state_message = state_obj
                .and_then(|obj| obj.get("message"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(|val| truncate_chars(val, MAX_RAW_INPUT_PREVIEW_CHARS));

            let state_error = state_obj
                .and_then(|obj| obj.get("error"))
                .and_then(|err| {
                    err.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| err.as_str())
                })
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(|val| truncate_chars(val, MAX_RAW_INPUT_PREVIEW_CHARS));

            let agent_type = state_role.or_else(|| item_role.clone());

            let label = state_nickname
                .or_else(|| item_nickname.clone())
                .or_else(|| agent_type.clone());

            let error = if status == Some(SubagentStatus::Failed) {
                state_error.or_else(|| state_message.clone())
            } else {
                state_error
            };

            let last_message = if status == Some(SubagentStatus::Failed) {
                None
            } else {
                state_message
            };

            let can_stop = if is_terminal {
                Some(false)
            } else if status.is_some_and(SubagentStatus::is_active) {
                Some(true)
            } else {
                None
            };

            SubagentDelta {
                subagent_id: SubagentId::from(tid),
                parent_subagent_id: parent_subagent_id.clone(),
                turn: None,
                label,
                agent_type,
                model: state_model.or_else(|| item_model.clone()),
                effort: state_effort.or_else(|| item_effort.clone()),
                status,
                started_at_ms: (!phase_completed || is_spawn).then_some(now),
                settled_at_ms: is_terminal.then_some(now),
                tokens: None,
                tool_count: None,
                current_operation: FieldPatch::clear_if(is_terminal),
                last_message,
                error,
                is_background: None,
                can_stop,
                has_transcript: Some(true),
                initial_prompt: (is_spawn && !is_reopen).then(|| prompt.clone()).flatten(),
                reopen: is_reopen,
            }
        })
        .collect()
}

pub fn normalize_codex_thread_read_history(
    response: &Value,
    subagent_id: &SubagentId,
) -> Option<LoadedSubagentHistory> {
    let thread = response.get("thread").and_then(Value::as_object)?;

    let mut events = Vec::new();
    let mut last_assistant_text: Option<String> = None;

    if let Some(turns) = thread.get("turns").and_then(Value::as_array) {
        for turn in turns {
            let Some(items) = turn.get("items").and_then(Value::as_array) else {
                continue;
            };

            for raw_item in items {
                let Some(item) = raw_item.as_object() else {
                    continue;
                };

                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

                match item_type {
                    "userMessage" => {
                        let text = extract_codex_user_message_text(item);
                        let images = extract_inline_images_from_value(item.get("content"));

                        if !text.is_empty() || !images.is_empty() {
                            events.push(TranscriptEvent::UserMessage {
                                text,
                                images,
                                created_at_ms: None,
                            });
                        }
                    }
                    "agentMessage" => {
                        if let Some(text) = item.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            last_assistant_text = Some(text.to_string());

                            events.push(TranscriptEvent::AssistantTextDelta(text.to_string()));
                        }

                        for image in extract_inline_images_from_value(item.get("content")) {
                            events.push(TranscriptEvent::AssistantImage(image));
                        }
                    }
                    "reasoning" => {
                        let text = extract_reasoning_item_text(item);

                        if !text.is_empty() {
                            events.push(TranscriptEvent::ThoughtTextDelta(text));
                        }
                    }
                    _ => {
                        if let Some(started) = normalize_codex_item_started_event(item) {
                            events.push(started);
                        }

                        if let Some(completed) = normalize_codex_item_completed_event(item, None) {
                            events.push(completed);
                        }
                    }
                }
            }
        }
    }

    let label = thread
        .get("name")
        .or_else(|| thread.get("agentNickname"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let model = thread
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let effort = thread
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    if events.is_empty() && label.is_none() && model.is_none() {
        return None;
    }

    let summary_patch = Some(SubagentDelta {
        subagent_id: subagent_id.clone(),
        label,
        model,
        effort,
        last_message: last_assistant_text
            .map(|text| truncate_chars(text.trim(), MAX_RAW_INPUT_PREVIEW_CHARS)),
        has_transcript: Some(true),
        ..SubagentDelta::default()
    });

    Some(LoadedSubagentHistory {
        events,
        summary_patch,
        refresh_on_reopen: false,
    })
}

fn push_unique_non_empty(list: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();

    if !trimmed.is_empty() && !list.iter().any(|existing| existing == trimmed) {
        list.push(trimmed.to_string());
    }
}

fn extract_codex_user_message_text(item: &Map<String, Value>) -> String {
    if let Some(text) = item
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return text.to_string();
    }

    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return String::new();
    };

    let parts: Vec<&str> = content
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;

            if obj.get("type").and_then(Value::as_str) != Some("text") {
                return None;
            }

            obj.get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
        })
        .collect();

    parts.join("\n")
}

pub fn extract_reasoning_item_text(item: &Map<String, Value>) -> String {
    for key in ["summary", "content"] {
        if let Some(entries) = item.get(key).and_then(Value::as_array) {
            let parts: Vec<&str> = entries
                .iter()
                .filter_map(Value::as_str)
                .filter(|val| !val.is_empty())
                .collect();

            if !parts.is_empty() {
                return parts.join("\n\n");
            }
        }
    }

    String::new()
}
