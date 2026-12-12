//! Permission, structured question, and URL elicitation prompts, decisions, and receipt normalization.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::transcript::ToolCallKind;
use crate::id::{SubagentId, ToolCallId};
use crate::mcp::McpPermissionTarget;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionAnswerReceiptEntry {
    pub question: String,
    pub answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<bool>,
}

const OPTIONAL_FREEFORM_PREFIX: &str = "Optional free-form answer to:";

/// Collapses companion optional free-form elicitation fields (`Optional free-form answer to: <q>`)
/// into their parent question entry and strips whitespace-only answers so answered question cards
/// match AGY's compact Q&A presentation for both new and previously persisted receipts.
pub fn normalize_question_receipt_entries(
    entries: &[QuestionAnswerReceiptEntry],
) -> Vec<QuestionAnswerReceiptEntry> {
    let mut normalized: Vec<QuestionAnswerReceiptEntry> = Vec::with_capacity(entries.len());

    for entry in entries {
        let trimmed_answer = entry.answer.trim();

        if let Some(target_question) = entry
            .question
            .strip_prefix(OPTIONAL_FREEFORM_PREFIX)
            .map(str::trim)
            && !target_question.is_empty()
            && let Some(parent) = normalized
                .iter_mut()
                .rev()
                .find(|existing| existing.question.trim() == target_question)
        {
            if !trimmed_answer.is_empty() {
                let write_in = format!("{trimmed_answer} (write-in)");

                if parent.answer.is_empty() {
                    parent.answer = write_in;
                } else {
                    parent.answer = format!("{}, {write_in}", parent.answer);
                }

                parent.skipped = None;
            }

            continue;
        }

        normalized.push(QuestionAnswerReceiptEntry {
            question: entry.question.clone(),
            answer: trimmed_answer.to_string(),
            skipped: entry.skipped,
        });
    }

    normalized
}

fn extract_optional_freeform_target(field: &QuestionField) -> Option<&str> {
    if field.input_kind != QuestionFieldKind::Text || field.required || !field.options.is_empty() {
        return None;
    }

    field
        .prompt
        .trim()
        .strip_prefix(OPTIONAL_FREEFORM_PREFIX)
        .or_else(|| {
            field
                .header
                .as_deref()
                .and_then(|header| header.trim().strip_prefix(OPTIONAL_FREEFORM_PREFIX))
        })
        .map(str::trim)
        .filter(|target| !target.is_empty())
}

/// Folds companion optional free-form text fields (`Optional free-form answer to: <q>`)
/// into their parent choice field (`allow_other = true`, `other_field_id = Some(companion_id)`)
/// so multi-question forms present one step per logical question instead of duplicating steps.
pub fn fold_optional_freeform_fields(fields: Vec<QuestionField>) -> Vec<QuestionField> {
    let mut folded: Vec<QuestionField> = Vec::with_capacity(fields.len());
    let mut deferred_companions: Vec<(String, String)> = Vec::new();

    for field in fields {
        if let Some(target_question) = extract_optional_freeform_target(&field) {
            if let Some(parent) = folded.iter_mut().rev().find(|existing| {
                matches!(
                    existing.input_kind,
                    QuestionFieldKind::SingleSelect | QuestionFieldKind::MultiSelect
                ) && existing.other_field_id.is_none()
                    && (existing.prompt.trim() == target_question
                        || existing.header.as_deref().map(str::trim) == Some(target_question))
            }) {
                parent.allow_other = true;
                parent.other_field_id = Some(field.id);

                continue;
            }

            deferred_companions.push((target_question.to_string(), field.id.clone()));
            folded.push(field);

            continue;
        }

        folded.push(field);
    }

    if deferred_companions.is_empty() {
        return folded;
    }

    let mut absorbed_ids: HashSet<String> = HashSet::new();

    for (target_question, companion_id) in deferred_companions {
        if let Some(parent) = folded.iter_mut().find(|existing| {
            existing.id != companion_id
                && matches!(
                    existing.input_kind,
                    QuestionFieldKind::SingleSelect | QuestionFieldKind::MultiSelect
                )
                && existing.other_field_id.is_none()
                && (existing.prompt.trim() == target_question
                    || existing.header.as_deref().map(str::trim) == Some(target_question.as_str()))
        }) {
            parent.allow_other = true;
            parent.other_field_id = Some(companion_id.clone());

            absorbed_ids.insert(companion_id);
        }
    }

    if !absorbed_ids.is_empty() {
        folded.retain(|field| !absorbed_ids.contains(&field.id));
    }

    folded
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionAnswerRequestKind {
    Form,
    Url,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionAnswerOutcome {
    Answered,
    Accepted,
    Declined,
    Cancelled,
}

/// Client-managed synthetic permission option ID granting session-scoped MCP server approval.
pub const MCP_ALLOW_SESSION_OPTION_ID: &str = "__nmd_mcp_allow_session";

/// Client-managed synthetic permission option ID granting persistent MCP server approval.
pub const MCP_ALLOW_ALWAYS_OPTION_ID: &str = "__nmd_mcp_allow_always";

pub fn is_client_mcp_approval_option_id(option_id: &str) -> bool {
    matches!(
        option_id,
        MCP_ALLOW_SESSION_OPTION_ID | MCP_ALLOW_ALWAYS_OPTION_ID
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionPrompt {
    pub permission_request_id: String,
    pub tool_call_id: ToolCallId,
    pub title: String,
    pub tool_kind: ToolCallKind,
    pub is_question: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input_preview: Option<String>,
    #[serde(default)]
    pub options: Vec<PermissionOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<SubagentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_target: Option<McpPermissionTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionFieldKind {
    SingleSelect,
    MultiSelect,
    Text,
    Number,
    Integer,
    Boolean,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionField {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub prompt: String,
    pub input_kind: QuestionFieldKind,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    pub required: bool,
    pub allow_other: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_field_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionPromptSource {
    ElicitationForm,
    PermissionInteraction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionPrompt {
    pub question_request_id: String,
    pub source: QuestionPromptSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<ToolCallId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub questions: Vec<QuestionField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<SubagentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UrlPrompt {
    pub elicitation_request_id: String,
    pub elicitation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<ToolCallId>,
    pub message: String,
    pub url: String,
    pub display_host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<SubagentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    Selected { option_id: String },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub enum QuestionDecision {
    Accepted { answers: BTreeMap<String, Value> },
    Declined,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlDecision {
    Accepted,
    Declined,
    Cancelled,
}
