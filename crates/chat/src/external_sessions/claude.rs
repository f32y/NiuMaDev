use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::{fs, mem};

use nmd_base::id::{ExternalChatId, ToolCallId, TranscriptItemId};
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, NoticeItem, NoticeLevel, NoticeType, ThoughtItem, ToolCallItem,
    ToolCallStatus, TranscriptItem, UserMessageItem,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{
    ExternalChatPreview, ExternalChatPreviewMessage, ExternalChatPreviewRole, ExternalChatSource,
};
use nmd_storage::blob_store::BlobStore;
use serde_json::Value;

use super::images::ExternalImageImporter;
use super::jsonl::{
    FAST_FULL_SCAN_MAX_BYTES, FileWatermark, HEAD_SCAN_MAX_BYTES, TAIL_SCAN_BYTES, contains_bytes,
    for_each_jsonl_line, for_each_jsonl_tail_line, for_each_jsonl_value, parse_jsonl_bytes,
    watermark_from_metadata,
};
use super::paths::{
    ParsedExternalSummary, file_stem_lossy, parse_timestamp_ms, single_line_truncate,
    truncate_chars,
};
use crate::claude::normalize::{
    classify_claude_tool_kind, extract_claude_tool_input_text, extract_claude_tool_locations,
    format_claude_tool_title,
};

const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;
const MAX_PREVIEW_MESSAGE_CHARS: usize = 4_000;
const CLAUDE_HEAD_MODEL_BUDGET_BYTES: u64 = 64 * 1024;

/// Lists Claude Code JSONL transcripts directly under `<root>/projects/<bucket>/*.jsonl`,
/// sorted by modification time descending and capped at `max_files`.
pub fn collect_claude_files(root: &Path, max_files: usize) -> Vec<(PathBuf, FileWatermark)> {
    let projects_dir = root.join("projects");

    let Ok(buckets) = fs::read_dir(&projects_dir) else {
        return Vec::new();
    };

    let mut files = Vec::new();

    for bucket_entry in buckets.flatten() {
        let Ok(file_type) = bucket_entry.file_type() else {
            continue;
        };

        if !file_type.is_dir() {
            continue;
        }

        let bucket_path = bucket_entry.path();

        let Ok(entries) = fs::read_dir(&bucket_path) else {
            continue;
        };

        for entry in entries.flatten() {
            let file_name = entry.file_name();

            if !file_name
                .to_str()
                .is_some_and(|name| name.ends_with(".jsonl"))
            {
                continue;
            }

            if let Ok(meta) = entry.metadata()
                && let Some(watermark) = watermark_from_metadata(&meta)
            {
                files.push((entry.path(), watermark));
            }
        }
    }

    files.sort_by_key(|(_, watermark)| Reverse(watermark.mtime_ms));
    files.truncate(max_files);

    files
}

#[derive(Default)]
struct ClaudeSummaryAcc {
    cwd: Option<String>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    first_user_text: Option<String>,
    preview_snippet: Option<String>,
    model: Option<String>,
    git_branch: Option<String>,
    message_count: u64,
    saw_any_message: bool,
    created_at_ms: Option<u64>,
    updated_at_ms: Option<u64>,
}

fn claude_line_may_match_summary(line: &[u8], need_meta: bool, need_model: bool) -> bool {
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

    // Pure tool_result user records hold large tool outputs and never contribute display text.
    if is_user
        && !need_meta
        && contains_bytes(line, b"\"tool_result\"")
        && !contains_bytes(line, b"\"type\":\"text\"")
        && !contains_bytes(line, b"\"type\": \"text\"")
    {
        return false;
    }

    // Assistant records without text blocks only matter if we still need the model slug.
    if is_assistant && !need_meta && !need_model && !contains_bytes(line, b"\"text\"") {
        return false;
    }

    true
}

fn apply_claude_summary_record(acc: &mut ClaudeSummaryAcc, record: &Value, count_messages: bool) {
    if record.get("isMeta").and_then(Value::as_bool) == Some(true)
        || record.get("isSidechain").and_then(Value::as_bool) == Some(true)
    {
        return;
    }

    if let Some(ts) = record.get("timestamp").and_then(parse_timestamp_ms) {
        acc.created_at_ms = Some(acc.created_at_ms.map_or(ts, |prev| prev.min(ts)));
        acc.updated_at_ms = Some(acc.updated_at_ms.map_or(ts, |prev| prev.max(ts)));
    }

    if acc.cwd.is_none()
        && let Some(raw_cwd) = record.get("cwd").and_then(Value::as_str)
    {
        let trimmed = raw_cwd.trim();

        if !trimmed.is_empty() {
            acc.cwd = Some(trimmed.to_string());
        }
    }

    if acc.git_branch.is_none()
        && let Some(branch) = record.get("gitBranch").and_then(Value::as_str)
    {
        let trimmed = branch.trim();

        if !trimmed.is_empty() {
            acc.git_branch = Some(trimmed.to_string());
        }
    }

    let record_type = record
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match record_type {
        "custom-title" => {
            if let Some(title) = record
                .get("customTitle")
                .or_else(|| record.get("title"))
                .and_then(Value::as_str)
            {
                let clean = single_line_truncate(title, 120);

                if !clean.is_empty() {
                    acc.custom_title = Some(clean);
                }
            }
        }
        "ai-title" => {
            if let Some(title) = record
                .get("aiTitle")
                .or_else(|| record.get("title"))
                .and_then(Value::as_str)
            {
                let clean = single_line_truncate(title, 120);

                if !clean.is_empty() {
                    acc.ai_title = Some(clean);
                }
            }
        }
        "user" => {
            if let Some(content) = record.get("message").and_then(|msg| msg.get("content")) {
                let text = extract_claude_user_text(content);

                if !text.is_empty() {
                    acc.saw_any_message = true;

                    if count_messages {
                        acc.message_count += 1;
                    }

                    if acc.first_user_text.is_none() {
                        acc.first_user_text = Some(single_line_truncate(&text, 120));
                        acc.preview_snippet = Some(single_line_truncate(&text, 180));
                    }
                }
            }
        }
        "assistant" => {
            if let Some(msg) = record.get("message") {
                if let Some(raw_model) = msg.get("model").and_then(Value::as_str) {
                    let trimmed = raw_model.trim();

                    if !trimmed.is_empty() {
                        acc.model = Some(trimmed.to_string());
                    }
                }

                if let Some(content) = msg.get("content") {
                    let text = extract_claude_assistant_text(content);

                    if !text.is_empty() {
                        acc.saw_any_message = true;

                        if count_messages {
                            acc.message_count += 1;
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// Extracts metadata and preview summary from a Claude Code JSONL transcript.
pub fn parse_claude_summary(
    path: &Path,
    watermark: FileWatermark,
) -> Option<ParsedExternalSummary> {
    let external_id = ExternalChatId::from(file_stem_lossy(path));

    if external_id.as_str().is_empty() {
        return None;
    }

    let mut acc = ClaudeSummaryAcc::default();

    if watermark.size_bytes <= FAST_FULL_SCAN_MAX_BYTES {
        let _ = for_each_jsonl_line(path, None, |line, _| {
            let need_meta =
                acc.cwd.is_none() || acc.created_at_ms.is_none() || acc.git_branch.is_none();

            if !claude_line_may_match_summary(line, need_meta, true) {
                return true;
            }

            if let Some(record) = parse_jsonl_bytes(line) {
                apply_claude_summary_record(&mut acc, &record, true);
            }

            true
        });
    } else {
        let _ = for_each_jsonl_line(path, Some(HEAD_SCAN_MAX_BYTES), |line, bytes_read| {
            let need_meta =
                acc.cwd.is_none() || acc.created_at_ms.is_none() || acc.git_branch.is_none();

            if claude_line_may_match_summary(line, need_meta, acc.model.is_none())
                && let Some(record) = parse_jsonl_bytes(line)
            {
                apply_claude_summary_record(&mut acc, &record, false);
            }

            let have_head = acc.cwd.is_some()
                && acc.first_user_text.is_some()
                && acc.created_at_ms.is_some()
                && (acc.model.is_some() || bytes_read >= CLAUDE_HEAD_MODEL_BUDGET_BYTES);

            !have_head
        });

        let _ = for_each_jsonl_tail_line(path, TAIL_SCAN_BYTES, |line| {
            if claude_line_may_match_summary(line, true, true)
                && let Some(record) = parse_jsonl_bytes(line)
            {
                apply_claude_summary_record(&mut acc, &record, false);
            }

            true
        });
    }

    let title = acc
        .custom_title
        .or(acc.ai_title)
        .or(acc.first_user_text)
        .unwrap_or_else(|| "Claude Code Session".to_string());

    let fallback_ts = watermark.mtime_ms;

    Some(ParsedExternalSummary {
        source: ExternalChatSource::Claude,
        provider_type: ProviderType::Claude,
        external_chat_id: external_id,
        file_path: path.to_string_lossy().to_string(),
        watermark,
        cwd: acc.cwd,
        title,
        preview_snippet: acc.preview_snippet,
        model: acc.model,
        git_branch: acc.git_branch,
        message_count: acc.message_count,
        created_at_ms: acc.created_at_ms.unwrap_or(fallback_ts),
        updated_at_ms: acc.updated_at_ms.unwrap_or(fallback_ts),
        skipped: !acc.saw_any_message,
    })
}

/// Reads bounded preview messages from a Claude Code JSONL transcript.
pub fn preview_claude_file(
    path: &Path,
    external_chat_id: &ExternalChatId,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    let mut cwd: Option<String> = None;
    let mut custom_title: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut first_user_title: Option<String> = None;
    let mut messages = Vec::new();
    let mut total_messages: u64 = 0;
    let mut stopped_early = false;

    for_each_jsonl_line(path, None, |line, _| {
        if !claude_line_may_match_summary(line, cwd.is_none(), false) {
            return true;
        }

        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        if record.get("isMeta").and_then(Value::as_bool) == Some(true)
            || record.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            return true;
        }

        if cwd.is_none()
            && let Some(raw_cwd) = record.get("cwd").and_then(Value::as_str)
            && !raw_cwd.trim().is_empty()
        {
            cwd = Some(raw_cwd.trim().to_string());
        }

        let ts = record.get("timestamp").and_then(parse_timestamp_ms);

        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        match record_type {
            "custom-title" => {
                if let Some(title) = record
                    .get("customTitle")
                    .or_else(|| record.get("title"))
                    .and_then(Value::as_str)
                {
                    let clean = single_line_truncate(title, 120);

                    if !clean.is_empty() {
                        custom_title = Some(clean);
                    }
                }
            }
            "ai-title" => {
                if let Some(title) = record
                    .get("aiTitle")
                    .or_else(|| record.get("title"))
                    .and_then(Value::as_str)
                {
                    let clean = single_line_truncate(title, 120);

                    if !clean.is_empty() {
                        ai_title = Some(clean);
                    }
                }
            }
            "user" => {
                if let Some(content) = record.get("message").and_then(|msg| msg.get("content")) {
                    let text = extract_claude_user_text(content);

                    if !text.is_empty() {
                        total_messages += 1;

                        if first_user_title.is_none() {
                            first_user_title = Some(single_line_truncate(&text, 120));
                        }

                        if messages.len() < max_messages {
                            messages.push(ExternalChatPreviewMessage {
                                role: ExternalChatPreviewRole::User,
                                text: truncate_chars(&text, MAX_PREVIEW_MESSAGE_CHARS),
                                timestamp_ms: ts,
                            });
                        } else {
                            stopped_early = true;

                            return false;
                        }
                    }
                }
            }
            "assistant" => {
                if let Some(content) = record.get("message").and_then(|msg| msg.get("content")) {
                    let text = extract_claude_assistant_text(content);

                    if !text.is_empty() {
                        total_messages += 1;

                        if messages.len() < max_messages {
                            messages.push(ExternalChatPreviewMessage {
                                role: ExternalChatPreviewRole::Assistant,
                                text: truncate_chars(&text, MAX_PREVIEW_MESSAGE_CHARS),
                                timestamp_ms: ts,
                            });
                        } else {
                            stopped_early = true;

                            return false;
                        }
                    }
                }
            }
            _ => {}
        }

        true
    })
    .ok()?;

    if stopped_early && custom_title.is_none() && ai_title.is_none() {
        let _ = for_each_jsonl_tail_line(path, TAIL_SCAN_BYTES, |line| {
            if (contains_bytes(line, b"\"custom-title\"") || contains_bytes(line, b"\"ai-title\""))
                && let Some(record) = parse_jsonl_bytes(line)
            {
                let record_type = record
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                if record_type == "custom-title"
                    && let Some(title) = record
                        .get("customTitle")
                        .or_else(|| record.get("title"))
                        .and_then(Value::as_str)
                {
                    let clean = single_line_truncate(title, 120);

                    if !clean.is_empty() {
                        custom_title = Some(clean);
                    }
                } else if record_type == "ai-title"
                    && let Some(title) = record
                        .get("aiTitle")
                        .or_else(|| record.get("title"))
                        .and_then(Value::as_str)
                {
                    let clean = single_line_truncate(title, 120);

                    if !clean.is_empty() {
                        ai_title = Some(clean);
                    }
                }
            }

            true
        });
    }

    let title = custom_title
        .or(ai_title)
        .or(first_user_title)
        .unwrap_or_else(|| "Claude Code Session".to_string());

    Some(ExternalChatPreview {
        source: ExternalChatSource::Claude,
        external_chat_id: external_chat_id.clone(),
        title,
        cwd,
        message_count: if stopped_early { 0 } else { total_messages },
        truncated: stopped_early || total_messages > messages.len() as u64,
        messages,
    })
}

/// Reconstructs transcript items (user/assistant messages, thoughts, tool calls, and images)
/// from a Claude Code JSONL file.
pub fn hydrate_claude_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    let mut items: Vec<TranscriptItem> = Vec::new();
    let mut tool_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut image_importer = ExternalImageImporter::new(blobs);
    let mut current_turn: u32 = 0;
    let mut seq: u64 = 0;

    let mut next_id = |prefix: &str| {
        seq += 1;

        TranscriptItemId::from(format!("imp-claude-{prefix}-{seq}"))
    };

    let _ = for_each_jsonl_value(path, |record| {
        if record.get("isMeta").and_then(Value::as_bool) == Some(true)
            || record.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            return true;
        }

        let created_at_ms = record
            .get("timestamp")
            .and_then(parse_timestamp_ms)
            .unwrap_or(0);

        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        match record_type {
            "user" => {
                let Some(content) = record.get("message").and_then(|msg| msg.get("content")) else {
                    return true;
                };

                if let Some(blocks) = content.as_array() {
                    let mut text_parts = Vec::new();
                    let mut attachments = Vec::new();

                    for block in blocks {
                        let block_type = block
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default();

                        match block_type {
                            "tool_result" => {
                                apply_claude_tool_result(
                                    block,
                                    &mut items,
                                    &tool_index_by_id,
                                    &mut image_importer,
                                );
                            }
                            "text" => {
                                if let Some(raw) = block.get("text").and_then(Value::as_str) {
                                    let cleaned = strip_claude_wrapper_noise(raw);

                                    if !cleaned.is_empty() {
                                        text_parts.push(cleaned);
                                    }
                                }
                            }
                            "image" => {
                                if let Some(blob) =
                                    import_claude_image_block(block, &mut image_importer)
                                {
                                    attachments.push(blob);
                                }
                            }
                            _ => {}
                        }
                    }

                    let joined = text_parts.join("\n\n");

                    if !joined.is_empty() || !attachments.is_empty() {
                        current_turn = current_turn.saturating_add(1);

                        items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
                            id: next_id("user"),
                            turn: current_turn,
                            text: joined,
                            attachments,
                            references: None,
                            created_at_ms,
                        })));
                    }
                } else if let Some(raw) = content.as_str() {
                    let cleaned = strip_claude_wrapper_noise(raw);

                    if !cleaned.is_empty() {
                        current_turn = current_turn.saturating_add(1);

                        items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
                            id: next_id("user"),
                            turn: current_turn,
                            text: cleaned,
                            attachments: Vec::new(),
                            references: None,
                            created_at_ms,
                        })));
                    }
                }
            }
            "assistant" => {
                let Some(content) = record.get("message").and_then(|msg| msg.get("content")) else {
                    return true;
                };

                let turn = current_turn.max(1);

                if let Some(blocks) = content.as_array() {
                    let mut text_parts = Vec::new();
                    let mut images = Vec::new();

                    let flush_text = |items: &mut Vec<TranscriptItem>,
                                      text_parts: &mut Vec<String>,
                                      images: &mut Vec<BlobRef>,
                                      next_id: &mut dyn FnMut(&str) -> TranscriptItemId| {
                        let joined = text_parts.join("\n\n");

                        text_parts.clear();

                        let attached = if images.is_empty() {
                            None
                        } else {
                            Some(mem::take(images))
                        };

                        if !joined.is_empty() || attached.is_some() {
                            items.push(TranscriptItem::AssistantMessage(Box::new(
                                AssistantMessageItem {
                                    id: next_id("asst"),
                                    turn,
                                    text: joined,
                                    images: attached,
                                    async_questions: None,
                                    streaming: false,
                                    created_at_ms,
                                },
                            )));
                        }
                    };

                    for block in blocks {
                        let block_type = block
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default();

                        match block_type {
                            "thinking" => {
                                flush_text(&mut items, &mut text_parts, &mut images, &mut next_id);

                                if let Some(thinking) =
                                    block.get("thinking").and_then(Value::as_str)
                                {
                                    let trimmed = thinking.trim();

                                    if !trimmed.is_empty() {
                                        items.push(TranscriptItem::Thought(Box::new(
                                            ThoughtItem {
                                                id: next_id("thought"),
                                                turn,
                                                text: trimmed.to_string(),
                                                streaming: false,
                                                created_at_ms,
                                            },
                                        )));
                                    }
                                }
                            }
                            "tool_use" => {
                                flush_text(&mut items, &mut text_parts, &mut images, &mut next_id);

                                let call_id = block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string();

                                let name = block
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("tool")
                                    .to_string();

                                let input = block.get("input");
                                let tool_kind = classify_claude_tool_kind(&name);
                                let title = format_claude_tool_title(&name, input);
                                let input_text = extract_claude_tool_input_text(&name, input);
                                let locations = extract_claude_tool_locations(input);

                                let item_idx = items.len();
                                let item_id = next_id("tool");

                                let tool_call_id = if call_id.is_empty() {
                                    ToolCallId::from(item_id.as_str().to_string())
                                } else {
                                    ToolCallId::from(call_id.clone())
                                };

                                items.push(TranscriptItem::ToolCall(Box::new(ToolCallItem {
                                    id: item_id,
                                    turn,
                                    tool_call_id,
                                    name,
                                    title,
                                    tool_type: tool_kind,
                                    status: ToolCallStatus::Completed,
                                    locations,
                                    diffs: None,
                                    images: None,
                                    html_render: None,
                                    input_text,
                                    output_text: None,
                                    exit_code: None,
                                    created_at_ms,
                                })));

                                if !call_id.is_empty() {
                                    tool_index_by_id.insert(call_id, item_idx);
                                }
                            }
                            "text" => {
                                if let Some(raw) = block.get("text").and_then(Value::as_str) {
                                    let trimmed = raw.trim();

                                    if !trimmed.is_empty() {
                                        text_parts.push(trimmed.to_string());
                                    }
                                }
                            }
                            "image" => {
                                if let Some(blob) =
                                    import_claude_image_block(block, &mut image_importer)
                                {
                                    images.push(blob);
                                }
                            }
                            _ => {}
                        }
                    }

                    flush_text(&mut items, &mut text_parts, &mut images, &mut next_id);
                } else if let Some(raw) = content.as_str() {
                    let trimmed = raw.trim();

                    if !trimmed.is_empty() {
                        items.push(TranscriptItem::AssistantMessage(Box::new(
                            AssistantMessageItem {
                                id: next_id("asst"),
                                turn,
                                text: trimmed.to_string(),
                                images: None,
                                async_questions: None,
                                streaming: false,
                                created_at_ms,
                            },
                        )));
                    }
                }
            }
            "system"
                if record.get("subtype").and_then(Value::as_str) == Some("compact_boundary") =>
            {
                let message = record
                    .get("content")
                    .or_else(|| record.get("message"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                    .unwrap_or("Conversation compacted")
                    .to_string();

                items.push(TranscriptItem::Notice(Box::new(NoticeItem {
                    id: next_id("notice"),
                    turn: current_turn.max(1),
                    level: NoticeLevel::Info,
                    notice_type: NoticeType::ContextCompacted,
                    message,
                    created_at_ms,
                })));
            }
            _ => {}
        }

        true
    });

    items
}

fn apply_claude_tool_result(
    block: &Value,
    items: &mut [TranscriptItem],
    tool_index_by_id: &HashMap<String, usize>,
    image_importer: &mut ExternalImageImporter<'_>,
) {
    let Some(call_id) = block.get("tool_use_id").and_then(Value::as_str) else {
        return;
    };

    let Some(&idx) = tool_index_by_id.get(call_id) else {
        return;
    };

    let Some(TranscriptItem::ToolCall(tool)) = items.get_mut(idx) else {
        return;
    };

    let is_error = block
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    tool.status = if is_error {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    };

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
                        if let Some(blob) = import_claude_image_block(part, image_importer) {
                            images.push(blob);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if !text_parts.is_empty() {
        tool.output_text = Some(truncate_chars(
            &text_parts.join("\n"),
            MAX_TOOL_OUTPUT_CHARS,
        ));
    }

    if !images.is_empty() {
        tool.images = Some(images);
    }
}

fn import_claude_image_block(
    block: &Value,
    importer: &mut ExternalImageImporter<'_>,
) -> Option<BlobRef> {
    let source = block.get("source")?;

    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let data = source.get("data").and_then(Value::as_str)?;
            let media_type = source.get("media_type").and_then(Value::as_str);

            importer.import_base64(data, media_type)
        }
        Some("url") => {
            let url = source.get("url").and_then(Value::as_str)?;

            importer.import_local_path_or_uri(url)
        }
        _ => None,
    }
}

fn extract_claude_user_text(content: &Value) -> String {
    if let Some(raw) = content.as_str() {
        return strip_claude_wrapper_noise(raw);
    }

    let Some(blocks) = content.as_array() else {
        return String::new();
    };

    let mut parts = Vec::new();

    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text")
            && let Some(raw) = block.get("text").and_then(Value::as_str)
        {
            let cleaned = strip_claude_wrapper_noise(raw);

            if !cleaned.is_empty() {
                parts.push(cleaned);
            }
        }
    }

    parts.join("\n\n")
}

fn extract_claude_assistant_text(content: &Value) -> String {
    if let Some(raw) = content.as_str() {
        return raw.trim().to_string();
    }

    let Some(blocks) = content.as_array() else {
        return String::new();
    };

    let mut parts = Vec::new();

    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text")
            && let Some(raw) = block.get("text").and_then(Value::as_str)
        {
            let trimmed = raw.trim();

            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
        }
    }

    parts.join("\n\n")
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
        cleaned = strip_xml_tag_block(&cleaned, tag);
    }

    cleaned.trim().to_string()
}

fn strip_xml_tag_block(input: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");

    let mut out = input.to_string();

    while let Some(start) = out.find(&open) {
        if let Some(rel_end) = out[start + open.len()..].find(&close) {
            let end = start + open.len() + rel_end + close.len();

            out.replace_range(start..end, "");
        } else {
            break;
        }
    }

    out
}
