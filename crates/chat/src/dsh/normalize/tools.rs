//! DSH tool call and result normalization, kind classification, title formatting, and diff builders.

use std::collections::HashSet;

use nmd_base::format::collapse_whitespace;
use nmd_protocol::chat::{ToolCallStatus, ToolCallType, ToolDiff, ToolLocation};
use serde_json::{Map, Value};

use super::MAX_TOOL_OUTPUT_CHARS;
use crate::agent_client::{InlineImageSource, extract_inline_image_from_block};
use crate::diff_builder::build_precomputed_tool_diff;
use crate::mcp_approvals::{
    extract_mcp_target_from_tool_and_input, extract_shell_command_input, format_mcp_tool_display,
};
use crate::normalize_common::truncate_single_line;

#[derive(Clone, Debug)]
pub struct ParsedDshToolCall {
    pub call_id: String,
    pub name: String,
    pub title: String,
    pub tool_type: ToolCallType,
    pub locations: Vec<ToolLocation>,
    pub input_text: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DshToolResultPatch {
    pub tool_call_id: String,
    pub status: ToolCallStatus,
    pub output_text: Option<String>,
    pub diffs: Vec<ToolDiff>,
    pub images: Vec<InlineImageSource>,
    pub exit_code: Option<i32>,
}

pub fn normalize_dsh_tool_call(
    call_id: &str,
    name: &str,
    raw_arguments: &str,
) -> ParsedDshToolCall {
    let args = serde_json::from_str::<Value>(raw_arguments)
        .ok()
        .and_then(|val| val.as_object().cloned());

    let lower = name.to_ascii_lowercase();
    let tool_kind = classify_dsh_tool_kind(&lower);

    let mut locations = Vec::new();
    let mut seen = HashSet::new();

    let raw_path = args.as_ref().and_then(|obj| {
        ["file_path", "path", "workdir", "cd", "cwd"]
            .iter()
            .find_map(|key| {
                obj.get(*key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
            })
    });

    if let Some(path) = raw_path
        && seen.insert(path.to_string())
    {
        let line = args
            .as_ref()
            .and_then(|obj| obj.get("offset"))
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok())
            .filter(|&val| val >= 1);

        locations.push(ToolLocation {
            path: path.to_string(),
            line,
        });
    }

    let args_val = args.as_ref().map(|obj| Value::Object(obj.clone()));
    let title = format_dsh_tool_title(name, &lower, tool_kind, args.as_ref(), raw_path);
    let input_text = extract_dsh_tool_input_text(name, &lower, args_val.as_ref());

    ParsedDshToolCall {
        call_id: call_id.to_string(),
        name: name.to_string(),
        title,
        tool_type: tool_kind,
        locations,
        input_text,
    }
}

pub fn extract_dsh_tool_result_call_id(data: &Value) -> Option<String> {
    let message = data.get("message")?.as_object()?;

    if let Some(id) = message
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
    {
        return Some(id.to_string());
    }

    if let Some(id) = message
        .get("source")
        .and_then(Value::as_object)
        .and_then(|src| src.get("callId"))
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
    {
        return Some(id.to_string());
    }

    message
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks.iter().find_map(|block| {
                let obj = block.as_object()?;

                if obj.get("type").and_then(Value::as_str) == Some("tool-result") {
                    obj.get("toolCallId")
                        .and_then(Value::as_str)
                        .filter(|val| !val.trim().is_empty())
                        .map(str::to_string)
                } else {
                    None
                }
            })
        })
}

pub fn extract_dsh_tool_result_patch(
    data: &Value,
    tool_name: Option<&str>,
) -> Option<DshToolResultPatch> {
    let record = data.as_object()?;
    let message = record.get("message").and_then(Value::as_object);

    let mut tool_call_id = extract_dsh_tool_result_call_id(data).unwrap_or_default();

    let mut is_error = record
        .get("error")
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        || message
            .and_then(|m| m.get("isError"))
            .and_then(Value::as_bool)
            == Some(true);

    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    if let Some(blocks) = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    {
        for block in blocks {
            let Some(obj) = block.as_object() else {
                continue;
            };

            match obj.get("type").and_then(Value::as_str) {
                Some("tool-result") => {
                    if tool_call_id.is_empty()
                        && let Some(id) = obj.get("toolCallId").and_then(Value::as_str)
                    {
                        tool_call_id = id.to_string();
                    }

                    if obj.get("isError").and_then(Value::as_bool) == Some(true) {
                        is_error = true;
                    }

                    if let Some(inner) = obj.get("content").and_then(Value::as_array) {
                        for child in inner {
                            if let Some(image) = extract_inline_image_from_block(Some(child)) {
                                images.push(image);
                            } else if child.get("type").and_then(Value::as_str) == Some("text")
                                && let Some(text) = child.get("text").and_then(Value::as_str)
                            {
                                text_parts.push(text.to_string());
                            }
                        }
                    }
                }
                Some("text") => {
                    if let Some(text) = obj.get("text").and_then(Value::as_str) {
                        text_parts.push(text.to_string());
                    }
                }
                _ => {
                    if let Some(image) = extract_inline_image_from_block(Some(block)) {
                        images.push(image);
                    }
                }
            }
        }
    }

    if tool_call_id.is_empty() {
        return None;
    }

    let raw_output = text_parts.join("\n");

    let output_text = if raw_output.is_empty() {
        None
    } else if raw_output.chars().count() > MAX_TOOL_OUTPUT_CHARS {
        let truncated: String = raw_output.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();

        Some(format!("{truncated}\n... [truncated]"))
    } else {
        Some(raw_output.clone())
    };

    let mut diffs = Vec::new();

    if let Some(raw_diffs) = record
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("diffs"))
        .and_then(Value::as_array)
    {
        for entry in raw_diffs {
            let Some(diff_obj) = entry.as_object() else {
                continue;
            };

            let Some(path) = diff_obj
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            let Some(new_text) = diff_obj.get("newText").and_then(Value::as_str) else {
                continue;
            };

            let old_text = diff_obj.get("oldText").and_then(Value::as_str);

            diffs.push(build_precomputed_tool_diff(
                path.to_string(),
                old_text,
                new_text,
                None,
                false,
            ));
        }
    }

    let mut exit_code = None;

    let lower_tool = tool_name.map(str::to_ascii_lowercase).unwrap_or_default();

    if matches!(lower_tool.as_str(), "bash" | "pwsh" | "shell") {
        if let Some(code) = parse_bracketed_exit_code(&raw_output) {
            exit_code = Some(code);
        } else if !is_error {
            exit_code = Some(0);
        }
    }

    Some(DshToolResultPatch {
        tool_call_id,
        status: if is_error {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        },
        output_text,
        diffs,
        images,
        exit_code,
    })
}

pub(super) fn classify_dsh_tool_kind(lower: &str) -> ToolCallType {
    match lower {
        "read"
        | "read_file"
        | "view_file"
        | "read_image"
        | "office_render"
        | "get_goal"
        | "schedule_list"
        | "schedule_view"
        | "job_list"
        | "job_output"
        | "list_subagent_models" => ToolCallType::Read,
        "edit" | "write" | "apply_patch" | "multi_edit" | "create_goal" | "update_goal"
        | "schedule_create" | "schedule_edit" | "office_convert" | "office_recalculate"
        | "plugin_manager" | "plugin_market" => ToolCallType::Edit,
        "delete" | "remove_file" => ToolCallType::Delete,
        "glob" | "grep" | "search" | "find" => ToolCallType::Search,
        "bash" | "pwsh" | "shell" | "exec" | "subagent" | "subagent_fork" | "workflow"
        | "job_kill" | "interrupt_agent" | "working_directory" => ToolCallType::Execute,
        "web_fetch" | "web_search" | "fetch" => ToolCallType::Fetch,
        "todo_write" | "exit_plan_mode" | "ask_user_question" | "skill" | "send_message"
        | "wait_agent" | "present" => ToolCallType::Think,
        _ => ToolCallType::Other,
    }
}

pub(super) fn format_dsh_tool_title(
    name: &str,
    lower: &str,
    tool_kind: ToolCallType,
    args: Option<&Map<String, Value>>,
    raw_path: Option<&str>,
) -> String {
    if matches!(lower, "bash" | "pwsh" | "shell")
        && let Some(obj) = args
    {
        if let Some(desc) = obj
            .get("description")
            .and_then(Value::as_str)
            .map(collapse_whitespace)
            .filter(|v| !v.is_empty())
        {
            return desc;
        }

        if let Some(cmd) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return truncate_single_line(cmd, 100);
        }
    }

    if let Some(path) = raw_path
        && matches!(
            tool_kind,
            ToolCallType::Read | ToolCallType::Edit | ToolCallType::Delete
        )
    {
        return format!("{name} {path}");
    }

    if matches!(lower, "grep" | "glob")
        && let Some(pattern) = args
            .and_then(|o| o.get("pattern"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        return format!("{name} {pattern}");
    }

    if lower.starts_with("mcp__") {
        let segments: Vec<&str> = name.split("__").collect();

        if segments.len() >= 3 {
            let server = segments[1];
            let tool = segments[2..].join("__");
            let args_val = args.map(|obj| Value::Object(obj.clone()));
            let formatted = format_mcp_tool_display(server, Some(&tool), args_val.as_ref());

            if !formatted.title.is_empty() {
                return formatted.title;
            }

            return format!("{server}/{tool}");
        }
    }

    name.to_string()
}

pub(super) fn extract_dsh_tool_input_text(
    name: &str,
    lower: &str,
    args: Option<&Value>,
) -> Option<String> {
    if let Some(target) = extract_mcp_target_from_tool_and_input(name, args) {
        return format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), args)
            .input_text;
    }

    if matches!(lower, "bash" | "pwsh" | "shell" | "exec") {
        return extract_shell_command_input(args);
    }

    None
}

pub(super) fn parse_bracketed_exit_code(output: &str) -> Option<i32> {
    let lower = output.to_ascii_lowercase();
    let idx = lower.rfind("[exit code:")?;
    let after = &output[idx + "[exit code:".len()..];
    let end = after.find(']')?;

    after[..end].trim().parse::<i32>().ok()
}
