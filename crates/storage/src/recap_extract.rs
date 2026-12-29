//! Pure-Rust metrics extraction from persisted `TranscriptItem` records for Chat Recap indexing.

use std::collections::HashSet;

use nmd_base::format::truncate_chars_plain;
use nmd_chat_core::diff::tool_diff_line_counts;
use nmd_protocol::chat::{ToolDiff, TranscriptItem};

const MAX_TOOL_NAME_CHARS: usize = 96;

/// Compact per-item statistics persisted into `transcript_item_stats`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractedRecapItemStats {
    pub kind: &'static str,
    pub turn: u32,
    pub created_at_ms: u64,
    pub char_count: u64,
    pub attachment_count: u64,
    pub file_ref_count: u64,
    pub tool_name: Option<String>,
    pub tool_type: Option<&'static str>,
    pub tool_status: Option<&'static str>,
    pub diff_added_lines: u64,
    pub diff_deleted_lines: u64,
    pub diff_file_count: u64,
    pub turn_outcome: Option<&'static str>,
    pub turn_duration_ms: u64,
    pub subagent_tool_count: u64,
}

/// Extracts compact recap statistics from a `TranscriptItem`.
///
/// Returns `None` for item variants that do not contribute to Chat Recap metrics
/// (e.g. notices, artifacts, Q&A receipts, and duplicate background task settlement entries).
pub fn extract_recap_item_stats(item: &TranscriptItem) -> Option<ExtractedRecapItemStats> {
    match item {
        TranscriptItem::UserMessage(msg) => Some(ExtractedRecapItemStats {
            kind: "user_message",
            turn: msg.turn,
            created_at_ms: msg.created_at_ms,
            char_count: count_unicode_chars(&msg.text),
            attachment_count: msg.attachments.len() as u64,
            file_ref_count: msg.references.as_ref().map_or(0, |refs| refs.len() as u64),
            ..ExtractedRecapItemStats::default()
        }),
        TranscriptItem::AssistantMessage(msg) => Some(ExtractedRecapItemStats {
            kind: "assistant_message",
            turn: msg.turn,
            created_at_ms: msg.created_at_ms,
            char_count: count_unicode_chars(&msg.text),
            ..ExtractedRecapItemStats::default()
        }),
        TranscriptItem::Thought(thought) => Some(ExtractedRecapItemStats {
            kind: "thought",
            turn: thought.turn,
            created_at_ms: thought.created_at_ms,
            char_count: count_unicode_chars(&thought.text),
            ..ExtractedRecapItemStats::default()
        }),
        TranscriptItem::ToolCall(tool) => {
            let raw_name = if !tool.name.trim().is_empty() {
                tool.name.trim()
            } else {
                tool.title.trim()
            };

            let tool_name =
                (!raw_name.is_empty()).then(|| truncate_chars_plain(raw_name, MAX_TOOL_NAME_CHARS));

            let (diff_added_lines, diff_deleted_lines, diff_file_count) = tool
                .diffs
                .as_deref()
                .map(summarize_tool_diffs)
                .unwrap_or((0, 0, 0));

            Some(ExtractedRecapItemStats {
                kind: "tool_call",
                turn: tool.turn,
                created_at_ms: tool.created_at_ms,
                tool_name,
                tool_type: Some(tool.tool_type.as_str()),
                tool_status: Some(tool.status.as_str()),
                diff_added_lines,
                diff_deleted_lines,
                diff_file_count,
                ..ExtractedRecapItemStats::default()
            })
        }
        TranscriptItem::TurnStatus(status) => Some(ExtractedRecapItemStats {
            kind: "turn_status",
            turn: status.turn,
            created_at_ms: status.created_at_ms,
            turn_outcome: Some(status.status.as_str()),
            turn_duration_ms: status.duration_ms,
            ..ExtractedRecapItemStats::default()
        }),
        TranscriptItem::Subagent(sub) => Some(ExtractedRecapItemStats {
            kind: "subagent",
            turn: sub.summary.turn,
            created_at_ms: sub.created_at_ms,
            subagent_tool_count: u64::from(sub.summary.tool_count.unwrap_or(0)),
            ..ExtractedRecapItemStats::default()
        }),
        TranscriptItem::BackgroundTask(task) => {
            if task.is_settlement_entry() {
                return None;
            }

            Some(ExtractedRecapItemStats {
                kind: "background_task",
                turn: task.turn,
                created_at_ms: task.created_at_ms,
                ..ExtractedRecapItemStats::default()
            })
        }
        TranscriptItem::QuestionAnswer(_)
        | TranscriptItem::Notice(_)
        | TranscriptItem::Artifact(_) => None,
    }
}

/// Decodes a persisted `transcript_items.payload_json` row and extracts its recap statistics.
pub fn extract_recap_item_stats_from_json(payload_json: &str) -> Option<ExtractedRecapItemStats> {
    let item = TranscriptItem::from_json_str(payload_json).ok()?;
    extract_recap_item_stats(&item)
}

fn count_unicode_chars(text: &str) -> u64 {
    text.trim().chars().count() as u64
}

fn summarize_tool_diffs(diffs: &[ToolDiff]) -> (u64, u64, u64) {
    let mut total_added = 0u64;
    let mut total_deleted = 0u64;
    let mut touched_paths: HashSet<&str> = HashSet::new();

    for diff in diffs {
        let path = diff.path.trim();

        if !path.is_empty() {
            touched_paths.insert(path);
        }

        let (added, deleted) = tool_diff_line_counts(diff);
        total_added = total_added.saturating_add(u64::from(added));
        total_deleted = total_deleted.saturating_add(u64::from(deleted));
    }

    let file_count = if !touched_paths.is_empty() {
        touched_paths.len() as u64
    } else {
        diffs.len() as u64
    };

    (total_added, total_deleted, file_count)
}
