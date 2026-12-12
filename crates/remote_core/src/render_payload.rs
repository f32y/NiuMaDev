//! JSON render-payload projection shared by remote clients (`nmd_mobile`, `nmd_web_core`).
//!
//! Produces identical camelCase/snake_case wire payloads for windowed chat replicas,
//! subagent transcripts, and unified line-level tool diffs.

use std::borrow::Cow;

use nmd_protocol::chat::{
    ChatPhase, ToolDiff, ViewSlots, fold_optional_freeform_fields,
    normalize_question_receipt_entries,
};
use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;

use crate::grouper::{
    DiffLine, DiffLineKind, GroupedRow, WorkStep, compute_diff_lines, format_unified_patch,
    group_transcript,
};
use crate::replica::ChatViewReplica;

/// Errors returned while projecting a serialized [`ToolDiff`] into a [`DiffResultPayload`].
#[derive(Debug, Error)]
pub enum DiffPayloadError {
    #[error("invalid ToolDiff JSON: {0}")]
    InvalidInput(serde_json::Error),
    #[error("{0}")]
    Serialize(serde_json::Error),
}

/// Top-level JSON render snapshot projected from a [`ChatViewReplica`].
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRenderPayload<'a> {
    pub chat_id: &'a str,
    pub revision: u64,
    pub start_index: usize,
    pub end_index: usize,
    pub total_items: usize,
    pub has_older: bool,
    pub is_hibernated_preview: bool,
    pub is_loading: bool,
    pub error_message: Option<&'a str>,
    pub slots: &'a ViewSlots,
    pub rows: Vec<GroupedRowPayload>,
}

/// Wire representation of one grouped transcript row.
#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum GroupedRowPayload {
    User {
        item: Value,
    },
    Assistant {
        item: Value,
    },
    WorkGroup {
        id: String,
        turn: u32,
        is_streaming: bool,
        completed_count: usize,
        failed_count: usize,
        active_preview: Option<String>,
        steps: Vec<Value>,
    },
    SingleThought {
        item: Value,
    },
    SingleToolCall {
        item: Value,
    },
    TurnDiffRollup {
        id: String,
        turn: u32,
        total_added: u32,
        total_deleted: u32,
        partial: bool,
        files: Vec<FileDiffSummaryPayload>,
    },
    QuestionAnswer {
        item: Value,
    },
    Notice {
        item: Value,
    },
    TurnStatus {
        item: Value,
    },
    SubagentGroup {
        id: String,
        turn: u32,
        items: Vec<Value>,
    },
    BackgroundTaskGroup {
        id: String,
        turn: u32,
        items: Vec<Value>,
    },
    Artifact {
        item: Value,
    },
    TurnDivider {
        id: String,
        turn: u32,
    },
}

/// Wire representation of a per-file diff summary inside a turn rollup.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDiffSummaryPayload {
    pub path: String,
    pub change_kind: String,
    pub added: u32,
    pub deleted: u32,
    pub truncated: bool,
    pub diff: ToolDiff,
}

/// Computed unified diff payload for remote clients.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffResultPayload {
    pub lines: Vec<DiffLinePayload>,
    pub unified_patch: String,
}

/// One rendered diff line inside [`DiffResultPayload`].
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffLinePayload {
    pub kind: &'static str,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

/// Returns the active streaming turn number for a replica, if its chat phase is in-flight.
pub fn active_turn_for_replica(replica: &ChatViewReplica) -> Option<u32> {
    if matches!(
        replica.slots().phase,
        ChatPhase::Starting
            | ChatPhase::Prompting
            | ChatPhase::AwaitingPermission
            | ChatPhase::Cancelling
    ) {
        replica.items().last().map(|item| item.turn())
    } else {
        None
    }
}

/// Folds companion optional free-form question prompts inside `pending_questions` when present.
pub fn normalize_view_slots<'a>(slots: &'a ViewSlots) -> Cow<'a, ViewSlots> {
    if slots.pending_questions.is_none() {
        return Cow::Borrowed(slots);
    }

    let mut normalized = slots.clone();

    if let Some(questions) = normalized.pending_questions.as_mut() {
        for prompt in questions {
            let existing = std::mem::take(&mut prompt.questions);

            prompt.questions = fold_optional_freeform_fields(existing);
        }
    }

    Cow::Owned(normalized)
}

/// Groups a replica's transcript items into serializable [`GroupedRowPayload`] entries.
pub fn group_replica_rows(
    replica: &ChatViewReplica,
    active_turn: Option<u32>,
) -> Vec<GroupedRowPayload> {
    group_transcript(replica.items(), active_turn)
        .into_iter()
        .map(to_grouped_row_payload)
        .collect()
}

/// Projects a [`ChatViewReplica`] into a JSON [`ChatRenderPayload`].
pub fn render_replica_json(
    replica: &ChatViewReplica,
    is_hibernated_preview: bool,
    is_loading: bool,
    error_message: Option<&str>,
) -> String {
    render_chat_payload_json(
        replica.snapshot().chat_id.as_str(),
        Some(replica),
        is_hibernated_preview,
        is_loading,
        error_message,
    )
}

/// Projects an optional [`ChatViewReplica`] into a JSON [`ChatRenderPayload`], falling back to
/// empty cursor/slots metadata when the replica has not finished loading yet.
pub fn render_chat_payload_json(
    chat_id: &str,
    replica: Option<&ChatViewReplica>,
    is_hibernated_preview: bool,
    is_loading: bool,
    error_message: Option<&str>,
) -> String {
    let default_slots = ViewSlots::default();

    let (revision, start_index, end_index, total_items, has_older, slots, rows) =
        if let Some(replica) = replica {
            let cursor = replica.cursor();
            let active_turn = active_turn_for_replica(replica);
            let rows = group_replica_rows(replica, active_turn);

            (
                cursor.revision,
                cursor.start_index,
                cursor.end_index,
                cursor.total_items,
                replica.has_older_items(),
                replica.slots(),
                rows,
            )
        } else {
            (0, 0, 0, 0, false, &default_slots, Vec::new())
        };

    let slots = normalize_view_slots(slots);

    let payload = ChatRenderPayload {
        chat_id,
        revision,
        start_index,
        end_index,
        total_items,
        has_older,
        is_hibernated_preview,
        is_loading,
        error_message,
        slots: slots.as_ref(),
        rows,
    };

    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
}

/// Projects a subagent [`ChatViewReplica`] into the web subagent window JSON object.
pub fn render_subagent_rows_json(replica: &ChatViewReplica) -> String {
    let rows = group_replica_rows(replica, None);
    let snap = replica.snapshot();

    serde_json::to_string(&json!({
        "revision": snap.cursor.revision,
        "startIndex": snap.cursor.start_index,
        "endIndex": snap.cursor.end_index,
        "totalItems": snap.cursor.total_items,
        "hasOlder": replica.has_older_items(),
        "rows": rows,
    }))
    .unwrap_or_else(|_| "{}".to_string())
}

/// Computes render-ready unified diff lines and unified patch string from a serialized `ToolDiff`.
pub fn compute_diff_payload_json(diff_json: &str) -> Result<String, DiffPayloadError> {
    let diff: ToolDiff = serde_json::from_str(diff_json).map_err(DiffPayloadError::InvalidInput)?;

    let lines = compute_diff_lines(&diff)
        .into_iter()
        .map(to_diff_line_payload)
        .collect();

    let unified_patch = format_unified_patch(&diff);

    serde_json::to_string(&DiffResultPayload {
        lines,
        unified_patch,
    })
    .map_err(DiffPayloadError::Serialize)
}

/// Converts a computed [`DiffLine`] into its wire [`DiffLinePayload`].
pub fn to_diff_line_payload(line: DiffLine) -> DiffLinePayload {
    let kind = match line.kind {
        DiffLineKind::Context => "context",
        DiffLineKind::Added => "added",
        DiffLineKind::Deleted => "deleted",
        DiffLineKind::Gap => "gap",
    };

    DiffLinePayload {
        kind,
        old_line: line.old_line,
        new_line: line.new_line,
        text: line.text,
    }
}

/// Converts a [`GroupedRow`] into its serializable [`GroupedRowPayload`], normalizing
/// question-answer receipt entries consistently across all remote clients.
pub fn to_grouped_row_payload(row: GroupedRow) -> GroupedRowPayload {
    match row {
        GroupedRow::User(item) => GroupedRowPayload::User {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::Assistant(item) => GroupedRowPayload::Assistant {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::WorkGroup(group) => GroupedRowPayload::WorkGroup {
            id: group.id,
            turn: group.turn,
            is_streaming: group.is_streaming,
            completed_count: group.completed_count,
            failed_count: group.failed_count,
            active_preview: group.active_preview,
            steps: group
                .steps
                .into_iter()
                .map(|step| match step {
                    WorkStep::Thought(t) => json!({ "kind": "thought", "item": t }),
                    WorkStep::ToolCall(tc) => json!({ "kind": "tool_call", "item": tc }),
                })
                .collect(),
        },
        GroupedRow::SingleThought(item) => GroupedRowPayload::SingleThought {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::SingleToolCall(item) => GroupedRowPayload::SingleToolCall {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnDiffRollup(rollup) => GroupedRowPayload::TurnDiffRollup {
            id: rollup.id,
            turn: rollup.turn,
            total_added: rollup.total_added,
            total_deleted: rollup.total_deleted,
            partial: rollup.partial,
            files: rollup
                .files
                .into_iter()
                .map(|f| FileDiffSummaryPayload {
                    path: f.path,
                    change_kind: format!("{:?}", f.change_kind).to_ascii_lowercase(),
                    added: f.added,
                    deleted: f.deleted,
                    truncated: f.truncated,
                    diff: f.diff,
                })
                .collect(),
        },
        GroupedRow::QuestionAnswer(mut item) => {
            item.entries = normalize_question_receipt_entries(&item.entries);

            GroupedRowPayload::QuestionAnswer {
                item: serde_json::to_value(item).unwrap_or(Value::Null),
            }
        }
        GroupedRow::Notice(item) => GroupedRowPayload::Notice {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnStatus(item) => GroupedRowPayload::TurnStatus {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::SubagentGroup { id, turn, items } => GroupedRowPayload::SubagentGroup {
            id,
            turn,
            items: items
                .into_iter()
                .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
                .collect(),
        },
        GroupedRow::BackgroundTaskGroup { id, turn, items } => {
            GroupedRowPayload::BackgroundTaskGroup {
                id,
                turn,
                items: items
                    .into_iter()
                    .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
                    .collect(),
            }
        }
        GroupedRow::Artifact(item) => GroupedRowPayload::Artifact {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnDivider { id, turn } => GroupedRowPayload::TurnDivider { id, turn },
    }
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{
        NoticeItem, NoticeKind, NoticeLevel, PlanStep, PlanStepStatus, QuestionAnswerItem,
        QuestionAnswerOutcome, QuestionAnswerReceiptEntry, QuestionAnswerRequestKind, ToolCallItem,
        ToolCallKind, ToolCallStatus, TurnOutcome, TurnStatusItem,
    };
    use nmd_protocol::id::{ToolCallId, TranscriptItemId};

    use super::*;

    #[test]
    fn normalizes_question_receipt_entries_in_grouped_row_payload() {
        let item = QuestionAnswerItem {
            id: TranscriptItemId::from("qa-1"),
            turn: 1,
            request_kind: QuestionAnswerRequestKind::Form,
            title: Some("Clarify".to_string()),
            entries: vec![
                QuestionAnswerReceiptEntry {
                    question: "Which target?".to_string(),
                    answer: "iOS".to_string(),
                    skipped: None,
                },
                QuestionAnswerReceiptEntry {
                    question: "Optional free-form answer to: Which target?".to_string(),
                    answer: "Need iPad too".to_string(),
                    skipped: None,
                },
            ],
            outcome: QuestionAnswerOutcome::Answered,
            url: None,
            display_host: None,
            elicitation_id: None,
            completed_at_ms: Some(100),
            created_at_ms: 100,
        };

        let row = to_grouped_row_payload(GroupedRow::QuestionAnswer(Box::new(item)));
        let json = serde_json::to_value(&row).unwrap();
        let entries = json["item"]["entries"].as_array().unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["question"], "Which target?");
        assert_eq!(entries[0]["answer"], "iOS, Need iPad too (write-in)");
    }

    #[test]
    fn serializes_recent_tool_notice_and_turn_status_fields() {
        let tool = ToolCallItem {
            id: TranscriptItemId::from("tc-1"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-1"),
            name: "mcp__github__search".to_string(),
            title: "Search issues".to_string(),
            tool_kind: ToolCallKind::Search,
            status: ToolCallStatus::Completed,
            locations: vec![],
            diffs: None,
            images: None,
            html_render: None,
            input_text: Some("{\"q\":\"ios\"}".to_string()),
            output_text: Some("ok".to_string()),
            exit_code: None,
            created_at_ms: 10,
        };

        let tool_json = serde_json::to_value(to_grouped_row_payload(GroupedRow::SingleToolCall(
            Box::new(tool),
        )))
        .unwrap();

        assert_eq!(tool_json["item"]["inputText"], "{\"q\":\"ios\"}");

        let notice = NoticeItem {
            id: TranscriptItemId::from("n-1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_kind: NoticeKind::ContextCompacted,
            message: "Context compacted".to_string(),
            created_at_ms: 20,
        };

        let notice_json =
            serde_json::to_value(to_grouped_row_payload(GroupedRow::Notice(Box::new(notice))))
                .unwrap();

        assert_eq!(notice_json["item"]["noticeKind"], "context_compacted");

        let status = TurnStatusItem {
            id: TranscriptItemId::from("ts-1"),
            turn: 1,
            status: TurnOutcome::Completed,
            started_at_ms: 10,
            ended_at_ms: 30,
            duration_ms: 20,
            plan: Some(vec![PlanStep {
                content: "Sync iOS features".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            }]),
            created_at_ms: 30,
        };

        let status_json = serde_json::to_value(to_grouped_row_payload(GroupedRow::TurnStatus(
            Box::new(status),
        )))
        .unwrap();

        assert_eq!(
            status_json["item"]["plan"][0]["content"],
            "Sync iOS features"
        );
    }
}
