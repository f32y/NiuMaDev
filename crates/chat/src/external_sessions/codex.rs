use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_base::id::{ExternalChatId, ToolCallId, TranscriptItemId};
use nmd_protocol::chat::{
    AssistantMessageItem, AsyncQuestionAttachment, BlobRef, ThoughtItem, ToolCallItem,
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
    ParsedExternalSummary, extract_tool_input_text, extract_tool_locations, file_stem_lossy,
    infer_tool_kind_and_title, parse_timestamp_ms, single_line_truncate, truncate_chars,
};
use crate::codex::normalize::{
    format_codex_async_question_fields_text, parse_codex_async_question_fields,
};
use crate::utils::extract_str_any;

const MAX_SCAN_DEPTH: usize = 4;
const MAX_SESSION_INDEX_LINES: usize = 10_000;
const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;
const MAX_PREVIEW_MESSAGE_CHARS: usize = 4_000;
const CODEX_HEAD_MODEL_BUDGET_BYTES: u64 = 64 * 1024;

/// Loads thread titles indexed in `<codex_home>/session_index.jsonl`.
pub fn load_codex_session_index(root: &Path) -> HashMap<String, String> {
    let index_path = root.join("session_index.jsonl");

    let mut titles = HashMap::new();
    let mut seen = 0usize;

    let _ = for_each_jsonl_value(&index_path, |record| {
        seen += 1;

        if seen > MAX_SESSION_INDEX_LINES {
            return false;
        }

        let id = record
            .get("id")
            .or_else(|| record.get("session_id"))
            .or_else(|| record.get("thread_id"))
            .and_then(Value::as_str);

        let title = record
            .get("thread_name")
            .or_else(|| record.get("title"))
            .and_then(Value::as_str);

        if let (Some(id), Some(title)) = (id, title) {
            let clean = single_line_truncate(title, 120);

            if !id.trim().is_empty() && !clean.is_empty() {
                titles.insert(id.trim().to_string(), clean);
            }
        }

        true
    });

    titles
}

/// Lists Codex `rollout-*.jsonl` files under `<root>/sessions` and `<root>/archived_sessions`,
/// sorted by modification time descending and capped at `max_files`.
pub fn collect_codex_files(root: &Path, max_files: usize) -> Vec<(PathBuf, FileWatermark)> {
    let mut files = Vec::new();

    for sub in ["sessions", "archived_sessions"] {
        let dir = root.join(sub);

        if dir.is_dir() {
            collect_rollout_recursive(&dir, 0, &mut files);
        }
    }

    files.sort_by_key(|(_, watermark)| Reverse(watermark.mtime_ms));
    files.truncate(max_files);

    files
}

fn collect_rollout_recursive(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, FileWatermark)>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        if file_type.is_dir() {
            collect_rollout_recursive(&entry.path(), depth + 1, out);

            continue;
        }

        let file_name = entry.file_name();

        let Some(name) = file_name.to_str() else {
            continue;
        };

        if name.starts_with("rollout-")
            && name.ends_with(".jsonl")
            && let Ok(meta) = entry.metadata()
            && let Some(watermark) = watermark_from_metadata(&meta)
        {
            out.push((entry.path(), watermark));
        }
    }
}

#[derive(Default)]
struct CodexSummaryAcc {
    external_id: Option<String>,
    cwd: Option<String>,
    meta_title: Option<String>,
    first_user_text: Option<String>,
    preview_snippet: Option<String>,
    model: Option<String>,
    git_branch: Option<String>,
    response_item_messages: u64,
    legacy_event_messages: u64,
    saw_any_message: bool,
    created_at_ms: Option<u64>,
    updated_at_ms: Option<u64>,
    excluded_subagent: bool,
}

fn codex_line_may_match_summary(line: &[u8]) -> bool {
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

fn apply_codex_summary_record(
    acc: &mut CodexSummaryAcc,
    record: &Value,
    count_messages: bool,
) -> bool {
    if let Some(ts) = record.get("timestamp").and_then(parse_timestamp_ms) {
        acc.created_at_ms = Some(acc.created_at_ms.map_or(ts, |prev| prev.min(ts)));
        acc.updated_at_ms = Some(acc.updated_at_ms.map_or(ts, |prev| prev.max(ts)));
    }

    let record_type = record
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match record_type {
        "session_meta" => {
            if let Some(payload) = record.get("payload") {
                if is_excluded_codex_meta(payload) {
                    acc.excluded_subagent = true;

                    return false;
                }

                if acc.external_id.is_none()
                    && let Some(id) = payload.get("id").and_then(Value::as_str)
                    && !id.trim().is_empty()
                {
                    acc.external_id = Some(id.trim().to_string());
                }

                if acc.cwd.is_none()
                    && let Some(raw_cwd) = payload.get("cwd").and_then(Value::as_str)
                    && !raw_cwd.trim().is_empty()
                {
                    acc.cwd = Some(raw_cwd.trim().to_string());
                }

                if acc.meta_title.is_none()
                    && let Some(title) = payload
                        .get("thread_name")
                        .or_else(|| payload.get("title"))
                        .and_then(Value::as_str)
                {
                    let clean = single_line_truncate(title, 120);

                    if !clean.is_empty() {
                        acc.meta_title = Some(clean);
                    }
                }

                if acc.git_branch.is_none()
                    && let Some(branch) = payload
                        .get("git")
                        .and_then(|git| git.get("branch"))
                        .and_then(Value::as_str)
                    && !branch.trim().is_empty()
                {
                    acc.git_branch = Some(branch.trim().to_string());
                }
            }
        }
        "turn_context" => {
            if let Some(raw_model) = record
                .get("payload")
                .and_then(|p| p.get("model"))
                .and_then(Value::as_str)
                && !raw_model.trim().is_empty()
            {
                acc.model = Some(raw_model.trim().to_string());
            }
        }
        "response_item" => {
            if let Some(payload) = record.get("payload")
                && payload.get("type").and_then(Value::as_str) == Some("message")
            {
                let role = payload
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                let text = extract_codex_message_text(payload);

                if role == "user" && !is_codex_injected_prompt(&text) && !text.is_empty() {
                    acc.saw_any_message = true;

                    if count_messages {
                        acc.response_item_messages += 1;
                    }

                    if acc.first_user_text.is_none() {
                        acc.first_user_text = Some(single_line_truncate(&text, 120));
                        acc.preview_snippet = Some(single_line_truncate(&text, 180));
                    }
                } else if role == "assistant" && !text.is_empty() {
                    acc.saw_any_message = true;

                    if count_messages {
                        acc.response_item_messages += 1;
                    }
                }
            }
        }
        "event_msg" => {
            if let Some(payload) = record.get("payload") {
                let event_type = payload
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                if event_type == "user_message" {
                    let text = payload
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default();

                    if !text.is_empty() && !is_codex_injected_prompt(text) {
                        acc.saw_any_message = true;

                        if count_messages {
                            acc.legacy_event_messages += 1;
                        }

                        if acc.first_user_text.is_none() {
                            acc.first_user_text = Some(single_line_truncate(text, 120));
                            acc.preview_snippet = Some(single_line_truncate(text, 180));
                        }
                    }
                } else if event_type == "agent_message" {
                    let text = payload
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default();

                    if !text.is_empty() {
                        acc.saw_any_message = true;

                        if count_messages {
                            acc.legacy_event_messages += 1;
                        }
                    }
                }
            }
        }
        _ => {}
    }

    true
}

/// Extracts summary metadata from a Codex `rollout-*.jsonl` session file.
pub fn parse_codex_summary(
    path: &Path,
    watermark: FileWatermark,
    index_titles: &HashMap<String, String>,
) -> Option<ParsedExternalSummary> {
    let mut acc = CodexSummaryAcc::default();

    if watermark.size_bytes <= FAST_FULL_SCAN_MAX_BYTES {
        let _ = for_each_jsonl_line(path, None, |line, _| {
            if !codex_line_may_match_summary(line) {
                return true;
            }

            if let Some(record) = parse_jsonl_bytes(line) {
                return apply_codex_summary_record(&mut acc, &record, true);
            }

            true
        });
    } else {
        let _ = for_each_jsonl_line(path, Some(HEAD_SCAN_MAX_BYTES), |line, bytes_read| {
            if codex_line_may_match_summary(line)
                && let Some(record) = parse_jsonl_bytes(line)
                && !apply_codex_summary_record(&mut acc, &record, false)
            {
                return false;
            }

            let have_head = acc.external_id.is_some()
                && acc.cwd.is_some()
                && acc.first_user_text.is_some()
                && acc.created_at_ms.is_some()
                && (acc.model.is_some() || bytes_read >= CODEX_HEAD_MODEL_BUDGET_BYTES);

            !have_head
        });

        if !acc.excluded_subagent {
            let _ = for_each_jsonl_tail_line(path, TAIL_SCAN_BYTES, |line| {
                if codex_line_may_match_summary(line)
                    && let Some(record) = parse_jsonl_bytes(line)
                {
                    return apply_codex_summary_record(&mut acc, &record, false);
                }

                true
            });
        }
    }

    let resolved_id = acc
        .external_id
        .unwrap_or_else(|| derive_codex_id_from_filename(path));

    if resolved_id.is_empty() {
        return None;
    }

    let message_count = if acc.response_item_messages > 0 {
        acc.response_item_messages
    } else {
        acc.legacy_event_messages
    };

    let title = index_titles
        .get(&resolved_id)
        .cloned()
        .or(acc.meta_title)
        .or(acc.first_user_text)
        .unwrap_or_else(|| "Codex Session".to_string());

    let fallback_ts = watermark.mtime_ms;

    Some(ParsedExternalSummary {
        source: ExternalChatSource::Codex,
        provider_type: ProviderType::Codex,
        external_chat_id: ExternalChatId::from(resolved_id),
        file_path: path.to_string_lossy().to_string(),
        watermark,
        cwd: acc.cwd,
        title,
        preview_snippet: acc.preview_snippet,
        model: acc.model,
        git_branch: acc.git_branch,
        message_count,
        created_at_ms: acc.created_at_ms.unwrap_or(fallback_ts),
        updated_at_ms: acc.updated_at_ms.unwrap_or(fallback_ts),
        skipped: acc.excluded_subagent || !acc.saw_any_message,
    })
}

/// Reads bounded preview messages from a Codex rollout JSONL file.
pub fn preview_codex_file(
    path: &Path,
    external_chat_id: &ExternalChatId,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    let mut cwd: Option<String> = None;
    let mut meta_title: Option<String> = None;
    let mut response_msgs = Vec::new();
    let mut legacy_msgs = Vec::new();
    let mut response_total: u64 = 0;
    let mut legacy_total: u64 = 0;
    let mut stopped_early = false;

    for_each_jsonl_line(path, None, |line, _| {
        if !codex_line_may_match_summary(line) {
            return true;
        }

        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        let ts = record.get("timestamp").and_then(parse_timestamp_ms);

        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        match record_type {
            "session_meta" => {
                if let Some(payload) = record.get("payload") {
                    if cwd.is_none()
                        && let Some(raw_cwd) = payload.get("cwd").and_then(Value::as_str)
                        && !raw_cwd.trim().is_empty()
                    {
                        cwd = Some(raw_cwd.trim().to_string());
                    }

                    if meta_title.is_none()
                        && let Some(title) = payload
                            .get("thread_name")
                            .or_else(|| payload.get("title"))
                            .and_then(Value::as_str)
                    {
                        let clean = single_line_truncate(title, 120);

                        if !clean.is_empty() {
                            meta_title = Some(clean);
                        }
                    }
                }
            }
            "response_item" => {
                if let Some(payload) = record.get("payload")
                    && payload.get("type").and_then(Value::as_str) == Some("message")
                {
                    let role = payload
                        .get("role")
                        .and_then(Value::as_str)
                        .unwrap_or_default();

                    let text = extract_codex_message_text(payload);

                    if role == "user" && !text.is_empty() && !is_codex_injected_prompt(&text) {
                        response_total += 1;

                        if response_msgs.len() < max_messages {
                            response_msgs.push(ExternalChatPreviewMessage {
                                role: ExternalChatPreviewRole::User,
                                text: truncate_chars(&text, MAX_PREVIEW_MESSAGE_CHARS),
                                timestamp_ms: ts,
                            });
                        } else {
                            stopped_early = true;

                            return false;
                        }
                    } else if role == "assistant" && !text.is_empty() {
                        response_total += 1;

                        if response_msgs.len() < max_messages {
                            response_msgs.push(ExternalChatPreviewMessage {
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
            "event_msg" => {
                if let Some(payload) = record.get("payload") {
                    let event_type = payload
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();

                    if event_type == "user_message"
                        && let Some(text) = payload.get("message").and_then(Value::as_str)
                    {
                        let trimmed = text.trim();

                        if !trimmed.is_empty() && !is_codex_injected_prompt(trimmed) {
                            legacy_total += 1;

                            if legacy_msgs.len() < max_messages {
                                legacy_msgs.push(ExternalChatPreviewMessage {
                                    role: ExternalChatPreviewRole::User,
                                    text: truncate_chars(trimmed, MAX_PREVIEW_MESSAGE_CHARS),
                                    timestamp_ms: ts,
                                });
                            } else if response_total == 0 {
                                stopped_early = true;

                                return false;
                            }
                        }
                    } else if event_type == "agent_message"
                        && let Some(text) = payload.get("message").and_then(Value::as_str)
                    {
                        let trimmed = text.trim();

                        if !trimmed.is_empty() {
                            legacy_total += 1;

                            if legacy_msgs.len() < max_messages {
                                legacy_msgs.push(ExternalChatPreviewMessage {
                                    role: ExternalChatPreviewRole::Assistant,
                                    text: truncate_chars(trimmed, MAX_PREVIEW_MESSAGE_CHARS),
                                    timestamp_ms: ts,
                                });
                            } else if response_total == 0 {
                                stopped_early = true;

                                return false;
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        true
    })
    .ok()?;

    let (messages, total) = if response_total > 0 {
        (response_msgs, response_total)
    } else {
        (legacy_msgs, legacy_total)
    };

    let title = meta_title
        .or_else(|| {
            messages
                .iter()
                .find(|msg| msg.role == ExternalChatPreviewRole::User)
                .map(|msg| single_line_truncate(&msg.text, 120))
        })
        .unwrap_or_else(|| "Codex Session".to_string());

    Some(ExternalChatPreview {
        source: ExternalChatSource::Codex,
        external_chat_id: external_chat_id.clone(),
        title,
        cwd,
        message_count: if stopped_early { 0 } else { total },
        truncated: stopped_early || total > messages.len() as u64,
        messages,
    })
}

/// Reconstructs transcript items from a Codex rollout JSONL file.
pub fn hydrate_codex_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    let mut response_items: Vec<TranscriptItem> = Vec::new();
    let mut legacy_items: Vec<TranscriptItem> = Vec::new();
    let mut tool_index_by_call_id: HashMap<String, usize> = HashMap::new();
    let mut image_importer = ExternalImageImporter::new(blobs);
    let mut response_turn: u32 = 0;
    let mut legacy_turn: u32 = 0;
    let mut seq: u64 = 0;

    let mut next_id = |prefix: &str| {
        seq += 1;

        TranscriptItemId::from(format!("imp-codex-{prefix}-{seq}"))
    };

    let _ = for_each_jsonl_value(path, |record| {
        let created_at_ms = record
            .get("timestamp")
            .and_then(parse_timestamp_ms)
            .unwrap_or(0);

        let record_type = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        match record_type {
            "response_item" => {
                let Some(payload) = record.get("payload") else {
                    return true;
                };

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
                        let images = import_codex_content_images(payload, &mut image_importer);

                        if role == "user" {
                            if (!text.is_empty() && !is_codex_injected_prompt(&text))
                                || !images.is_empty()
                            {
                                response_turn = response_turn.saturating_add(1);

                                response_items.push(TranscriptItem::UserMessage(Box::new(
                                    UserMessageItem {
                                        id: next_id("user"),
                                        turn: response_turn,
                                        text: if is_codex_injected_prompt(&text) {
                                            String::new()
                                        } else {
                                            text
                                        },
                                        attachments: images,
                                        references: None,
                                        created_at_ms,
                                    },
                                )));
                            }
                        } else if role == "assistant" && (!text.is_empty() || !images.is_empty()) {
                            let turn = response_turn.max(1);

                            response_items.push(TranscriptItem::AssistantMessage(Box::new(
                                AssistantMessageItem {
                                    id: next_id("asst"),
                                    turn,
                                    text,
                                    images: (!images.is_empty()).then_some(images),
                                    async_questions: None,
                                    streaming: false,
                                    created_at_ms,
                                },
                            )));
                        }
                    }
                    "reasoning" => {
                        let summary = extract_codex_reasoning_text(payload);

                        if !summary.is_empty() {
                            let turn = response_turn.max(1);

                            response_items.push(TranscriptItem::Thought(Box::new(ThoughtItem {
                                id: next_id("thought"),
                                turn,
                                text: summary,
                                streaming: false,
                                created_at_ms,
                            })));
                        }
                    }
                    "function_call" | "custom_tool_call" => {
                        let turn = response_turn.max(1);

                        let call_id = payload
                            .get("call_id")
                            .or_else(|| payload.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();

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
                        ) || name
                            .ends_with("__request_user_input_async")
                            || name.ends_with("__send_user_message_async");

                        if is_async_question_tool
                            && let Some(raw_questions) =
                                parsed_args.as_ref().and_then(|args| args.get("questions"))
                            && let Some(fields) = parse_codex_async_question_fields(raw_questions)
                        {
                            let item_id = next_id("asst");

                            let message_id = if call_id.is_empty() {
                                item_id.as_str().to_string()
                            } else {
                                call_id
                            };

                            let text = format_codex_async_question_fields_text(&fields);

                            response_items.push(TranscriptItem::AssistantMessage(Box::new(
                                AssistantMessageItem {
                                    id: item_id,
                                    turn,
                                    text,
                                    images: None,
                                    async_questions: Some(AsyncQuestionAttachment {
                                        message_id,
                                        questions: fields,
                                    }),
                                    streaming: false,
                                    created_at_ms,
                                },
                            )));

                            return true;
                        }

                        let (tool_kind, title) =
                            infer_tool_kind_and_title(&name, parsed_args.as_ref());

                        let input_text = extract_tool_input_text(&name, parsed_args.as_ref());
                        let locations = extract_tool_locations(parsed_args.as_ref());
                        let item_idx = response_items.len();
                        let item_id = next_id("tool");

                        let tool_call_id = if call_id.is_empty() {
                            ToolCallId::from(item_id.as_str().to_string())
                        } else {
                            ToolCallId::from(call_id.clone())
                        };

                        response_items.push(TranscriptItem::ToolCall(Box::new(ToolCallItem {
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
                            tool_index_by_call_id.insert(call_id, item_idx);
                        }
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        if let Some(call_id) = payload.get("call_id").and_then(Value::as_str)
                            && let Some(&idx) = tool_index_by_call_id.get(call_id)
                            && let Some(TranscriptItem::ToolCall(tool)) =
                                response_items.get_mut(idx)
                        {
                            let raw_output = payload
                                .get("output")
                                .map(|val| match val {
                                    Value::String(text) => text.clone(),
                                    other => other.to_string(),
                                })
                                .unwrap_or_default();

                            if !raw_output.trim().is_empty() {
                                tool.output_text =
                                    Some(truncate_chars(&raw_output, MAX_TOOL_OUTPUT_CHARS));
                            }
                        }
                    }
                    _ => {}
                }
            }
            "event_msg" => {
                let Some(payload) = record.get("payload") else {
                    return true;
                };

                match payload.get("type").and_then(Value::as_str) {
                    Some("user_message") => {
                        let text = payload
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or_default()
                            .to_string();

                        let mut images = Vec::new();

                        for key in ["images", "local_images"] {
                            if let Some(arr) = payload.get(key).and_then(Value::as_array) {
                                for entry in arr {
                                    if let Some(raw) = entry.as_str()
                                        && let Some(blob) =
                                            image_importer.import_local_path_or_uri(raw)
                                    {
                                        images.push(blob);
                                    }
                                }
                            }
                        }

                        if (!text.is_empty() && !is_codex_injected_prompt(&text))
                            || !images.is_empty()
                        {
                            legacy_turn = legacy_turn.saturating_add(1);

                            legacy_items.push(TranscriptItem::UserMessage(Box::new(
                                UserMessageItem {
                                    id: next_id("legacy-user"),
                                    turn: legacy_turn,
                                    text: if is_codex_injected_prompt(&text) {
                                        String::new()
                                    } else {
                                        text
                                    },
                                    attachments: images,
                                    references: None,
                                    created_at_ms,
                                },
                            )));
                        }
                    }
                    Some("agent_message") => {
                        let payload_obj = payload.as_object();

                        let async_questions = if payload.get("delivery").and_then(Value::as_str)
                            == Some("async")
                            && let Some(raw_questions) = payload.get("questions")
                            && let Some(fields) = parse_codex_async_question_fields(raw_questions)
                        {
                            let message_id = payload_obj
                                .and_then(|obj| extract_str_any(obj, &["id"]))
                                .unwrap_or_else(|| next_id("legacy-async").as_str().to_string());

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
                                async_questions.as_ref().map(|aq| {
                                    format_codex_async_question_fields_text(&aq.questions)
                                })
                            });

                        if let Some(text) = text {
                            legacy_items.push(TranscriptItem::AssistantMessage(Box::new(
                                AssistantMessageItem {
                                    id: next_id("legacy-asst"),
                                    turn: legacy_turn.max(1),
                                    text,
                                    images: None,
                                    async_questions,
                                    streaming: false,
                                    created_at_ms,
                                },
                            )));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }

        true
    });

    if !response_items.is_empty() {
        response_items
    } else {
        legacy_items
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

fn import_codex_content_images(
    payload: &Value,
    importer: &mut ExternalImageImporter<'_>,
) -> Vec<BlobRef> {
    let mut blobs = Vec::new();

    if let Some(parts) = payload.get("content").and_then(Value::as_array) {
        for part in parts {
            let part_type = part.get("type").and_then(Value::as_str).unwrap_or_default();

            if matches!(part_type, "input_image" | "image" | "output_image")
                && let Some(url) = part
                    .get("image_url")
                    .or_else(|| part.get("url"))
                    .and_then(Value::as_str)
                && let Some(blob) = importer.import_local_path_or_uri(url)
            {
                blobs.push(blob);
            }
        }
    }

    blobs
}

fn derive_codex_id_from_filename(path: &Path) -> String {
    let stem = file_stem_lossy(path);

    if let Some(stripped) = stem.strip_prefix("rollout-") {
        // Filenames look like rollout-2026-01-02T03-04-05-<uuid>; keep the UUID suffix when present.
        if stripped.len() > 36 {
            let candidate = &stripped[stripped.len() - 36..];

            if candidate.chars().filter(|&ch| ch == '-').count() == 4 {
                return candidate.to_string();
            }
        }

        return stripped.to_string();
    }

    stem
}
