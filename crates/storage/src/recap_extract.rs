//! Pure-Rust metrics extraction from persisted `TranscriptItem` records for Chat Recap indexing.

use std::collections::HashSet;

use nmd_base::format::truncate_chars_plain;
use nmd_protocol::chat::{ToolDiff, ToolDiffChangeType, TranscriptItem};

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
    let item: TranscriptItem = serde_json::from_str(payload_json).ok()?;

    extract_recap_item_stats(&item)
}

fn count_unicode_chars(text: &str) -> u64 {
    text.trim().chars().count() as u64
}

fn count_text_lines(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }

    text.lines().count() as u64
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

        let (added, deleted) = if let Some(pre) = &diff.precomputed {
            (u64::from(pre.added), u64::from(pre.deleted))
        } else {
            estimate_diff_line_counts(diff)
        };

        total_added = total_added.saturating_add(added);
        total_deleted = total_deleted.saturating_add(deleted);
    }

    let file_count = if !touched_paths.is_empty() {
        touched_paths.len() as u64
    } else {
        diffs.len() as u64
    };

    (total_added, total_deleted, file_count)
}

fn estimate_diff_line_counts(diff: &ToolDiff) -> (u64, u64) {
    match diff.change_type {
        Some(ToolDiffChangeType::Added) => return (count_text_lines(&diff.new_text), 0),
        Some(ToolDiffChangeType::Deleted) => {
            return (0, count_text_lines(diff.old_text.as_deref().unwrap_or("")));
        }
        _ => {}
    }

    let Some(old_text) = diff.old_text.as_deref() else {
        return (count_text_lines(&diff.new_text), 0);
    };

    if old_text == diff.new_text {
        return (0, 0);
    }

    if diff.new_text.is_empty() {
        return (0, count_text_lines(old_text));
    }

    if old_text.is_empty() {
        return (count_text_lines(&diff.new_text), 0);
    }

    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = diff.new_text.lines().collect();

    let mut prefix = 0usize;

    let min_len = old_lines.len().min(new_lines.len());

    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;

    while suffix < (min_len - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let deleted = old_lines.len().saturating_sub(prefix + suffix) as u64;
    let added = new_lines.len().saturating_sub(prefix + suffix) as u64;

    (added, deleted)
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{BackgroundTaskId, SubagentId, ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{
        AssistantMessageItem, BackgroundTaskItem, BackgroundTaskStatus, BackgroundTaskType,
        FileReference, FileReferenceType, PrecomputedToolDiff, SubagentItem, SubagentStatus,
        SubagentSummary, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType, TurnOutcome,
        TurnStatusItem, UserMessageItem,
    };

    use super::*;

    #[test]
    fn extracts_user_assistant_and_thought_unicode_char_counts() {
        let user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u1"),
            turn: 1,
            text: "  你好 world!  ".to_string(),
            attachments: Vec::new(),
            references: Some(vec![FileReference {
                relative_path: "src/main.rs".to_string(),
                absolute_path: "/repo/src/main.rs".to_string(),
                reference_type: FileReferenceType::File,
            }]),
            created_at_ms: 1_700_000_000_000,
        }));

        let u_stats = extract_recap_item_stats(&user).expect("user stats");

        assert_eq!(u_stats.kind, "user_message");
        assert_eq!(u_stats.char_count, 9);
        assert_eq!(u_stats.file_ref_count, 1);

        let assistant = TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a1"),
            turn: 1,
            text: "回复内容123".to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: 1_700_000_001_000,
        }));

        let a_stats = extract_recap_item_stats(&assistant).expect("assistant stats");

        assert_eq!(a_stats.kind, "assistant_message");
        assert_eq!(a_stats.char_count, 7);

        let thought = TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from("t1"),
            turn: 1,
            text: "思考过程".to_string(),
            streaming: false,
            created_at_ms: 1_700_000_000_500,
        }));

        let t_stats = extract_recap_item_stats(&thought).expect("thought stats");

        assert_eq!(t_stats.kind, "thought");
        assert_eq!(t_stats.char_count, 4);
    }

    #[test]
    fn extracts_tool_call_diffs_precomputed_and_fallback() {
        let item = TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("tc1"),
            turn: 2,
            tool_call_id: ToolCallId::from("call-1"),
            name: "edit_file".to_string(),
            title: "Edit files".to_string(),
            tool_type: ToolCallType::Edit,
            status: ToolCallStatus::Completed,
            locations: Vec::new(),
            diffs: Some(vec![
                ToolDiff {
                    path: "a.rs".to_string(),
                    old_text: None,
                    new_text: String::new(),
                    change_type: Some(ToolDiffChangeType::Edited),
                    truncated: None,
                    precomputed: Some(PrecomputedToolDiff {
                        added: 12,
                        deleted: 4,
                        content_hash: 1,
                        hunks: Vec::new(),
                    }),
                },
                ToolDiff {
                    path: "b.rs".to_string(),
                    old_text: Some("line1\nold2\nline3".to_string()),
                    new_text: "line1\nnew2a\nnew2b\nline3".to_string(),
                    change_type: Some(ToolDiffChangeType::Edited),
                    truncated: None,
                    precomputed: None,
                },
            ]),
            images: None,
            html_render: None,
            input_text: None,
            output_text: None,
            exit_code: None,
            created_at_ms: 1_700_000_002_000,
        }));

        let stats = extract_recap_item_stats(&item).expect("tool stats");

        assert_eq!(stats.tool_name.as_deref(), Some("edit_file"));
        assert_eq!(stats.tool_type, Some("edit"));
        assert_eq!(stats.tool_status, Some("completed"));
        assert_eq!(stats.diff_added_lines, 14);
        assert_eq!(stats.diff_deleted_lines, 5);
        assert_eq!(stats.diff_file_count, 2);
    }

    #[test]
    fn skips_background_task_settlement_duplicates_and_tracks_subagent_and_turn_status() {
        let launch = TranscriptItem::BackgroundTask(Box::new(BackgroundTaskItem {
            id: TranscriptItemId::from("bgtask-1"),
            turn: 1,
            task_id: BackgroundTaskId::from("task-1"),
            group_id: "g1".to_string(),
            task_type: BackgroundTaskType::Command,
            label: "cargo test".to_string(),
            command: None,
            cwd: None,
            status: BackgroundTaskStatus::Running,
            started_at_ms: 1_700_000_000_000,
            settled_at_ms: None,
            duration_ms: None,
            exit_code: None,
            progress: None,
            summary: None,
            error: None,
            output_preview: None,
            output_file: None,
            resource_links: None,
            parent_tool_call_id: None,
            parent_subagent_id: None,
            can_stop: None,
            has_output: None,
            created_at_ms: 1_700_000_000_000,
        }));

        let settled = TranscriptItem::BackgroundTask(Box::new(BackgroundTaskItem {
            id: TranscriptItemId::from("bgtask-done-1"),
            turn: 1,
            task_id: BackgroundTaskId::from("task-1"),
            group_id: "g1".to_string(),
            task_type: BackgroundTaskType::Command,
            label: "cargo test".to_string(),
            command: None,
            cwd: None,
            status: BackgroundTaskStatus::Completed,
            started_at_ms: 1_700_000_000_000,
            settled_at_ms: Some(1_700_000_005_000),
            duration_ms: Some(5_000),
            exit_code: Some(0),
            progress: None,
            summary: None,
            error: None,
            output_preview: None,
            output_file: None,
            resource_links: None,
            parent_tool_call_id: None,
            parent_subagent_id: None,
            can_stop: None,
            has_output: None,
            created_at_ms: 1_700_000_005_000,
        }));

        assert!(extract_recap_item_stats(&launch).is_some());
        assert!(extract_recap_item_stats(&settled).is_none());

        let subagent = TranscriptItem::Subagent(Box::new(SubagentItem {
            id: TranscriptItemId::from("sub-1"),
            summary: SubagentSummary {
                subagent_id: SubagentId::from("sa-1"),
                parent_subagent_id: None,
                turn: 1,
                label: "Research".to_string(),
                agent_type: Some("research".to_string()),
                model: None,
                effort: None,
                status: SubagentStatus::Completed,
                started_at_ms: 1_700_000_000_000,
                settled_at_ms: Some(1_700_000_010_000),
                tokens: None,
                tool_count: Some(7),
                current_operation: None,
                last_message: None,
                error: None,
                is_background: false,
                can_stop: false,
                has_transcript: true,
            },
            created_at_ms: 1_700_000_000_000,
        }));

        let s_stats = extract_recap_item_stats(&subagent).expect("subagent stats");

        assert_eq!(s_stats.kind, "subagent");
        assert_eq!(s_stats.subagent_tool_count, 7);

        let turn_status = TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
            id: TranscriptItemId::from("ts-1"),
            turn: 1,
            status: TurnOutcome::Completed,
            started_at_ms: 1_700_000_000_000,
            ended_at_ms: 1_700_000_012_000,
            duration_ms: 12_000,
            plan: None,
            created_at_ms: 1_700_000_012_000,
        }));

        let ts_stats = extract_recap_item_stats(&turn_status).expect("turn status stats");

        assert_eq!(ts_stats.turn_outcome, Some("completed"));
        assert_eq!(ts_stats.turn_duration_ms, 12_000);
    }
}
