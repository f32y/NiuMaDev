//! ACP tool call normalization, title/input extraction, output truncation, and diff parsing.

use nmd_base::format::{collapse_whitespace, truncate_chars_bounded};
use nmd_base::id::ToolCallId;
use nmd_base::path::normalize_local_path;
use nmd_chat_core::{extract_focus_label_from_value, normalize_focus_label_text};
use nmd_protocol::chat::{ToolCallStatus, ToolCallType, ToolDiff, ToolLocation};
use serde_json::{Map, Value};

use super::artifacts::extract_artifact_from_tool_call;
use super::{
    MAX_TOOL_OUTPUT_CHARS, TRUNCATED_OUTPUT_PREFIX, extract_content_block_text,
    extract_update_steps_input,
};
use crate::acp::subagent_dialects::{
    client_event_to_transcript_event, extract_meta_subagent_delta,
};
use crate::agent_client::{
    ClientEvent, InlineImageSource, ToolCallUpdateData, TranscriptEvent,
    extract_inline_image_from_block, extract_inline_images_from_value,
};
use crate::diff_builder::build_precomputed_tool_diff;
use crate::mcp_approvals::{
    extract_mcp_input_summary_and_text, extract_mcp_target_from_acp_fields,
    extract_shell_command_input, format_mcp_tool_display,
};
use crate::normalize_common::truncate_chars;

pub fn normalize_tool_kind(raw: Option<&str>) -> ToolCallType {
    match raw {
        Some("read") => ToolCallType::Read,
        Some("edit") => ToolCallType::Edit,
        Some("delete") => ToolCallType::Delete,
        Some("move") => ToolCallType::Move,
        Some("search") => ToolCallType::Search,
        Some("execute") => ToolCallType::Execute,
        Some("think") => ToolCallType::Think,
        Some("fetch") => ToolCallType::Fetch,
        Some("switch_mode") => ToolCallType::SwitchMode,
        _ => ToolCallType::Other,
    }
}

pub fn normalize_tool_status(raw: Option<&str>) -> ToolCallStatus {
    match raw {
        Some("pending") => ToolCallStatus::Pending,
        Some("in_progress") => ToolCallStatus::InProgress,
        Some("completed") => ToolCallStatus::Completed,
        Some("failed") => ToolCallStatus::Failed,
        Some("cancelled") => ToolCallStatus::Cancelled,
        _ => ToolCallStatus::InProgress,
    }
}

pub fn normalize_tool_locations(raw: Option<&Value>) -> Vec<ToolLocation> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut locations = Vec::new();

    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };

        let Some(path) = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        else {
            continue;
        };

        let line = obj
            .get("line")
            .and_then(Value::as_u64)
            .filter(|&val| val > 0)
            .and_then(|val| u32::try_from(val).ok());

        locations.push(ToolLocation {
            path: normalize_local_path(path),
            line,
        });
    }

    locations
}

pub(super) fn normalize_tool_call_started_with_meta(
    update: &Map<String, Value>,
) -> Vec<ClientEvent> {
    let base_events = normalize_tool_call_started(update);
    let meta = update.get("_meta").and_then(Value::as_object);

    let Some(delta) = extract_meta_subagent_delta(meta) else {
        return base_events;
    };

    let subagent_id = delta.subagent_id.clone();
    let parent_subagent_id = delta.parent_subagent_id.clone();

    let mut out = vec![ClientEvent::SubagentUpserted(delta)];

    for event in base_events {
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

pub(super) fn normalize_tool_call_update_with_meta(
    update: &Map<String, Value>,
) -> Vec<ClientEvent> {
    let Some(data) = normalize_tool_call_update(update) else {
        return Vec::new();
    };

    let meta = update.get("_meta").and_then(Value::as_object);

    let Some(delta) = extract_meta_subagent_delta(meta) else {
        return vec![ClientEvent::ToolCallUpdated(data)];
    };

    let subagent_id = delta.subagent_id.clone();
    let parent_subagent_id = delta.parent_subagent_id.clone();

    vec![
        ClientEvent::SubagentUpserted(delta),
        ClientEvent::SubagentTranscript {
            subagent_id,
            parent_subagent_id,
            event: TranscriptEvent::ToolCallUpdated(data),
        },
    ]
}

pub(super) fn normalize_tool_call_started(update: &Map<String, Value>) -> Vec<ClientEvent> {
    let Some(tool_call_id) = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Vec::new();
    };

    let raw_title = update
        .get("title")
        .and_then(Value::as_str)
        .map(collapse_whitespace)
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| "Tool call".to_string());

    let name = extract_tool_name(update).unwrap_or_else(|| raw_title.clone());

    if name.eq_ignore_ascii_case("update_steps")
        && let Some(steps) = extract_update_steps_input(update.get("rawInput"))
    {
        return vec![ClientEvent::PlanUpdated(steps)];
    }

    let tool_kind = normalize_tool_kind(update.get("kind").and_then(Value::as_str));

    let (resolved_title, input_text) = resolve_acp_tool_title_and_input(
        update,
        Some(name.as_str()),
        Some(raw_title.as_str()),
        Some(tool_kind),
    );

    let title = resolved_title.unwrap_or(raw_title);
    let status = normalize_tool_status(update.get("status").and_then(Value::as_str));
    let locations = normalize_tool_locations(update.get("locations"));

    let mut events = vec![ClientEvent::ToolCallStarted {
        tool_call_id: ToolCallId::from(tool_call_id),
        name: name.clone(),
        title: title.clone(),
        tool_kind,
        status,
        locations: locations.clone(),
        input_text: input_text.clone(),
    }];

    let extracted = extract_tool_output(update.get("content"), update.get("rawOutput"));

    let detected_artifact =
        extract_artifact_from_tool_call(&name, update.get("rawInput"), &locations);

    if extracted.output_text.is_some()
        || !extracted.diffs.is_empty()
        || !extracted.images.is_empty()
        || extracted.exit_code.is_some()
    {
        events.push(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
            tool_call_id: ToolCallId::from(tool_call_id),
            name: Some(name),
            title: Some(title),
            tool_type: Some(tool_kind),
            status: Some(status),
            locations,
            diffs: extracted.diffs,
            images: extracted.images,
            input_text,
            output_text: extracted.output_text,
            exit_code: extracted.exit_code,
        }));
    }

    if let Some(artifact) = detected_artifact {
        events.push(ClientEvent::ArtifactUpserted(artifact));
    }

    events
}

pub(super) fn normalize_tool_call_update(
    update: &Map<String, Value>,
) -> Option<ToolCallUpdateData> {
    let tool_call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;

    let extracted = extract_tool_output(update.get("content"), update.get("rawOutput"));

    let name = extract_tool_name(update);

    let tool_kind = update
        .get("kind")
        .and_then(Value::as_str)
        .map(|raw| normalize_tool_kind(Some(raw)));

    let raw_title = update.get("title").and_then(Value::as_str);

    let (title, input_text) =
        resolve_acp_tool_title_and_input(update, name.as_deref(), raw_title, tool_kind);

    Some(ToolCallUpdateData {
        tool_call_id: ToolCallId::from(tool_call_id),
        name,
        title,
        tool_type: tool_kind,
        status: update
            .get("status")
            .and_then(Value::as_str)
            .map(|raw| normalize_tool_status(Some(raw))),
        locations: normalize_tool_locations(update.get("locations")),
        diffs: extracted.diffs,
        images: extracted.images,
        input_text,
        output_text: extracted.output_text,
        exit_code: extracted.exit_code,
    })
}

pub(super) fn is_generic_acp_command_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();

    lower.is_empty()
        || lower == "tool call"
        || lower == "run_command"
        || lower == "run command"
        || lower == "execute"
}

pub(super) fn resolve_acp_tool_title_and_input(
    update: &Map<String, Value>,
    name: Option<&str>,
    raw_title: Option<&str>,
    tool_kind: Option<ToolCallType>,
) -> (Option<String>, Option<String>) {
    if name.is_some_and(|n| n.eq_ignore_ascii_case("update_focus")) {
        let title = extract_focus_label_from_value(update.get("rawInput"))
            .or_else(|| raw_title.and_then(normalize_focus_label_text));

        return (title, None);
    }

    let raw_input = update.get("rawInput").or_else(|| update.get("args"));

    if let Some(target) = extract_mcp_target_from_acp_fields(Some(update), None) {
        let formatted =
            format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), raw_input);

        let title = if formatted.title.is_empty() {
            raw_title.map(str::to_string)
        } else {
            Some(formatted.title)
        };

        return (title, formatted.input_text);
    }

    if let Some(title_str) = raw_title
        && title_str
            .trim()
            .to_ascii_lowercase()
            .starts_with("mcp tool")
    {
        let (summary, input_text) = extract_mcp_input_summary_and_text(raw_input);

        let title = match summary {
            Some(detail) if !detail.is_empty() => format!("{}: {detail}", title_str.trim()),
            _ => title_str.to_string(),
        };

        return (Some(title), input_text);
    }

    let is_execute = tool_kind == Some(ToolCallType::Execute)
        || name.is_some_and(|n| {
            matches!(
                n.to_ascii_lowercase().as_str(),
                "run_command" | "bash" | "shell" | "pwsh" | "exec"
            )
        });

    if is_execute && let Some(cmd) = extract_shell_command_input(raw_input) {
        let title = match raw_title {
            Some(existing) if !is_generic_acp_command_title(existing) => {
                Some(collapse_whitespace(existing))
            }
            _ => {
                let compact = collapse_whitespace(&cmd);

                Some(truncate_chars_bounded(&compact, 100))
            }
        };

        return (title, Some(cmd));
    }

    (
        raw_title.map(collapse_whitespace).filter(|t| !t.is_empty()),
        None,
    )
}

pub(super) fn extract_tool_name(update: &Map<String, Value>) -> Option<String> {
    for key in ["name", "toolName"] {
        if let Some(val) = update
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(val.to_string());
        }
    }

    if let Some(meta) = update.get("_meta").and_then(Value::as_object) {
        for key in ["toolName", "name"] {
            if let Some(val) = meta
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Some(val.to_string());
            }
        }
    }

    None
}

pub(super) struct ExtractedToolOutput {
    output_text: Option<String>,
    diffs: Vec<ToolDiff>,
    images: Vec<InlineImageSource>,
    exit_code: Option<i32>,
}

pub(super) fn extract_tool_output(
    content: Option<&Value>,
    raw_output: Option<&Value>,
) -> ExtractedToolOutput {
    let mut parts = Vec::new();
    let mut diffs = Vec::new();
    let mut images = Vec::new();
    let mut exit_code: Option<i32> = None;

    if let Some(entries) = content.and_then(Value::as_array) {
        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };

            match obj.get("type").and_then(Value::as_str) {
                Some("diff") => {
                    if let Some(diff) = normalize_diff_entry(obj) {
                        diffs.push(diff);
                    }
                }
                Some("content") => {
                    if let Some(image) = extract_inline_image_from_block(obj.get("content")) {
                        images.push(image);
                    } else {
                        let text = extract_content_block_text(obj.get("content"));

                        if !text.is_empty() {
                            parts.push(text);
                        }
                    }
                }
                Some("text") => {
                    if let Some(text) = obj.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        parts.push(text.to_string());
                    }
                }
                _ => {
                    if let Some(image) = extract_inline_image_from_block(Some(entry)) {
                        images.push(image);
                    } else {
                        let text = extract_content_block_text(Some(entry));

                        if !text.is_empty() {
                            parts.push(text);
                        }
                    }
                }
            }
        }
    }

    if let Some(raw) = raw_output {
        if images.is_empty() {
            if let Some(obj) = raw.as_object() {
                images.extend(extract_inline_images_from_value(obj.get("content")));
            } else {
                images.extend(extract_inline_images_from_value(Some(raw)));
            }
        }

        if let Some(obj) = raw.as_object() {
            if let Some(code) = obj
                .get("exitCode")
                .or_else(|| obj.get("exit_code"))
                .and_then(Value::as_i64)
                .and_then(|val| i32::try_from(val).ok())
            {
                exit_code = Some(code);
            }

            if parts.is_empty() {
                if let Some(stdout) = obj.get("stdout").and_then(Value::as_str)
                    && !stdout.is_empty()
                {
                    parts.push(stdout.to_string());
                }

                if let Some(stderr) = obj.get("stderr").and_then(Value::as_str)
                    && !stderr.is_empty()
                {
                    parts.push(stderr.to_string());
                }

                if parts.is_empty()
                    && let Ok(serialized) = serde_json::to_string(raw)
                    && serialized != "{}"
                {
                    parts.push(serialized);
                }
            }
        } else if parts.is_empty() {
            match raw {
                Value::String(text) if !text.is_empty() => parts.push(text.clone()),
                Value::Null => {}
                other => parts.push(other.to_string()),
            }
        }
    }

    let output_text = if parts.is_empty() {
        None
    } else {
        Some(truncate_chars(&parts.join("\n"), MAX_TOOL_OUTPUT_CHARS))
    };

    ExtractedToolOutput {
        output_text,
        diffs,
        images,
        exit_code,
    }
}

pub(super) fn normalize_diff_entry(obj: &Map<String, Value>) -> Option<ToolDiff> {
    let raw_path = obj
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())?;

    let path = normalize_local_path(raw_path);
    let raw_old = obj.get("oldText").and_then(Value::as_str);
    let raw_new = obj.get("newText").and_then(Value::as_str).unwrap_or("");

    let old_has_marker = raw_old.is_some_and(|val| val.starts_with(TRUNCATED_OUTPUT_PREFIX));
    let new_has_marker = raw_new.starts_with(TRUNCATED_OUTPUT_PREFIX);
    let upstream_truncated = old_has_marker || new_has_marker;

    Some(build_precomputed_tool_diff(
        path,
        raw_old,
        raw_new,
        None,
        upstream_truncated,
    ))
}
