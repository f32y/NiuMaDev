//! JSON render-payload projection shared by remote clients (`nmd_mobile`, `nmd_web_core`).
//!
//! Produces identical camelCase/snake_case JSON payloads for windowed chat replicas,
//! subagent transcripts, and unified line-level tool diffs directly from grouped domain types.

use std::borrow::Cow;
use std::mem;

use nmd_chat_core::fold_optional_freeform_fields;
use nmd_protocol::chat::{ChatPhase, SubagentSummary, ToolDiff, ViewSlots};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::json;
use thiserror::Error;

use crate::grouper::{
    DiffLine, GroupedRow, compute_diff_lines, format_unified_patch, group_transcript,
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
    pub rows: Vec<GroupedRow>,
}

/// Unified JSON render snapshot projected for a subagent transcript stream.
///
/// Includes both iOS metadata (`subagentId`, `summary`, `isLoading`, `errorMessage`)
/// and Web pagination metadata (`revision`, `startIndex`, `endIndex`, `totalItems`, `hasOlder`, `rows`).
#[derive(Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubagentRenderPayload<'a> {
    pub subagent_id: &'a str,
    pub summary: Option<&'a SubagentSummary>,
    pub revision: u64,
    pub start_index: usize,
    pub end_index: usize,
    pub total_items: usize,
    pub has_older: bool,
    pub is_loading: bool,
    pub error_message: Option<&'a str>,
    pub rows: Vec<GroupedRow>,
}

/// Computed unified diff payload for remote clients.
#[derive(Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiffResultPayload {
    pub lines: Vec<DiffLine>,
    pub unified_patch: String,
}

/// Returns the active streaming turn number for a replica while its chat is in-flight.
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
            let existing = mem::take(&mut prompt.questions);
            prompt.questions = fold_optional_freeform_fields(existing);
        }
    }

    Cow::Owned(normalized)
}

/// Groups a replica's transcript items into serializable [`GroupedRow`] entries.
pub fn group_replica_rows(replica: &ChatViewReplica, active_turn: Option<u32>) -> Vec<GroupedRow> {
    group_transcript(replica.items(), active_turn)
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

/// Projects a subagent [`ChatViewReplica`] into the unified JSON [`SubagentRenderPayload`].
pub fn render_subagent_payload_json(
    subagent_id: &str,
    summary: Option<&SubagentSummary>,
    replica: Option<&ChatViewReplica>,
    is_loading: bool,
    error_message: Option<&str>,
) -> String {
    let (revision, start_index, end_index, total_items, has_older, rows) =
        if let Some(replica) = replica {
            let cursor = replica.cursor();
            let rows = group_replica_rows(replica, None);

            (
                cursor.revision,
                cursor.start_index,
                cursor.end_index,
                cursor.total_items,
                replica.has_older_items(),
                rows,
            )
        } else {
            (0, 0, 0, 0, false, Vec::new())
        };

    let payload = SubagentRenderPayload {
        subagent_id,
        summary,
        revision,
        start_index,
        end_index,
        total_items,
        has_older,
        is_loading,
        error_message,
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
    let lines = compute_diff_lines(&diff);
    let unified_patch = format_unified_patch(&diff);

    serde_json::to_string(&DiffResultPayload {
        lines,
        unified_patch,
    })
    .map_err(DiffPayloadError::Serialize)
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{
        NoticeItem, NoticeLevel, NoticeType, PlanStep, PlanStepStatus, QuestionAnswerItem,
        QuestionAnswerOutcome, QuestionAnswerReceiptEntry, QuestionAnswerRequestType, ToolCallItem,
        ToolCallStatus, ToolCallType, ToolDiffChangeType, TranscriptItem, TurnOutcome,
        TurnStatusItem,
    };

    use super::*;

    #[test]
    fn normalizes_question_receipt_entries_in_grouped_row_payload() {
        let item = QuestionAnswerItem {
            id: TranscriptItemId::from("qa-1"),
            turn: 1,
            request_type: QuestionAnswerRequestType::Form,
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

        let rows = group_transcript(&[TranscriptItem::QuestionAnswer(Box::new(item))], None);
        let json = serde_json::to_value(&rows[0]).unwrap();
        let entries = json["item"]["entries"].as_array().unwrap();

        assert_eq!(json["kind"], "question_answer");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["question"], "Which target?");
        assert_eq!(entries[0]["answer"], "iOS, Need iPad too (write-in)");
    }

    #[test]
    fn serializes_recent_tool_notice_diff_and_turn_status_fields() {
        let tool = ToolCallItem {
            id: TranscriptItemId::from("tc-1"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-1"),
            name: "mcp__github__search".to_string(),
            title: "Search issues".to_string(),
            tool_type: ToolCallType::Search,
            status: ToolCallStatus::Completed,
            locations: vec![],
            diffs: Some(vec![ToolDiff {
                path: "src/lib.rs".to_string(),
                old_text: Some("old\n".to_string()),
                new_text: "new\n".to_string(),
                change_type: Some(ToolDiffChangeType::Edited),
                truncated: None,
                precomputed: None,
            }]),
            images: None,
            html_render: None,
            input_text: Some("{\"q\":\"ios\"}".to_string()),
            output_text: Some("ok".to_string()),
            exit_code: None,
            created_at_ms: 10,
        };

        let tool_rows = group_transcript(&[TranscriptItem::ToolCall(Box::new(tool))], None);
        let tool_json = serde_json::to_value(&tool_rows[0]).unwrap();
        assert_eq!(tool_json["kind"], "single_tool_call");
        assert_eq!(tool_json["item"]["inputText"], "{\"q\":\"ios\"}");

        let rollup_json = serde_json::to_value(&tool_rows[1]).unwrap();
        assert_eq!(rollup_json["kind"], "turn_diff_rollup");
        assert_eq!(rollup_json["totalAdded"], 1);
        assert_eq!(rollup_json["files"][0]["changeType"], "edited");

        let notice = NoticeItem {
            id: TranscriptItemId::from("n-1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_type: NoticeType::ContextCompacted,
            message: "Context compacted".to_string(),
            created_at_ms: 20,
        };

        let notice_json = serde_json::to_value(GroupedRow::Notice {
            item: Box::new(notice),
        })
        .unwrap();
        assert_eq!(notice_json["kind"], "notice");
        assert_eq!(notice_json["item"]["noticeType"], "context_compacted");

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

        let status_json = serde_json::to_value(GroupedRow::TurnStatus {
            item: Box::new(status),
        })
        .unwrap();
        assert_eq!(status_json["kind"], "turn_status");
        assert_eq!(
            status_json["item"]["plan"][0]["content"],
            "Sync iOS features"
        );
    }
}
