//! Unified Codex rollout JSONL record decoder for summary, preview, and hydration scans.

use nmd_agent_core::agent_client::InlineImageSource;
use nmd_agent_core::jsonl::contains_bytes;
use nmd_agent_core::normalize_common::{
    extract_tool_input_text, extract_tool_locations, format_codex_async_question_fields_text,
    infer_tool_kind_and_title, parse_codex_async_question_fields,
};
use nmd_agent_core::time::parse_timestamp_ms;
use nmd_agent_core::utils::extract_str_any;
use nmd_base::format::collapse_whitespace_truncated;
use nmd_protocol::chat::AsyncQuestionAttachment;
use serde_json::Value;

use super::{DecodeDetail, LogChannel, LogMetaPatch, LogRecord, LogToolResult};

/// Fast byte pre-filter skipping non-summary Codex rollout lines before JSON parsing.
pub fn codex_line_may_match_summary(line: &[u8]) -> bool {
    if contains_bytes(line, b"\"session_meta\"") || contains_bytes(line, b"\"turn_context\"") {
        return true;
    }
    if contains_bytes(line, b"\"response_item\"") && contains_bytes(line, b"\"message\"") {
        return true;
    }
    if contains_bytes(line, b"\"event_msg\"")
        && (contains_bytes(line, b"\"user_message\"") || contains_bytes(line, b"\"agent_message\""))
    {
        return true;
    }

    false
}

/// Decodes a single parsed Codex rollout JSONL record into normalized `LogRecord` entries.
pub fn decode_codex_record(record: &Value, detail: DecodeDetail, out: &mut Vec<LogRecord>) {
    let timestamp_ms = record.get("timestamp").and_then(parse_timestamp_ms);

    if let Some(ts) = timestamp_ms {
        out.push(LogRecord::Timestamp(ts));
    }

    let record_type = record
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match record_type {
        "session_meta" => {
            if let Some(payload) = record.get("payload") {
                let mut meta = LogMetaPatch::default();

                if is_excluded_codex_meta(payload) {
                    meta.excluded = true;
                    out.push(LogRecord::Meta(Box::new(meta)));
                    return;
                }

                meta.external_id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .map(str::to_string);

                meta.cwd = payload
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .map(str::to_string);

                meta.meta_title = payload
                    .get("thread_name")
                    .or_else(|| payload.get("title"))
                    .and_then(Value::as_str)
                    .map(|val| collapse_whitespace_truncated(val, 120))
                    .filter(|val| !val.is_empty());

                meta.git_branch = payload
                    .get("git")
                    .and_then(|git| git.get("branch"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .map(str::to_string);

                out.push(LogRecord::Meta(Box::new(meta)));
            }
        }
        "turn_context" => {
            if let Some(raw_model) = record
                .get("payload")
                .and_then(|p| p.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            {
                out.push(LogRecord::Meta(Box::new(LogMetaPatch {
                    model: Some(raw_model.to_string()),
                    ..LogMetaPatch::default()
                })));
            }
        }
        "response_item" => {
            if let Some(payload) = record.get("payload") {
                decode_codex_response_item(payload, detail, timestamp_ms, out);
            }
        }
        "event_msg" => {
            if let Some(payload) = record.get("payload") {
                decode_codex_event_msg(payload, detail, timestamp_ms, out);
            }
        }
        _ => {}
    }
}

fn decode_codex_response_item(
    payload: &Value,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    out: &mut Vec<LogRecord>,
) {
    let item_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match item_type {
        "message" => {
            let role = payload
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let text = extract_codex_message_text(payload);

            let images = if detail == DecodeDetail::Full {
                extract_codex_content_images(payload)
            } else {
                Vec::new()
            };

            if role == "user" {
                let injected = is_codex_injected_prompt(&text);

                if (!text.is_empty() && !injected) || !images.is_empty() {
                    out.push(LogRecord::UserMessage {
                        channel: LogChannel::Primary,
                        text: if injected { String::new() } else { text },
                        images,
                        timestamp_ms,
                    });
                }
            } else if role == "assistant" && (!text.is_empty() || !images.is_empty()) {
                out.push(LogRecord::AssistantMessage {
                    channel: LogChannel::Primary,
                    text,
                    images,
                    async_questions: None,
                    timestamp_ms,
                });
            }
        }
        "reasoning" if detail == DecodeDetail::Full => {
            let summary = extract_codex_reasoning_text(payload);

            if !summary.is_empty() {
                out.push(LogRecord::Thought {
                    channel: LogChannel::Primary,
                    text: summary,
                    timestamp_ms,
                });
            }
        }
        "function_call" | "custom_tool_call" if detail == DecodeDetail::Full => {
            let call_id = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .unwrap_or_default();

            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();

            let parsed_args = payload
                .get("arguments")
                .or_else(|| payload.get("input"))
                .and_then(|raw| match raw {
                    Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                    other => Some(other.clone()),
                });

            let is_async_question_tool = matches!(
                name.rsplit_once('.')
                    .map_or(name.as_str(), |(_, tail)| tail),
                "request_user_input_async" | "send_user_message_async"
            ) || name.ends_with("__request_user_input_async")
                || name.ends_with("__send_user_message_async");

            if is_async_question_tool
                && let Some(raw_questions) =
                    parsed_args.as_ref().and_then(|args| args.get("questions"))
                && let Some(fields) = parse_codex_async_question_fields(raw_questions)
            {
                let text = format_codex_async_question_fields_text(&fields);

                out.push(LogRecord::AssistantMessage {
                    channel: LogChannel::Primary,
                    text,
                    images: Vec::new(),
                    async_questions: Some(AsyncQuestionAttachment {
                        message_id: call_id.to_string(),
                        questions: fields,
                    }),
                    timestamp_ms,
                });

                return;
            }

            let (tool_type, title) = infer_tool_kind_and_title(&name, parsed_args.as_ref());
            let input_text = extract_tool_input_text(&name, parsed_args.as_ref());
            let locations = extract_tool_locations(parsed_args.as_ref());

            out.push(LogRecord::ToolCall {
                channel: LogChannel::Primary,
                call_id: call_id.to_string(),
                name,
                title,
                tool_type,
                locations,
                input_text,
                timestamp_ms,
            });
        }
        "function_call_output" | "custom_tool_call_output" if detail == DecodeDetail::Full => {
            if let Some(call_id) = payload.get("call_id").and_then(Value::as_str) {
                let raw_output = payload.get("output").map(|val| match val {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                });

                out.push(LogRecord::ToolResult(Box::new(LogToolResult {
                    call_id: call_id.to_string(),
                    output_text: raw_output,
                    timestamp_ms,
                    ..LogToolResult::default()
                })));
            }
        }
        _ => {}
    }
}

fn decode_codex_event_msg(
    payload: &Value,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    out: &mut Vec<LogRecord>,
) {
    match payload.get("type").and_then(Value::as_str) {
        Some("user_message") => {
            let text = payload
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();

            let mut images = Vec::new();

            if detail == DecodeDetail::Full {
                for key in ["images", "local_images"] {
                    if let Some(arr) = payload.get(key).and_then(Value::as_array) {
                        for entry in arr {
                            if let Some(raw) = entry.as_str() {
                                images.push(InlineImageSource::LocalFile {
                                    path: raw.to_string(),
                                });
                            }
                        }
                    }
                }
            }

            let injected = is_codex_injected_prompt(&text);

            if (!text.is_empty() && !injected) || !images.is_empty() {
                out.push(LogRecord::UserMessage {
                    channel: LogChannel::Legacy,
                    text: if injected { String::new() } else { text },
                    images,
                    timestamp_ms,
                });
            }
        }
        Some("agent_message") => {
            let payload_obj = payload.as_object();

            let async_questions = if detail == DecodeDetail::Full
                && payload.get("delivery").and_then(Value::as_str) == Some("async")
                && let Some(raw_questions) = payload.get("questions")
                && let Some(fields) = parse_codex_async_question_fields(raw_questions)
            {
                let message_id = payload_obj
                    .and_then(|obj| extract_str_any(obj, &["id"]))
                    .unwrap_or_default();

                Some(AsyncQuestionAttachment {
                    message_id,
                    questions: fields,
                })
            } else {
                None
            };

            let text = payload_obj
                .and_then(|obj| extract_str_any(obj, &["message"]))
                .or_else(|| {
                    async_questions
                        .as_ref()
                        .map(|aq| format_codex_async_question_fields_text(&aq.questions))
                });

            if let Some(text) = text {
                out.push(LogRecord::AssistantMessage {
                    channel: LogChannel::Legacy,
                    text,
                    images: Vec::new(),
                    async_questions,
                    timestamp_ms,
                });
            }
        }
        _ => {}
    }
}

fn is_excluded_codex_meta(payload: &Value) -> bool {
    if let Some(thread_source) = payload.get("thread_source").and_then(Value::as_str)
        && matches!(
            thread_source,
            "subagent" | "guardian_review" | "memory_consolidation"
        )
    {
        return true;
    }

    if let Some(source) = payload.get("source") {
        if let Some(raw) = source.as_str()
            && matches!(raw, "subagent" | "internal")
        {
            return true;
        }
        if let Some(obj) = source.as_object()
            && (obj.contains_key("subagent") || obj.contains_key("internal"))
        {
            return true;
        }
    }

    false
}

fn is_codex_injected_prompt(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("<permissions instructions>")
        || trimmed.starts_with("<collaboration_mode>")
        || trimmed.starts_with("<app-context>")
        || trimmed.starts_with("# AGENTS.md instructions")
}

fn extract_codex_message_text(payload: &Value) -> String {
    let Some(content) = payload.get("content") else {
        return String::new();
    };
    if let Some(raw) = content.as_str() {
        return raw.trim().to_string();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };

    let mut out = Vec::new();

    for part in parts {
        let part_type = part.get("type").and_then(Value::as_str).unwrap_or_default();

        if matches!(part_type, "input_text" | "output_text" | "text")
            && let Some(text) = part.get("text").and_then(Value::as_str)
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
    }

    out.join("\n\n")
}

fn extract_codex_reasoning_text(payload: &Value) -> String {
    let mut parts = Vec::new();

    if let Some(summary) = payload.get("summary").and_then(Value::as_array) {
        for item in summary {
            if let Some(text) = item
                .get("text")
                .and_then(Value::as_str)
                .or_else(|| item.as_str())
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
    }

    if parts.is_empty()
        && let Some(raw) = payload.get("text").and_then(Value::as_str)
        && !raw.trim().is_empty()
    {
        parts.push(raw.trim().to_string());
    }

    parts.join("\n\n")
}

fn extract_codex_content_images(payload: &Value) -> Vec<InlineImageSource> {
    let mut images = Vec::new();

    if let Some(parts) = payload.get("content").and_then(Value::as_array) {
        for part in parts {
            let part_type = part.get("type").and_then(Value::as_str).unwrap_or_default();

            if matches!(part_type, "input_image" | "image" | "output_image")
                && let Some(url) = part
                    .get("image_url")
                    .or_else(|| part.get("url"))
                    .and_then(Value::as_str)
            {
                images.push(InlineImageSource::LocalFile {
                    path: url.to_string(),
                });
            }
        }
    }

    images
}
