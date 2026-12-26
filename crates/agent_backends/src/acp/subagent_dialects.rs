use nmd_agent_core::agent_client::{ClientEvent, SubagentDelta, TranscriptEvent};
use nmd_agent_core::normalize_common::truncate_chars;
use nmd_agent_core::time::now_ms;
use nmd_agent_core::utils::extract_str_any;
use nmd_base::id::SubagentId;
use nmd_protocol::chat::SubagentStatus;
use serde_json::{Map, Value};

const MAX_SUMMARY_CHARS: usize = 4_000;
const MAX_OPERATION_CHARS: usize = 160;

#[derive(Clone, Copy, PartialEq, Eq)]
enum GenericSubagentKind {
    Update,
    Started,
    Progress,
    Completed,
    Failed,
    Stopped,
}

impl GenericSubagentKind {
    fn parse(kind: &str) -> Option<Self> {
        match kind {
            "subagent_update" => Some(Self::Update),
            "subagent_spawned" | "subagent_started" | "subagent.started" | "subagent.spawned" => {
                Some(Self::Started)
            }
            "subagent_progress" | "subagent_updated" | "subagent.progress" | "subagent.updated" => {
                Some(Self::Progress)
            }
            "subagent_finished" | "subagent_completed" | "subagent.finished"
            | "subagent.completed" => Some(Self::Completed),
            "subagent_failed" | "subagent.failed" => Some(Self::Failed),
            "subagent_stopped" | "subagent_cancelled" | "subagent.stopped"
            | "subagent.cancelled" => Some(Self::Stopped),
            _ => None,
        }
    }

    fn default_status(self) -> Option<SubagentStatus> {
        match self {
            Self::Started => Some(SubagentStatus::Running),
            Self::Completed => Some(SubagentStatus::Completed),
            Self::Failed => Some(SubagentStatus::Failed),
            Self::Stopped => Some(SubagentStatus::Stopped),
            Self::Update | Self::Progress => None,
        }
    }
}

fn get_any<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| obj.get(*key))
}

fn get_u32(obj: &Map<String, Value>, keys: &[&str]) -> Option<u32> {
    get_any(obj, keys)
        .and_then(Value::as_u64)
        .and_then(|val| u32::try_from(val).ok())
}

/// Returns true when `session_update` is one of the generic ACP subagent summary notification kinds.
pub fn is_generic_acp_subagent_update_kind(kind: &str) -> bool {
    GenericSubagentKind::parse(kind).is_some()
}

/// Normalizes any generic ACP `subagent_*` / `subagent.*` or `subagent_update` summary payload.
pub fn normalize_generic_acp_subagent_update(
    kind: &str,
    update: &Map<String, Value>,
) -> Option<SubagentDelta> {
    let kind_tag = GenericSubagentKind::parse(kind)?;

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

    let status = update
        .get("status")
        .and_then(Value::as_str)
        .map(SubagentStatus::parse)
        .or_else(|| kind_tag.default_status());

    let now = now_ms();

    let started_at_ms = get_any(update, &["startedAtMs", "started_at_ms"])
        .and_then(Value::as_u64)
        .or_else(|| (kind_tag == GenericSubagentKind::Started).then_some(now));
    let explicit_settled_at =
        get_any(update, &["settledAtMs", "settled_at_ms"]).and_then(Value::as_u64);
    let has_transcript = get_any(update, &["hasTranscript", "has_transcript"])
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut delta = SubagentDelta::new(subagent_id)
        .with_parent(
            extract_str_any(
                update,
                &[
                    "parentSubagentId",
                    "parent_subagent_id",
                    "parentSessionId",
                    "parent_session_id",
                ],
            )
            .map(SubagentId::from),
        )
        .with_label(extract_str_any(update, &["label", "title", "name", "role"]))
        .with_agent_type(extract_str_any(
            update,
            &["agentType", "agent_type", "typeName"],
        ))
        .with_model(extract_str_any(update, &["model"]))
        .with_effort(extract_str_any(update, &["effort", "reasoningEffort"]))
        .with_started_at(started_at_ms)
        .with_tokens(update.get("tokens").and_then(Value::as_u64))
        .with_tool_count(get_u32(update, &["toolCount", "tool_count"]))
        .with_last_message(
            extract_str_any(
                update,
                &["lastMessage", "last_message", "summary", "result"],
            )
            .map(|val| truncate_chars(&val, MAX_SUMMARY_CHARS)),
        )
        .with_error(
            extract_str_any(update, &["error", "errorMessage", "error_message"])
                .map(|val| truncate_chars(&val, MAX_SUMMARY_CHARS)),
        )
        .with_has_transcript(has_transcript)
        .with_initial_prompt(extract_str_any(
            update,
            &["prompt", "initialPrompt", "initial_prompt"],
        ));
    delta.turn = get_u32(update, &["turn"]);
    delta.is_background =
        get_any(update, &["isBackground", "is_background"]).and_then(Value::as_bool);

    if let Some(terminal) = status.filter(|s| s.is_terminal()) {
        delta = delta.settle(terminal, explicit_settled_at.unwrap_or(now));
    } else {
        delta = delta
            .with_opt_status(status)
            .with_settled_at(explicit_settled_at);
        delta.can_stop = get_any(update, &["canStop", "can_stop"]).and_then(Value::as_bool);

        let operation = if let Some(op_obj) =
            get_any(update, &["currentOperation", "current_operation"]).and_then(Value::as_object)
        {
            extract_str_any(op_obj, &["summary", "title", "label", "message"]).map(|summary| {
                let tool = extract_str_any(op_obj, &["kind", "tool", "name"])
                    .unwrap_or_else(|| "tool".to_string());
                (tool, summary)
            })
        } else if kind_tag == GenericSubagentKind::Progress {
            extract_str_any(update, &["progress", "message", "operation"])
                .map(|progress| ("progress".to_string(), progress))
        } else {
            None
        };

        if let Some((tool_name, summary)) = operation {
            delta = delta.with_tool_operation(
                tool_name,
                Some(truncate_chars(&summary, MAX_OPERATION_CHARS)),
            );
        }
    }

    Some(delta)
}

/// Extracts subagent attribution metadata from `_meta` fields (including Cognition/Devin
/// `cognition.ai/subagent_*` and generic `subagentId` / `childSessionId` fields).
pub fn extract_meta_subagent_id(meta: Option<&Map<String, Value>>) -> Option<SubagentId> {
    extract_str_any(
        meta?,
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
    let status = extract_str_any(obj, &["cognition.ai/subagent_status", "subagentStatus"])
        .map_or(SubagentStatus::Running, |raw| SubagentStatus::parse(&raw));

    Some(
        SubagentDelta::new(subagent_id)
            .with_parent(
                extract_str_any(
                    obj,
                    &[
                        "cognition.ai/parent_subagent_id",
                        "parentSubagentId",
                        "parent_subagent_id",
                    ],
                )
                .map(SubagentId::from),
            )
            .with_label(extract_str_any(
                obj,
                &[
                    "cognition.ai/subagent_label",
                    "cognition.ai/subagent_name",
                    "subagentLabel",
                    "subagent_label",
                ],
            ))
            .with_agent_type(extract_str_any(
                obj,
                &["cognition.ai/subagent_type", "subagentType", "agentType"],
            ))
            .with_status(status)
            .with_has_transcript(true),
    )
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

    if label.is_some()
        || agent_type.is_some()
        || model.is_some()
        || status.is_some()
        || error.is_some()
        || inner_events.is_empty()
    {
        let now = now_ms();
        let resolved_status = status.unwrap_or(SubagentStatus::Running);

        let base = SubagentDelta::new(subagent_id.clone())
            .with_parent(parent_subagent_id.clone())
            .with_label(label)
            .with_agent_type(agent_type)
            .with_model(model)
            .with_error(error)
            .with_has_transcript(true);

        let delta = if resolved_status.is_terminal() {
            base.settle(resolved_status, now)
        } else {
            base.with_status(resolved_status)
                .with_started_at(Some(now))
                .with_can_stop(false)
        };

        out.push(ClientEvent::SubagentUpserted(delta));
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
