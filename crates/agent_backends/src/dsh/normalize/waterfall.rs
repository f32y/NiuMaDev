//! DSH waterfall approval and user-question request parsing and outcome builders.

use nmd_agent_core::agent_client::{PermissionDecision, QuestionDecision};
use nmd_agent_core::json_serde::{
    default_on_error, lenient_bool, non_empty_trimmed, parse_map_ref, parse_value_ref,
};
use nmd_agent_core::mcp_approvals::extract_mcp_target_from_tool_and_input;
use nmd_agent_core::normalize_common::{
    build_question_field, parse_labeled_question_options, standard_permission_options,
};
use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{PermissionPrompt, QuestionPrompt, QuestionPromptSource};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::dsh::normalize::tools::{ParsedDshToolCall, classify_dsh_tool_kind};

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

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshApprovalRequestDto {
    tool_name: Option<String>,
    call_id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    reason: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DshQuestionIntentDisplayDto {
    question: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DshQuestionIntentDto {
    kind: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    display: Option<DshQuestionIntentDisplayDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DshUserQuestionItemDto {
    #[serde(deserialize_with = "non_empty_trimmed")]
    id: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    intent: Option<DshQuestionIntentDto>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    question: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    detail: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    header: Option<String>,
    #[serde(deserialize_with = "lenient_bool")]
    multi_select: bool,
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
            let dto = parse_map_ref::<DshApprovalRequestDto>(obj).unwrap_or_default();
            let tool_name = dto.tool_name.as_deref().unwrap_or("tool");
            let tool_call_id = dto
                .call_id
                .filter(|val| !val.trim().is_empty())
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
                .or(dto.reason);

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
                options: standard_permission_options(
                    ("allow-once", "Allow once"),
                    None,
                    ("reject-once", "Reject"),
                ),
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
        let Some(item) = parse_value_ref::<DshUserQuestionItemDto>(raw) else {
            continue;
        };
        let Some(id) = item.id else {
            continue;
        };

        let intent_kind = item.intent.as_ref().and_then(|i| i.kind.as_deref());
        let is_approval = intent_kind == Some("approval");

        let base_prompt = if is_approval {
            item.intent
                .as_ref()
                .and_then(|i| i.display.as_ref())
                .and_then(|d| d.question.as_ref())
                .and_then(resolve_localized_text)
        } else {
            None
        }
        .or(item.question);

        let Some(base_prompt) = base_prompt else {
            continue;
        };

        if intent_kind == Some("plan-review")
            && let Some(detail) = item.detail
            && top_message.is_none()
        {
            top_message = Some(detail);
        }

        let header = item.header.or_else(|| match intent_kind {
            Some("plan-review") => Some("Plan Review".to_string()),
            Some("approval") => Some("Approval".to_string()),
            _ => None,
        });

        let (question_options, spec_options) =
            parse_labeled_question_options(raw.get("options"), false, true);

        let multi_select = !is_approval && item.multi_select && !question_options.is_empty();
        let allow_other = !is_approval || question_options.is_empty();

        specs.push(DshQuestionSpec {
            id: id.clone(),
            options: spec_options,
            multi_select,
        });

        fields.push(build_question_field(
            id,
            header,
            base_prompt,
            question_options,
            multi_select,
            allow_other,
        ));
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
