use std::collections::HashMap;
use std::mem;

use nmd_base::format::{collapse_whitespace, truncate_chars_bounded as truncate_chars};
use nmd_base::path::short_display_path;
use nmd_chat_core::diff::{
    MaterializedDiffLineType, format_tool_diff_unified_patch, infer_tool_diff_change_kind,
    materialize_tool_diff,
};
use nmd_chat_core::{
    async_question_replies_to_receipt_entries, extract_focus_label, extract_thought_headline,
    is_internal_progress_tool, normalize_question_receipt_entries,
    parse_user_message_async_question_replies,
};
use nmd_protocol::chat::{
    ArtifactItem, AssistantMessageItem, BackgroundTaskItem, NoticeItem, QuestionAnswerItem,
    QuestionAnswerOutcome, QuestionAnswerRequestType, SubagentItem, ThoughtItem, ToolCallItem,
    ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType, TranscriptItem, TurnStatusItem,
    UserMessageItem,
};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::Serialize;

const MAX_DISPLAY_DIFF_LINES: usize = 800;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiffLineType {
    Context,
    Added,
    Deleted,
    Gap,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiffLine {
    #[serde(rename = "lineType")]
    pub ty: DiffLineType,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FileDiffSummary {
    pub path: String,
    pub change_type: ToolDiffChangeType,
    pub added: u32,
    pub deleted: u32,
    pub truncated: bool,
    pub diff: ToolDiff,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(
    feature = "schemars",
    derive(JsonSchema),
    schemars(extend("x-swift-unknown-with-id" = true))
)]
#[serde(tag = "kind", content = "item", rename_all = "snake_case")]
pub enum WorkStep {
    Thought(Box<ThoughtItem>),
    ToolCall(Box<ToolCallItem>),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WorkGroupRow {
    pub id: String,
    pub turn: u32,
    pub steps: Vec<WorkStep>,
    pub is_streaming: bool,
    pub completed_count: usize,
    pub failed_count: usize,
    pub active_preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TurnDiffRollup {
    pub id: String,
    pub turn: u32,
    pub files: Vec<FileDiffSummary>,
    pub total_added: u32,
    pub total_deleted: u32,
    pub partial: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubagentGroupRow {
    pub id: String,
    pub turn: u32,
    pub items: Vec<SubagentItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskGroupRow {
    pub id: String,
    pub turn: u32,
    pub items: Vec<BackgroundTaskItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[cfg_attr(
    feature = "schemars",
    derive(JsonSchema),
    schemars(extend("x-swift-unknown-with-id" = true))
)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum GroupedRow {
    User { item: Box<UserMessageItem> },
    Assistant { item: Box<AssistantMessageItem> },
    WorkGroup(WorkGroupRow),
    SingleThought { item: Box<ThoughtItem> },
    SingleToolCall { item: Box<ToolCallItem> },
    TurnDiffRollup(TurnDiffRollup),
    QuestionAnswer { item: Box<QuestionAnswerItem> },
    Notice { item: Box<NoticeItem> },
    TurnStatus { item: Box<TurnStatusItem> },
    SubagentGroup(SubagentGroupRow),
    BackgroundTaskGroup(BackgroundTaskGroupRow),
    Artifact { item: Box<ArtifactItem> },
    TurnDivider { id: String, turn: u32 },
}

#[derive(Default)]
struct GrouperState {
    rows: Vec<GroupedRow>,
    work_buf: Vec<WorkStep>,
    work_turn: Option<u32>,
    work_focus: Option<String>,
    subagent_buf: Vec<SubagentItem>,
    subagent_turn: Option<u32>,
    bgtask_buf: Vec<BackgroundTaskItem>,
    bgtask_turn: Option<u32>,
    turn_diffs: Vec<(String, ToolDiff)>,
}

impl GrouperState {
    fn flush_all_groups(&mut self) {
        self.flush_work();
        self.flush_subagents();
        self.flush_bgtasks();
    }

    fn flush_work(&mut self) {
        let focus_label = self.work_focus.take();

        let Some(turn) = self.work_turn.take() else {
            self.work_buf.clear();
            return;
        };
        if self.work_buf.is_empty() {
            return;
        }

        if self.work_buf.len() == 1 {
            match self.work_buf.remove(0) {
                WorkStep::Thought(item) => self.rows.push(GroupedRow::SingleThought { item }),
                WorkStep::ToolCall(item) => self.rows.push(GroupedRow::SingleToolCall { item }),
            }

            return;
        }

        let steps = mem::take(&mut self.work_buf);

        let first_id = match &steps[0] {
            WorkStep::Thought(t) => t.id.as_str(),
            WorkStep::ToolCall(tc) => tc.id.as_str(),
        };

        let mut is_streaming = false;
        let mut completed_count = 0;
        let mut failed_count = 0;
        let mut active_preview = None;

        for step in &steps {
            match step {
                WorkStep::Thought(t) => {
                    if t.streaming {
                        is_streaming = true;
                        active_preview = extract_thought_headline(&t.text)
                            .or_else(|| Some("Thinking…".to_string()));
                    } else {
                        completed_count += 1;
                    }
                }
                WorkStep::ToolCall(tc) => match tc.status {
                    ToolCallStatus::Pending | ToolCallStatus::InProgress => {
                        is_streaming = true;
                        active_preview = Some(tool_preview_label(tc));
                    }
                    ToolCallStatus::Completed => completed_count += 1,
                    ToolCallStatus::Failed | ToolCallStatus::Cancelled => failed_count += 1,
                },
            }
        }

        if is_streaming && let Some(explicit_focus) = focus_label {
            active_preview = Some(explicit_focus);
        }

        self.rows.push(GroupedRow::WorkGroup(WorkGroupRow {
            id: format!("wg-{first_id}"),
            turn,
            steps,
            is_streaming,
            completed_count,
            failed_count,
            active_preview,
        }));
    }

    fn flush_subagents(&mut self) {
        if let Some(turn) = self.subagent_turn.take()
            && !self.subagent_buf.is_empty()
        {
            let items = mem::take(&mut self.subagent_buf);
            let id = format!("subgrp-{}", items[0].id.as_str());

            self.rows.push(GroupedRow::SubagentGroup(SubagentGroupRow {
                id,
                turn,
                items,
            }));
        } else {
            self.subagent_buf.clear();
        }
    }

    fn flush_bgtasks(&mut self) {
        if let Some(turn) = self.bgtask_turn.take()
            && !self.bgtask_buf.is_empty()
        {
            let items = mem::take(&mut self.bgtask_buf);
            let id = format!("bggrp-{}", items[0].id.as_str());

            self.rows
                .push(GroupedRow::BackgroundTaskGroup(BackgroundTaskGroupRow {
                    id,
                    turn,
                    items,
                }));
        } else {
            self.bgtask_buf.clear();
        }
    }

    fn flush_turn_diffs(&mut self, turn: u32) {
        flush_turn_diffs(&mut self.rows, turn, &mut self.turn_diffs);
    }
}

/// Projects flat `TranscriptItem`s into render-ready grouped rows with per-turn diff rollups.
pub fn group_transcript(items: &[TranscriptItem], active_turn: Option<u32>) -> Vec<GroupedRow> {
    let mut state = GrouperState::default();
    let mut current_turn: Option<u32> = None;
    let mut saw_turn_status = false;

    for item in items {
        let item_turn = item.turn();

        if let Some(prev_turn) = current_turn
            && prev_turn != item_turn
        {
            state.flush_all_groups();

            if active_turn != Some(prev_turn) {
                state.flush_turn_diffs(prev_turn);

                if !saw_turn_status {
                    state.rows.push(GroupedRow::TurnDivider {
                        id: format!("turn-divider-{prev_turn}"),
                        turn: prev_turn,
                    });
                }
            } else {
                state.turn_diffs.clear();
            }

            saw_turn_status = false;
        }

        current_turn = Some(item_turn);

        match item {
            TranscriptItem::Thought(thought) => {
                state.flush_subagents();
                state.flush_bgtasks();

                if state.work_turn != Some(thought.turn) {
                    state.flush_work();
                }

                state.work_turn = Some(thought.turn);
                state.work_buf.push(WorkStep::Thought(thought.clone()));
            }
            TranscriptItem::ToolCall(tool) => {
                if is_internal_progress_tool(tool) {
                    if tool.name.eq_ignore_ascii_case("update_focus")
                        && let Some(label) = extract_focus_label(tool)
                    {
                        if state.work_turn != Some(tool.turn) {
                            state.flush_work();
                            state.work_turn = Some(tool.turn);
                        }
                        state.work_focus = Some(label);
                    }

                    continue;
                }

                state.flush_subagents();
                state.flush_bgtasks();

                if let Some(diffs) = &tool.diffs {
                    for diff in diffs {
                        state
                            .turn_diffs
                            .push((normalize_diff_key(&diff.path), diff.clone()));
                    }
                }

                if state.work_turn != Some(tool.turn) {
                    state.flush_work();
                }

                state.work_turn = Some(tool.turn);
                state.work_buf.push(WorkStep::ToolCall(tool.clone()));
            }
            TranscriptItem::Subagent(sub) => {
                state.flush_work();
                state.flush_bgtasks();

                if state.subagent_turn != Some(sub.summary.turn) {
                    state.flush_subagents();
                }

                state.subagent_turn = Some(sub.summary.turn);
                state.subagent_buf.push(sub.as_ref().clone());
            }
            TranscriptItem::BackgroundTask(task) => {
                state.flush_work();
                state.flush_subagents();

                if state.bgtask_turn != Some(task.turn) {
                    state.flush_bgtasks();
                }

                state.bgtask_turn = Some(task.turn);
                state.bgtask_buf.push(task.as_ref().clone());
            }
            TranscriptItem::UserMessage(user) => {
                state.flush_all_groups();

                if let Some(replies) = parse_user_message_async_question_replies(user) {
                    state.rows.push(GroupedRow::QuestionAnswer {
                        item: Box::new(QuestionAnswerItem {
                            id: user.id.clone(),
                            turn: user.turn,
                            request_type: QuestionAnswerRequestType::Form,
                            title: None,
                            entries: async_question_replies_to_receipt_entries(&replies),
                            outcome: QuestionAnswerOutcome::Answered,
                            url: None,
                            display_host: None,
                            elicitation_id: None,
                            completed_at_ms: Some(user.created_at_ms),
                            created_at_ms: user.created_at_ms,
                        }),
                    });
                } else {
                    state.rows.push(GroupedRow::User { item: user.clone() });
                }
            }
            TranscriptItem::AssistantMessage(msg) => {
                state.flush_all_groups();
                state.rows.push(GroupedRow::Assistant { item: msg.clone() });
            }
            TranscriptItem::QuestionAnswer(qa) => {
                state.flush_all_groups();
                let mut normalized = qa.clone();
                normalized.entries = normalize_question_receipt_entries(&normalized.entries);
                state
                    .rows
                    .push(GroupedRow::QuestionAnswer { item: normalized });
            }
            TranscriptItem::Notice(notice) => {
                state.flush_all_groups();
                state.rows.push(GroupedRow::Notice {
                    item: notice.clone(),
                });
            }
            TranscriptItem::Artifact(artifact) => {
                state.flush_all_groups();
                state.rows.push(GroupedRow::Artifact {
                    item: artifact.clone(),
                });
            }
            TranscriptItem::TurnStatus(status) => {
                state.flush_all_groups();

                if active_turn != Some(status.turn) {
                    state.flush_turn_diffs(status.turn);
                }

                saw_turn_status = true;
                state.rows.push(GroupedRow::TurnStatus {
                    item: status.clone(),
                });
            }
        }
    }

    state.flush_all_groups();

    if let Some(last_turn) = current_turn
        && active_turn != Some(last_turn)
    {
        state.flush_turn_diffs(last_turn);
    }

    state.rows
}

fn flush_turn_diffs(rows: &mut Vec<GroupedRow>, turn: u32, diffs: &mut Vec<(String, ToolDiff)>) {
    if diffs.is_empty() {
        return;
    }

    let mut order: Vec<String> = Vec::new();
    let mut merged: HashMap<String, FileDiffSummary> = HashMap::new();

    for (key, diff) in diffs.drain(..) {
        let (added, deleted) = diff_line_counts(&diff);
        let ty = infer_tool_diff_change_kind(&diff);
        let truncated = diff.truncated == Some(true);

        if let Some(existing) = merged.get_mut(&key) {
            existing.added = existing.added.saturating_add(added);
            existing.deleted = existing.deleted.saturating_add(deleted);
            existing.change_type = merge_change_kind(existing.change_type, ty);
            existing.truncated |= truncated;
            existing.diff = diff;
        } else {
            order.push(key.clone());

            merged.insert(
                key,
                FileDiffSummary {
                    path: diff.path.clone(),
                    change_type: ty,
                    added,
                    deleted,
                    truncated,
                    diff,
                },
            );
        }
    }

    let mut files = Vec::with_capacity(order.len());
    let mut total_added = 0u32;
    let mut total_deleted = 0u32;
    let mut partial = false;

    for key in order {
        if let Some(summary) = merged.remove(&key) {
            total_added = total_added.saturating_add(summary.added);
            total_deleted = total_deleted.saturating_add(summary.deleted);
            partial |= summary.truncated;
            files.push(summary);
        }
    }

    if !files.is_empty() {
        rows.push(GroupedRow::TurnDiffRollup(TurnDiffRollup {
            id: format!("diff-rollup-{turn}"),
            turn,
            files,
            total_added,
            total_deleted,
            partial,
        }));
    }
}

fn is_generic_tool_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();

    lower.is_empty()
        || matches!(
            lower.as_str(),
            "tool call"
                | "run_command"
                | "run command"
                | "exec_command"
                | "shell_command"
                | "execute"
                | "bash"
                | "shell"
                | "pwsh"
                | "exec"
                | "read_file"
                | "view_file"
                | "open_file"
                | "cat"
                | "read"
                | "edit_file"
                | "write_file"
                | "replace_file_content"
                | "multi_replace_file_content"
                | "apply_patch"
                | "write_to_file"
                | "edit"
                | "write"
                | "grep_search"
                | "find_by_name"
                | "search_web"
                | "grep"
                | "glob"
                | "search"
                | "read_url_content"
                | "web_fetch"
                | "fetch"
                | "update_focus"
                | "update_steps"
        )
}

fn summarize_input_text(input: &str) -> Option<String> {
    let trimmed = input.trim();

    if trimmed.is_empty() {
        return None;
    }

    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(trimmed) {
        for key in [
            "toolSummary",
            "focus",
            "CommandLine",
            "command",
            "cmd",
            "query",
            "Query",
            "pattern",
            "Pattern",
            "url",
            "Url",
            "Path",
            "path",
            "file_path",
            "TargetFile",
        ] {
            if let Some(val) = map.get(key).and_then(serde_json::Value::as_str) {
                let compact = collapse_whitespace(val);

                if !compact.is_empty() {
                    let display = if matches!(key, "Path" | "path" | "file_path" | "TargetFile") {
                        short_display_path(&compact)
                    } else {
                        compact
                    };

                    return Some(truncate_chars(&display, 96));
                }
            }
        }
    }

    let first_line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let compact = collapse_whitespace(first_line);

    (!compact.is_empty()).then(|| truncate_chars(&compact, 96))
}

fn tool_preview_label(tc: &ToolCallItem) -> String {
    let title = collapse_whitespace(&tc.title);

    if !is_generic_tool_title(&title) {
        return truncate_chars(&title, 100);
    }
    if let Some(diff) = tc.diffs.as_ref().and_then(|d| d.first()) {
        return short_display_path(&diff.path);
    }
    if let Some(loc) = tc.locations.first() {
        return short_display_path(&loc.path);
    }
    if let Some(summary) = tc.input_text.as_deref().and_then(summarize_input_text) {
        return summary;
    }

    match tc.tool_type {
        ToolCallType::Read => "Reading file…".to_string(),
        ToolCallType::Edit => "Editing file…".to_string(),
        ToolCallType::Execute => "Running command…".to_string(),
        ToolCallType::Search => "Searching…".to_string(),
        ToolCallType::Fetch => "Fetching…".to_string(),
        _ => tc.name.replace('_', " "),
    }
}

fn normalize_diff_key(path: &str) -> String {
    path.replace('\\', "/").trim().to_string()
}

fn merge_change_kind(first: ToolDiffChangeType, next: ToolDiffChangeType) -> ToolDiffChangeType {
    match (first, next) {
        (_, ToolDiffChangeType::Deleted) => ToolDiffChangeType::Deleted,
        (ToolDiffChangeType::Added, ToolDiffChangeType::Edited) => ToolDiffChangeType::Added,
        (ToolDiffChangeType::Deleted, ToolDiffChangeType::Added) => ToolDiffChangeType::Edited,
        _ => next,
    }
}

fn diff_line_counts(diff: &ToolDiff) -> (u32, u32) {
    let materialized = materialize_tool_diff(diff, MAX_DISPLAY_DIFF_LINES);
    (
        materialized.added.min(u32::MAX as usize) as u32,
        materialized.deleted.min(u32::MAX as usize) as u32,
    )
}

/// Converts a `ToolDiff` into render-ready unified lines, preferring host precomputed hunks.
pub fn compute_diff_lines(diff: &ToolDiff) -> Vec<DiffLine> {
    materialize_tool_diff(diff, MAX_DISPLAY_DIFF_LINES)
        .lines
        .into_iter()
        .map(|line| DiffLine {
            ty: match line.ty {
                MaterializedDiffLineType::Context => DiffLineType::Context,
                MaterializedDiffLineType::Added => DiffLineType::Added,
                MaterializedDiffLineType::Removed => DiffLineType::Deleted,
                MaterializedDiffLineType::HunkSeparator { .. } => DiffLineType::Gap,
            },
            old_line: line.old_line.map(|n| n.min(u32::MAX as usize) as u32),
            new_line: line.new_line.map(|n| n.min(u32::MAX as usize) as u32),
            text: line.text,
        })
        .collect()
}

/// Formats a `ToolDiff` into standard unified diff text suitable for clipboard export.
pub fn format_unified_patch(diff: &ToolDiff) -> String {
    format_tool_diff_unified_patch(diff, MAX_DISPLAY_DIFF_LINES)
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ToolCallId, TranscriptItemId};

    use super::*;

    #[test]
    fn groups_consecutive_work_items_and_rolls_up_turn_diffs() {
        let items = vec![
            TranscriptItem::Thought(Box::new(ThoughtItem {
                id: TranscriptItemId::from("t-1"),
                turn: 1,
                text: "planning".to_string(),
                streaming: false,
                created_at_ms: 10,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-1"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-1"),
                name: "edit_file".to_string(),
                title: "Edit lib.rs".to_string(),
                tool_type: ToolCallType::Edit,
                status: ToolCallStatus::Completed,
                locations: Vec::new(),
                diffs: Some(vec![ToolDiff {
                    path: "src/lib.rs".to_string(),
                    old_text: Some("fn a() {}\n".to_string()),
                    new_text: "fn a() {}\nfn b() {}\n".to_string(),
                    change_type: Some(ToolDiffChangeType::Edited),
                    truncated: None,
                    precomputed: None,
                }]),
                images: None,
                html_render: None,
                input_text: None,
                output_text: None,
                exit_code: None,
                created_at_ms: 20,
            })),
        ];
        let rows = group_transcript(&items, None);

        assert_eq!(rows.len(), 2);
        assert!(matches!(rows[0], GroupedRow::WorkGroup(_)));

        let GroupedRow::TurnDiffRollup(rollup) = &rows[1] else {
            panic!("expected turn diff rollup");
        };

        assert_eq!(rollup.files.len(), 1);
        assert_eq!(rollup.total_added, 1);
        assert_eq!(rollup.total_deleted, 0);
        let patch = format_unified_patch(&rollup.files[0].diff);
        assert!(patch.contains("--- a/src/lib.rs"));
        assert!(patch.contains("+fn b() {}"));
    }

    #[test]
    fn filters_internal_progress_tools_and_uses_update_focus_as_active_preview() {
        let items = vec![
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-focus"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-focus"),
                name: "update_focus".to_string(),
                title: "Inspecting theme palette".to_string(),
                tool_type: ToolCallType::Other,
                status: ToolCallStatus::Completed,
                locations: Vec::new(),
                diffs: None,
                images: None,
                html_render: None,
                input_text: None,
                output_text: None,
                exit_code: None,
                created_at_ms: 10,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-steps"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-steps"),
                name: "update_steps".to_string(),
                title: "update_steps".to_string(),
                tool_type: ToolCallType::Other,
                status: ToolCallStatus::Completed,
                locations: Vec::new(),
                diffs: None,
                images: None,
                html_render: None,
                input_text: None,
                output_text: None,
                exit_code: None,
                created_at_ms: 15,
            })),
            TranscriptItem::Thought(Box::new(ThoughtItem {
                id: TranscriptItemId::from("t-1"),
                turn: 1,
                text: "Checking colors".to_string(),
                streaming: false,
                created_at_ms: 20,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-cmd"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-cmd"),
                name: "run_command".to_string(),
                title: "run_command".to_string(),
                tool_type: ToolCallType::Execute,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
                diffs: None,
                images: None,
                html_render: None,
                input_text: Some("cargo test -p nmd_remote_core".to_string()),
                output_text: None,
                exit_code: None,
                created_at_ms: 25,
            })),
        ];
        let rows = group_transcript(&items, Some(1));
        assert_eq!(rows.len(), 1);

        let GroupedRow::WorkGroup(wg) = &rows[0] else {
            panic!("expected work group");
        };

        assert_eq!(wg.steps.len(), 2);
        assert!(wg.is_streaming);
        assert_eq!(
            wg.active_preview.as_deref(),
            Some("Inspecting theme palette")
        );
    }
}
