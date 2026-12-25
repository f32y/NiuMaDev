//! Unified Claude Code JSONL record decoder shared by live subagent history loading and
//! external session summary/preview/hydration scans.

use std::collections::HashMap;
use std::mem;

use nmd_agent_core::agent_client::{InlineImageSource, extract_inline_image_from_block};
use nmd_agent_core::jsonl::contains_bytes;
use nmd_agent_core::normalize_common::{
    classify_claude_tool_kind, extract_claude_tool_input_text, extract_claude_tool_locations,
    format_claude_tool_title,
};
use nmd_agent_core::time::parse_timestamp_ms;
use nmd_base::format::collapse_whitespace_truncated;
use nmd_protocol::chat::{NoticeLevel, NoticeType, ToolCallStatus};
use serde_json::Value;

use super::{DecodeDetail, LogChannel, LogMetaPatch, LogRecord, LogToolResult};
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
    if record.get("isMeta").and_then(Value::as_bool) == Some(true)
        || (mode == ClaudeLogMode::MainSession
            && record.get("isSidechain").and_then(Value::as_bool) == Some(true))
    {
        return;
    }

    let timestamp_ms = record.get("timestamp").and_then(parse_timestamp_ms);

    if let Some(ts) = timestamp_ms {
        out.push(LogRecord::Timestamp(ts));
    }

    let mut meta = LogMetaPatch {
        cwd: non_empty_trimmed(record.get("cwd")),
        git_branch: non_empty_trimmed(record.get("gitBranch")),
        ..LogMetaPatch::default()
    };

    match record
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "custom-title" => meta.custom_title = extract_clean_title(record, "customTitle"),
        "ai-title" => meta.ai_title = extract_clean_title(record, "aiTitle"),
        "user" => {
            emit_meta_if_present(&mut meta, out);
            decode_claude_user(record, mode, detail, timestamp_ms, state, out);
        }
        "assistant" => {
            if let Some(inner) = record.get("message").and_then(Value::as_object) {
                if let Some(raw_model) = inner.get("model").and_then(Value::as_str) {
                    meta.model = match mode {
                        ClaudeLogMode::MainSession => {
                            non_empty_trimmed(Some(&Value::String(raw_model.to_string())))
                        }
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
                && record.get("subtype").and_then(Value::as_str) == Some("compact_boundary") =>
        {
            let message =
                non_empty_trimmed(record.get("content").or_else(|| record.get("message")))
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
    match record.get("type").and_then(Value::as_str) {
        Some("custom-title") => (extract_clean_title(record, "customTitle"), None),
        Some("ai-title") => (None, extract_clean_title(record, "aiTitle")),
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
    let obj = usage?.as_object()?;

    if let Some(total) = obj
        .get("total_tokens")
        .or_else(|| obj.get("totalTokens"))
        .and_then(Value::as_u64)
        .filter(|&val| val > 0)
    {
        return Some(total);
    }

    let sum = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens",
    ]
    .into_iter()
    .fold(0u64, |acc, key| {
        acc.saturating_add(obj.get(key).and_then(Value::as_u64).unwrap_or(0))
    });

    (sum > 0).then_some(sum)
}

fn non_empty_trimmed(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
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

fn extract_clean_title(record: &Value, primary_key: &str) -> Option<String> {
    let raw = record
        .get(primary_key)
        .or_else(|| record.get("title"))
        .and_then(Value::as_str)?;
    let clean = collapse_whitespace_truncated(raw, 120);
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
            out.push(LogRecord::UserMessage {
                channel: LogChannel::Primary,
                text: cleaned,
                images: Vec::new(),
                timestamp_ms,
            });
        }

        return;
    }

    let Some(blocks) = content.as_array() else {
        return;
    };

    let tool_use_result = record
        .get("toolUseResult")
        .or_else(|| record.get("tool_use_result"));
    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("tool_result") if detail == DecodeDetail::Full => {
                decode_claude_tool_result(block, tool_use_result, mode, timestamp_ms, state, out);
            }
            Some("text") => {
                if let Some(raw) = block.get("text").and_then(Value::as_str) {
                    let cleaned = clean_text(raw);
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
    block: &Value,
    tool_use_result: Option<&Value>,
    mode: ClaudeLogMode,
    timestamp_ms: Option<u64>,
    state: &mut ClaudeDecodeState,
    out: &mut Vec<LogRecord>,
) {
    let Some(call_id) = block.get("tool_use_id").and_then(Value::as_str) else {
        return;
    };

    let is_error = block
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let status = Some(if is_error {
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
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(raw) = part.get("text").and_then(Value::as_str)
                            && !raw.trim().is_empty()
                        {
                            text_parts.push(raw.to_string());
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
            out.push(LogRecord::AssistantMessage {
                channel: LogChannel::Primary,
                text: trimmed.to_string(),
                images: Vec::new(),
                async_questions: None,
                timestamp_ms,
            });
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
        match block.get("type").and_then(Value::as_str) {
            Some("thinking") if full => {
                if is_main {
                    flush(out, &mut text_parts, &mut images);
                }

                if let Some(thinking) = block.get("thinking").and_then(Value::as_str) {
                    let text = if is_main { thinking.trim() } else { thinking };

                    if !text.is_empty() {
                        out.push(LogRecord::Thought {
                            channel: LogChannel::Primary,
                            text: text.to_string(),
                            timestamp_ms,
                        });
                    }
                }
            }
            Some("tool_use") if full => {
                if is_main {
                    flush(out, &mut text_parts, &mut images);
                }

                let call_id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");

                if !is_main && (call_id.is_empty() || is_claude_subagent_tool_name(name)) {
                    continue;
                }

                let input = block.get("input");

                if !is_main {
                    state
                        .tool_names_by_id
                        .insert(call_id.to_string(), name.to_string());
                }

                out.push(LogRecord::ToolCall {
                    channel: LogChannel::Primary,
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    title: format_claude_tool_title(name, input),
                    tool_type: classify_claude_tool_kind(name),
                    locations: extract_claude_tool_locations(input),
                    input_text: extract_claude_tool_input_text(name, input),
                    timestamp_ms,
                });
            }
            Some("text") => {
                if let Some(raw) = block.get("text").and_then(Value::as_str) {
                    if !is_main {
                        if !raw.is_empty() {
                            out.push(LogRecord::AssistantMessage {
                                channel: LogChannel::Primary,
                                text: raw.to_string(),
                                images: Vec::new(),
                                async_questions: None,
                                timestamp_ms,
                            });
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
