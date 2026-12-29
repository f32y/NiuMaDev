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
use thiserror::Error;

use crate::grouper::{
    DiffLine, GroupedRow, compute_diff_lines, format_unified_patch, group_transcript_with_focus,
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
    group_transcript_with_focus(
        replica.items(),
        active_turn,
        replica.slots().turn_focus.as_deref(),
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
