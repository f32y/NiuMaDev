//! Unified Antigravity JSONL record decoder shared by live subagent history/enrichment
//! (`acp/subagent_loader`) and external session summary/preview/hydration scans (`chat`).

use std::collections::{HashMap, VecDeque};

use nmd_agent_core::agent_client::InlineImageSource;
use nmd_agent_core::json_serde as js;
use nmd_agent_core::jsonl::contains_bytes;
use nmd_agent_core::normalize_common::{extract_xml_tag, truncate_chars};
use nmd_agent_core::utils::{extract_str_any, extract_str_ref_any};
use nmd_protocol::chat::ToolCallStatus;
use serde::Deserialize;
use serde_json::Value;

use super::{
    DecodeDetail, LogChannel, LogMetaPatch, LogRecord, LogToolResult, PlannerTailState,
    TokenUsageDto,
};

const MAX_SUBAGENT_TOOL_OUTPUT_CHARS: usize = 8_000;

/// Selects between main external session logs and subagent brain logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgLogMode {
    MainSession,
    Subagent,
}

/// Cross-line FIFO tool-pairing state for Antigravity subagent logs.
#[derive(Default)]
pub struct AgDecodeState {
    pending_fifo_tools: VecDeque<(String, String)>,
    tool_names_by_id: HashMap<String, String>,
    synthetic_tool_seq: u64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgRecordHeaderDto {
    #[serde(
        alias = "createdAt",
        alias = "created_at",
        deserialize_with = "js::lenient_timestamp_ms"
    )]
    timestamp: Option<u64>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    model: Option<String>,
    #[serde(
        rename = "type",
        alias = "stepType",
        deserialize_with = "js::non_empty_trimmed"
    )]
    record_type: Option<String>,
    #[serde(
        alias = "role",
        alias = "author",
        deserialize_with = "js::non_empty_trimmed"
    )]
    source: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    status: Option<String>,
    #[serde(alias = "toolCallId", deserialize_with = "js::non_empty_trimmed")]
    tool_call_id: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    id: Option<String>,
    #[serde(alias = "isError", deserialize_with = "js::lenient_bool")]
    is_error: bool,
}

impl AgRecordHeaderDto {
    fn resolve_model(&self, record: &Value, ignore_inherit: bool) -> Option<String> {
        let model = self.model.clone().or_else(|| {
            record
                .get("metadata")
                .and_then(Value::as_object)
                .and_then(|obj| extract_str_any(obj, &["model"]))
        })?;

        (!(ignore_inherit && model.eq_ignore_ascii_case("inherit"))).then_some(model)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgPartDto {
    #[serde(deserialize_with = "js::lenient_bool")]
    thought: bool,
    #[serde(deserialize_with = "js::default_on_error")]
    text: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgToolItemDto {
    #[serde(deserialize_with = "js::default_on_error")]
    id: Option<String>,
    #[serde(rename = "toolCallId", deserialize_with = "js::default_on_error")]
    tool_call_id: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    name: Option<String>,
    #[serde(rename = "isError", deserialize_with = "js::lenient_bool")]
    is_error: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgMediaItemDto {
    #[serde(deserialize_with = "js::default_on_error")]
    data: Option<String>,
    #[serde(
        rename = "mimeType",
        alias = "mediaType",
        deserialize_with = "js::default_on_error"
    )]
    mime_type: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    uri: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    path: Option<String>,
}

/// Fast byte pre-filter skipping non-summary Antigravity JSONL lines before JSON parsing.
pub fn ag_line_may_match_summary(line: &[u8], need_model: bool) -> bool {
    if contains_bytes(line, b"\"type\":\"GENERIC\"")
        || contains_bytes(line, b"\"type\": \"GENERIC\"")
        || contains_bytes(line, b"\"source\":\"SYSTEM\"")
        || contains_bytes(line, b"\"source\": \"SYSTEM\"")
        || contains_bytes(line, b"\"type\":\"CHECKPOINT\"")
    {
        return false;
    }
    if need_model && contains_bytes(line, b"\"model\"") {
        return true;
    }
    if (contains_bytes(line, b"\"functionResponse\"") || contains_bytes(line, b"\"toolResults\""))
        && !contains_bytes(line, b"\"text\"")
        && !contains_bytes(line, b"\"message\"")
    {
        return false;
    }

    contains_bytes(line, b"\"USER")
        || contains_bytes(line, b"\"user\"")
        || contains_bytes(line, b"\"MODEL\"")
        || contains_bytes(line, b"\"ASSISTANT\"")
        || contains_bytes(line, b"\"model\"")
        || contains_bytes(line, b"\"assistant\"")
}

/// Extracts timestamp milliseconds from an Antigravity transcript JSONL record.
pub fn extract_ag_timestamp_ms(record: &Value) -> Option<u64> {
    js::parse_value_ref::<AgRecordHeaderDto>(record).and_then(|dto| dto.timestamp)
}

/// Extracts a model slug from an Antigravity record, optionally filtering `"inherit"`.
pub fn extract_ag_model(record: &Value, ignore_inherit: bool) -> Option<String> {
    js::parse_value_ref::<AgRecordHeaderDto>(record)?.resolve_model(record, ignore_inherit)
}

/// Extracts total token usage reported on an Antigravity transcript record.
pub fn extract_ag_tokens(record: &Value) -> Option<u64> {
    record
        .get("usage")
        .and_then(js::parse_value_ref::<TokenUsageDto>)
        .and_then(|usage| usage.resolve(true))
        .or_else(|| js::parse_value_ref::<TokenUsageDto>(record).and_then(|dto| dto.resolve(false)))
}

/// Decodes a single Antigravity transcript JSONL record into normalized `LogRecord` entries.
pub fn decode_antigravity_record(
    record: &Value,
    mode: AgLogMode,
    detail: DecodeDetail,
    state: &mut AgDecodeState,
    out: &mut Vec<LogRecord>,
) {
    let Some(header) = js::parse_value_ref::<AgRecordHeaderDto>(record) else {
        return;
    };

    let timestamp_ms = header.timestamp;

    if let Some(ts) = timestamp_ms {
        out.push(LogRecord::Timestamp(ts));
    }

    let is_subagent = mode == AgLogMode::Subagent;

    let mut meta = LogMetaPatch {
        model: header.resolve_model(record, is_subagent),
        tokens: is_subagent.then(|| extract_ag_tokens(record)).flatten(),
        ..LogMetaPatch::default()
    };

    if is_subagent {
        decode_subagent_body(record, &header, detail, timestamp_ms, state, &mut meta, out);
    } else {
        decode_main_body(record, &header, detail, timestamp_ms, out);
    }

    if meta.model.is_some()
        || meta.tokens.is_some()
        || meta.last_send_message.is_some()
        || meta.planner_tail.is_some()
    {
        out.push(LogRecord::Meta(Box::new(meta)));
    }
}

fn decode_main_body(
    record: &Value,
    header: &AgRecordHeaderDto,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    out: &mut Vec<LogRecord>,
) {
    let step_type = header.record_type.as_deref().unwrap_or_default();
    let role = header.source.as_deref().unwrap_or_default();
    let is_user = matches!(role, "USER_EXPLICIT" | "USER" | "user");
    let is_model = matches!(role, "MODEL" | "ASSISTANT" | "model" | "assistant");

    if is_user
        && (step_type.is_empty() || matches!(step_type, "USER_INPUT" | "REQUEST" | "user_input"))
        && let Some(text) = extract_user_text(record, false)
    {
        let images = if detail == DecodeDetail::Full {
            extract_ag_media_images(record)
        } else {
            Vec::new()
        };

        out.push(LogRecord::UserMessage {
            channel: LogChannel::Primary,
            text,
            images,
            timestamp_ms,
        });

        return;
    }

    if detail == DecodeDetail::Full {
        if is_model && let Some(thought) = extract_thought(record, true) {
            out.push(LogRecord::thought(thought, timestamp_ms));
        }

        for (call_id, name, args) in collect_tool_calls(record, true) {
            let normalized_args = args.map(|val| normalize_ag_tool_args(&val));

            out.push(LogRecord::inferred_tool_call(
                call_id,
                name,
                normalized_args.as_ref(),
                timestamp_ms,
            ));
        }

        for (call_id, output, is_error) in collect_tool_results(record) {
            out.push(LogRecord::ToolResult(Box::new(LogToolResult {
                call_id,
                status: is_error.then_some(ToolCallStatus::Failed),
                output_text: (!output.is_empty()).then_some(output),
                timestamp_ms,
                ..LogToolResult::default()
            })));
        }
    }

    if is_model
        && (step_type.is_empty()
            || matches!(
                step_type,
                "PLANNER_RESPONSE" | "RESPONSE" | "MODEL_RESPONSE" | "assistant"
            ))
    {
        let text = collect_ag_text_fields(record);
        let trimmed = text.trim();

        if !trimmed.is_empty() {
            out.push(LogRecord::assistant_text(trimmed.to_string(), timestamp_ms));
        }
    }
}

fn decode_subagent_body(
    record: &Value,
    header: &AgRecordHeaderDto,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    state: &mut AgDecodeState,
    meta: &mut LogMetaPatch,
    out: &mut Vec<LogRecord>,
) {
    let record_type = header.record_type.as_deref().unwrap_or_default();
    let source = header.source.as_deref().unwrap_or_default();
    let is_tool_result = matches!(record_type, "GENERIC" | "TOOL_RESULT")
        || matches!(source, "GENERIC" | "TOOL" | "tool");
    let is_user_or_system = matches!(record_type, "USER_INPUT" | "SYSTEM_MESSAGE")
        || matches!(source, "USER_EXPLICIT" | "USER" | "user" | "SYSTEM");
    let is_model_turn = record_type == "PLANNER_RESPONSE"
        || (!is_tool_result
            && !is_user_or_system
            && matches!(source, "MODEL" | "ASSISTANT" | "model" | "assistant"));

    if is_tool_result {
        meta.planner_tail = Some(PlannerTailState::Reset);

        if detail != DecodeDetail::Full {
            return;
        }

        let paired = header
            .tool_call_id
            .as_deref()
            .or(header.id.as_deref())
            .and_then(|id| {
                let name = state.tool_names_by_id.get(id)?.clone();
                state.pending_fifo_tools.retain(|(pid, _)| pid != id);
                Some((id.to_string(), name))
            })
            .or_else(|| state.pending_fifo_tools.pop_front());

        if let Some((call_id, name)) = paired {
            let output_text = extract_ag_generic_output(record)
                .map(|val| truncate_chars(&val, MAX_SUBAGENT_TOOL_OUTPUT_CHARS));

            out.push(LogRecord::ToolResult(Box::new(LogToolResult {
                call_id,
                name: Some(name),
                status: Some(if header.is_error {
                    ToolCallStatus::Failed
                } else {
                    ToolCallStatus::Completed
                }),
                output_text,
                timestamp_ms,
                ..LogToolResult::default()
            })));
        }
    } else if is_user_or_system {
        if let Some(text) = extract_user_text(record, true) {
            out.push(LogRecord::user_text(text, timestamp_ms));
        }
    } else if is_model_turn {
        if detail == DecodeDetail::Full
            && let Some(thought) = extract_thought(record, false)
        {
            out.push(LogRecord::thought(thought, timestamp_ms));
        }

        let calls = collect_tool_calls(record, false);
        let has_tools = !calls.is_empty();

        for (raw_id, name, raw_args) in calls {
            let normalized_args = raw_args.map(|val| normalize_ag_tool_args(&val));
            let args_ref = normalized_args.as_ref();

            if name == "send_message"
                && let Some(msg) = args_ref
                    .and_then(Value::as_object)
                    .and_then(|obj| extract_str_any(obj, &["Message", "message", "content"]))
            {
                meta.last_send_message = Some(msg);
            }

            if detail == DecodeDetail::Full {
                let call_id = if !raw_id.is_empty() {
                    raw_id
                } else {
                    state.synthetic_tool_seq += 1;
                    format!("ag-sub-tool-{}", state.synthetic_tool_seq)
                };

                state.tool_names_by_id.insert(call_id.clone(), name.clone());
                state
                    .pending_fifo_tools
                    .push_back((call_id.clone(), name.clone()));

                out.push(LogRecord::inferred_tool_call(
                    call_id,
                    name,
                    args_ref,
                    timestamp_ms,
                ));
            }
        }

        if let Some(text) = record
            .as_object()
            .and_then(|obj| extract_str_any(obj, &["content", "text"]))
        {
            out.push(LogRecord::assistant_text(text, timestamp_ms));
        }

        let rec_status = header.status.as_deref().unwrap_or("");

        meta.planner_tail = Some(
            if matches!(rec_status, "RUNNING" | "IN_PROGRESS" | "PENDING") {
                PlannerTailState::Running
            } else if !has_tools && matches!(rec_status, "DONE" | "COMPLETED" | "") {
                PlannerTailState::DoneWithoutTools
            } else {
                PlannerTailState::Reset
            },
        );
    }
}

fn extract_user_text(record: &Value, include_system_message: bool) -> Option<String> {
    let raw = if include_system_message {
        record
            .as_object()
            .and_then(|obj| extract_str_any(obj, &["content", "text"]))
            .unwrap_or_default()
    } else {
        collect_ag_text_fields(record)
    };

    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    if let Some(inner) = extract_xml_tag(trimmed, "USER_REQUEST") {
        let clean = inner.trim();
        if !clean.is_empty() {
            return Some(clean.to_string());
        }
    }

    if include_system_message && let Some(inner) = extract_xml_tag(trimmed, "SYSTEM_MESSAGE") {
        let clean = inner.trim();

        if let Some(idx) = clean.find("content=") {
            let body = clean[idx + "content=".len()..].trim();
            if !body.is_empty() {
                return Some(body.to_string());
            }
        }

        if !clean.is_empty() {
            return Some(clean.to_string());
        }
    }

    Some(trimmed.to_string())
}

fn extract_thought(record: &Value, include_parts: bool) -> Option<String> {
    if let Some(thought) = record
        .as_object()
        .and_then(|obj| extract_str_any(obj, &["thinking", "thought"]))
    {
        return Some(thought);
    }
    if !include_parts {
        return None;
    }

    let out: Vec<String> = record_parts(record)?
        .iter()
        .filter_map(js::parse_value_ref::<AgPartDto>)
        .filter(|part| part.thought)
        .filter_map(|part| {
            let text = part.text?;
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .collect();

    (!out.is_empty()).then(|| out.join("\n\n"))
}

fn collect_tool_calls(record: &Value, include_parts: bool) -> Vec<(String, String, Option<Value>)> {
    let mut calls = Vec::new();

    let mut push_call = |val: &Value| {
        if let Some(dto) = js::parse_value_ref::<AgToolItemDto>(val)
            && let Some(name) = dto.name
        {
            calls.push((
                dto.id.unwrap_or_default(),
                name,
                val.get("args").or_else(|| val.get("arguments")).cloned(),
            ));
        }
    };

    if let Some(arr) = record
        .get("tool_calls")
        .or_else(|| record.get("toolCalls"))
        .and_then(Value::as_array)
    {
        arr.iter().for_each(&mut push_call);
    }

    if include_parts && let Some(parts) = record_parts(record) {
        for fc in parts.iter().filter_map(|p| p.get("functionCall")) {
            push_call(fc);
        }
    }

    calls
}

fn collect_tool_results(record: &Value) -> Vec<(String, String, bool)> {
    let mut results = Vec::new();

    if let Some(arr) = record.get("toolResults").and_then(Value::as_array) {
        for entry in arr {
            let Some(dto) = js::parse_value_ref::<AgToolItemDto>(entry) else {
                continue;
            };

            let call_id = dto.id.or(dto.tool_call_id).unwrap_or_default();

            if !call_id.is_empty() {
                results.push((
                    call_id,
                    entry
                        .get("output")
                        .or_else(|| entry.get("response"))
                        .map(value_to_preview_string)
                        .unwrap_or_default(),
                    dto.is_error,
                ));
            }
        }
    }

    if let Some(parts) = record_parts(record) {
        for part in parts {
            if let Some(fr) = part.get("functionResponse")
                && let Some(call_id) = js::parse_value_ref::<AgToolItemDto>(fr)
                    .and_then(|dto| dto.id)
                    .filter(|s| !s.is_empty())
            {
                results.push((
                    call_id,
                    fr.get("response")
                        .map(value_to_preview_string)
                        .unwrap_or_default(),
                    fr.get("response").and_then(|r| r.get("error")).is_some(),
                ));
            }
        }
    }

    results
}

fn record_parts(record: &Value) -> Option<&Vec<Value>> {
    record
        .get("parts")
        .or_else(|| record.get("content").and_then(|c| c.get("parts")))
        .and_then(Value::as_array)
}

fn value_to_preview_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(map) => extract_str_ref_any(map, &["output", "error"])
            .map(str::to_string)
            .unwrap_or_else(|| value.to_string()),
        other => other.to_string(),
    }
}

fn collect_ag_text_fields(record: &Value) -> String {
    if let Some(obj) = record.as_object()
        && let Some(text) = ["text", "response", "message", "content"]
            .into_iter()
            .find_map(|key| obj.get(key).and_then(Value::as_str))
    {
        return text.to_string();
    }

    let Some(parts) = record_parts(record) else {
        return String::new();
    };

    let out: Vec<String> = parts
        .iter()
        .filter_map(js::parse_value_ref::<AgPartDto>)
        .filter(|part| !part.thought)
        .filter_map(|part| part.text)
        .filter(|text| !text.trim().is_empty())
        .collect();

    out.join("\n\n")
}

fn extract_ag_media_images(record: &Value) -> Vec<InlineImageSource> {
    let Some(media_arr) = record.get("media").and_then(Value::as_array) else {
        return Vec::new();
    };

    media_arr
        .iter()
        .filter_map(js::parse_value_ref::<AgMediaItemDto>)
        .filter_map(|dto| {
            if let Some(base64_data) = dto.data {
                Some(InlineImageSource::Base64 {
                    media_type: dto.mime_type,
                    base64_data,
                })
            } else {
                dto.uri
                    .or(dto.path)
                    .map(|path| InlineImageSource::LocalFile { path })
            }
        })
        .collect()
}

fn normalize_ag_tool_args(args: &Value) -> Value {
    let Some(map) = args.as_object() else {
        return args.clone();
    };

    let out = map
        .iter()
        .map(|(key, val)| {
            let normalized = match val.as_str() {
                Some(raw) if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 => {
                    serde_json::from_str::<String>(raw)
                        .map(Value::String)
                        .unwrap_or_else(|_| val.clone())
                }
                _ => val.clone(),
            };

            (key.clone(), normalized)
        })
        .collect();

    Value::Object(out)
}

fn extract_ag_generic_output(record: &Value) -> Option<String> {
    record
        .as_object()
        .and_then(|obj| extract_str_any(obj, &["content", "output", "text"]))
        .or_else(|| {
            record
                .get("output")
                .filter(|val| !val.is_null())
                .and_then(|val| serde_json::to_string(val).ok())
        })
}
