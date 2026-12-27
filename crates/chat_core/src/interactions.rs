//! Presentation normalization for structured question prompts and answered Q&A receipts.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;

use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{
    AsyncQuestionAnswer, QuestionAnswerReceiptEntry, QuestionField, QuestionFieldType,
    QuestionPrompt, QuestionPromptDeliveryMode, QuestionPromptSource, UserMessageItem,
};
use serde::{Deserialize, Serialize};

const OPTIONAL_FREEFORM_PREFIX: &str = "Optional free-form answer to:";

/// Open/close markers matching Codex's `AnsweredQuestion` contextual user fragment block.
pub const ASYNC_QUESTION_REPLY_OPEN_TAG: &str = "<send_user_message_question_reply>";

pub const ASYNC_QUESTION_REPLY_CLOSE_TAG: &str = "</send_user_message_question_reply>";
pub const ASYNC_QUESTION_TOOL_NAME: &str = "request_user_input_async";
pub const ASYNC_QUESTION_REQUEST_ID_PREFIX: &str = "async-msg:";
const MAX_ASYNC_QUESTION_TITLE_BYTES: usize = 512;

/// One structured answer inside a Codex `<send_user_message_question_reply>` user message block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AsyncQuestionReplyEntry {
    pub question_item_id: String,
    pub question: String,
    pub answer: String,
}

/// Builds the stable pending-question `question_request_id` for an async question message.
pub fn async_question_request_id(message_id: &str) -> String {
    format!("{ASYNC_QUESTION_REQUEST_ID_PREFIX}{message_id}")
}

/// Builds an async `QuestionPrompt` bound to a source assistant message ID.
pub fn build_async_question_prompt(
    message_id: &str,
    questions: Vec<QuestionField>,
) -> QuestionPrompt {
    QuestionPrompt {
        question_request_id: async_question_request_id(message_id),
        source: QuestionPromptSource::AsyncMessage,
        delivery_mode: QuestionPromptDeliveryMode::Async,
        source_message_id: Some(message_id.to_string()),
        tool_call_id: Some(ToolCallId::from(message_id)),
        message: None,
        questions,
        subagent_id: None,
        subagent_label: None,
    }
}

/// Builds the stable `questionItemId` matching Codex desktop & TUI:
/// `JSON.stringify(["request_user_input_async", message_id, index])`.
pub fn async_question_item_id(message_id: &str, index: usize) -> String {
    serde_json::json!([ASYNC_QUESTION_TOOL_NAME, message_id, index]).to_string()
}

/// Parsed identity for one answered async question entry (tuple index or legacy bare message ID).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AnsweredAsyncQuestionKey {
    Indexed { message_id: String, index: usize },
    Bare(String),
}

/// Parses a `questionItemId` string once into a structured key so answered checks avoid
/// formatting JSON tuples on every reconciliation pass.
pub fn parse_answered_async_question_key(raw_id: &str) -> Option<AnsweredAsyncQuestionKey> {
    let trimmed = raw_id.trim();

    if trimmed.is_empty() {
        return None;
    }
    if let Ok((tool, message_id, index)) = serde_json::from_str::<(String, String, usize)>(trimmed)
        && tool == ASYNC_QUESTION_TOOL_NAME
        && !message_id.trim().is_empty()
    {
        return Some(AnsweredAsyncQuestionKey::Indexed { message_id, index });
    }

    Some(AnsweredAsyncQuestionKey::Bare(trimmed.to_string()))
}

/// Incremental lookup index for answered async questions avoiding per-reconcile JSON allocations.
#[derive(Clone, Debug, Default)]
pub struct AnsweredAsyncQuestionIndex {
    indexed: HashMap<String, HashSet<usize>>,
    bare: HashSet<String>,
}

impl AnsweredAsyncQuestionIndex {
    pub fn is_empty(&self) -> bool {
        self.indexed.is_empty() && self.bare.is_empty()
    }

    pub fn clear(&mut self) {
        self.indexed.clear();
        self.bare.clear();
    }

    pub fn insert(&mut self, key: &AnsweredAsyncQuestionKey) {
        match key {
            AnsweredAsyncQuestionKey::Indexed { message_id, index } => {
                self.indexed
                    .entry(message_id.clone())
                    .or_default()
                    .insert(*index);
            }
            AnsweredAsyncQuestionKey::Bare(id) => {
                self.bare.insert(id.clone());
            }
        }
    }

    pub fn is_message_answered(&self, message_id: &str, question_count: usize) -> bool {
        if self.is_empty() {
            return false;
        }
        if self.bare.contains(message_id) {
            return true;
        }

        question_count > 0
            && self
                .indexed
                .get(message_id)
                .is_some_and(|indices| (0..question_count).all(|idx| indices.contains(&idx)))
    }
}

/// Tuple IDs acknowledge one question. Only a legacy bare message ID acknowledges the batch.
pub fn record_answered_async_question_id<S: BuildHasher>(
    answered: &mut HashSet<String, S>,
    raw_id: &str,
) {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return;
    }
    answered.insert(trimmed.to_string());
}

/// Records all answered `questionItemId`s from parsed async-question replies into `answered`.
pub fn record_answered_async_question_replies<S: BuildHasher>(
    answered: &mut HashSet<String, S>,
    replies: &[AsyncQuestionReplyEntry],
) {
    for reply in replies {
        record_answered_async_question_id(answered, &reply.question_item_id);
    }
}

/// Returns whether an async question message (`message_id` with `question_count` questions) is
/// already answered according to `answered`. Allocation-free when `answered` is empty.
pub fn is_async_question_message_answered<S: BuildHasher>(
    answered: &HashSet<String, S>,
    message_id: &str,
    question_count: usize,
) -> bool {
    if answered.is_empty() {
        return false;
    }
    if answered.contains(message_id) {
        return true;
    }

    question_count > 0
        && (0..question_count)
            .all(|idx| answered.contains(&async_question_item_id(message_id, idx)))
}

/// Extracts the originating `message_id` from a `questionItemId` (supporting both the tuple JSON
/// format `["request_user_input_async", message_id, index]` and legacy raw message IDs).
pub fn extract_async_question_message_id(question_item_id: &str) -> Option<String> {
    let trimmed = question_item_id.trim();

    if trimmed.is_empty() {
        return None;
    }
    if let Ok((tool, message_id, _index)) = serde_json::from_str::<(String, String, usize)>(trimmed)
        && tool == ASYNC_QUESTION_TOOL_NAME
        && !message_id.trim().is_empty()
    {
        return Some(message_id);
    }

    Some(trimmed.to_string())
}

/// Serializes one or more async-question answers into Codex's `<send_user_message_question_reply>`
/// JSON array message so upstream Codex, history replay, and cross-client sync recognize them.
pub fn format_async_question_reply_message(entries: &[AsyncQuestionReplyEntry]) -> String {
    let payload: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| {
            let end = entry
                .question
                .floor_char_boundary(entry.question.len().min(MAX_ASYNC_QUESTION_TITLE_BYTES));
            let compact_question = entry.question[..end].replace(['\n', '\r'], " ");

            serde_json::json!({
                "answer": entry.answer,
                "question": compact_question,
                "questionItemId": entry.question_item_id,
            })
        })
        .collect();
    let json = serde_json::Value::Array(payload);

    format!("{ASYNC_QUESTION_REPLY_OPEN_TAG}\n{json}\n{ASYNC_QUESTION_REPLY_CLOSE_TAG}")
}

/// Parses a `<send_user_message_question_reply>` user message block (supporting both single
/// object and JSON array payloads, optionally preceded by Codex's IDE context prefix).
pub fn parse_async_question_reply_message(text: &str) -> Option<Vec<AsyncQuestionReplyEntry>> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Replies {
        Many(Vec<AsyncQuestionReplyEntry>),
        One(AsyncQuestionReplyEntry),
    }

    let trimmed = text.trim();

    if !trimmed.ends_with(ASYNC_QUESTION_REPLY_CLOSE_TAG) {
        return None;
    }

    let body = if trimmed.starts_with("# Context from my IDE setup:\n") {
        trimmed
            .rsplit_once("\n## My request for Codex:\n")?
            .1
            .trim()
    } else {
        trimmed
    };

    let json = body
        .strip_prefix(ASYNC_QUESTION_REPLY_OPEN_TAG)?
        .strip_suffix(ASYNC_QUESTION_REPLY_CLOSE_TAG)?;

    let replies = match serde_json::from_str::<Replies>(json).ok()? {
        Replies::Many(list) => list,
        Replies::One(single) => vec![single],
    };

    (!replies.is_empty()).then_some(replies)
}

/// Converts structured `AsyncQuestionAnswer` items into `AsyncQuestionReplyEntry` records for
/// answered-index tracking and UI receipt rendering.
pub fn async_question_answers_to_reply_entries(
    answers: &[AsyncQuestionAnswer],
) -> Vec<AsyncQuestionReplyEntry> {
    answers
        .iter()
        .map(|entry| AsyncQuestionReplyEntry {
            question_item_id: async_question_item_id(
                &entry.source_message_id,
                entry.question_index,
            ),
            question: entry.question.clone(),
            answer: entry.answer.clone(),
        })
        .collect()
}

/// Parses an async-question reply `UserMessageItem`, preferring structured `async_question_replies`
/// and falling back to legacy markup in `user.text` when no attachments or references are present.
pub fn parse_user_message_async_question_replies(
    user: &UserMessageItem,
) -> Option<Vec<AsyncQuestionReplyEntry>> {
    if let Some(replies) = user
        .async_question_replies
        .as_deref()
        .filter(|list| !list.is_empty())
    {
        return Some(async_question_answers_to_reply_entries(replies));
    }

    if !user.attachments.is_empty()
        || user
            .references
            .as_ref()
            .is_some_and(|refs| !refs.is_empty())
    {
        return None;
    }

    parse_async_question_reply_message(&user.text)
}

/// Formats parsed async-question replies into clean quoted Markdown for previews, clipboard, or export.
pub fn format_async_question_reply_display(entries: &[AsyncQuestionReplyEntry]) -> String {
    entries
        .iter()
        .filter_map(|entry| {
            let answer = entry.answer.trim();
            (!answer.is_empty()).then(|| format!("> {}\n\n{answer}", entry.question))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Converts parsed async-question replies into `QuestionAnswerReceiptEntry` rows for UI rendering.
pub fn async_question_replies_to_receipt_entries(
    entries: &[AsyncQuestionReplyEntry],
) -> Vec<QuestionAnswerReceiptEntry> {
    let raw: Vec<QuestionAnswerReceiptEntry> = entries
        .iter()
        .map(|entry| {
            let trimmed_answer = entry.answer.trim();
            QuestionAnswerReceiptEntry {
                question: entry.question.clone(),
                answer: trimmed_answer.to_string(),
                skipped: trimmed_answer.is_empty().then_some(true),
            }
        })
        .collect();

    normalize_question_receipt_entries(&raw)
}

/// Collapses companion optional free-form elicitation fields (`Optional free-form answer to: <q>`)
/// into their parent question entry and strips whitespace-only answers so answered question cards
/// present compact Q&A summaries for both new and previously persisted receipts.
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
    if field.input_type != QuestionFieldType::Text || field.required || !field.options.is_empty() {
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
                    existing.input_type,
                    QuestionFieldType::SingleSelect | QuestionFieldType::MultiSelect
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
                    existing.input_type,
                    QuestionFieldType::SingleSelect | QuestionFieldType::MultiSelect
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use nmd_protocol::chat::{QuestionField, QuestionFieldType, QuestionOption};

    use super::fold_optional_freeform_fields;

    #[test]
    fn fold_optional_freeform_fields_collapses_companion_inputs_and_preserves_standalone() {
        let q1_prompt = "Which region should be scaled?";
        let q2_prompt = "How should secondary labels scale?";

        let raw = vec![
            QuestionField {
                id: "q1".to_string(),
                header: Some(q1_prompt.to_string()),
                prompt: q1_prompt.to_string(),
                input_type: QuestionFieldType::SingleSelect,
                options: vec![QuestionOption {
                    id: "opt1".to_string(),
                    label: "Option 1".to_string(),
                    description: None,
                    recommended: Some(true),
                }],
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "q1_freeform".to_string(),
                header: None,
                prompt: format!("Optional free-form answer to: {q1_prompt}"),
                input_type: QuestionFieldType::Text,
                options: Vec::new(),
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "q2".to_string(),
                header: Some(q2_prompt.to_string()),
                prompt: q2_prompt.to_string(),
                input_type: QuestionFieldType::MultiSelect,
                options: vec![QuestionOption {
                    id: "opt2".to_string(),
                    label: "Option 2".to_string(),
                    description: None,
                    recommended: None,
                }],
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "q2_freeform".to_string(),
                header: None,
                prompt: format!("Optional free-form answer to: {q2_prompt}"),
                input_type: QuestionFieldType::Text,
                options: Vec::new(),
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "notes".to_string(),
                header: Some("Notes".to_string()),
                prompt: "Additional optional notes".to_string(),
                input_type: QuestionFieldType::Text,
                options: Vec::new(),
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
        ];
        let folded = fold_optional_freeform_fields(raw);

        assert_eq!(folded.len(), 3);
        assert_eq!(folded[0].id, "q1");
        assert!(folded[0].allow_other);
        assert_eq!(folded[0].other_field_id.as_deref(), Some("q1_freeform"));
        assert_eq!(folded[1].id, "q2");
        assert!(folded[1].allow_other);
        assert_eq!(folded[1].other_field_id.as_deref(), Some("q2_freeform"));
        assert_eq!(folded[2].id, "notes");
        assert_eq!(folded[2].other_field_id, None);
    }

    #[test]
    fn async_question_receipts_require_every_item_or_a_legacy_batch_id() {
        use super::{
            async_question_item_id, is_async_question_message_answered,
            record_answered_async_question_id,
        };

        let mut ids = HashSet::new();
        record_answered_async_question_id(&mut ids, &async_question_item_id("batch", 0));
        assert!(!is_async_question_message_answered(&ids, "batch", 2));
        record_answered_async_question_id(&mut ids, &async_question_item_id("batch", 1));
        assert!(is_async_question_message_answered(&ids, "batch", 2));
        record_answered_async_question_id(&mut ids, "legacy");
        assert!(is_async_question_message_answered(&ids, "legacy", 2));
    }

    #[test]
    fn async_question_reply_message_round_trips_and_formats_previews() {
        use super::{
            AsyncQuestionReplyEntry, async_question_item_id,
            async_question_replies_to_receipt_entries, extract_async_question_message_id,
            format_async_question_reply_message, parse_async_question_reply_message,
        };
        use crate::preview::format_user_message_preview;
        use crate::transcript::push_prompt_history_dedup;

        let id0 = async_question_item_id("call-42", 0);
        let id1 = async_question_item_id("call-42", 1);
        assert_eq!(id0, r#"["request_user_input_async","call-42",0]"#);
        assert_eq!(
            extract_async_question_message_id(&id0).as_deref(),
            Some("call-42")
        );
        assert_eq!(
            extract_async_question_message_id("legacy-msg-id").as_deref(),
            Some("legacy-msg-id")
        );

        let entries = vec![
            AsyncQuestionReplyEntry {
                question_item_id: id0.clone(),
                question: "Which env?\nLine 2".to_string(),
                answer: "Staging".to_string(),
            },
            AsyncQuestionReplyEntry {
                question_item_id: id1.clone(),
                question: "Deadline?".to_string(),
                answer: "Friday".to_string(),
            },
        ];
        let reply_msg = format_async_question_reply_message(&entries);

        assert!(reply_msg.starts_with("<send_user_message_question_reply>"));
        assert!(reply_msg.ends_with("</send_user_message_question_reply>"));

        let parsed = parse_async_question_reply_message(&reply_msg).expect("parse batch");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].question_item_id, id0);
        assert_eq!(parsed[0].question, "Which env? Line 2");
        assert_eq!(parsed[0].answer, "Staging");
        assert_eq!(parsed[1].answer, "Friday");

        // Single-object legacy form + IDE context prefix also parse cleanly.
        let ide_prefixed = "# Context from my IDE setup:\nopen file: foo.rs\n## My request for Codex:\n\
             <send_user_message_question_reply>{\"questionItemId\":\"msg-9\",\"question\":\"Continue?\",\"answer\":\"Yes\"}</send_user_message_question_reply>";
        let single = parse_async_question_reply_message(ide_prefixed).expect("parse single");
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].question_item_id, "msg-9");
        assert_eq!(single[0].answer, "Yes");

        // Reject invalid / trailing text / empty array.
        assert!(
            parse_async_question_reply_message(
                "<send_user_message_question_reply>[]</send_user_message_question_reply>"
            )
            .is_none()
        );
        assert!(parse_async_question_reply_message(&format!("{reply_msg} trailing")).is_none());

        // Receipt entries, previews, and prompt history hide raw XML tags.
        let receipts = async_question_replies_to_receipt_entries(&parsed);
        assert_eq!(receipts.len(), 2);
        assert_eq!(receipts[0].answer, "Staging");
        assert_eq!(
            format_user_message_preview(&reply_msg, 0, &[], 120),
            "Staging · Friday"
        );
        let mut history = Vec::new();
        assert!(push_prompt_history_dedup(&mut history, &reply_msg));
        assert!(!history[0].contains("<send_user_message_question_reply>"));
        assert!(history[0].contains("> Which env? Line 2\n\nStaging"));
    }
}
