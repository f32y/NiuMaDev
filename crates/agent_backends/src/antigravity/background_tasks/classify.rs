//! Tool classification and normalized field extraction for Antigravity background tasks.

use nmd_agent_core::agent_client::{ClientEvent, TranscriptEvent};
use nmd_agent_core::mcp_approvals::parse_mcp_tool_name;
use nmd_agent_core::utils::{extract_str_any, extract_str_ref_any};
use nmd_protocol::chat::{BackgroundTaskType, ToolCallStatus, ToolCallType};
use serde_json::{Map, Value};

use crate::acp::normalize::extract_mcp_target_from_acp_fields;

const ANTIGRAVITY_BG_TOOLS: &[&str] = &["run_command", "run_workflow", "schedule", "manage_task"];

const NON_BACKGROUND_TOOLS: &[&str] = &[
    "read_file",
    "view_file",
    "write_file",
    "edit_file",
    "grep_search",
    "find_by_name",
    "list_dir",
    "search_web",
    "invoke_subagent",
    "define_subagent",
    "manage_subagents",
    "send_message",
    "swarm",
    "ask_question",
    "update_steps",
    "call_mcp_tool",
    "mcp_call",
    "list_resources",
    "read_resource",
];

const MCP_SERVER_KEYS: &[&str] = &["ServerName", "serverName", "server_name"];

const BG_INPUT_KEYS: &[&str] = &[
    "CommandLine",
    "ScriptPath",
    "DurationSeconds",
    "CronExpression",
];

pub(super) fn has_any_key(obj: &Map<String, Value>, keys: &[&str]) -> bool {
    keys.iter().any(|key| obj.contains_key(*key))
}

pub(super) fn is_antigravity_bg_tool_name(lower_name: &str) -> bool {
    ANTIGRAVITY_BG_TOOLS.contains(&lower_name)
}

pub(super) fn is_non_background_tool_kind(ty: Option<ToolCallType>) -> bool {
    matches!(
        ty,
        Some(
            ToolCallType::Read
                | ToolCallType::Edit
                | ToolCallType::Delete
                | ToolCallType::Move
                | ToolCallType::Search
                | ToolCallType::Think
                | ToolCallType::Fetch
                | ToolCallType::SwitchMode
        )
    )
}

pub(super) fn is_known_non_background_tool_name(lower_name: &str) -> bool {
    let bare = lower_name.rsplit(':').next().unwrap_or(lower_name);
    NON_BACKGROUND_TOOLS.contains(&bare)
}

pub(super) fn is_mcp_tool_call(
    update: &Map<String, Value>,
    lower_name: &str,
    raw_input: Option<&Value>,
) -> bool {
    parse_mcp_tool_name(lower_name).is_some()
        || extract_mcp_target_from_acp_fields(Some(update), None).is_some()
        || raw_input
            .and_then(Value::as_object)
            .is_some_and(|obj| has_any_key(obj, MCP_SERVER_KEYS))
}

pub(super) fn is_manage_task_input(raw_input: Option<&Value>) -> bool {
    let Some(obj) = raw_input.and_then(Value::as_object) else {
        return false;
    };
    let Some(action) = extract_str_ref_any(obj, &["Action", "action"]) else {
        return false;
    };

    if action.eq_ignore_ascii_case("list") {
        return !has_any_key(obj, &["CommandLine", "ScriptPath"])
            && !has_any_key(obj, MCP_SERVER_KEYS);
    }

    ["kill", "status", "send_input"]
        .iter()
        .any(|kind| action.eq_ignore_ascii_case(kind))
        && extract_str_ref_any(obj, &["TaskId", "taskId", "task_id"]).is_some()
}

pub(super) fn is_background_capable_input(raw_input: Option<&Value>) -> bool {
    raw_input
        .and_then(Value::as_object)
        .is_some_and(|obj| has_any_key(obj, BG_INPUT_KEYS))
}

pub(super) fn resolve_task_kind(
    lower_name: &str,
    input_obj: Option<&Map<String, Value>>,
) -> BackgroundTaskType {
    if lower_name == "run_workflow"
        || input_obj.is_some_and(|obj| has_any_key(obj, &["ScriptPath", "Script"]))
    {
        return BackgroundTaskType::Workflow;
    }
    if lower_name == "schedule"
        || input_obj.is_some_and(|obj| has_any_key(obj, &["DurationSeconds", "CronExpression"]))
    {
        return BackgroundTaskType::Monitor;
    }

    BackgroundTaskType::Command
}

pub(super) fn extract_raw_tool_name(update: &Map<String, Value>) -> Option<String> {
    extract_str_any(update, &["name", "toolName"]).or_else(|| {
        update
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|meta| extract_str_any(meta, &["toolName", "name"]))
    })
}

#[derive(Default)]
pub(super) struct NormalizedToolFields {
    pub(super) name: Option<String>,
    pub(super) ty: Option<ToolCallType>,
    pub(super) status: Option<ToolCallStatus>,
    pub(super) output: Option<String>,
    pub(super) exit_code: Option<i32>,
}

pub(super) fn extract_normalized_tool_fields(
    events: &[ClientEvent],
    tool_call_id: &str,
) -> NormalizedToolFields {
    let mut fields = NormalizedToolFields::default();

    for event in events {
        let ClientEvent::Transcript { event, .. } = event else {
            continue;
        };

        match event {
            TranscriptEvent::ToolCallStarted {
                tool_call_id: id,
                name: started_name,
                tool_kind,
                status: started_status,
                ..
            } if id.as_str() == tool_call_id => {
                fields.name = Some(started_name.clone());
                fields.ty = Some(*tool_kind);
                fields.status = Some(*started_status);
            }
            TranscriptEvent::ToolCallUpdated(data)
                if data.tool_call_id.as_str() == tool_call_id =>
            {
                if data.name.is_some() {
                    fields.name.clone_from(&data.name);
                }

                fields.ty = data.tool_type.or(fields.ty);
                fields.status = data.status.or(fields.status);

                if data.output_text.is_some() {
                    fields.output.clone_from(&data.output_text);
                }

                fields.exit_code = data.exit_code.or(fields.exit_code);
            }
            _ => {}
        }
    }

    fields
}

pub(super) fn extract_notification_text(update: &Map<String, Value>) -> String {
    update
        .get("content")
        .and_then(|content| {
            content
                .as_str()
                .or_else(|| content.get("text").and_then(Value::as_str))
        })
        .or_else(|| update.get("text").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string()
}

pub(super) fn stringify_payload_text(
    output_text: Option<&str>,
    raw_output: Option<&Value>,
) -> String {
    let mut parts = Vec::new();

    if let Some(text) = output_text
        && !text.is_empty()
    {
        parts.push(text.to_string());
    }

    if let Some(raw) = raw_output {
        match raw {
            Value::String(s) if Some(s.as_str()) != output_text && !s.is_empty() => {
                parts.push(s.clone());
            }
            Value::Object(obj) => {
                for key in ["message", "output", "text", "stdout", "stderr", "result"] {
                    if let Some(text) = obj.get(key).and_then(Value::as_str)
                        && !text.is_empty()
                        && Some(text) != output_text
                    {
                        parts.push(text.to_string());
                    }
                }

                if let Ok(serialized) = serde_json::to_string(raw) {
                    parts.push(serialized);
                }
            }
            Value::Array(_) => {
                if let Ok(serialized) = serde_json::to_string(raw) {
                    parts.push(serialized);
                }
            }
            _ => {}
        }
    }

    parts.join("\n")
}
