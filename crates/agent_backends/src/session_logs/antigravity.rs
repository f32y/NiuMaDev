//! Unified Antigravity JSONL record decoder shared by live subagent history/enrichment
//! (`acp/subagent_loader`) and external session summary/preview/hydration scans (`chat`).

use std::collections::{HashMap, VecDeque};

use nmd_agent_core::agent_client::InlineImageSource;
use nmd_agent_core::jsonl::contains_bytes;
use nmd_agent_core::normalize_common::{
    extract_tool_input_text, extract_tool_locations, extract_xml_tag, infer_tool_kind_and_title,
    truncate_chars,
};
use nmd_agent_core::time::parse_timestamp_ms;
use nmd_agent_core::utils::extract_str_any;
use nmd_protocol::chat::ToolCallStatus;
use serde_json::{Map, Value};

use super::{DecodeDetail, LogChannel, LogMetaPatch, LogRecord, LogToolResult, PlannerTailState};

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
    record
        .get("timestamp")
        .or_else(|| record.get("createdAt"))
        .or_else(|| record.get("created_at"))
        .and_then(parse_timestamp_ms)
}

/// Extracts a model slug from an Antigravity record, optionally filtering `"inherit"`.
pub fn extract_ag_model(record: &Value, ignore_inherit: bool) -> Option<String> {
    let trimmed = record
        .get("model")
        .or_else(|| record.get("metadata").and_then(|m| m.get("model")))
        .and_then(Value::as_str)?
        .trim();

    (!trimmed.is_empty() && !(ignore_inherit && trimmed.eq_ignore_ascii_case("inherit")))
        .then(|| trimmed.to_string())
}

/// Extracts total token usage reported on an Antigravity transcript record.
pub fn extract_ag_tokens(record: &Value) -> Option<u64> {
    if let Some(usage) = record.get("usage").and_then(Value::as_object) {
        if let Some(total) = usage
            .get("total_tokens")
            .or_else(|| usage.get("totalTokens"))
            .and_then(Value::as_u64)
            .filter(|&val| val > 0)
        {
            return Some(total);
        }

        let sum = first_u64(usage, &["input_tokens", "prompt_tokens"])
            .saturating_add(first_u64(usage, &["output_tokens", "completion_tokens"]));

        if sum > 0 {
            return Some(sum);
        }
    }

    if let Some(obj) = record.as_object() {
        let top_sum = first_u64(obj, &["input_tokens", "inputTokens"])
            .saturating_add(first_u64(obj, &["cache_read_tokens", "cacheReadTokens"]))
            .saturating_add(first_u64(obj, &["output_tokens", "outputTokens"]));
        if top_sum > 0 {
            return Some(top_sum);
        }
    }

    record
        .get("token_count")
        .or_else(|| record.get("tokenCount"))
        .and_then(Value::as_u64)
        .filter(|&val| val > 0)
}

/// Decodes a single Antigravity transcript JSONL record into normalized `LogRecord` entries.
pub fn decode_antigravity_record(
    record: &Value,
    mode: AgLogMode,
    detail: DecodeDetail,
    state: &mut AgDecodeState,
    out: &mut Vec<LogRecord>,
) {
    let timestamp_ms = extract_ag_timestamp_ms(record);

    if let Some(ts) = timestamp_ms {
        out.push(LogRecord::Timestamp(ts));
    }

    let is_subagent = mode == AgLogMode::Subagent;

    let mut meta = LogMetaPatch {
        model: extract_ag_model(record, is_subagent),
        tokens: is_subagent.then(|| extract_ag_tokens(record)).flatten(),
        ..LogMetaPatch::default()
    };

    let record_type = record
        .get("type")
        .or_else(|| record.get("stepType"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    let role = record
        .get("source")
        .or_else(|| record.get("role"))
        .or_else(|| record.get("author"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    if is_subagent {
        decode_subagent_body(
            record,
            record_type,
            role,
            detail,
            timestamp_ms,
            state,
            &mut meta,
            out,
        );
    } else {
        decode_main_body(record, record_type, role, detail, timestamp_ms, out);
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
    step_type: &str,
    role: &str,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    out: &mut Vec<LogRecord>,
) {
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
            out.push(LogRecord::Thought {
                channel: LogChannel::Primary,
                text: thought,
                timestamp_ms,
            });
        }

        for (id, name, args) in collect_tool_calls(record, true) {
            let (tool_type, title) = infer_tool_kind_and_title(&name, args.as_ref());

            out.push(LogRecord::ToolCall {
                channel: LogChannel::Primary,
                call_id: id,
                title,
                tool_type,
                locations: extract_tool_locations(args.as_ref()),
                input_text: extract_tool_input_text(&name, args.as_ref()),
                name,
                timestamp_ms,
            });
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
            out.push(LogRecord::AssistantMessage {
                channel: LogChannel::Primary,
                text: trimmed.to_string(),
                images: Vec::new(),
                async_questions: None,
                timestamp_ms,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_subagent_body(
    record: &Value,
    record_type: &str,
    source: &str,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    state: &mut AgDecodeState,
    meta: &mut LogMetaPatch,
    out: &mut Vec<LogRecord>,
) {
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

        let explicit_id = record
            .get("tool_call_id")
            .or_else(|| record.get("toolCallId"))
            .or_else(|| record.get("id"))
            .and_then(Value::as_str)
            .filter(|id| state.tool_names_by_id.contains_key(*id))
            .map(str::to_string);

        let paired = if let Some(id) = explicit_id {
            let name = state
                .tool_names_by_id
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "tool".to_string());

            state.pending_fifo_tools.retain(|(pid, _)| pid != &id);

            Some((id, name))
        } else {
            state.pending_fifo_tools.pop_front()
        };

        if let Some((call_id, name)) = paired {
            let output_text = extract_ag_generic_output(record)
                .map(|val| truncate_chars(&val, MAX_SUBAGENT_TOOL_OUTPUT_CHARS));

            let is_error = record
                .get("is_error")
                .or_else(|| record.get("isError"))
                .and_then(Value::as_bool)
                .unwrap_or(false);

            out.push(LogRecord::ToolResult(Box::new(LogToolResult {
                call_id,
                name: Some(name),
                status: Some(if is_error {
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
            out.push(LogRecord::UserMessage {
                channel: LogChannel::Primary,
                text,
                images: Vec::new(),
                timestamp_ms,
            });
        }
    } else if is_model_turn {
        if detail == DecodeDetail::Full
            && let Some(thought) = extract_thought(record, false)
        {
            out.push(LogRecord::Thought {
                channel: LogChannel::Primary,
                text: thought,
                timestamp_ms,
            });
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

                let (tool_type, title) = infer_tool_kind_and_title(&name, args_ref);
                state.tool_names_by_id.insert(call_id.clone(), name.clone());
                state
                    .pending_fifo_tools
                    .push_back((call_id.clone(), name.clone()));

                out.push(LogRecord::ToolCall {
                    channel: LogChannel::Primary,
                    call_id,
                    title,
                    tool_type,
                    locations: extract_tool_locations(args_ref),
                    input_text: extract_tool_input_text(&name, args_ref),
                    name,
                    timestamp_ms,
                });
            }
        }

        if let Some(text) = record
            .get("content")
            .or_else(|| record.get("text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            out.push(LogRecord::AssistantMessage {
                channel: LogChannel::Primary,
                text: text.to_string(),
                images: Vec::new(),
                async_questions: None,
                timestamp_ms,
            });
        }

        let rec_status = record.get("status").and_then(Value::as_str).unwrap_or("");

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

fn first_u64(obj: &Map<String, Value>, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_u64))
        .unwrap_or(0)
}

fn extract_user_text(record: &Value, include_system_message: bool) -> Option<String> {
    let raw = if include_system_message {
        record
            .get("content")
            .or_else(|| record.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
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
        .get("thinking")
        .or_else(|| record.get("thought"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return Some(thought.to_string());
    }

    if !include_parts {
        return None;
    }

    let parts = record_parts(record)?;

    let out: Vec<String> = parts
        .iter()
        .filter(|part| part.get("thought").and_then(Value::as_bool) == Some(true))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .collect();

    (!out.is_empty()).then(|| out.join("\n\n"))
}

fn collect_tool_calls(record: &Value, include_parts: bool) -> Vec<(String, String, Option<Value>)> {
    let mut calls = Vec::new();

    if let Some(arr) = record
        .get("tool_calls")
        .or_else(|| record.get("toolCalls"))
        .and_then(Value::as_array)
    {
        for call in arr {
            if let Some(name) = call.get("name").and_then(Value::as_str) {
                calls.push((
                    call.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name.to_string(),
                    call.get("args").or_else(|| call.get("arguments")).cloned(),
                ));
            }
        }
    }

    if include_parts && let Some(parts) = record_parts(record) {
        for part in parts {
            if let Some(fc) = part.get("functionCall")
                && let Some(name) = fc.get("name").and_then(Value::as_str)
            {
                calls.push((
                    fc.get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name.to_string(),
                    fc.get("args").cloned(),
                ));
            }
        }
    }

    calls
}

fn collect_tool_results(record: &Value) -> Vec<(String, String, bool)> {
    let mut results = Vec::new();

    if let Some(arr) = record.get("toolResults").and_then(Value::as_array) {
        for entry in arr {
            let call_id = entry
                .get("id")
                .or_else(|| entry.get("toolCallId"))
                .and_then(Value::as_str)
                .unwrap_or_default();

            if !call_id.is_empty() {
                results.push((
                    call_id.to_string(),
                    entry
                        .get("output")
                        .or_else(|| entry.get("response"))
                        .map(value_to_preview_string)
                        .unwrap_or_default(),
                    entry
                        .get("isError")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                ));
            }
        }
    }

    if let Some(parts) = record_parts(record) {
        for part in parts {
            if let Some(fr) = part.get("functionResponse")
                && let Some(call_id) = fr
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                results.push((
                    call_id.to_string(),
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
        Value::Object(map) => map
            .get("output")
            .or_else(|| map.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| value.to_string()),
        other => other.to_string(),
    }
}

fn collect_ag_text_fields(record: &Value) -> String {
    if let Some(text) = record
        .get("text")
        .or_else(|| record.get("response"))
        .or_else(|| record.get("message"))
        .or_else(|| record.get("content"))
        .and_then(Value::as_str)
    {
        return text.to_string();
    }

    let Some(parts) = record_parts(record) else {
        return String::new();
    };

    let out: Vec<&str> = parts
        .iter()
        .filter(|part| part.get("thought").and_then(Value::as_bool) != Some(true))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .filter(|text| !text.trim().is_empty())
        .collect();

    out.join("\n\n")
}

fn extract_ag_media_images(record: &Value) -> Vec<InlineImageSource> {
    let mut images = Vec::new();

    if let Some(media_arr) = record.get("media").and_then(Value::as_array) {
        for entry in media_arr {
            if let Some(data) = entry.get("data").and_then(Value::as_str) {
                let mime = entry
                    .get("mimeType")
                    .or_else(|| entry.get("mediaType"))
                    .and_then(Value::as_str)
                    .map(str::to_string);

                images.push(InlineImageSource::Base64 {
                    media_type: mime,
                    base64_data: data.to_string(),
                });
            } else if let Some(uri) = entry
                .get("uri")
                .or_else(|| entry.get("path"))
                .and_then(Value::as_str)
            {
                images.push(InlineImageSource::LocalFile {
                    path: uri.to_string(),
                });
            }
        }
    }

    images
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
        .get("content")
        .or_else(|| record.get("output"))
        .or_else(|| record.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
        .or_else(|| {
            record
                .get("output")
                .filter(|val| !val.is_null())
                .and_then(|val| serde_json::to_string(val).ok())
        })
}
