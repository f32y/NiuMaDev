//! DSH waterfall approval and user-question request parsing and outcome builders.

use nmd_agent_core::agent_client::{PermissionDecision, QuestionDecision};
use nmd_agent_core::mcp_approvals::extract_mcp_target_from_tool_and_input;
use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{
    PermissionOption, PermissionOptionType, PermissionPrompt, QuestionField, QuestionFieldType,
    QuestionOption, QuestionPrompt, QuestionPromptSource,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::tools::{ParsedDshToolCall, classify_dsh_tool_kind};

#[derive(Clone, Debug)]
pub struct DshQuestionSpec {
    pub id: String,
    pub options: Vec<(String, String)>,
    pub multi_select: bool,
}

pub enum DshNormalizedWaterfall {
    Approval(PermissionPrompt),
    UserQuestions {
        prompt: QuestionPrompt,
        specs: Vec<DshQuestionSpec>,
    },
    Unsupported,
}

pub fn normalize_dsh_waterfall_request(
    event: &str,
    event_id: &str,
    request: &Value,
    cached_tool_call: Option<&ParsedDshToolCall>,
) -> DshNormalizedWaterfall {
    let Some(obj) = request.as_object() else {
        return DshNormalizedWaterfall::Unsupported;
    };

    match event {
        "approval/request" => {
            let tool_name = obj
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool");

            let tool_call_id = obj
                .get("callId")
                .and_then(Value::as_str)
                .filter(|val| !val.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("approval-{event_id}"));

            let tool_kind = cached_tool_call
                .map(|tc| tc.tool_type)
                .unwrap_or_else(|| classify_dsh_tool_kind(&tool_name.to_ascii_lowercase()));
            let base_title = cached_tool_call
                .map(|tc| tc.title.as_str())
                .unwrap_or(tool_name);

            let reason = obj
                .get("displayReason")
                .and_then(resolve_localized_text)
                .or_else(|| {
                    obj.get("reason")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                });

            let title = match reason {
                Some(r) => format!("{base_title} - {r}"),
                None => base_title.to_string(),
            };

            let mcp_target = extract_mcp_target_from_tool_and_input(
                tool_name,
                obj.get("arguments").or_else(|| obj.get("input")),
            );

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(tool_call_id),
                title,
                tool_type: tool_kind,
                is_question: false,
                raw_input_preview: None,
                options: vec![
                    PermissionOption {
                        option_id: "allow-once".to_string(),
                        name: "Allow once".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "reject-once".to_string(),
                        name: "Reject".to_string(),
                        option_type: PermissionOptionType::RejectOnce,
                        warning: None,
                    },
                ],
                subagent_id: None,
                subagent_label: None,
                mcp_target,
            };

            DshNormalizedWaterfall::Approval(prompt)
        }
        "user-questions/request" => parse_dsh_user_questions_request(obj),
        _ => DshNormalizedWaterfall::Unsupported,
    }
}

pub fn build_dsh_approval_outcome(decision: PermissionDecision) -> Value {
    let outcome = match decision {
        PermissionDecision::Selected { option_id } if option_id == "allow-once" => "allowed-once",
        PermissionDecision::Selected { .. } => "rejected",
        PermissionDecision::Cancelled => "cancelled",
    };

    json!({
        "kind": "result",
        "value": outcome,
    })
}

pub fn build_dsh_user_question_outcome(
    decision: QuestionDecision,
    specs: &[DshQuestionSpec],
) -> Value {
    match decision {
        QuestionDecision::Accepted { answers } => {
            let mut answer_items = Vec::new();

            for spec in specs {
                let raw = answers.get(&spec.id);
                let mut selected_labels = Vec::new();
                let mut custom: Option<String> = None;

                if let Some(value) = raw {
                    match value {
                        Value::String(text) => {
                            let trimmed = text.trim();

                            if let Some((_, label)) = spec
                                .options
                                .iter()
                                .find(|(id, lbl)| id == trimmed || lbl == trimmed)
                            {
                                selected_labels.push(label.clone());
                            } else if !trimmed.is_empty() {
                                custom = Some(trimmed.to_string());
                            }
                        }
                        Value::Array(items) => {
                            for item in items {
                                if let Some(s) = item.as_str() {
                                    let trimmed = s.trim();

                                    if let Some((_, label)) = spec
                                        .options
                                        .iter()
                                        .find(|(id, lbl)| id == trimmed || lbl == trimmed)
                                    {
                                        if !selected_labels.contains(label) {
                                            selected_labels.push(label.clone());
                                        }
                                    } else if !trimmed.is_empty() && custom.is_none() {
                                        custom = Some(trimmed.to_string());
                                    }

                                    if !spec.multi_select && !selected_labels.is_empty() {
                                        break;
                                    }
                                }
                            }
                        }
                        other if !other.is_null() => {
                            custom = Some(other.to_string());
                        }
                        _ => {}
                    }
                }

                let mut entry = Map::new();
                entry.insert("id".to_string(), Value::String(spec.id.clone()));
                entry.insert(
                    "selected".to_string(),
                    Value::Array(selected_labels.into_iter().map(Value::String).collect()),
                );

                if let Some(custom_text) = custom {
                    entry.insert("custom".to_string(), Value::String(custom_text));
                }

                answer_items.push(Value::Object(entry));
            }

            json!({
                "kind": "result",
                "value": { "answers": answer_items },
            })
        }
        QuestionDecision::Declined | QuestionDecision::Cancelled => json!({
            "kind": "rejected",
            "error": {
                "name": "UserQuestionError",
                "code": "ASK_CANCELLED",
                "message": "Question cancelled by user",
            },
        }),
    }
}

pub(super) fn parse_dsh_user_questions_request(obj: &Map<String, Value>) -> DshNormalizedWaterfall {
    let Some(raw_questions) = obj.get("questions").and_then(Value::as_array) else {
        return DshNormalizedWaterfall::Unsupported;
    };

    let mut fields = Vec::new();
    let mut specs = Vec::new();
    let mut top_message = None;

    for raw in raw_questions {
        let Some(item) = raw.as_object() else {
            continue;
        };
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };

        let intent = item.get("intent").and_then(Value::as_object);
        let intent_kind = intent.and_then(|i| i.get("kind")).and_then(Value::as_str);
        let is_approval = intent_kind == Some("approval");

        let base_prompt = if is_approval {
            intent
                .and_then(|i| i.get("display"))
                .and_then(|d| d.get("question"))
                .and_then(resolve_localized_text)
        } else {
            None
        }
        .or_else(|| {
            item.get("question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        });

        let Some(base_prompt) = base_prompt else {
            continue;
        };

        let detail = item
            .get("detail")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty());

        if intent_kind == Some("plan-review")
            && let Some(d) = detail
            && top_message.is_none()
        {
            top_message = Some(d.to_string());
        }

        let header = item
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| match intent_kind {
                Some("plan-review") => Some("Plan Review".to_string()),
                Some("approval") => Some("Approval".to_string()),
                _ => None,
            });

        let mut question_options = Vec::new();
        let mut spec_options = Vec::new();

        if let Some(opts) = item.get("options").and_then(Value::as_array) {
            for (idx, opt) in opts.iter().enumerate() {
                let Some(opt_obj) = opt.as_object() else {
                    continue;
                };
                let Some(label) = opt_obj
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                else {
                    continue;
                };

                let opt_id = format!("opt_{idx}");

                let description = opt_obj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);

                spec_options.push((opt_id.clone(), label.to_string()));

                question_options.push(QuestionOption {
                    id: opt_id,
                    label: label.to_string(),
                    description,
                    recommended: None,
                });
            }
        }

        let multi_select = !is_approval
            && item.get("multiSelect").and_then(Value::as_bool) == Some(true)
            && !question_options.is_empty();
        let allow_other = !is_approval || question_options.is_empty();

        let input_kind = if question_options.is_empty() {
            QuestionFieldType::Text
        } else if multi_select {
            QuestionFieldType::MultiSelect
        } else {
            QuestionFieldType::SingleSelect
        };

        specs.push(DshQuestionSpec {
            id: id.to_string(),
            options: spec_options,
            multi_select,
        });

        fields.push(QuestionField {
            id: id.to_string(),
            header,
            prompt: base_prompt,
            input_type: input_kind,
            options: question_options,
            required: true,
            allow_other,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    if fields.is_empty() {
        return DshNormalizedWaterfall::Unsupported;
    }

    let prompt = QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode: Default::default(),
        source_message_id: None,
        tool_call_id: None,
        message: top_message,
        questions: fields,
        subagent_id: None,
        subagent_label: None,
    };

    DshNormalizedWaterfall::UserQuestions { prompt, specs }
}

pub(super) fn resolve_localized_text(val: &Value) -> Option<String> {
    let obj = val.as_object()?;

    if let Some(en) = obj
        .get("en")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return Some(en.to_string());
    }

    obj.values()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|v| !v.is_empty())
        .map(str::to_string)
}
