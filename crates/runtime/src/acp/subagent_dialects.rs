use nmd_protocol::chat::{SubagentOperation, SubagentStatus};
use nmd_protocol::id::SubagentId;
use serde_json::{Map, Value};

use crate::active_chat::now_ms;
use crate::agent_client::{ClientEvent, SubagentDelta, TranscriptEvent};

const MAX_SUMMARY_CHARS: usize = 4_000;
const MAX_OPERATION_CHARS: usize = 160;

/// Returns true when `session_update` is one of the generic ACP subagent summary notification kinds.
pub fn is_generic_acp_subagent_update_kind(kind: &str) -> bool {
    matches!(
        kind,
        "subagent_update"
            | "subagent_spawned"
            | "subagent_started"
            | "subagent.started"
            | "subagent.spawned"
            | "subagent_progress"
            | "subagent_updated"
            | "subagent.progress"
            | "subagent.updated"
            | "subagent_finished"
            | "subagent_completed"
            | "subagent.finished"
            | "subagent.completed"
            | "subagent_failed"
            | "subagent.failed"
            | "subagent_stopped"
            | "subagent_cancelled"
            | "subagent.stopped"
            | "subagent.cancelled"
    )
}

/// Normalizes any generic ACP `subagent_*` / `subagent.*` or `subagent_update` summary payload.
pub fn normalize_generic_acp_subagent_update(
    kind: &str,
    update: &Map<String, Value>,
) -> Option<SubagentDelta> {
    if !is_generic_acp_subagent_update_kind(kind) {
        return None;
    }

    let subagent_id = extract_str_any(
        update,
        &[
            "subagentId",
            "subagent_id",
            "childSessionId",
            "child_session_id",
            "id",
            "sessionId",
        ],
    )?;

    let parent_subagent_id = extract_str_any(
        update,
        &[
            "parentSubagentId",
            "parent_subagent_id",
            "parentSessionId",
            "parent_session_id",
        ],
    )
    .map(SubagentId::from);

    let default_status =
        match kind {
            "subagent_spawned" | "subagent_started" | "subagent.started" | "subagent.spawned" => {
                Some(SubagentStatus::Running)
            }
            "subagent_finished" | "subagent_completed" | "subagent.finished"
            | "subagent.completed" => Some(SubagentStatus::Completed),
            "subagent_failed" | "subagent.failed" => Some(SubagentStatus::Failed),
            "subagent_stopped" | "subagent_cancelled" | "subagent.stopped"
            | "subagent.cancelled" => Some(SubagentStatus::Stopped),
            _ => None,
        };

    let status = update
        .get("status")
        .and_then(Value::as_str)
        .map(SubagentStatus::parse)
        .or(default_status);

    let is_terminal = status.is_some_and(SubagentStatus::is_terminal);
    let now = now_ms();

    let label = extract_str_any(update, &["label", "title", "name", "role"]);
    let agent_type = extract_str_any(update, &["agentType", "agent_type", "typeName"]);
    let model = extract_str_any(update, &["model"]);
    let effort = extract_str_any(update, &["effort", "reasoningEffort"]);

    let error = extract_str_any(update, &["error", "errorMessage", "error_message"])
        .map(|val| truncate_chars(&val, MAX_SUMMARY_CHARS));

    let last_message = extract_str_any(
        update,
        &["lastMessage", "last_message", "summary", "result"],
    )
    .map(|val| truncate_chars(&val, MAX_SUMMARY_CHARS));

    let current_operation = if is_terminal {
        Some(None)
    } else if let Some(op_obj) = update
        .get("currentOperation")
        .or_else(|| update.get("current_operation"))
        .and_then(Value::as_object)
    {
        let summary =
            extract_str_any(op_obj, &["summary", "title", "label", "message"]).unwrap_or_default();

        if summary.is_empty() {
            None
        } else {
            let op_kind = extract_str_any(op_obj, &["kind", "tool", "name"])
                .unwrap_or_else(|| "tool".to_string());

            Some(Some(SubagentOperation {
                tool_name: op_kind,
                summary: Some(truncate_chars(&summary, MAX_OPERATION_CHARS)),
            }))
        }
    } else if matches!(
        kind,
        "subagent_progress" | "subagent_updated" | "subagent.progress" | "subagent.updated"
    ) && let Some(progress) =
        extract_str_any(update, &["progress", "message", "operation"])
    {
        Some(Some(SubagentOperation {
            tool_name: "progress".to_string(),
            summary: Some(truncate_chars(&progress, MAX_OPERATION_CHARS)),
        }))
    } else {
        None
    };

    let started_at_ms = update
        .get("startedAtMs")
        .or_else(|| update.get("started_at_ms"))
        .and_then(Value::as_u64)
        .or_else(|| {
            matches!(
                kind,
                "subagent_spawned" | "subagent_started" | "subagent.started" | "subagent.spawned"
            )
            .then_some(now)
        });

    let settled_at_ms = update
        .get("settledAtMs")
        .or_else(|| update.get("settled_at_ms"))
        .and_then(Value::as_u64)
        .or_else(|| is_terminal.then_some(now));

    let has_transcript = update
        .get("hasTranscript")
        .or_else(|| update.get("has_transcript"))
        .and_then(Value::as_bool)
        .or(Some(false));

    let can_stop = if is_terminal {
        Some(false)
    } else {
        update
            .get("canStop")
            .or_else(|| update.get("can_stop"))
            .and_then(Value::as_bool)
    };

    Some(SubagentDelta {
        subagent_id: SubagentId::from(subagent_id),
        parent_subagent_id,
        turn: update
            .get("turn")
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok()),
        label,
        agent_type,
        model,
        effort,
        status,
        started_at_ms,
        settled_at_ms,
        tokens: update.get("tokens").and_then(Value::as_u64),
        tool_count: update
            .get("toolCount")
            .or_else(|| update.get("tool_count"))
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok()),
        current_operation,
        last_message,
        error,
        is_background: update
            .get("isBackground")
            .or_else(|| update.get("is_background"))
            .and_then(Value::as_bool),
        can_stop,
        has_transcript,
        initial_prompt: extract_str_any(update, &["prompt", "initialPrompt", "initial_prompt"]),
        reopen: false,
    })
}

/// Extracts subagent attribution metadata from `_meta` fields (including Cognition/Devin
/// `cognition.ai/subagent_*` and generic `subagentId` / `childSessionId` fields).
pub fn extract_meta_subagent_id(meta: Option<&Map<String, Value>>) -> Option<SubagentId> {
    let obj = meta?;

    extract_str_any(
        obj,
        &[
            "cognition.ai/subagent_id",
            "cognition.ai/subagentId",
            "subagentId",
            "subagent_id",
            "childSessionId",
            "child_session_id",
        ],
    )
    .map(SubagentId::from)
}

/// Builds an optional `SubagentDelta` from Cognition or generic `_meta` fields attached to a tool call.
pub fn extract_meta_subagent_delta(meta: Option<&Map<String, Value>>) -> Option<SubagentDelta> {
    let obj = meta?;
    let subagent_id = extract_meta_subagent_id(Some(obj))?;

    let parent_subagent_id = extract_str_any(
        obj,
        &[
            "cognition.ai/parent_subagent_id",
            "parentSubagentId",
            "parent_subagent_id",
        ],
    )
    .map(SubagentId::from);

    let label = extract_str_any(
        obj,
        &[
            "cognition.ai/subagent_label",
            "cognition.ai/subagent_name",
            "subagentLabel",
            "subagent_label",
        ],
    );

    let agent_type = extract_str_any(
        obj,
        &["cognition.ai/subagent_type", "subagentType", "agentType"],
    );

    let status = extract_str_any(obj, &["cognition.ai/subagent_status", "subagentStatus"])
        .map(|raw| SubagentStatus::parse(&raw));

    Some(SubagentDelta {
        subagent_id,
        parent_subagent_id,
        label,
        agent_type,
        status: status.or(Some(SubagentStatus::Running)),
        has_transcript: Some(true),
        ..SubagentDelta::default()
    })
}

/// Normalizes OpenCode `opencode/session/child_update` and `session/child_update` notifications
/// into `SubagentUpserted` and `SubagentTranscript` events.
pub fn normalize_opencode_child_update(
    params: &Value,
    inner_events: Vec<ClientEvent>,
) -> Vec<ClientEvent> {
    let Some(obj) = params.as_object() else {
        return Vec::new();
    };

    let Some(child_id_str) = extract_str_any(
        obj,
        &[
            "childSessionId",
            "child_session_id",
            "subagentId",
            "subagent_id",
            "sessionId",
        ],
    ) else {
        return Vec::new();
    };

    let subagent_id = SubagentId::from(child_id_str);

    let parent_subagent_id =
        extract_str_any(obj, &["parentSubagentId", "parent_subagent_id"]).map(SubagentId::from);

    let mut out = Vec::new();

    let label = extract_str_any(obj, &["title", "label", "name"]);
    let agent_type = extract_str_any(obj, &["agentType", "agent_type", "agent"]);
    let model = extract_str_any(obj, &["model"]);
    let status = extract_str_any(obj, &["status"]).map(|s| SubagentStatus::parse(&s));
    let error = extract_str_any(obj, &["error"]);
    let is_terminal = status.is_some_and(SubagentStatus::is_terminal);

    if label.is_some()
        || agent_type.is_some()
        || model.is_some()
        || status.is_some()
        || error.is_some()
        || inner_events.is_empty()
    {
        let now = now_ms();

        out.push(ClientEvent::SubagentUpserted(SubagentDelta {
            subagent_id: subagent_id.clone(),
            parent_subagent_id: parent_subagent_id.clone(),
            label,
            agent_type,
            model,
            status: status.or(Some(SubagentStatus::Running)),
            started_at_ms: (!is_terminal).then_some(now),
            settled_at_ms: is_terminal.then_some(now),
            current_operation: is_terminal.then_some(None),
            error,
            can_stop: Some(false),
            has_transcript: Some(true),
            ..SubagentDelta::default()
        }));
    }

    for event in inner_events {
        if let Some(transcript_event) = client_event_to_transcript_event(event) {
            out.push(ClientEvent::SubagentTranscript {
                subagent_id: subagent_id.clone(),
                parent_subagent_id: parent_subagent_id.clone(),
                event: transcript_event,
            });
        }
    }

    out
}

pub fn client_event_to_transcript_event(event: ClientEvent) -> Option<TranscriptEvent> {
    match event {
        ClientEvent::AssistantTextDelta { delta } => {
            Some(TranscriptEvent::AssistantTextDelta(delta))
        }
        ClientEvent::AssistantImage(image) => Some(TranscriptEvent::AssistantImage(image)),
        ClientEvent::ThoughtTextDelta { delta } => Some(TranscriptEvent::ThoughtTextDelta(delta)),
        ClientEvent::ToolCallStarted {
            tool_call_id,
            name,
            title,
            tool_kind,
            status,
            locations,
            input_text,
        } => Some(TranscriptEvent::ToolCallStarted {
            tool_call_id,
            name,
            title,
            tool_kind,
            status,
            locations,
            input_text,
        }),
        ClientEvent::ToolCallUpdated(data) => Some(TranscriptEvent::ToolCallUpdated(data)),
        _ => None,
    }
}

fn extract_str_any(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(val) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(val.to_string());
        }
    }

    None
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    text.chars().take(max_chars).collect()
}
