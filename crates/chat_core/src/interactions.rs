//! Presentation normalization for structured question prompts and answered Q&A receipts.

use std::collections::HashSet;

use nmd_protocol::chat::{QuestionAnswerReceiptEntry, QuestionField, QuestionFieldKind};

const OPTIONAL_FREEFORM_PREFIX: &str = "Optional free-form answer to:";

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

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{QuestionField, QuestionFieldKind, QuestionOption};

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
                input_kind: QuestionFieldKind::SingleSelect,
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
                input_kind: QuestionFieldKind::Text,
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
                input_kind: QuestionFieldKind::MultiSelect,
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
                input_kind: QuestionFieldKind::Text,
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
                input_kind: QuestionFieldKind::Text,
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
}
