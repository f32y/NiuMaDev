//! Unified Codex rollout JSONL record decoder for summary, preview, and full-load scans.

use nmd_agent_core::agent_client::InlineImageSource;
use nmd_agent_core::json_serde as js;
use nmd_agent_core::jsonl::contains_bytes;
use nmd_agent_core::normalize_common::{join_non_empty_streams, parse_header_exit_code_from_text};
use nmd_agent_core::utils::extract_str_any;
use nmd_base::format::collapse_whitespace_truncated;
use nmd_protocol::chat::{AsyncQuestionAttachment, ToolCallStatus};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::codex::normalize::{
    format_codex_async_question_fields_text, parse_codex_async_question_fields,
};
use crate::shared::session_log::{
    DecodeDetail, LogChannel, LogMetaUpdate, LogRecord, LogToolResult,
};

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexRecordDto {
    #[serde(rename = "type", deserialize_with = "js::non_empty_trimmed")]
    record_type: Option<String>,
    #[serde(deserialize_with = "js::lenient_timestamp_ms")]
    timestamp: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexSessionMetaDto {
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    id: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    cwd: Option<String>,
    #[serde(alias = "thread_name", deserialize_with = "js::non_empty_trimmed")]
    title: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    thread_source: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    source: Option<Value>,
}

impl CodexSessionMetaDto {
    fn is_excluded(&self) -> bool {
        matches!(
            self.thread_source.as_deref(),
            Some("subagent" | "guardian_review" | "memory_consolidation")
        ) || self.source.as_ref().is_some_and(|src| {
            src.as_str()
                .is_some_and(|raw| matches!(raw, "subagent" | "internal"))
                || src
                    .as_object()
                    .is_some_and(|obj| obj.contains_key("subagent") || obj.contains_key("internal"))
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexResponseItemDto {
    #[serde(rename = "type", deserialize_with = "js::non_empty_trimmed")]
    item_type: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    role: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    call_id: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    id: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    name: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexPartDto {
    #[serde(rename = "type", deserialize_with = "js::non_empty_trimmed")]
    part_type: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CodexReasoningItemDto {
    Text(String),
    Object {
        #[serde(default, deserialize_with = "js::non_empty_trimmed")]
        text: Option<String>,
    },
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexReasoningDto {
    #[serde(deserialize_with = "js::lossy_vec")]
    summary: Vec<CodexReasoningItemDto>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    text: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexEventMsgDto {
    #[serde(rename = "type", deserialize_with = "js::non_empty_trimmed")]
    event_type: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    id: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    delivery: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    message: Option<String>,
    #[serde(deserialize_with = "js::lossy_vec")]
    images: Vec<String>,
    #[serde(deserialize_with = "js::lossy_vec")]
    local_images: Vec<String>,
}

/// Fast byte pre-filter skipping non-summary Codex rollout lines before JSON parsing.
pub fn codex_line_may_match_summary(line: &[u8]) -> bool {
    contains_bytes(line, b"\"session_meta\"")
        || contains_bytes(line, b"\"turn_context\"")
        || (contains_bytes(line, b"\"response_item\"") && contains_bytes(line, b"\"message\""))
        || (contains_bytes(line, b"\"event_msg\"")
            && (contains_bytes(line, b"\"user_message\"")
                || contains_bytes(line, b"\"agent_message\"")))
}

/// Decodes a single parsed Codex rollout JSONL record into normalized `LogRecord` entries.
pub fn decode_codex_record(record: &Value, detail: DecodeDetail, out: &mut Vec<LogRecord>) {
    let Some(header) = js::parse_value_ref::<CodexRecordDto>(record) else {
        return;
    };

    let timestamp_ms = header.timestamp;

    if let Some(ts) = timestamp_ms {
        out.push(LogRecord::Timestamp(ts));
    }

    let Some(payload) = record.get("payload") else {
        return;
    };

    match header.record_type.as_deref().unwrap_or_default() {
        "session_meta" => {
            let Some(dto) = js::parse_value_ref::<CodexSessionMetaDto>(payload) else {
                return;
            };

            let patch = if dto.is_excluded() {
                LogMetaUpdate {
                    excluded: true,
                    ..LogMetaUpdate::default()
                }
            } else {
                LogMetaUpdate {
                    external_id: dto.id,
                    cwd: dto.cwd,
                    meta_title: dto
                        .title
                        .map(|val| collapse_whitespace_truncated(&val, 120))
                        .filter(|val| !val.is_empty()),
                    git_branch: payload
                        .get("git")
                        .and_then(Value::as_object)
                        .and_then(|git| extract_str_any(git, &["branch"])),
                    ..LogMetaUpdate::default()
                }
            };

            out.push(LogRecord::Meta(Box::new(patch)));
        }
        "turn_context" => {
            if let Some(model) = payload
                .as_object()
                .and_then(|obj| extract_str_any(obj, &["model"]))
            {
                out.push(LogRecord::Meta(Box::new(LogMetaUpdate {
                    model: Some(model),
                    ..LogMetaUpdate::default()
                })));
            }
        }
        "response_item" => decode_codex_response_item(payload, detail, timestamp_ms, out),
        "event_msg" => decode_codex_event_msg(payload, detail, timestamp_ms, out),
        _ => {}
    }
}

fn decode_codex_response_item(
    payload: &Value,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    out: &mut Vec<LogRecord>,
) {
    let Some(dto) = js::parse_value_ref::<CodexResponseItemDto>(payload) else {
        return;
    };

    match dto.item_type.as_deref().unwrap_or_default() {
        "message" => {
            let Some(role) = dto.role.as_deref() else {
                return;
            };

            let (text, images) = extract_codex_message_content(payload, detail);

            if role == "user" {
                push_codex_user_message(LogChannel::Primary, text, images, timestamp_ms, out);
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
                out.push(LogRecord::thought(summary, timestamp_ms));
            }
        }
        "function_call" | "custom_tool_call" if detail == DecodeDetail::Full => {
            let call_id = dto.call_id.or(dto.id).unwrap_or_default();
            let name = dto.name.unwrap_or_else(|| "tool".to_string());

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
                        message_id: call_id,
                        questions: fields,
                    }),
                    timestamp_ms,
                });

                return;
            }

            out.push(LogRecord::inferred_tool_call(
                call_id,
                name,
                parsed_args.as_ref(),
                timestamp_ms,
            ));
        }
        "local_shell_call" if detail == DecodeDetail::Full => {
            let call_id = dto.call_id.or(dto.id).unwrap_or_default();
            let action = payload.get("action").and_then(Value::as_object);

            let command = action.and_then(|obj| match obj.get("command") {
                Some(Value::String(cmd)) if !cmd.trim().is_empty() => Some(cmd.trim().to_string()),
                Some(Value::Array(parts)) => {
                    let joined: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
                    (!joined.is_empty()).then(|| joined.join(" "))
                }
                _ => None,
            });

            let cwd = action
                .and_then(|obj| extract_str_any(obj, &["working_directory", "workdir", "cwd"]));

            let args = match (command, cwd) {
                (Some(cmd), Some(dir)) => Some(json!({ "command": cmd, "cwd": dir })),
                (Some(cmd), None) => Some(json!({ "command": cmd })),
                (None, Some(dir)) => Some(json!({ "cwd": dir })),
                (None, None) => action.cloned().map(Value::Object),
            };

            out.push(LogRecord::inferred_tool_call(
                call_id,
                "shell".to_string(),
                args.as_ref(),
                timestamp_ms,
            ));
        }
        "function_call_output" | "custom_tool_call_output" | "local_shell_call_output"
            if detail == DecodeDetail::Full =>
        {
            if let Some(call_id) = dto.call_id.or(dto.id) {
                let (output_text, exit_code, status) =
                    decode_codex_tool_output_value(payload.get("output"));

                out.push(LogRecord::ToolResult(Box::new(LogToolResult {
                    call_id,
                    status,
                    output_text,
                    exit_code,
                    timestamp_ms,
                    ..LogToolResult::default()
                })));
            }
        }
        _ => {}
    }
}

fn decode_codex_tool_output_object(
    obj: &serde_json::Map<String, Value>,
) -> Option<(Option<String>, Option<i32>)> {
    let exit_code = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("exit_code").or_else(|| meta.get("exitCode")))
        .or_else(|| obj.get("exit_code").or_else(|| obj.get("exitCode")))
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());

    let output = obj
        .get("output")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            join_non_empty_streams(
                obj.get("stdout").and_then(Value::as_str),
                obj.get("stderr").and_then(Value::as_str),
            )
        });

    (output.is_some() || exit_code.is_some()).then_some((output, exit_code))
}

fn decode_codex_tool_output_value(
    raw: Option<&Value>,
) -> (Option<String>, Option<i32>, Option<ToolCallStatus>) {
    let Some(val) = raw else {
        return (None, None, None);
    };

    let (output_text, mut exit_code) = match val {
        Value::String(text) => {
            let trimmed = text.trim();

            if trimmed.starts_with('{')
                && trimmed.ends_with('}')
                && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed)
                && let Some(unwrapped) = decode_codex_tool_output_object(&obj)
            {
                unwrapped
            } else {
                ((!text.is_empty()).then(|| text.clone()), None)
            }
        }
        Value::Object(obj) => {
            decode_codex_tool_output_object(obj).unwrap_or_else(|| (Some(val.to_string()), None))
        }
        Value::Null => (None, None),
        other => (Some(other.to_string()), None),
    };

    if exit_code.is_none()
        && let Some(ref text) = output_text
    {
        exit_code = parse_header_exit_code_from_text(text, true);
    }

    let status = match exit_code {
        Some(code) if code != 0 => Some(ToolCallStatus::Failed),
        Some(_) => Some(ToolCallStatus::Completed),
        None => None,
    };

    (output_text, exit_code, status)
}

fn decode_codex_event_msg(
    payload: &Value,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    out: &mut Vec<LogRecord>,
) {
    let Some(dto) = js::parse_value_ref::<CodexEventMsgDto>(payload) else {
        return;
    };

    match dto.event_type.as_deref().unwrap_or_default() {
        "user_message" => {
            let text = dto.message.unwrap_or_default();

            let images = if detail == DecodeDetail::Full {
                dto.images
                    .into_iter()
                    .chain(dto.local_images)
                    .map(|path| InlineImageSource::LocalFile { path })
                    .collect()
            } else {
                Vec::new()
            };

            push_codex_user_message(LogChannel::Legacy, text, images, timestamp_ms, out);
        }
        "agent_message" => {
            let async_questions = if detail == DecodeDetail::Full
                && dto.delivery.as_deref() == Some("async")
                && let Some(raw_questions) = payload.get("questions")
                && let Some(fields) = parse_codex_async_question_fields(raw_questions)
            {
                Some(AsyncQuestionAttachment {
                    message_id: dto.id.unwrap_or_default(),
                    questions: fields,
                })
            } else {
                None
            };

            let text = dto.message.or_else(|| {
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

fn push_codex_user_message(
    channel: LogChannel,
    text: String,
    images: Vec<InlineImageSource>,
    timestamp_ms: Option<u64>,
    out: &mut Vec<LogRecord>,
) {
    let injected = is_codex_injected_prompt(&text);

    if (!text.is_empty() && !injected) || !images.is_empty() {
        out.push(LogRecord::UserMessage {
            channel,
            text: if injected { String::new() } else { text },
            images,
            timestamp_ms,
        });
    }
}

fn is_codex_injected_prompt(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("<permissions instructions>")
        || trimmed.starts_with("<collaboration_mode>")
        || trimmed.starts_with("<app-context>")
        || trimmed.starts_with("# AGENTS.md instructions")
}

fn extract_codex_message_content(
    payload: &Value,
    detail: DecodeDetail,
) -> (String, Vec<InlineImageSource>) {
    let Some(content) = payload.get("content") else {
        return (String::new(), Vec::new());
    };
    if let Some(raw) = content.as_str() {
        return (raw.trim().to_string(), Vec::new());
    }
    let Some(parts) = content.as_array() else {
        return (String::new(), Vec::new());
    };

    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    for part in parts {
        let Some(dto) = js::parse_value_ref::<CodexPartDto>(part) else {
            continue;
        };

        match dto.part_type.as_deref().unwrap_or_default() {
            "input_text" | "output_text" | "text" => {
                if let Some(text) = dto.text {
                    text_parts.push(text);
                }
            }
            "input_image" | "image" | "output_image" if detail == DecodeDetail::Full => {
                if let Some(url) = part
                    .get("image_url")
                    .or_else(|| part.get("url"))
                    .and_then(Value::as_str)
                {
                    images.push(InlineImageSource::LocalFile {
                        path: url.to_string(),
                    });
                }
            }
            _ => {}
        }
    }

    (text_parts.join("\n\n"), images)
}

fn extract_codex_reasoning_text(payload: &Value) -> String {
    let Some(dto) = js::parse_value_ref::<CodexReasoningDto>(payload) else {
        return String::new();
    };

    let parts: Vec<String> = dto
        .summary
        .into_iter()
        .filter_map(|item| match item {
            CodexReasoningItemDto::Text(raw) => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            CodexReasoningItemDto::Object { text } => text,
        })
        .collect();

    if parts.is_empty() {
        dto.text.unwrap_or_default()
    } else {
        parts.join("\n\n")
    }
}
