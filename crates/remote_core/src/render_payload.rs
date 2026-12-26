//! JSON render-payload projection shared by remote clients (`nmd_mobile`, `nmd_web_core`).
//!
//! Produces identical camelCase/snake_case JSON payloads for windowed chat replicas,
//! subagent transcripts, and unified line-level tool diffs directly from grouped domain types.

use std::borrow::Cow;
use std::mem;

use nmd_chat_core::fold_optional_freeform_fields;
use nmd_protocol::chat::{
    ChatPhase, RewindCapabilities, RewindScope, SubagentSummary, ToolDiff, ViewSlots,
    derive_view_slots_activity, has_active_plan,
};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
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

/// Derived status, attention, plan, rewind, and config option metadata computed from [`ViewSlots`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DerivedChatSlots {
    #[serde(default)]
    pub is_working: bool,
    #[serde(default)]
    pub needs_attention: bool,
    #[serde(default)]
    pub has_active_plan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_rewind_scope: Option<RewindScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_option_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_option_id: Option<String>,
    #[serde(default)]
    pub can_cancel: bool,
}

impl DerivedChatSlots {
    /// Computes derived metadata from `slots` for an active chat view.
    pub fn from_slots(slots: &ViewSlots) -> Self {
        Self::from_slots_with_hibernation(slots, false)
    }

    /// Computes derived metadata from `slots`, accounting for hibernated previews.
    pub fn from_slots_with_hibernation(slots: &ViewSlots, is_hibernated_preview: bool) -> Self {
        let activity = derive_view_slots_activity(slots);
        let is_working = (!is_hibernated_preview && slots.phase.is_working())
            || activity.active_subagent_count > 0
            || activity.active_background_task_count > 0;

        let needs_attention = activity.has_pending_permission
            || activity.has_pending_question
            || activity.has_pending_url_elicitation
            || activity.plan_artifact_awaiting_review
            || slots.phase == ChatPhase::AwaitingPermission;

        let model_option_id = slots
            .config_options
            .iter()
            .find(|opt| opt.is_model())
            .map(|opt| opt.id.clone());

        let effort_option_id = slots
            .config_options
            .iter()
            .find(|opt| opt.is_thought_level())
            .map(|opt| opt.id.clone());

        Self {
            is_working,
            needs_attention,
            has_active_plan: has_active_plan(&slots.plan),
            default_rewind_scope: slots
                .rewind_capabilities
                .and_then(RewindCapabilities::default_scope),
            model_option_id,
            effort_option_id,
            can_cancel: !is_hibernated_preview && slots.phase.can_cancel(),
        }
    }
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
    #[serde(default)]
    pub derived: DerivedChatSlots,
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
    let derived =
        DerivedChatSlots::from_slots_with_hibernation(slots.as_ref(), is_hibernated_preview);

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
        derived,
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
    use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId, ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{
        ArtifactItem, ArtifactStatus, ArtifactType, BackgroundTask, BackgroundTaskStatus,
        BackgroundTaskType, ChatConfigOption, ChatSnapshot, ConfigSelectOption, NoticeItem,
        NoticeLevel, NoticeType, PermissionPrompt, PlanStep, PlanStepStatus, QuestionAnswerItem,
        QuestionAnswerOutcome, QuestionAnswerReceiptEntry, QuestionAnswerRequestType,
        QuestionPrompt, QuestionPromptDeliveryMode, QuestionPromptSource, SubagentStatus,
        ToolCallItem, ToolCallStatus, ToolCallType, ToolDiffChangeType, TranscriptItem,
        TurnOutcome, TurnStatusItem, UrlPrompt, ViewCursor,
    };
    use serde_json::Value;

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

    #[test]
    fn derived_chat_slots_tracks_working_attention_plan_rewind_and_config_options() {
        let mut slots = ViewSlots {
            phase: ChatPhase::Ready,
            config_options: vec![
                ChatConfigOption::select(
                    "mode",
                    "Mode",
                    "default",
                    vec![ConfigSelectOption::new("default", "Default")],
                ),
                ChatConfigOption::select(
                    "model",
                    "Model",
                    "claude-sonnet",
                    vec![ConfigSelectOption::new("claude-sonnet", "Sonnet")],
                ),
                ChatConfigOption::select(
                    "reasoning_effort",
                    "Effort",
                    "high",
                    vec![ConfigSelectOption::new("high", "High")],
                ),
            ],
            plan: vec![
                PlanStep {
                    content: "Step 1".to_string(),
                    status: PlanStepStatus::Completed,
                    priority: None,
                },
                PlanStep {
                    content: "Step 2".to_string(),
                    status: PlanStepStatus::InProgress,
                    priority: None,
                },
            ],
            rewind_capabilities: Some(RewindCapabilities {
                conversation: true,
                files: true,
            }),
            subagents: Some(vec![SubagentSummary {
                subagent_id: SubagentId::from("sa-1"),
                parent_subagent_id: None,
                turn: 1,
                label: "Research".to_string(),
                agent_type: None,
                model: None,
                effort: None,
                status: SubagentStatus::Running,
                started_at_ms: 100,
                settled_at_ms: None,
                tokens: None,
                tool_count: None,
                current_operation: None,
                last_message: None,
                error: None,
                is_background: false,
                can_stop: true,
                has_transcript: true,
            }]),
            ..ViewSlots::default()
        };

        let derived = DerivedChatSlots::from_slots(&slots);

        assert!(derived.is_working);
        assert!(!derived.needs_attention);
        assert!(derived.has_active_plan);
        assert_eq!(
            derived.default_rewind_scope,
            Some(RewindScope::ConversationAndFiles)
        );
        assert_eq!(derived.model_option_id.as_deref(), Some("model"));
        assert_eq!(
            derived.effort_option_id.as_deref(),
            Some("reasoning_effort")
        );
        assert!(!derived.can_cancel);

        // Settling the subagent and starting a background task keeps is_working true.
        slots.subagents.as_mut().unwrap()[0].status = SubagentStatus::Completed;

        slots.background_tasks = Some(vec![BackgroundTask {
            task_id: BackgroundTaskId::from("bg-1"),
            group_id: "g-1".to_string(),
            turn: 1,
            task_type: BackgroundTaskType::Command,
            label: "cargo test".to_string(),
            status: BackgroundTaskStatus::Running,
            started_at_ms: 100,
            ..BackgroundTask::default()
        }]);

        assert!(DerivedChatSlots::from_slots(&slots).is_working);

        // Completing all plan steps clears has_active_plan.
        slots.plan[1].status = PlanStepStatus::Completed;
        assert!(!DerivedChatSlots::from_slots(&slots).has_active_plan);

        // Async non-blocking questions do not trigger needs_attention, while blocking prompts do.
        slots.pending_questions = Some(vec![QuestionPrompt {
            question_request_id: "q-async".to_string(),
            source: QuestionPromptSource::AsyncMessage,
            delivery_mode: QuestionPromptDeliveryMode::Async,
            source_message_id: None,
            tool_call_id: None,
            message: Some("Optional follow-up".to_string()),
            questions: Vec::new(),
            subagent_id: None,
            subagent_label: None,
        }]);

        assert!(!DerivedChatSlots::from_slots(&slots).needs_attention);

        slots.pending_questions.as_mut().unwrap()[0].delivery_mode =
            QuestionPromptDeliveryMode::Blocking;
        slots.pending_questions.as_mut().unwrap()[0].source = QuestionPromptSource::ElicitationForm;
        assert!(DerivedChatSlots::from_slots(&slots).needs_attention);
        slots.pending_questions = None;

        slots.latest_plan_artifact = Some(ArtifactItem {
            id: TranscriptItemId::from("art-1"),
            turn: 1,
            artifact_id: "plan-1".to_string(),
            artifact_type: ArtifactType::Plan,
            title: "Plan".to_string(),
            summary: None,
            path: None,
            request_feedback: true,
            status: ArtifactStatus::AwaitingReview,
            created_at_ms: 200,
        });

        assert!(DerivedChatSlots::from_slots(&slots).needs_attention);

        // Pending URL elicitation or permission triggers needs_attention even without an artifact.
        slots.latest_plan_artifact = None;

        slots.pending_url_elicitations = Some(vec![UrlPrompt {
            elicitation_request_id: "req-1".to_string(),
            elicitation_id: "u-1".to_string(),
            tool_call_id: None,
            message: "Sign in".to_string(),
            url: "https://example.com".to_string(),
            display_host: "example.com".to_string(),
            subagent_id: None,
            subagent_label: None,
        }]);

        assert!(DerivedChatSlots::from_slots(&slots).needs_attention);

        slots.pending_url_elicitations = None;

        slots.pending_permissions.push(PermissionPrompt {
            permission_request_id: "perm-1".to_string(),
            tool_call_id: ToolCallId::from("tc-1"),
            title: "Run shell".to_string(),
            tool_type: ToolCallType::Execute,
            is_question: false,
            raw_input_preview: None,
            options: Vec::new(),
            subagent_id: None,
            subagent_label: None,
            mcp_target: None,
        });

        assert!(DerivedChatSlots::from_slots(&slots).needs_attention);

        // Prompting allows cancel; Cancelling does not.
        slots.phase = ChatPhase::Prompting;
        assert!(DerivedChatSlots::from_slots(&slots).can_cancel);
        slots.phase = ChatPhase::Cancelling;
        assert!(!DerivedChatSlots::from_slots(&slots).can_cancel);

        // Hibernated preview clears phase-based working and cancel flags when idle in background.
        let hibernated_slots = ViewSlots {
            phase: ChatPhase::Prompting,
            rewind_capabilities: Some(RewindCapabilities {
                conversation: false,
                files: true,
            }),
            ..ViewSlots::default()
        };
        let hibernated_derived =
            DerivedChatSlots::from_slots_with_hibernation(&hibernated_slots, true);

        assert!(!hibernated_derived.is_working);
        assert!(!hibernated_derived.can_cancel);
        assert_eq!(
            hibernated_derived.default_rewind_scope,
            Some(RewindScope::FilesOnly)
        );
        assert_eq!(
            DerivedChatSlots::from_slots(&ViewSlots::default()).default_rewind_scope,
            None
        );

        // Render payload JSON includes camelCase derived metadata.
        slots.phase = ChatPhase::Prompting;
        slots.rewind_capabilities = Some(RewindCapabilities {
            conversation: true,
            files: false,
        });

        let replica = ChatViewReplica::from_snapshot(ChatSnapshot {
            chat_id: ChatId::from("c-derived"),
            cursor: ViewCursor {
                revision: 1,
                start_index: 0,
                end_index: 0,
                total_items: 0,
            },
            items: Vec::new(),
            slots,
        });
        let raw = render_chat_payload_json("c-derived", Some(&replica), false, false, None);
        let parsed: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(parsed["derived"]["isWorking"], true);
        assert_eq!(parsed["derived"]["needsAttention"], true);
        assert_eq!(parsed["derived"]["hasActivePlan"], false);
        assert_eq!(parsed["derived"]["defaultRewindScope"], "conversation_only");
        assert_eq!(parsed["derived"]["modelOptionId"], "model");
        assert_eq!(parsed["derived"]["effortOptionId"], "reasoning_effort");
        assert_eq!(parsed["derived"]["canCancel"], true);
    }
}
