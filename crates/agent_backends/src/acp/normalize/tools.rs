//! ACP tool call normalization, title/input extraction, output truncation, and diff parsing.

use nmd_agent_core::agent_client::{
    ClientEvent, InlineImageSource, ToolCallNormalizedMeta, ToolCallUpdateData, TranscriptEvent,
    TranscriptTarget, extract_inline_image_from_block, extract_inline_images_from_value,
};
use nmd_agent_core::json_serde::{
    default_on_error, lenient_opt_u32, non_empty_trimmed, parse_map_ref, parse_value_ref,
};
use nmd_agent_core::mcp_approvals::{
    MCP_WRAPPER_TOOLS, extract_mcp_input_summary_and_text, extract_mcp_server_and_tool_from_object,
    extract_shell_command_input, format_mcp_tool_display, parse_mcp_tool_name,
};
use nmd_agent_core::normalize_common::{
    is_common_command_tool_name, normalize_text_diff_entry, parse_exit_code_from_text,
    parse_header_exit_code_from_text,
};
use nmd_agent_core::utils::extract_str_any;
use nmd_base::format::{collapse_whitespace, truncate_chars_bounded, truncate_chars_plain};
use nmd_base::id::ToolCallId;
use nmd_base::path::normalize_local_path;
use nmd_chat_core::{
    extract_focus_label_from_value, extract_tool_input_summary, normalize_focus_label_text,
};
use nmd_protocol::chat::{
    McpPermissionTarget, McpToolTarget, ToolCallStatus, ToolCallType, ToolDiff, ToolLocation,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::acp::normalize::artifacts::extract_artifact_from_tool_call;
use crate::acp::normalize::{
    MAX_TOOL_OUTPUT_CHARS, TRUNCATED_OUTPUT_PREFIX, extract_content_block_text,
    extract_update_steps_input,
};
use crate::acp::presets::cognition::extract_meta_subagent_delta;
use crate::shared::acp_transport::extract_previewable_image_locations;

/// Extracts an MCP permission target from ACP `toolCall` fields and optional request `_meta`.
pub(crate) fn extract_mcp_target_from_acp_fields(
    fields: Option<&Map<String, Value>>,
    request_meta: Option<&Map<String, Value>>,
) -> Option<McpPermissionTarget> {
    let raw_name = fields.and_then(extract_acp_tool_name);

    if let Some(name) = raw_name.as_deref()
        && let Some(target) = parse_mcp_tool_name(name)
    {
        return Some(target);
    }

    let lower_name = raw_name
        .as_deref()
        .map(|name| name.trim().to_ascii_lowercase());
    let is_wrapper_tool = lower_name
        .as_deref()
        .is_some_and(|name| MCP_WRAPPER_TOOLS.contains(&name));
    let title_mentions_mcp = fields
        .and_then(|obj| obj.get("title"))
        .and_then(Value::as_str)
        .is_some_and(|title| title.to_ascii_lowercase().contains("mcp"));

    let input_candidates = [
        fields
            .and_then(|obj| obj.get("rawInput"))
            .and_then(Value::as_object),
        fields
            .and_then(|obj| obj.get("args"))
            .and_then(Value::as_object),
    ];

    for input_obj in input_candidates.into_iter().flatten() {
        if let Some((server, tool)) = extract_mcp_server_and_tool_from_object(input_obj) {
            let has_resource_hint = input_obj.contains_key("Uri") || input_obj.contains_key("uri");

            if is_wrapper_tool || tool.is_some() || title_mentions_mcp || has_resource_hint {
                let resolved_tool = tool.or_else(|| {
                    raw_name
                        .as_deref()
                        .filter(|name| {
                            !name.eq_ignore_ascii_case("call_mcp_tool")
                                && !name.eq_ignore_ascii_case("mcp_call")
                        })
                        .map(str::to_string)
                });

                return McpPermissionTarget::new(server, resolved_tool);
            }
        }
    }

    let meta_candidates = [
        fields
            .and_then(|obj| obj.get("_meta"))
            .and_then(Value::as_object),
        request_meta,
    ];

    for meta in meta_candidates.into_iter().flatten() {
        if let Some((server, tool)) = extract_server_and_tool_from_meta(meta) {
            let resolved_tool = tool.or_else(|| {
                raw_name
                    .as_deref()
                    .filter(|name| {
                        !name.eq_ignore_ascii_case("call_mcp_tool")
                            && !name.eq_ignore_ascii_case("mcp_call")
                    })
                    .map(str::to_string)
            });

            return McpPermissionTarget::new(server, resolved_tool);
        }
    }

    None
}

fn extract_acp_tool_name(fields: &Map<String, Value>) -> Option<String> {
    extract_str_any(fields, &["name", "toolName"]).or_else(|| {
        fields
            .get("_meta")
            .and_then(Value::as_object)
            .and_then(|meta| extract_str_any(meta, &["toolName", "name"]))
    })
}

fn extract_server_and_tool_from_meta(
    meta: &Map<String, Value>,
) -> Option<(String, Option<String>)> {
    if let Some(direct) = extract_mcp_server_and_tool_from_object(meta) {
        return Some(direct);
    }

    for nested_key in ["mcp", "antigravity"] {
        if let Some(nested) = meta.get(nested_key).and_then(Value::as_object)
            && let Some(found) = extract_mcp_server_and_tool_from_object(nested)
        {
            return Some(found);
        }
    }

    None
}

pub fn normalize_tool_kind(raw: Option<&str>) -> ToolCallType {
    raw.map(ToolCallType::parse).unwrap_or(ToolCallType::Other)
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

#[derive(Default, Deserialize)]
#[serde(default)]
struct AcpToolLocationDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    path: Option<String>,
    #[serde(deserialize_with = "lenient_opt_u32")]
    line: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpToolMetaNameDto {
    tool_name: Option<String>,
    name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpToolCallUpdateDto {
    tool_call_id: Option<String>,
    name: Option<String>,
    tool_name: Option<String>,
    #[serde(rename = "_meta", deserialize_with = "default_on_error")]
    meta: Option<AcpToolMetaNameDto>,
    title: Option<String>,
    kind: Option<String>,
    status: Option<String>,
}

impl AcpToolCallUpdateDto {
    fn resolve_name(&self) -> Option<String> {
        [
            self.name.as_deref(),
            self.tool_name.as_deref(),
            self.meta
                .as_ref()
                .and_then(|meta| meta.tool_name.as_deref()),
            self.meta.as_ref().and_then(|meta| meta.name.as_deref()),
        ]
        .into_iter()
        .flatten()
        .find(|s| !s.trim().is_empty())
        .map(str::to_string)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct AcpRawToolOutputDto {
    #[serde(alias = "exit_code", deserialize_with = "default_on_error")]
    exit_code: Option<i32>,
    stdout: Option<String>,
    stderr: Option<String>,
    output: Option<String>,
    #[serde(alias = "command_output")]
    command_output: Option<String>,
    result: Option<String>,
    text: Option<String>,
    error: Option<String>,
    message: Option<String>,
}

pub fn normalize_tool_locations(raw: Option<&Value>) -> Vec<ToolLocation> {
    let Some(entries) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    entries
        .iter()
        .filter_map(parse_value_ref::<AcpToolLocationDto>)
        .filter_map(|dto| {
            Some(ToolLocation {
                path: normalize_local_path(&dto.path?),
                line: dto.line.filter(|&val| val > 0),
            })
        })
        .collect()
}

pub(super) fn normalize_tool_call_started_with_meta(
    update: &Map<String, Value>,
) -> Vec<ClientEvent> {
    let base_events = normalize_tool_call_started(update);
    let meta = update.get("_meta").and_then(Value::as_object);

    let Some(delta) = extract_meta_subagent_delta(meta) else {
        return base_events;
    };

    let subagent_target = TranscriptTarget::Subagent {
        subagent_id: delta.subagent_id.clone(),
        parent_subagent_id: delta.parent_subagent_id.clone(),
    };
    let mut out = vec![ClientEvent::SubagentUpserted(delta)];

    for mut event in base_events {
        if let ClientEvent::Transcript { target, .. } = &mut event {
            *target = subagent_target.clone();
            out.push(event);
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
        return vec![ClientEvent::main_transcript(
            TranscriptEvent::ToolCallUpdated(data),
        )];
    };

    let subagent_id = delta.subagent_id.clone();
    let parent_subagent_id = delta.parent_subagent_id.clone();

    vec![
        ClientEvent::SubagentUpserted(delta),
        ClientEvent::subagent_transcript(
            subagent_id,
            parent_subagent_id,
            TranscriptEvent::ToolCallUpdated(data),
        ),
    ]
}

pub(super) fn normalize_tool_call_started(update: &Map<String, Value>) -> Vec<ClientEvent> {
    let Some(dto) = parse_map_ref::<AcpToolCallUpdateDto>(update) else {
        return Vec::new();
    };
    let Some(tool_call_id) = dto.tool_call_id.as_deref().filter(|id| !id.is_empty()) else {
        return Vec::new();
    };

    let raw_title = dto
        .title
        .as_deref()
        .map(collapse_whitespace)
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| "Tool call".to_string());
    let name = dto.resolve_name().unwrap_or_else(|| raw_title.clone());

    if name.eq_ignore_ascii_case("update_steps")
        && let Some(steps) = extract_update_steps_input(update.get("rawInput"))
    {
        return vec![ClientEvent::PlanUpdated(steps)];
    }

    let tool_kind = normalize_tool_kind(dto.kind.as_deref());

    let (resolved_title, input_text) = resolve_acp_tool_title_and_input(
        update,
        Some(name.as_str()),
        Some(raw_title.as_str()),
        Some(tool_kind),
    );
    let title = resolved_title.unwrap_or(raw_title);
    let status = normalize_tool_status(dto.status.as_deref());
    let locations = normalize_tool_locations(update.get("locations"));

    let normalized_meta = build_acp_tool_normalized_meta(
        update,
        Some(name.as_str()),
        Some(title.as_str()),
        Some(tool_kind),
        &locations,
    );

    let mut events = vec![ClientEvent::main_transcript(
        TranscriptEvent::ToolCallStarted {
            tool_call_id: ToolCallId::from(tool_call_id),
            name: name.clone(),
            title: title.clone(),
            tool_kind,
            status,
            locations: locations.clone(),
            input_text: input_text.clone(),
            normalized: normalized_meta.clone(),
        },
    )];

    let extracted = extract_tool_output(
        update.get("content"),
        update.get("rawOutput"),
        Some(tool_kind),
        Some(name.as_str()),
    );

    let detected_artifact =
        extract_artifact_from_tool_call(&name, update.get("rawInput"), &locations);

    if extracted.output_text.is_some()
        || !extracted.diffs.is_empty()
        || !extracted.images.is_empty()
        || extracted.exit_code.is_some()
    {
        events.push(ClientEvent::main_transcript(
            TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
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
                input_summary: normalized_meta.input_summary,
                local_image_paths: normalized_meta.local_image_paths,
                mcp_target: normalized_meta.mcp_target,
                is_internal_progress: normalized_meta.is_internal_progress,
                focus_label: normalized_meta.focus_label,
            }),
        ));
    }

    if let Some(artifact) = detected_artifact {
        events.push(ClientEvent::ArtifactUpserted(artifact));
    }

    events
}

pub(super) fn normalize_tool_call_update(
    update: &Map<String, Value>,
) -> Option<ToolCallUpdateData> {
    let dto: AcpToolCallUpdateDto = parse_map_ref(update)?;
    let tool_call_id = dto.tool_call_id.as_deref().filter(|id| !id.is_empty())?;
    let name = dto.resolve_name();
    let tool_kind = dto
        .kind
        .as_deref()
        .map(|raw| normalize_tool_kind(Some(raw)));

    let extracted = extract_tool_output(
        update.get("content"),
        update.get("rawOutput"),
        tool_kind,
        name.as_deref(),
    );

    let (title, input_text) =
        resolve_acp_tool_title_and_input(update, name.as_deref(), dto.title.as_deref(), tool_kind);

    let locations = normalize_tool_locations(update.get("locations"));

    let normalized_meta = build_acp_tool_normalized_meta(
        update,
        name.as_deref(),
        title.as_deref(),
        tool_kind,
        &locations,
    );

    Some(ToolCallUpdateData {
        tool_call_id: ToolCallId::from(tool_call_id),
        name,
        title,
        tool_type: tool_kind,
        status: dto
            .status
            .as_deref()
            .map(|raw| normalize_tool_status(Some(raw))),
        locations,
        diffs: extracted.diffs,
        images: extracted.images,
        input_text,
        output_text: extracted.output_text,
        exit_code: extracted.exit_code,
        input_summary: normalized_meta.input_summary,
        local_image_paths: normalized_meta.local_image_paths,
        mcp_target: normalized_meta.mcp_target,
        is_internal_progress: normalized_meta.is_internal_progress,
        focus_label: normalized_meta.focus_label,
    })
}

fn build_acp_tool_normalized_meta(
    update: &Map<String, Value>,
    name: Option<&str>,
    title: Option<&str>,
    tool_kind: Option<ToolCallType>,
    locations: &[ToolLocation],
) -> ToolCallNormalizedMeta {
    let is_update_focus = name.is_some_and(|n| n.eq_ignore_ascii_case("update_focus"));
    let is_internal_progress =
        is_update_focus || name.is_some_and(|n| n.eq_ignore_ascii_case("update_steps"));

    let focus_label = if is_update_focus {
        title.and_then(normalize_focus_label_text)
    } else {
        None
    };

    let mcp_target: Option<McpToolTarget> = extract_mcp_target_from_acp_fields(Some(update), None);

    let is_image_reader = tool_kind == Some(ToolCallType::Read)
        || name.is_some_and(|n| {
            matches!(
                n.to_ascii_lowercase().as_str(),
                "view_image" | "read_image" | "read_file" | "read" | "view_file" | "read_media"
            )
        });

    let local_image_paths = if is_image_reader {
        extract_previewable_image_locations(locations).unwrap_or_default()
    } else {
        Vec::new()
    };

    let raw_input = update.get("rawInput").or_else(|| update.get("args"));
    let input_summary =
        extract_tool_input_summary(raw_input, tool_kind.unwrap_or(ToolCallType::Other));

    ToolCallNormalizedMeta {
        input_summary,
        local_image_paths,
        mcp_target,
        is_internal_progress: is_internal_progress.then_some(true),
        focus_label,
    }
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

    let is_execute =
        tool_kind == Some(ToolCallType::Execute) || name.is_some_and(is_common_command_tool_name);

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

pub(super) struct ExtractedToolOutput {
    output_text: Option<String>,
    diffs: Vec<ToolDiff>,
    images: Vec<InlineImageSource>,
    exit_code: Option<i32>,
}

fn is_metadata_only_raw_output(obj: &Map<String, Value>) -> bool {
    !obj.is_empty()
        && obj.keys().all(|key| {
            matches!(
                key.as_str(),
                "exitCode"
                    | "exit_code"
                    | "status"
                    | "durationMs"
                    | "duration_ms"
                    | "taskId"
                    | "task_id"
                    | "ok"
                    | "success"
                    | "isError"
                    | "is_error"
                    | "killed"
                    | "timedOut"
                    | "timed_out"
                    | "signal"
                    | "pid"
                    | "truncated"
            )
        })
}

fn extract_acp_content_entry(
    entry: &Value,
    parts: &mut Vec<String>,
    diffs: &mut Vec<ToolDiff>,
    images: &mut Vec<InlineImageSource>,
) {
    if let Some(text) = entry.as_str() {
        if !text.is_empty() {
            parts.push(text.to_string());
        }
        return;
    }

    let Some(obj) = entry.as_object() else {
        return;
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

fn extract_acp_content_value(
    value: &Value,
    parts: &mut Vec<String>,
    diffs: &mut Vec<ToolDiff>,
    images: &mut Vec<InlineImageSource>,
) {
    match value {
        Value::Array(entries) => {
            for entry in entries {
                extract_acp_content_entry(entry, parts, diffs, images);
            }
        }
        Value::Object(_) | Value::String(_) => {
            extract_acp_content_entry(value, parts, diffs, images);
        }
        _ => {}
    }
}

fn merge_unique_output_part(parts: &mut Vec<String>, candidate: String) {
    let trimmed = candidate.trim();

    if trimmed.is_empty() {
        return;
    }
    if parts.iter().any(|existing| existing.contains(trimmed)) {
        return;
    }
    if parts.len() == 1 && trimmed.contains(parts[0].trim()) {
        parts[0] = candidate;
        return;
    }

    parts.push(candidate);
}

pub(super) fn extract_tool_output(
    content: Option<&Value>,
    raw_output: Option<&Value>,
    tool_kind: Option<ToolCallType>,
    tool_name: Option<&str>,
) -> ExtractedToolOutput {
    let mut parts = Vec::new();
    let mut diffs = Vec::new();
    let mut images = Vec::new();
    let mut exit_code: Option<i32> = None;

    if let Some(content_val) = content {
        extract_acp_content_value(content_val, &mut parts, &mut diffs, &mut images);
    }

    if let Some(raw) = raw_output {
        if images.is_empty() {
            if let Some(obj) = raw.as_object() {
                images.extend(extract_inline_images_from_value(obj.get("content")));
            } else {
                images.extend(extract_inline_images_from_value(Some(raw)));
            }
        }

        let mut raw_parts = Vec::new();

        if let Some(obj) = raw.as_object() {
            if let Some(dto) = parse_value_ref::<AcpRawToolOutputDto>(raw) {
                if dto.exit_code.is_some() {
                    exit_code = dto.exit_code;
                }

                if let Some(stdout) = dto.stdout.filter(|val| !val.is_empty()) {
                    raw_parts.push(stdout);
                }
                if let Some(stderr) = dto.stderr.filter(|val| !val.is_empty()) {
                    raw_parts.push(stderr);
                }

                if raw_parts.is_empty() {
                    for candidate in [
                        dto.output,
                        dto.command_output,
                        dto.result,
                        dto.text,
                        dto.error,
                        dto.message,
                    ] {
                        if let Some(text) = candidate.filter(|val| !val.is_empty()) {
                            raw_parts.push(text);
                            break;
                        }
                    }
                }
            }

            if raw_parts.is_empty()
                && let Some(nested_content) = obj.get("content")
            {
                let mut nested_diffs = Vec::new();
                let mut nested_images = Vec::new();

                extract_acp_content_value(
                    nested_content,
                    &mut raw_parts,
                    &mut nested_diffs,
                    &mut nested_images,
                );

                if diffs.is_empty() {
                    diffs.extend(nested_diffs);
                }
                if images.is_empty() {
                    images.extend(nested_images);
                }
            }

            // Never stringify metadata-only completion payloads such as `{"exitCode": 0}` so
            // they do not overwrite command output streamed in earlier frames.
            if parts.is_empty()
                && raw_parts.is_empty()
                && !is_metadata_only_raw_output(obj)
                && let Ok(serialized) = serde_json::to_string(raw)
                && serialized != "{}"
            {
                raw_parts.push(serialized);
            }
        } else {
            match raw {
                Value::String(text) if !text.is_empty() => raw_parts.push(text.clone()),
                Value::Array(_) => {
                    let mut nested_diffs = Vec::new();
                    let mut nested_images = Vec::new();

                    extract_acp_content_value(
                        raw,
                        &mut raw_parts,
                        &mut nested_diffs,
                        &mut nested_images,
                    );

                    if diffs.is_empty() {
                        diffs.extend(nested_diffs);
                    }
                    if images.is_empty() {
                        images.extend(nested_images);
                    }
                }
                Value::Null => {}
                other if parts.is_empty() => raw_parts.push(other.to_string()),
                _ => {}
            }
        }

        for part in raw_parts {
            merge_unique_output_part(&mut parts, part);
        }
    }

    let output_text = if parts.is_empty() {
        None
    } else {
        Some(truncate_chars_plain(
            &parts.join("\n"),
            MAX_TOOL_OUTPUT_CHARS,
        ))
    };

    if exit_code.is_none()
        && let Some(ref text) = output_text
    {
        let is_execute = tool_kind == Some(ToolCallType::Execute)
            || tool_name.is_some_and(is_common_command_tool_name);

        if is_execute {
            exit_code = parse_exit_code_from_text(text);
        } else if tool_kind.is_none() {
            exit_code = parse_header_exit_code_from_text(text, false);
        }
    }

    ExtractedToolOutput {
        output_text,
        diffs,
        images,
        exit_code,
    }
}

pub(super) fn normalize_diff_entry(obj: &Map<String, Value>) -> Option<ToolDiff> {
    normalize_text_diff_entry(obj, true, false, Some(TRUNCATED_OUTPUT_PREFIX))
}
