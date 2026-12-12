//! Tool classification and normalized field extraction for ACP background tasks.

use nmd_protocol::chat::{BackgroundTaskKind, BackgroundTaskStatus, ToolCallKind, ToolCallStatus};
use serde_json::{Map, Value};

use crate::agent_client::ClientEvent;

use crate::mcp_approvals::{extract_mcp_target_from_acp_fields, parse_mcp_tool_name};

pub(super) fn is_active_status(status: BackgroundTaskStatus) -> bool {
    matches!(
        status,
        BackgroundTaskStatus::Pending
            | BackgroundTaskStatus::Running
            | BackgroundTaskStatus::Stopping
    )
}

pub(super) fn is_antigravity_bg_tool_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "run_command" | "run_workflow" | "schedule" | "manage_task"
    )
}

pub(super) fn is_non_background_tool_kind(kind: Option<ToolCallKind>) -> bool {
    matches!(
        kind,
        Some(
            ToolCallKind::Read
                | ToolCallKind::Edit
                | ToolCallKind::Delete
                | ToolCallKind::Move
                | ToolCallKind::Search
                | ToolCallKind::Think
                | ToolCallKind::Fetch
                | ToolCallKind::SwitchMode
        )
    )
}

pub(super) fn is_known_non_background_tool_name(lower_name: &str) -> bool {
    let bare = lower_name.rsplit(':').next().unwrap_or(lower_name);

    matches!(
        bare,
        "read_file"
            | "view_file"
            | "write_file"
            | "edit_file"
            | "grep_search"
            | "find_by_name"
            | "list_dir"
            | "search_web"
            | "invoke_subagent"
            | "define_subagent"
            | "manage_subagents"
            | "send_message"
            | "swarm"
            | "ask_question"
            | "update_steps"
            | "call_mcp_tool"
            | "mcp_call"
            | "list_resources"
            | "read_resource"
    )
}

pub(super) fn is_mcp_tool_call(
    update: &Map<String, Value>,
    lower_name: &str,
    raw_input: Option<&Value>,
) -> bool {
    if parse_mcp_tool_name(lower_name).is_some() {
        return true;
    }

    if extract_mcp_target_from_acp_fields(Some(update), None).is_some() {
        return true;
    }

    raw_input.and_then(Value::as_object).is_some_and(|obj| {
        obj.contains_key("ServerName")
            || obj.contains_key("serverName")
            || obj.contains_key("server_name")
    })
}

pub(super) fn is_manage_task_input(raw_input: Option<&Value>) -> bool {
    let Some(obj) = raw_input.and_then(Value::as_object) else {
        return false;
    };

    let Some(action) = non_empty_str(obj.get("Action").or_else(|| obj.get("action"))) else {
        return false;
    };

    let lower_action = action.to_ascii_lowercase();

    if lower_action == "list" {
        return !obj.contains_key("CommandLine")
            && !obj.contains_key("ScriptPath")
            && !obj.contains_key("ServerName")
            && !obj.contains_key("serverName")
            && !obj.contains_key("server_name");
    }

    matches!(lower_action.as_str(), "kill" | "status" | "send_input")
        && non_empty_str(
            obj.get("TaskId")
                .or_else(|| obj.get("taskId"))
                .or_else(|| obj.get("task_id")),
        )
        .is_some()
}

pub(super) fn is_background_capable_input(raw_input: Option<&Value>) -> bool {
    let Some(obj) = raw_input.and_then(Value::as_object) else {
        return false;
    };

    obj.contains_key("CommandLine")
        || obj.contains_key("ScriptPath")
        || obj.contains_key("DurationSeconds")
        || obj.contains_key("CronExpression")
}

pub(super) fn resolve_task_kind(
    lower_name: &str,
    input_obj: Option<&Map<String, Value>>,
) -> BackgroundTaskKind {
    if lower_name == "run_workflow"
        || input_obj.is_some_and(|obj| obj.contains_key("ScriptPath") || obj.contains_key("Script"))
    {
        return BackgroundTaskKind::Workflow;
    }

    if lower_name == "schedule"
        || input_obj.is_some_and(|obj| {
            obj.contains_key("DurationSeconds") || obj.contains_key("CronExpression")
        })
    {
        return BackgroundTaskKind::Monitor;
    }

    BackgroundTaskKind::Command
}

pub(super) fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) fn extract_raw_tool_name(update: &Map<String, Value>) -> Option<String> {
    for key in ["name", "toolName"] {
        if let Some(val) = non_empty_str(update.get(key)) {
            return Some(val);
        }
    }

    if let Some(meta) = update.get("_meta").and_then(Value::as_object) {
        for key in ["toolName", "name"] {
            if let Some(val) = non_empty_str(meta.get(key)) {
                return Some(val);
            }
        }
    }

    None
}

#[derive(Default)]
pub(super) struct NormalizedToolFields {
    pub(super) name: Option<String>,
    pub(super) kind: Option<ToolCallKind>,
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
        match event {
            ClientEvent::ToolCallStarted {
                tool_call_id: id,
                name: started_name,
                tool_kind,
                status: started_status,
                ..
            } if id.as_str() == tool_call_id => {
                fields.name = Some(started_name.clone());
                fields.kind = Some(*tool_kind);
                fields.status = Some(*started_status);
            }
            ClientEvent::ToolCallUpdated(data) if data.tool_call_id.as_str() == tool_call_id => {
                if data.name.is_some() {
                    fields.name = data.name.clone();
                }

                if data.tool_kind.is_some() {
                    fields.kind = data.tool_kind;
                }

                if data.status.is_some() {
                    fields.status = data.status;
                }

                if data.output_text.is_some() {
                    fields.output = data.output_text.clone();
                }

                if data.exit_code.is_some() {
                    fields.exit_code = data.exit_code;
                }
            }
            _ => {}
        }
    }

    fields
}

pub(super) fn extract_notification_text(update: &Map<String, Value>) -> String {
    if let Some(content) = update.get("content") {
        if let Some(text) = content.as_str() {
            return text.to_string();
        }

        if let Some(text) = content.get("text").and_then(Value::as_str) {
            return text.to_string();
        }
    }

    update
        .get("text")
        .and_then(Value::as_str)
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
