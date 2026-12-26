//! Framework-agnostic `QuestionPrompt` form initialization, field validation, and answer map
//! serialization shared across desktop, web, and mobile clients.

use std::collections::{BTreeMap, HashSet};

use nmd_protocol::chat::{QuestionField, QuestionFieldType, QuestionPrompt};
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};

/// Sentinel option ID representing the custom free-form "Other" choice.
pub const OTHER_OPTION_SENTINEL: &str = "__nmd_other__";

/// Structured per-field draft value for a pending `QuestionPrompt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuestionFieldInput {
    SingleSelect {
        #[serde(default)]
        selected: Option<String>,
        #[serde(default, rename = "otherText")]
        other_text: String,
    },
    MultiSelect {
        #[serde(default)]
        selected: Vec<String>,
        #[serde(default, rename = "useOther")]
        use_other: bool,
        #[serde(default, rename = "otherText")]
        other_text: String,
    },
    Boolean {
        #[serde(default)]
        value: Option<bool>,
    },
    Text {
        #[serde(default)]
        value: String,
    },
    Number {
        #[serde(default)]
        value: String,
    },
    Integer {
        #[serde(default)]
        value: String,
    },
}

/// Validation failure reason for a single `QuestionField`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum QuestionFieldError {
    MinLength { min: u32 },
    MinItems { min: u32 },
    MaxItems { max: u32 },
    InvalidNumber,
    InvalidInteger,
}

/// Validation result for a single `QuestionField`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionFieldValidationResult {
    pub valid: bool,
    pub answered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<QuestionFieldError>,
}

impl QuestionFieldValidationResult {
    pub const fn unanswered(required: bool) -> Self {
        Self {
            valid: !required,
            answered: false,
            error: None,
        }
    }

    pub const fn answered_ok() -> Self {
        Self {
            valid: true,
            answered: true,
            error: None,
        }
    }

    pub const fn answered_err(error: QuestionFieldError) -> Self {
        Self {
            valid: false,
            answered: true,
            error: Some(error),
        }
    }
}

/// Aggregate validation report for an entire `QuestionPrompt` form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionFormValidation {
    pub all_valid: bool,
    pub answered_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_invalid_index: Option<usize>,
    pub fields: BTreeMap<String, QuestionFieldValidationResult>,
}

/// Pure form state holding draft input values keyed by `QuestionField::id`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionFormState {
    #[serde(default)]
    pub fields: BTreeMap<String, QuestionFieldInput>,
}

impl QuestionFormState {
    /// Seeds default form inputs from a `QuestionPrompt`.
    pub fn from_prompt(prompt: &QuestionPrompt) -> Self {
        Self::from_fields(&prompt.questions)
    }

    /// Seeds default form inputs from a slice of `QuestionField` descriptors.
    pub fn from_fields(questions: &[QuestionField]) -> Self {
        let mut fields = BTreeMap::new();

        for field in questions {
            fields.insert(field.id.clone(), default_field_input(field));
        }

        Self { fields }
    }

    /// Validates all `questions` against this form state.
    pub fn validate(&self, questions: &[QuestionField]) -> QuestionFormValidation {
        let mut results = BTreeMap::new();
        let mut answered_count = 0usize;
        let mut all_valid = true;
        let mut first_invalid_index = None;

        for (idx, field) in questions.iter().enumerate() {
            let result = validate_question_field(field, self.fields.get(&field.id));
            answered_count += usize::from(result.answered);

            if !result.valid {
                all_valid = false;
                if first_invalid_index.is_none() {
                    first_invalid_index = Some(idx);
                }
            }

            results.insert(field.id.clone(), result);
        }

        QuestionFormValidation {
            all_valid,
            answered_count,
            first_invalid_index,
            fields: results,
        }
    }

    /// Serializes current draft values into the JSON answer map expected by the host/backend.
    pub fn build_answers(&self, questions: &[QuestionField]) -> BTreeMap<String, Value> {
        build_question_answers(questions, self)
    }
}

/// Builds the initial `QuestionFieldInput` for one `QuestionField` using its `default_value`.
pub fn default_field_input(field: &QuestionField) -> QuestionFieldInput {
    match field.input_type {
        QuestionFieldType::SingleSelect => QuestionFieldInput::SingleSelect {
            selected: field
                .default_value
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            other_text: String::new(),
        },
        QuestionFieldType::MultiSelect => {
            let mut selected = Vec::new();

            if let Some(raw) = field.default_value.as_deref() {
                for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let owned = item.to_string();
                    if !selected.contains(&owned) {
                        selected.push(owned);
                    }
                }
            }

            QuestionFieldInput::MultiSelect {
                selected,
                use_other: false,
                other_text: String::new(),
            }
        }
        QuestionFieldType::Boolean => QuestionFieldInput::Boolean {
            value: field
                .default_value
                .as_deref()
                .map(str::trim)
                .and_then(parse_boolean_string),
        },
        QuestionFieldType::Text => QuestionFieldInput::Text {
            value: field.default_value.clone().unwrap_or_default(),
        },
        QuestionFieldType::Number => QuestionFieldInput::Number {
            value: field.default_value.clone().unwrap_or_default(),
        },
        QuestionFieldType::Integer => QuestionFieldInput::Integer {
            value: field.default_value.clone().unwrap_or_default(),
        },
    }
}

/// Parses a boolean string (`true`/`1`/`yes` or `false`/`0`/`no`, ASCII case-insensitive).
pub fn parse_boolean_string(raw: &str) -> Option<bool> {
    if raw.eq_ignore_ascii_case("true") || raw == "1" || raw.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") || raw == "0" || raw.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

/// Resolves a boolean choice option ID to a `bool`, falling back to `option_index == 0`.
pub fn parse_boolean_option_id(option_id: &str, option_index: usize) -> bool {
    parse_boolean_string(option_id).unwrap_or(option_index == 0)
}

/// Validates one `QuestionField` against its optional `QuestionFieldInput`.
pub fn validate_question_field(
    field: &QuestionField,
    input: Option<&QuestionFieldInput>,
) -> QuestionFieldValidationResult {
    let Some(input) = input else {
        return QuestionFieldValidationResult::unanswered(field.required);
    };

    match (field.input_type, input) {
        (
            QuestionFieldType::SingleSelect,
            QuestionFieldInput::SingleSelect {
                selected,
                other_text,
            },
        ) => match selected.as_deref().filter(|s| !s.is_empty()) {
            None => QuestionFieldValidationResult::unanswered(field.required),
            Some(OTHER_OPTION_SENTINEL) => validate_text_length(field, other_text.trim()),
            Some(_) => QuestionFieldValidationResult::answered_ok(),
        },
        (
            QuestionFieldType::MultiSelect,
            QuestionFieldInput::MultiSelect {
                selected,
                use_other,
                other_text,
            },
        ) => {
            let unique_selected: HashSet<&str> = selected
                .iter()
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .collect();

            let has_other = *use_other && !other_text.trim().is_empty();
            let count = unique_selected.len() + usize::from(has_other);

            if count == 0 {
                QuestionFieldValidationResult::unanswered(field.required)
            } else if let Some(min) = field.min_items
                && count < min as usize
            {
                QuestionFieldValidationResult::answered_err(QuestionFieldError::MinItems { min })
            } else if let Some(max) = field.max_items
                && count > max as usize
            {
                QuestionFieldValidationResult::answered_err(QuestionFieldError::MaxItems { max })
            } else {
                QuestionFieldValidationResult::answered_ok()
            }
        }
        (QuestionFieldType::Boolean, QuestionFieldInput::Boolean { value }) => {
            if value.is_some() {
                QuestionFieldValidationResult::answered_ok()
            } else {
                QuestionFieldValidationResult::unanswered(field.required)
            }
        }
        (QuestionFieldType::Text, QuestionFieldInput::Text { value }) => {
            validate_text_length(field, value.trim())
        }
        (
            QuestionFieldType::Integer | QuestionFieldType::Number,
            QuestionFieldInput::Integer { value } | QuestionFieldInput::Number { value },
        ) => {
            let trimmed = value.trim();

            if trimmed.is_empty() {
                QuestionFieldValidationResult::unanswered(field.required)
            } else if !trimmed.parse::<f64>().is_ok_and(f64::is_finite) {
                QuestionFieldValidationResult::answered_err(QuestionFieldError::InvalidNumber)
            } else if field.input_type == QuestionFieldType::Integer
                && trimmed.parse::<i64>().is_err()
            {
                QuestionFieldValidationResult::answered_err(QuestionFieldError::InvalidInteger)
            } else {
                QuestionFieldValidationResult::answered_ok()
            }
        }
        _ => QuestionFieldValidationResult::unanswered(false),
    }
}

/// Serializes `form` values into the answer map for `questions`.
pub fn build_question_answers(
    questions: &[QuestionField],
    form: &QuestionFormState,
) -> BTreeMap<String, Value> {
    let mut answers = BTreeMap::new();

    for field in questions {
        let Some(input) = form.fields.get(&field.id) else {
            continue;
        };

        match (field.input_type, input) {
            (
                QuestionFieldType::SingleSelect,
                QuestionFieldInput::SingleSelect {
                    selected: Some(sel),
                    other_text,
                },
            ) => {
                if sel == OTHER_OPTION_SENTINEL {
                    let trimmed = other_text.trim();
                    if !trimmed.is_empty() {
                        let target_id = field.other_field_id.as_ref().unwrap_or(&field.id).clone();
                        answers.insert(target_id, Value::String(trimmed.to_string()));
                    }
                } else if !sel.is_empty() {
                    answers.insert(field.id.clone(), Value::String(sel.clone()));
                }
            }
            (
                QuestionFieldType::MultiSelect,
                QuestionFieldInput::MultiSelect {
                    selected,
                    use_other,
                    other_text,
                },
            ) => {
                let selected_set: HashSet<&str> = selected.iter().map(String::as_str).collect();

                let mut values: Vec<Value> = field
                    .options
                    .iter()
                    .filter(|opt| selected_set.contains(opt.id.as_str()))
                    .map(|opt| Value::String(opt.id.clone()))
                    .collect();

                let mut separate_other_written = false;

                if *use_other {
                    let trimmed = other_text.trim();

                    if !trimmed.is_empty() {
                        if let Some(other_id) = &field.other_field_id {
                            answers.insert(other_id.clone(), Value::String(trimmed.to_string()));
                            separate_other_written = true;
                        } else {
                            values.push(Value::String(trimmed.to_string()));
                        }
                    }
                }

                if !values.is_empty() || (field.required && !separate_other_written) {
                    answers.insert(field.id.clone(), Value::Array(values));
                }
            }
            (QuestionFieldType::Boolean, QuestionFieldInput::Boolean { value: Some(val) }) => {
                answers.insert(field.id.clone(), Value::Bool(*val));
            }
            (QuestionFieldType::Text, QuestionFieldInput::Text { value }) => {
                let text = value.trim().to_string();
                if !text.is_empty() || field.required {
                    answers.insert(field.id.clone(), Value::String(text));
                }
            }
            (
                QuestionFieldType::Integer,
                QuestionFieldInput::Integer { value } | QuestionFieldInput::Number { value },
            ) => {
                if let Ok(parsed) = value.trim().parse::<i64>() {
                    answers.insert(field.id.clone(), Value::Number(Number::from(parsed)));
                }
            }
            (
                QuestionFieldType::Number,
                QuestionFieldInput::Number { value } | QuestionFieldInput::Integer { value },
            ) => {
                if let Ok(parsed) = value.trim().parse::<f64>()
                    && let Some(number) = Number::from_f64(parsed)
                {
                    answers.insert(field.id.clone(), Value::Number(number));
                }
            }
            _ => {}
        }
    }

    answers
}

fn validate_text_length(field: &QuestionField, text: &str) -> QuestionFieldValidationResult {
    if text.is_empty() {
        return QuestionFieldValidationResult::unanswered(field.required);
    }
    if let Some(min) = field.min_length
        && text.chars().count() < min as usize
    {
        return QuestionFieldValidationResult::answered_err(QuestionFieldError::MinLength { min });
    }

    QuestionFieldValidationResult::answered_ok()
}

#[cfg(test)]
mod tests {
    use std::slice;

    use nmd_protocol::chat::QuestionOption;
    use serde_json::json;

    use super::*;

    fn option(id: &str, label: &str) -> QuestionOption {
        QuestionOption {
            id: id.to_string(),
            label: label.to_string(),
            description: None,
            recommended: None,
        }
    }

    fn base_field(id: &str, input_type: QuestionFieldType) -> QuestionField {
        QuestionField {
            id: id.to_string(),
            header: None,
            prompt: format!("Prompt for {id}"),
            input_type,
            options: Vec::new(),
            required: true,
            allow_other: false,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        }
    }

    #[test]
    fn seeds_defaults_across_all_six_field_types() {
        let questions = vec![
            QuestionField {
                default_value: Some("  opt_a ".to_string()),
                options: vec![option("opt_a", "A"), option("opt_b", "B")],
                ..base_field("single", QuestionFieldType::SingleSelect)
            },
            QuestionField {
                default_value: Some("mac, ios, mac".to_string()),
                options: vec![option("mac", "Mac"), option("ios", "iOS")],
                ..base_field("multi", QuestionFieldType::MultiSelect)
            },
            QuestionField {
                default_value: Some("YES".to_string()),
                ..base_field("flag", QuestionFieldType::Boolean)
            },
            QuestionField {
                default_value: Some("42".to_string()),
                ..base_field("count", QuestionFieldType::Integer)
            },
            QuestionField {
                default_value: Some("3.5".to_string()),
                ..base_field("ratio", QuestionFieldType::Number)
            },
            QuestionField {
                default_value: Some("hello".to_string()),
                ..base_field("note", QuestionFieldType::Text)
            },
        ];

        let form = QuestionFormState::from_fields(&questions);
        let report = form.validate(&questions);
        assert!(report.all_valid);
        assert_eq!(report.answered_count, 6);
        assert_eq!(report.first_invalid_index, None);

        let answers = form.build_answers(&questions);
        assert_eq!(answers.get("single"), Some(&json!("opt_a")));
        assert_eq!(answers.get("multi"), Some(&json!(["mac", "ios"])));
        assert_eq!(answers.get("flag"), Some(&json!(true)));
        assert_eq!(answers.get("count"), Some(&json!(42)));
        assert_eq!(answers.get("ratio"), Some(&json!(3.5)));
        assert_eq!(answers.get("note"), Some(&json!("hello")));
    }

    #[test]
    fn single_select_other_text_never_clobbers_regular_choice() {
        let field = QuestionField {
            options: vec![option("a", "A"), option("b", "B")],
            allow_other: true,
            min_length: Some(3),
            ..base_field("choice", QuestionFieldType::SingleSelect)
        };

        let mut form = QuestionFormState::from_fields(slice::from_ref(&field));

        form.fields.insert(
            "choice".to_string(),
            QuestionFieldInput::SingleSelect {
                selected: Some("a".to_string()),
                other_text: "stale custom text".to_string(),
            },
        );

        let answers = form.build_answers(slice::from_ref(&field));
        assert_eq!(answers.get("choice"), Some(&json!("a")));

        form.fields.insert(
            "choice".to_string(),
            QuestionFieldInput::SingleSelect {
                selected: Some(OTHER_OPTION_SENTINEL.to_string()),
                other_text: "ab".to_string(),
            },
        );

        let short_res = validate_question_field(&field, form.fields.get("choice"));
        assert!(!short_res.valid);
        assert_eq!(
            short_res.error,
            Some(QuestionFieldError::MinLength { min: 3 })
        );

        form.fields.insert(
            "choice".to_string(),
            QuestionFieldInput::SingleSelect {
                selected: Some(OTHER_OPTION_SENTINEL.to_string()),
                other_text: "custom".to_string(),
            },
        );

        assert!(validate_question_field(&field, form.fields.get("choice")).valid);
        let other_answers = form.build_answers(slice::from_ref(&field));
        assert_eq!(other_answers.get("choice"), Some(&json!("custom")));
    }

    #[test]
    fn validates_multi_select_bounds_and_other_field_id_routing() {
        let field = QuestionField {
            options: vec![option("a", "A"), option("b", "B"), option("c", "C")],
            allow_other: true,
            other_field_id: Some("picked_other".to_string()),
            min_items: Some(2),
            max_items: Some(2),
            ..base_field("picked", QuestionFieldType::MultiSelect)
        };

        let mut form = QuestionFormState::default();

        form.fields.insert(
            "picked".to_string(),
            QuestionFieldInput::MultiSelect {
                selected: vec!["a".to_string()],
                use_other: false,
                other_text: String::new(),
            },
        );

        assert_eq!(
            validate_question_field(&field, form.fields.get("picked")).error,
            Some(QuestionFieldError::MinItems { min: 2 })
        );

        form.fields.insert(
            "picked".to_string(),
            QuestionFieldInput::MultiSelect {
                selected: vec!["c".to_string(), "a".to_string()],
                use_other: true,
                other_text: "extra".to_string(),
            },
        );

        assert_eq!(
            validate_question_field(&field, form.fields.get("picked")).error,
            Some(QuestionFieldError::MaxItems { max: 2 })
        );

        form.fields.insert(
            "picked".to_string(),
            QuestionFieldInput::MultiSelect {
                selected: vec!["c".to_string()],
                use_other: true,
                other_text: "  Linux ".to_string(),
            },
        );

        assert!(validate_question_field(&field, form.fields.get("picked")).valid);
        let answers = form.build_answers(slice::from_ref(&field));
        assert_eq!(answers.get("picked"), Some(&json!(["c"])));
        assert_eq!(answers.get("picked_other"), Some(&json!("Linux")));
    }

    #[test]
    fn validates_text_integer_number_and_boolean_constraints() {
        let int_field = base_field("int_f", QuestionFieldType::Integer);
        let num_field = base_field("num_f", QuestionFieldType::Number);
        let text_field = QuestionField {
            min_length: Some(4),
            ..base_field("txt_f", QuestionFieldType::Text)
        };
        let bool_field = QuestionField {
            required: false,
            ..base_field("bool_f", QuestionFieldType::Boolean)
        };

        assert_eq!(
            validate_question_field(
                &int_field,
                Some(&QuestionFieldInput::Integer {
                    value: "3.14".to_string()
                })
            )
            .error,
            Some(QuestionFieldError::InvalidInteger)
        );
        assert_eq!(
            validate_question_field(
                &num_field,
                Some(&QuestionFieldInput::Number {
                    value: "NaN".to_string()
                })
            )
            .error,
            Some(QuestionFieldError::InvalidNumber)
        );
        assert_eq!(
            validate_question_field(
                &text_field,
                Some(&QuestionFieldInput::Text {
                    value: "  hi ".to_string()
                })
            )
            .error,
            Some(QuestionFieldError::MinLength { min: 4 })
        );
        assert!(
            validate_question_field(
                &bool_field,
                Some(&QuestionFieldInput::Boolean { value: None })
            )
            .valid
        );
    }
}
