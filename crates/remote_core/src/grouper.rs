use std::collections::HashSet;
use std::mem;
use std::sync::Arc;

use nmd_base::id::{SubagentId, TranscriptItemId};
use nmd_chat_core::diff::{
    MaterializedDiffLineType, format_tool_diff_unified_patch, materialize_tool_diff,
};
use nmd_chat_core::{
    TurnDiffAccumulator, WorkGroupStepMeta, async_question_replies_to_receipt_entries,
    build_turn_diff_file_entry, extract_focus_label, extract_thought_headline,
    is_empty_settled_assistant_message, is_internal_progress_tool, is_invisible_work_item,
    is_suppressed_legacy_subagent_tool, normalize_focus_label_text,
    normalize_question_receipt_entries, parse_user_message_async_question_replies,
    summarize_work_group, tool_preview_label,
};
use nmd_protocol::chat::{
    ArtifactItem, AssistantMessageItem, BackgroundTaskItem, NoticeItem, QuestionAnswerItem,
    QuestionAnswerOutcome, QuestionAnswerRequestType, SubagentItem, ThoughtItem, ToolCallItem,
    ToolCallStatus, ToolDiff, ToolDiffChangeType, TranscriptItem, TurnStatusItem, UserMessageItem,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<TranscriptItemId>,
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
    ToolCall(Arc<ToolCallItem>),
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_summary: Option<String>,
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
    SingleToolCall { item: Arc<ToolCallItem> },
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
    subagent_parent: Option<Option<SubagentId>>,
    bgtask_buf: Vec<BackgroundTaskItem>,
    bgtask_turn: Option<u32>,
    turn_diffs: TurnDiffAccumulator<ToolDiff, TranscriptItemId>,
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
        let mut step_metas = Vec::with_capacity(steps.len());

        for step in &steps {
            match step {
                WorkStep::Thought(t) => {
                    step_metas.push(WorkGroupStepMeta::thought(t.streaming));

                    if t.streaming {
                        is_streaming = true;
                        active_preview = extract_thought_headline(&t.text)
                            .or_else(|| Some("Thinking…".to_string()));
                    } else {
                        completed_count += 1;
                    }
                }
                WorkStep::ToolCall(tc) => {
                    step_metas.push(WorkGroupStepMeta::from_tool_call(tc));

                    match tc.status {
                        ToolCallStatus::Pending | ToolCallStatus::InProgress => {
                            is_streaming = true;
                            active_preview = Some(tool_preview_label(tc));
                        }
                        ToolCallStatus::Completed => completed_count += 1,
                        ToolCallStatus::Failed | ToolCallStatus::Cancelled => failed_count += 1,
                    }
                }
            }
        }

        if is_streaming && let Some(focus) = focus_label {
            active_preview = Some(focus);
        }

        let summary = summarize_work_group(&step_metas, is_streaming);
        let semantic_summary = (!summary.is_empty()).then_some(summary);

        self.rows.push(GroupedRow::WorkGroup(WorkGroupRow {
            id: format!("wg-{first_id}"),
            turn,
            steps,
            is_streaming,
            completed_count,
            failed_count,
            active_preview,
            semantic_summary,
        }));
    }

    fn flush_subagents(&mut self) {
        self.subagent_parent = None;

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
    group_transcript_with_focus(items, active_turn, None)
}

/// Projects flat `TranscriptItem`s into render-ready grouped rows, applying live `turn_focus`
/// onto the active turn's streaming work group when present.
pub fn group_transcript_with_focus(
    items: &[TranscriptItem],
    active_turn: Option<u32>,
    turn_focus: Option<&str>,
) -> Vec<GroupedRow> {
    let mut state = GrouperState::default();
    let mut current_turn: Option<u32> = None;
    let mut saw_turn_status = false;
    let live_turn_focus = turn_focus.and_then(normalize_focus_label_text);

    let turns_with_subagents: HashSet<u32> = items
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Subagent(sub) => Some(sub.summary.turn),
            _ => None,
        })
        .collect();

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
                if is_invisible_work_item(item, false) {
                    continue;
                }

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
                    if let Some(label) = extract_focus_label(tool) {
                        if state.work_turn != Some(tool.turn) {
                            state.flush_work();
                            state.work_turn = Some(tool.turn);
                        }
                        state.work_focus = Some(label);
                    }

                    continue;
                }

                if is_suppressed_legacy_subagent_tool(
                    tool,
                    turns_with_subagents.contains(&tool.turn),
                ) {
                    continue;
                }

                state.flush_subagents();
                state.flush_bgtasks();

                if let Some(diffs) = &tool.diffs {
                    for diff in diffs {
                        state
                            .turn_diffs
                            .record_with_meta(diff.clone(), tool.id.clone());
                    }
                }

                if state.work_turn != Some(tool.turn) {
                    state.flush_work();
                }

                state.work_turn = Some(tool.turn);
                state.work_buf.push(WorkStep::ToolCall(Arc::clone(tool)));
            }
            TranscriptItem::Subagent(sub) => {
                state.flush_work();
                state.flush_bgtasks();

                let same_group = state.subagent_turn == Some(sub.summary.turn)
                    && state.subagent_parent.as_ref() == Some(&sub.summary.parent_subagent_id);

                if !same_group {
                    state.flush_subagents();
                }

                state.subagent_turn = Some(sub.summary.turn);
                state.subagent_parent = Some(sub.summary.parent_subagent_id.clone());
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
                if is_empty_settled_assistant_message(msg) {
                    continue;
                }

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

    if let Some(focus) = live_turn_focus
        && let Some(GroupedRow::WorkGroup(wg)) = state.rows.last_mut()
        && wg.is_streaming
        && active_turn.is_none_or(|turn| turn == wg.turn)
    {
        wg.active_preview = Some(focus);
    }

    if let Some(last_turn) = current_turn
        && active_turn != Some(last_turn)
    {
        state.flush_turn_diffs(last_turn);
    }

    state.rows
}

fn flush_turn_diffs(
    rows: &mut Vec<GroupedRow>,
    turn: u32,
    diffs: &mut TurnDiffAccumulator<ToolDiff, TranscriptItemId>,
) {
    if diffs.is_empty() {
        return;
    }

    let entries: Vec<(ToolDiff, TranscriptItemId)> = diffs.entries().to_vec();
    diffs.clear();

    let mut files = Vec::with_capacity(entries.len());
    let mut total_added = 0u32;
    let mut total_deleted = 0u32;
    let mut partial = false;

    for (diff, item_id) in entries {
        let entry = build_turn_diff_file_entry(diff);
        total_added = total_added.saturating_add(entry.added);
        total_deleted = total_deleted.saturating_add(entry.deleted);
        partial |= entry.truncated;

        files.push(FileDiffSummary {
            item_id: Some(item_id),
            path: entry.path,
            change_type: entry.change_type,
            added: entry.added,
            deleted: entry.deleted,
            truncated: entry.truncated,
            diff: entry.diff,
        });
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
    use std::sync::Arc;

    use nmd_base::id::{SubagentId, ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{
        AssistantMessageItem, SubagentItem, SubagentStatus, SubagentSummary, ThoughtItem,
        ToolCallItem, ToolCallStatus, ToolCallType, TranscriptItem, UserMessageItem,
    };

    use super::{GroupedRow, group_transcript};

    fn subagent_item(id: &str, turn: u32, parent: Option<&str>, ts: u64) -> TranscriptItem {
        TranscriptItem::Subagent(Box::new(SubagentItem {
            id: TranscriptItemId::from(format!("sub-{id}")),
            summary: SubagentSummary {
                subagent_id: SubagentId::from(id),
                parent_subagent_id: parent.map(SubagentId::from),
                turn,
                label: format!("Auditor {id}"),
                agent_type: Some("research".to_string()),
                model: None,
                effort: None,
                status: SubagentStatus::Running,
                started_at_ms: ts,
                settled_at_ms: None,
                tokens: None,
                tool_count: None,
                current_operation: None,
                last_message: None,
                error: None,
                is_background: true,
                can_stop: false,
                has_transcript: true,
            },
            created_at_ms: ts,
        }))
    }

    fn tool_item(
        id: &str,
        turn: u32,
        name: &str,
        tool_type: ToolCallType,
        status: ToolCallStatus,
        ts: u64,
    ) -> TranscriptItem {
        TranscriptItem::ToolCall(Arc::new(ToolCallItem {
            id: TranscriptItemId::from(id),
            turn,
            tool_call_id: ToolCallId::from(id),
            title: name.to_string(),
            name: name.to_string(),
            tool_type,
            status,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: None,
            input_bytes: None,
            input_omitted: false,
            output_text: None,
            output_bytes: None,
            output_omitted: false,
            exit_code: None,
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: ts,
        }))
    }

    #[test]
    fn remote_grouper_merges_subagents_across_legacy_spawn_tools_and_empty_gaps() {
        let items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u1"),
                turn: 1,
                text: "Audit".to_string(),
                text_bytes: None,
                text_omitted: false,
                attachments: Vec::new(),
                references: None,
                async_question_replies: None,
                created_at_ms: 1_000,
            })),
            tool_item(
                "tc-1",
                1,
                "invoke_subagent",
                ToolCallType::Other,
                ToolCallStatus::Completed,
                1_100,
            ),
            subagent_item("a", 1, None, 1_200),
            tool_item(
                "tc-2",
                1,
                "subagent",
                ToolCallType::Other,
                ToolCallStatus::Completed,
                1_300,
            ),
            TranscriptItem::Thought(Box::new(ThoughtItem {
                id: TranscriptItemId::from("th-empty"),
                turn: 1,
                text: "  ".to_string(),
                text_bytes: None,
                text_omitted: false,
                streaming: false,
                created_at_ms: 1_350,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-empty"),
                turn: 1,
                text: String::new(),
                text_bytes: None,
                text_omitted: false,
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_380,
            })),
            subagent_item("b", 1, None, 1_400),
            tool_item(
                "tc-read",
                1,
                "read_file",
                ToolCallType::Read,
                ToolCallStatus::Completed,
                1_500,
            ),
            subagent_item("c", 1, None, 1_600),
            subagent_item("d", 1, Some("p-1"), 1_700),
        ];

        let rows = group_transcript(&items, None);

        let sub_counts: Vec<usize> = rows
            .iter()
            .filter_map(|row| match row {
                GroupedRow::SubagentGroup(grp) => Some(grp.items.len()),
                _ => None,
            })
            .collect();
        assert_eq!(sub_counts, vec![2, 1, 1]);
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(
                    r,
                    GroupedRow::SingleToolCall { .. } | GroupedRow::WorkGroup(_)
                ))
                .count(),
            1
        );
    }
}
