//! DSH tool call and result normalization, kind classification, title formatting, and diff builders.

use std::collections::HashSet;

use nmd_agent_core::agent_client::{
    InlineImageSource, ToolCallNormalizedMeta, extract_inline_image_from_block,
};
use nmd_agent_core::json_serde::{
    default_on_error, lenient_bool, lenient_opt_u32, lossy_vec, non_empty_trimmed, parse_map_ref,
    parse_value_ref,
};
use nmd_agent_core::mcp_approvals::{
    extract_mcp_target_from_tool_and_input, extract_shell_command_input, format_mcp_tool_display,
};
use nmd_agent_core::normalize_common::{classify_common_tool_name, normalize_text_diff_entry};
use nmd_agent_core::utils::extract_str_any;
use nmd_base::format::{collapse_whitespace, collapse_whitespace_truncated};
use nmd_chat_core::extract_tool_input_summary;
use nmd_protocol::chat::{ToolCallStatus, ToolCallType, ToolDiff, ToolLocation};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::dsh::normalize::MAX_TOOL_OUTPUT_CHARS;
use crate::shared::acp_transport::extract_previewable_image_locations;

#[derive(Clone, Debug)]
pub struct ParsedDshToolCall {
    pub call_id: String,
    pub name: String,
    pub title: String,
    pub tool_type: ToolCallType,
    pub locations: Vec<ToolLocation>,
    pub input_text: Option<String>,
    pub target_job_id: Option<String>,
    pub normalized: ToolCallNormalizedMeta,
}

#[derive(Clone, Debug)]
pub struct DshToolResultUpdate {
    pub tool_call_id: String,
    pub status: ToolCallStatus,
    pub output_text: Option<String>,
    pub diffs: Vec<ToolDiff>,
    pub images: Vec<InlineImageSource>,
    pub exit_code: Option<i32>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DshToolArgsDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    file_path: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    path: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    workdir: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    cd: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    cwd: Option<String>,
    #[serde(deserialize_with = "lenient_opt_u32")]
    offset: Option<u32>,
    description: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    command: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    pattern: Option<String>,
}

impl DshToolArgsDto {
    fn first_path(&self) -> Option<&str> {
        self.file_path
            .as_deref()
            .or(self.path.as_deref())
            .or(self.workdir.as_deref())
            .or(self.cd.as_deref())
            .or(self.cwd.as_deref())
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshToolResultSourceDto {
    call_id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshToolResultBlockDto {
    #[serde(rename = "type")]
    block_type: Option<String>,
    tool_call_id: Option<String>,
    #[serde(deserialize_with = "lenient_bool")]
    is_error: bool,
    text: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshToolResultMessageDto {
    tool_call_id: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    source: Option<DshToolResultSourceDto>,
    #[serde(deserialize_with = "lossy_vec")]
    content: Vec<DshToolResultBlockDto>,
}

pub fn normalize_dsh_tool_call(
    call_id: &str,
    name: &str,
    raw_arguments: &str,
) -> ParsedDshToolCall {
    let args = serde_json::from_str::<Value>(raw_arguments)
        .ok()
        .and_then(|val| val.as_object().cloned());
    let args_dto = args.as_ref().and_then(parse_map_ref::<DshToolArgsDto>);
    let lower = name.to_ascii_lowercase();
    let tool_kind = classify_dsh_tool_kind(&lower);
    let mut locations = Vec::new();
    let mut seen = HashSet::new();

    let raw_path = args_dto.as_ref().and_then(DshToolArgsDto::first_path);

    if let Some(path) = raw_path
        && seen.insert(path.to_string())
    {
        let line = args_dto
            .as_ref()
            .and_then(|dto| dto.offset)
            .filter(|&val| val >= 1);

        locations.push(ToolLocation {
            path: path.to_string(),
            line,
        });
    }

    let args_val = args.as_ref().map(|obj| Value::Object(obj.clone()));
    let title = format_dsh_tool_title(name, &lower, tool_kind, args.as_ref(), raw_path);
    let input_text = extract_dsh_tool_input_text(name, &lower, args_val.as_ref());
    let mcp_target = extract_mcp_target_from_tool_and_input(name, args_val.as_ref());

    let local_image_paths = if tool_kind == ToolCallType::Read
        || matches!(
            lower.as_str(),
            "read_image" | "view_image" | "read_file" | "read"
        ) {
        extract_previewable_image_locations(&locations).unwrap_or_default()
    } else {
        Vec::new()
    };

    let input_summary = extract_tool_input_summary(args_val.as_ref(), tool_kind);

    let target_job_id = (lower == "job_output")
        .then(|| {
            args.as_ref().and_then(|obj| {
                extract_str_any(obj, &["jobId", "job_id", "taskId", "task_id", "id"])
            })
        })
        .flatten();

    ParsedDshToolCall {
        call_id: call_id.to_string(),
        name: name.to_string(),
        title,
        tool_type: tool_kind,
        locations,
        input_text,
        target_job_id,
        normalized: ToolCallNormalizedMeta {
            input_summary,
            local_image_paths,
            mcp_target,
            is_internal_progress: None,
            focus_label: None,
        },
    }
}

pub fn extract_dsh_tool_result_call_id(data: &Value) -> Option<String> {
    let message: DshToolResultMessageDto = parse_value_ref(data.get("message")?)?;

    if let Some(id) = message.tool_call_id.filter(|val| !val.trim().is_empty()) {
        return Some(id);
    }
    if let Some(id) = message
        .source
        .and_then(|src| src.call_id)
        .filter(|val| !val.trim().is_empty())
    {
        return Some(id);
    }

    message.content.into_iter().find_map(|block| {
        (block.block_type.as_deref() == Some("tool-result"))
            .then_some(block.tool_call_id)
            .flatten()
            .filter(|val| !val.trim().is_empty())
    })
}

fn extract_dsh_value_output(
    value: &Value,
    text_parts: &mut Vec<String>,
    images: &mut Vec<InlineImageSource>,
) {
    match value {
        Value::String(text) => {
            if !text.is_empty() {
                text_parts.push(text.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_dsh_value_output(item, text_parts, images);
            }
        }
        Value::Object(obj) => {
            if let Some(image) = extract_inline_image_from_block(Some(value)) {
                images.push(image);
                return;
            }

            match obj.get("type").and_then(Value::as_str) {
                Some("text" | "error-text") => {
                    if let Some(text) = obj
                        .get("text")
                        .or_else(|| obj.get("value"))
                        .and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        text_parts.push(text.to_string());
                    }

                    return;
                }
                Some("json" | "error-json") => {
                    if let Some(inner) = obj.get("value")
                        && !inner.is_null()
                    {
                        match inner {
                            Value::String(text) if !text.is_empty() => {
                                text_parts.push(text.clone());
                            }
                            other => {
                                if let Ok(serialized) = serde_json::to_string(other)
                                    && serialized != "{}"
                                {
                                    text_parts.push(serialized);
                                }
                            }
                        }
                    }

                    return;
                }
                _ => {}
            }

            let before = text_parts.len();

            for key in ["stdout", "stderr"] {
                if let Some(text) = obj.get(key).and_then(Value::as_str)
                    && !text.is_empty()
                {
                    text_parts.push(text.to_string());
                }
            }

            if text_parts.len() == before
                && let Some(text) = ["text", "value", "output", "result", "message", "error"]
                    .into_iter()
                    .find_map(|key| obj.get(key).and_then(Value::as_str))
                && !text.is_empty()
            {
                text_parts.push(text.to_string());
            }

            if text_parts.len() == before
                && let Some(inner) = obj.get("content")
            {
                extract_dsh_value_output(inner, text_parts, images);
            }
        }
        _ => {}
    }
}

pub fn extract_dsh_tool_result_update(
    data: &Value,
    tool_name: Option<&str>,
) -> Option<DshToolResultUpdate> {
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

    if let Some(raw_content) = message.and_then(|m| m.get("content")) {
        if let Some(blocks) = raw_content.as_array() {
            for raw_block in blocks {
                let Some(block) = parse_value_ref::<DshToolResultBlockDto>(raw_block) else {
                    continue;
                };

                match block.block_type.as_deref() {
                    Some("tool-result") => {
                        if tool_call_id.is_empty()
                            && let Some(id) = block.tool_call_id
                        {
                            tool_call_id = id;
                        }

                        if block.is_error {
                            is_error = true;
                        }

                        let before_text = text_parts.len();
                        let before_images = images.len();

                        if let Some(inner) = raw_block.get("content") {
                            extract_dsh_value_output(inner, &mut text_parts, &mut images);
                        }

                        if text_parts.len() == before_text
                            && images.len() == before_images
                            && let Some(fallback) =
                                raw_block.get("output").or_else(|| raw_block.get("result"))
                        {
                            extract_dsh_value_output(fallback, &mut text_parts, &mut images);
                        }
                    }
                    Some("text") => {
                        if let Some(text) = block.text
                            && !text.is_empty()
                        {
                            text_parts.push(text);
                        }
                    }
                    _ => {
                        if let Some(image) = extract_inline_image_from_block(Some(raw_block)) {
                            images.push(image);
                        }
                    }
                }
            }
        } else if let Some(text) = raw_content.as_str()
            && !text.is_empty()
        {
            text_parts.push(text.to_string());
        }
    }

    if text_parts.is_empty() && images.is_empty() {
        if let Some(fallback) = record.get("output").or_else(|| record.get("result")) {
            extract_dsh_value_output(fallback, &mut text_parts, &mut images);
        }

        if text_parts.is_empty()
            && is_error
            && let Some(err_val) = record.get("error")
        {
            extract_dsh_value_output(err_val, &mut text_parts, &mut images);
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
            if let Some(diff_obj) = entry.as_object()
                && let Some(diff) = normalize_text_diff_entry(diff_obj, false, true, None)
            {
                diffs.push(diff);
            }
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

    Some(DshToolResultUpdate {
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
    if let Some(kind) = classify_common_tool_name(lower) {
        return kind;
    }

    match lower {
        "read_image"
        | "office_render"
        | "get_goal"
        | "schedule_list"
        | "schedule_view"
        | "job_list"
        | "list_subagent_models" => ToolCallType::Read,
        "create_goal" | "update_goal" | "schedule_create" | "schedule_edit" | "office_convert"
        | "office_recalculate" | "plugin_manager" | "plugin_market" => ToolCallType::Edit,
        "subagent" | "subagent_fork" | "workflow" | "job_kill" | "interrupt_agent"
        | "working_directory" => ToolCallType::Execute,
        "ask_user_question" | "skill" | "send_message" | "wait_agent" | "present" => {
            ToolCallType::Think
        }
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
    let args_dto = args.and_then(parse_map_ref::<DshToolArgsDto>);

    if matches!(lower, "bash" | "pwsh" | "shell")
        && let Some(dto) = args_dto.as_ref()
    {
        if let Some(desc) = dto
            .description
            .as_deref()
            .map(collapse_whitespace)
            .filter(|v| !v.is_empty())
        {
            return desc;
        }
        if let Some(cmd) = dto.command.as_deref() {
            return collapse_whitespace_truncated(cmd, 100);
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
        && let Some(pattern) = args_dto.as_ref().and_then(|dto| dto.pattern.as_deref())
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
