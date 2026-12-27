//! Unified Claude Code JSONL record decoder shared by live subagent history loading and
//! external session summary/preview/hydration scans.

use std::collections::HashMap;
use std::mem;

use nmd_agent_core::agent_client::{InlineImageSource, extract_inline_image_from_block};
use nmd_agent_core::json_serde as js;
use nmd_agent_core::jsonl::contains_bytes;
use nmd_agent_core::normalize_common::{
    classify_claude_tool_kind, extract_claude_tool_input_text, extract_claude_tool_locations,
    format_claude_tool_title,
};
use nmd_agent_core::utils::{extract_str_any, extract_str_ref_any};
use nmd_base::format::collapse_whitespace_truncated;
use nmd_protocol::chat::{NoticeLevel, NoticeType, ToolCallStatus};
use serde::Deserialize;
use serde_json::Value;

use super::{
    DecodeDetail, LogChannel, LogMetaPatch, LogRecord, LogToolResult, TokenUsageDto,
    build_session_log_tool_meta,
};
use crate::claude::normalize::{extract_claude_tool_output, is_claude_subagent_tool_name};

/// Selects between main external session transcripts and sidechain subagent transcripts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaudeLogMode {
    MainSession,
    Subagent,
}

/// Cross-line tool name tracking state for Claude JSONL decoding.
#[derive(Default)]
pub struct ClaudeDecodeState {
    tool_names_by_id: HashMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ClaudeRecordDto {
    #[serde(deserialize_with = "js::lenient_bool")]
    is_meta: bool,
    #[serde(deserialize_with = "js::lenient_bool")]
    is_sidechain: bool,
    #[serde(deserialize_with = "js::lenient_timestamp_ms")]
    timestamp: Option<u64>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    cwd: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    git_branch: Option<String>,
    #[serde(rename = "type", deserialize_with = "js::non_empty_trimmed")]
    record_type: Option<String>,
    #[serde(deserialize_with = "js::non_empty_trimmed")]
    subtype: Option<String>,
    #[serde(
        alias = "customTitle",
        alias = "aiTitle",
        deserialize_with = "js::non_empty_trimmed"
    )]
    title: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ClaudeBlockDto {
    #[serde(rename = "type", deserialize_with = "js::non_empty_trimmed")]
    block_type: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    text: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    thinking: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    id: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    name: Option<String>,
    #[serde(deserialize_with = "js::default_on_error")]
    tool_use_id: Option<String>,
    #[serde(deserialize_with = "js::lenient_bool")]
    is_error: bool,
}

/// Fast byte pre-filter skipping non-summary Claude JSONL lines before JSON parsing.
pub fn claude_line_may_match_summary(line: &[u8], need_meta: bool, need_model: bool) -> bool {
    if contains_bytes(line, b"\"isMeta\":true")
        || contains_bytes(line, b"\"isSidechain\":true")
        || contains_bytes(line, b"\"isMeta\": true")
        || contains_bytes(line, b"\"isSidechain\": true")
    {
        return false;
    }
    if contains_bytes(line, b"\"custom-title\"") || contains_bytes(line, b"\"ai-title\"") {
        return true;
    }
    if contains_bytes(line, b"\"type\":\"progress\"")
        || contains_bytes(line, b"\"type\":\"file-history-snapshot\"")
        || contains_bytes(line, b"\"type\":\"system\"")
        || contains_bytes(line, b"\"type\":\"queue-operation\"")
    {
        return need_meta
            && (contains_bytes(line, b"\"cwd\"") || contains_bytes(line, b"\"timestamp\""));
    }

    let is_user = contains_bytes(line, b"\"user\"");
    let is_assistant = contains_bytes(line, b"\"assistant\"");

    if !is_user && !is_assistant {
        return need_meta
            && (contains_bytes(line, b"\"cwd\"") || contains_bytes(line, b"\"timestamp\""));
    }
    if is_user
        && !need_meta
        && contains_bytes(line, b"\"tool_result\"")
        && !contains_bytes(line, b"\"type\":\"text\"")
        && !contains_bytes(line, b"\"type\": \"text\"")
    {
        return false;
    }
    if is_assistant && !need_meta && !need_model && !contains_bytes(line, b"\"text\"") {
        return false;
    }

    true
}

/// Decodes a single parsed Claude Code JSONL record into normalized `LogRecord` entries.
pub fn decode_claude_record(
    record: &Value,
    mode: ClaudeLogMode,
    detail: DecodeDetail,
    state: &mut ClaudeDecodeState,
    out: &mut Vec<LogRecord>,
) {
    let Some(header) = js::parse_value_ref::<ClaudeRecordDto>(record) else {
        return;
    };
    if header.is_meta || (mode == ClaudeLogMode::MainSession && header.is_sidechain) {
        return;
    }

    let timestamp_ms = header.timestamp;

    if let Some(ts) = timestamp_ms {
        out.push(LogRecord::Timestamp(ts));
    }

    let mut meta = LogMetaPatch {
        cwd: header.cwd,
        git_branch: header.git_branch,
        ..LogMetaPatch::default()
    };

    match header.record_type.as_deref().unwrap_or_default() {
        "custom-title" => meta.custom_title = clean_title(header.title),
        "ai-title" => meta.ai_title = clean_title(header.title),
        "user" => {
            emit_meta_if_present(&mut meta, out);
            decode_claude_user(record, mode, detail, timestamp_ms, state, out);
        }
        "assistant" => {
            if let Some(inner) = record.get("message").and_then(Value::as_object) {
                if let Some(raw_model) = extract_str_ref_any(inner, &["model"]) {
                    meta.model = match mode {
                        ClaudeLogMode::MainSession => Some(raw_model.to_string()),
                        ClaudeLogMode::Subagent => normalize_claude_model_name(raw_model),
                    };
                }

                if mode == ClaudeLogMode::Subagent {
                    meta.tokens = extract_usage_total_tokens(inner.get("usage"));
                }
            }

            emit_meta_if_present(&mut meta, out);
            decode_claude_assistant(record, mode, detail, timestamp_ms, state, out);
        }
        "system"
            if detail == DecodeDetail::Full
                && mode == ClaudeLogMode::MainSession
                && header.subtype.as_deref() == Some("compact_boundary") =>
        {
            let message = record
                .as_object()
                .and_then(|obj| extract_str_any(obj, &["content", "message"]))
                .unwrap_or_else(|| "Conversation compacted".to_string());

            out.push(LogRecord::Notice {
                level: NoticeLevel::Info,
                notice_type: NoticeType::ContextCompacted,
                message,
                timestamp_ms,
            });
        }
        _ => {}
    }

    emit_meta_if_present(&mut meta, out);
}

/// Extracts a custom or AI title record from a tail scan line.
pub fn extract_claude_title_from_record(record: &Value) -> (Option<String>, Option<String>) {
    let Some(dto) = js::parse_value_ref::<ClaudeRecordDto>(record) else {
        return (None, None);
    };

    match dto.record_type.as_deref() {
        Some("custom-title") => (clean_title(dto.title), None),
        Some("ai-title") => (None, clean_title(dto.title)),
        _ => (None, None),
    }
}

/// Normalizes a Claude model slug, filtering placeholder `"inherit"` and `"<synthetic>"` values.
pub fn normalize_claude_model_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("inherit")
        && !trimmed.eq_ignore_ascii_case("<synthetic>"))
    .then(|| trimmed.to_string())
}

/// Sums total tokens from a Claude message `usage` object.
pub fn extract_usage_total_tokens(usage: Option<&Value>) -> Option<u64> {
    js::parse_value_ref::<TokenUsageDto>(usage?)?.resolve(true)
}

fn emit_meta_if_present(meta: &mut LogMetaPatch, out: &mut Vec<LogRecord>) {
    if meta.cwd.is_some()
        || meta.git_branch.is_some()
        || meta.model.is_some()
        || meta.tokens.is_some()
        || meta.custom_title.is_some()
        || meta.ai_title.is_some()
    {
        out.push(LogRecord::Meta(Box::new(mem::take(meta))));
    }
}

fn clean_title(raw: Option<String>) -> Option<String> {
    let clean = collapse_whitespace_truncated(&raw?, 120);
    (!clean.is_empty()).then_some(clean)
}

fn decode_claude_user(
    record: &Value,
    mode: ClaudeLogMode,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    state: &mut ClaudeDecodeState,
    out: &mut Vec<LogRecord>,
) {
    let Some(content) = record.get("message").and_then(|msg| msg.get("content")) else {
        return;
    };

    let clean_text = |raw: &str| match mode {
        ClaudeLogMode::MainSession => strip_claude_wrapper_noise(raw),
        ClaudeLogMode::Subagent => raw.trim().to_string(),
    };

    if let Some(raw) = content.as_str() {
        let cleaned = clean_text(raw);

        if !cleaned.is_empty() {
            out.push(LogRecord::user_text(cleaned, timestamp_ms));
        }

        return;
    }

    let Some(blocks) = content.as_array() else {
        return;
    };

    let tool_use_result = (detail == DecodeDetail::Full && mode == ClaudeLogMode::Subagent)
        .then(|| {
            record
                .get("toolUseResult")
                .or_else(|| record.get("tool_use_result"))
        })
        .flatten();

    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    for block in blocks {
        let Some(dto) = js::parse_value_ref::<ClaudeBlockDto>(block) else {
            continue;
        };

        match dto.block_type.as_deref() {
            Some("tool_result") if detail == DecodeDetail::Full => {
                decode_claude_tool_result(
                    &dto,
                    block,
                    tool_use_result,
                    mode,
                    timestamp_ms,
                    state,
                    out,
                );
            }
            Some("text") => {
                if let Some(raw) = dto.text {
                    let cleaned = clean_text(&raw);
                    if !cleaned.is_empty() {
                        text_parts.push(cleaned);
                    }
                }
            }
            Some("image") if detail == DecodeDetail::Full => {
                if let Some(img) = extract_claude_log_image(block, mode) {
                    images.push(img);
                }
            }
            _ => {}
        }
    }

    let joined = text_parts.join(if mode == ClaudeLogMode::MainSession {
        "\n\n"
    } else {
        "\n"
    });

    if !joined.is_empty() || !images.is_empty() {
        out.push(LogRecord::UserMessage {
            channel: LogChannel::Primary,
            text: joined,
            images,
            timestamp_ms,
        });
    }
}

fn decode_claude_tool_result(
    dto: &ClaudeBlockDto,
    block: &Value,
    tool_use_result: Option<&Value>,
    mode: ClaudeLogMode,
    timestamp_ms: Option<u64>,
    state: &mut ClaudeDecodeState,
    out: &mut Vec<LogRecord>,
) {
    let Some(call_id) = dto.tool_use_id.as_deref() else {
        return;
    };

    let status = Some(if dto.is_error {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    });

    if mode == ClaudeLogMode::Subagent {
        let tool_name = state
            .tool_names_by_id
            .remove(call_id)
            .unwrap_or_else(|| "tool".to_string());

        if is_claude_subagent_tool_name(&tool_name) {
            return;
        }

        let extracted =
            extract_claude_tool_output(&tool_name, block.get("content"), tool_use_result);

        out.push(LogRecord::ToolResult(Box::new(LogToolResult {
            call_id: call_id.to_string(),
            name: Some(tool_name),
            status,
            output_text: extracted.output_text,
            diffs: extracted.diffs,
            images: extracted.images,
            exit_code: extracted.exit_code,
            timestamp_ms,
        })));

        return;
    }

    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    if let Some(content) = block.get("content") {
        if let Some(raw) = content.as_str() {
            if !raw.trim().is_empty() {
                text_parts.push(raw.to_string());
            }
        } else if let Some(parts) = content.as_array() {
            for part in parts {
                let Some(part_dto) = js::parse_value_ref::<ClaudeBlockDto>(part) else {
                    continue;
                };

                match part_dto.block_type.as_deref() {
                    Some("text") => {
                        if let Some(raw) = part_dto.text
                            && !raw.trim().is_empty()
                        {
                            text_parts.push(raw);
                        }
                    }
                    Some("image") => {
                        if let Some(img) = extract_claude_log_image(part, mode) {
                            images.push(img);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    out.push(LogRecord::ToolResult(Box::new(LogToolResult {
        call_id: call_id.to_string(),
        status,
        output_text: (!text_parts.is_empty()).then(|| text_parts.join("\n")),
        images,
        timestamp_ms,
        ..LogToolResult::default()
    })));
}

fn decode_claude_assistant(
    record: &Value,
    mode: ClaudeLogMode,
    detail: DecodeDetail,
    timestamp_ms: Option<u64>,
    state: &mut ClaudeDecodeState,
    out: &mut Vec<LogRecord>,
) {
    let Some(content) = record.get("message").and_then(|msg| msg.get("content")) else {
        return;
    };

    if let Some(raw) = content.as_str() {
        let trimmed = raw.trim();

        if !trimmed.is_empty() {
            out.push(LogRecord::assistant_text(trimmed.to_string(), timestamp_ms));
        }

        return;
    }

    let Some(blocks) = content.as_array() else {
        return;
    };

    let full = detail == DecodeDetail::Full;
    let is_main = mode == ClaudeLogMode::MainSession;
    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    let flush = |out: &mut Vec<LogRecord>,
                 text_parts: &mut Vec<String>,
                 images: &mut Vec<InlineImageSource>| {
        let joined = text_parts.join("\n\n");
        text_parts.clear();
        let imgs = mem::take(images);

        if !joined.is_empty() || !imgs.is_empty() {
            out.push(LogRecord::AssistantMessage {
                channel: LogChannel::Primary,
                text: joined,
                images: imgs,
                async_questions: None,
                timestamp_ms,
            });
        }
    };

    for block in blocks {
        let Some(dto) = js::parse_value_ref::<ClaudeBlockDto>(block) else {
            continue;
        };

        match dto.block_type.as_deref() {
            Some("thinking") if full => {
                if is_main {
                    flush(out, &mut text_parts, &mut images);
                }

                if let Some(text) = dto
                    .thinking
                    .map(|t| if is_main { t.trim().to_string() } else { t })
                    .filter(|t| !t.is_empty())
                {
                    out.push(LogRecord::thought(text, timestamp_ms));
                }
            }
            Some("tool_use") if full => {
                if is_main {
                    flush(out, &mut text_parts, &mut images);
                }

                let call_id = dto.id.unwrap_or_default();
                let name = dto.name.unwrap_or_else(|| "tool".to_string());

                if !is_main && (call_id.is_empty() || is_claude_subagent_tool_name(&name)) {
                    continue;
                }

                let input = block.get("input");

                if !is_main {
                    state.tool_names_by_id.insert(call_id.clone(), name.clone());
                }

                let title = format_claude_tool_title(&name, input);
                let tool_type = classify_claude_tool_kind(&name);
                let locations = extract_claude_tool_locations(input);
                let input_text = extract_claude_tool_input_text(&name, input);

                let normalized = build_session_log_tool_meta(
                    &name,
                    &title,
                    tool_type,
                    &locations,
                    input,
                    input_text.as_deref(),
                );

                out.push(LogRecord::ToolCall {
                    channel: LogChannel::Primary,
                    call_id,
                    title,
                    tool_type,
                    locations,
                    input_text,
                    normalized,
                    name,
                    timestamp_ms,
                });
            }
            Some("text") => {
                if let Some(raw) = dto.text {
                    if !is_main {
                        if !raw.is_empty() {
                            out.push(LogRecord::assistant_text(raw, timestamp_ms));
                        }
                    } else if !raw.trim().is_empty() {
                        text_parts.push(raw.trim().to_string());
                    }
                }
            }
            Some("image") if full => {
                if let Some(img) = extract_claude_log_image(block, mode) {
                    if is_main {
                        images.push(img);
                    } else {
                        out.push(LogRecord::AssistantMessage {
                            channel: LogChannel::Primary,
                            text: String::new(),
                            images: vec![img],
                            async_questions: None,
                            timestamp_ms,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    if is_main {
        flush(out, &mut text_parts, &mut images);
    }
}

fn extract_claude_log_image(block: &Value, mode: ClaudeLogMode) -> Option<InlineImageSource> {
    extract_inline_image_from_block(Some(block)).or_else(|| {
        (mode == ClaudeLogMode::MainSession)
            .then(|| block.get("source"))
            .flatten()
            .filter(|src| src.get("type").and_then(Value::as_str) == Some("url"))
            .and_then(|src| src.get("url").and_then(Value::as_str))
            .map(|url| InlineImageSource::LocalFile {
                path: url.to_string(),
            })
    })
}

fn strip_claude_wrapper_noise(raw: &str) -> String {
    let mut cleaned = raw.to_string();

    for tag in [
        "local-command-caveat",
        "local-command-stdout",
        "local-command-stderr",
        "command-name",
        "command-message",
        "command-args",
        "system-reminder",
    ] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");

        while let Some(start) = cleaned.find(&open) {
            if let Some(rel_end) = cleaned[start + open.len()..].find(&close) {
                cleaned.replace_range(start..start + open.len() + rel_end + close.len(), "");
            } else {
                break;
            }
        }
    }

    cleaned.trim().to_string()
}
