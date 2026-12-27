//! ACP permission and elicitation request/response normalizers.

use std::collections::BTreeMap;

use agent_client_protocol::v1::schema as acp;
use nmd_agent_core::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use nmd_agent_core::normalize_common::{parse_json_schema_form_fields, validate_http_url_host};
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{
    McpPermissionTarget, PermissionOption, PermissionOptionType, PermissionPrompt, QuestionPrompt,
    QuestionPromptSource, UrlPrompt,
};
use serde_json::Value;
use uuid::Uuid;

use crate::acp::normalize::MAX_RAW_INPUT_PREVIEW_CHARS;
use crate::acp::normalize::tools::{extract_mcp_target_from_acp_fields, normalize_tool_kind};
use crate::acp::presets::cognition::extract_meta_subagent_id;

pub fn normalize_permission_request(request: &acp::RequestPermissionRequest) -> PermissionPrompt {
    let raw_tool = serde_json::to_value(&request.tool_call).unwrap_or(Value::Null);
    let fields = raw_tool.as_object();

    let tool_call_id = request.tool_call.tool_call_id.to_string();

    let title = fields
        .and_then(|obj| obj.get("title"))
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "Permission requested".to_string());

    let tool_kind = normalize_tool_kind(
        fields
            .and_then(|obj| obj.get("kind"))
            .and_then(Value::as_str),
    );

    let raw_input_preview = fields.and_then(|obj| obj.get("rawInput")).and_then(|raw| {
        if raw.is_null() {
            return None;
        }

        let formatted = match raw {
            Value::String(text) => text.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
        };

        let trimmed = formatted.trim();

        if trimmed.is_empty() {
            None
        } else {
            Some(truncate_chars_plain(trimmed, MAX_RAW_INPUT_PREVIEW_CHARS))
        }
    });

    let options = request
        .options
        .iter()
        .map(|opt| PermissionOption {
            option_id: opt.option_id.to_string(),
            name: opt.name.clone(),
            option_type: match opt.kind {
                acp::PermissionOptionKind::AllowOnce => PermissionOptionType::AllowOnce,
                acp::PermissionOptionKind::AllowAlways => PermissionOptionType::AllowAlways,
                acp::PermissionOptionKind::RejectOnce => PermissionOptionType::RejectOnce,
                acp::PermissionOptionKind::RejectAlways => PermissionOptionType::RejectAlways,
                _ => PermissionOptionType::Other,
            },
            warning: None,
        })
        .collect();

    let request_meta = serde_json::to_value(request)
        .ok()
        .and_then(|val| val.get("_meta").and_then(Value::as_object).cloned());

    let subagent_id = fields
        .and_then(|obj| obj.get("_meta"))
        .and_then(Value::as_object)
        .and_then(|meta| extract_meta_subagent_id(Some(meta)))
        .or_else(|| extract_meta_subagent_id(request_meta.as_ref()));

    let mcp_target = extract_mcp_target_from_acp_fields(fields, request_meta.as_ref());

    PermissionPrompt {
        permission_request_id: Uuid::new_v4().to_string(),
        tool_call_id: ToolCallId::from(tool_call_id),
        title,
        tool_type: tool_kind,
        is_question: false,
        raw_input_preview,
        options,
        subagent_id,
        subagent_label: None,
        mcp_target,
    }
}

pub(crate) fn extract_mcp_target_from_session_update(
    params: &Value,
) -> Option<(ToolCallId, McpPermissionTarget)> {
    let update = params.get("update").and_then(Value::as_object)?;
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;

    if kind != "tool_call" && kind != "tool_call_update" {
        return None;
    }

    let tool_call_id = update
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    let target = extract_mcp_target_from_acp_fields(Some(update), None)?;
    Some((ToolCallId::from(tool_call_id), target))
}

pub fn build_permission_response(decision: PermissionDecision) -> acp::RequestPermissionResponse {
    let outcome = match decision {
        PermissionDecision::Selected { option_id } => acp::RequestPermissionOutcome::Selected(
            acp::SelectedPermissionOutcome::new(acp::PermissionOptionId::new(option_id)),
        ),
        PermissionDecision::Cancelled => acp::RequestPermissionOutcome::Cancelled,
    };

    acp::RequestPermissionResponse::new(outcome)
}

pub enum NormalizedElicitation {
    Form(QuestionPrompt),
    Url(UrlPrompt),
    Unsupported,
}

pub fn normalize_elicitation_request(
    request: &acp::CreateElicitationRequest,
) -> NormalizedElicitation {
    let tool_call_id = extract_elicitation_tool_call_id(request.scope());
    let subagent_id = serde_json::to_value(request)
        .ok()
        .and_then(|val| val.get("_meta").and_then(Value::as_object).cloned())
        .and_then(|meta| extract_meta_subagent_id(Some(&meta)));

    match &request.mode {
        acp::ElicitationMode::Form(form) => {
            let schema_json = serde_json::to_value(&form.requested_schema).unwrap_or(Value::Null);
            let fields = parse_json_schema_form_fields(&schema_json);

            if fields.is_empty() {
                return NormalizedElicitation::Unsupported;
            }

            NormalizedElicitation::Form(QuestionPrompt {
                question_request_id: Uuid::new_v4().to_string(),
                source: QuestionPromptSource::ElicitationForm,
                delivery_mode: Default::default(),
                source_message_id: None,
                tool_call_id,
                message: (!request.message.trim().is_empty()).then(|| request.message.clone()),
                questions: fields,
                subagent_id,
                subagent_label: None,
            })
        }
        acp::ElicitationMode::Url(url_mode) => {
            let Some(display_host) = validate_http_url_host(&url_mode.url) else {
                return NormalizedElicitation::Unsupported;
            };

            NormalizedElicitation::Url(UrlPrompt {
                elicitation_request_id: Uuid::new_v4().to_string(),
                elicitation_id: url_mode.elicitation_id.to_string(),
                tool_call_id,
                message: request.message.clone(),
                url: url_mode.url.clone(),
                display_host,
                subagent_id,
                subagent_label: None,
            })
        }
        _ => NormalizedElicitation::Unsupported,
    }
}

pub fn build_question_elicitation_response(
    decision: QuestionDecision,
) -> acp::CreateElicitationResponse {
    let action = match decision {
        QuestionDecision::Accepted { answers } => {
            let mut content = BTreeMap::new();

            for (key, value) in answers {
                if let Some(converted) = json_to_elicitation_value(&value) {
                    content.insert(key, converted);
                }
            }

            acp::ElicitationAction::Accept(acp::ElicitationAcceptAction::new().content(content))
        }
        QuestionDecision::Declined => acp::ElicitationAction::Decline,
        QuestionDecision::Cancelled => acp::ElicitationAction::Cancel,
    };

    acp::CreateElicitationResponse::new(action)
}

pub fn build_url_elicitation_response(decision: UrlDecision) -> acp::CreateElicitationResponse {
    let action = match decision {
        UrlDecision::Accepted => {
            acp::ElicitationAction::Accept(acp::ElicitationAcceptAction::new())
        }
        UrlDecision::Declined => acp::ElicitationAction::Decline,
        UrlDecision::Cancelled => acp::ElicitationAction::Cancel,
    };

    acp::CreateElicitationResponse::new(action)
}

fn extract_elicitation_tool_call_id(scope: &acp::ElicitationScope) -> Option<ToolCallId> {
    let raw = serde_json::to_value(scope).ok()?;
    raw.get("toolCallId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(ToolCallId::from)
}

fn json_to_elicitation_value(value: &Value) -> Option<acp::ElicitationContentValue> {
    match value {
        Value::String(s) => Some(acp::ElicitationContentValue::String(s.clone())),
        Value::Bool(b) => Some(acp::ElicitationContentValue::Boolean(*b)),
        Value::Number(n) => {
            if let Some(int_val) = n.as_i64() {
                Some(acp::ElicitationContentValue::Integer(int_val))
            } else {
                n.as_f64().map(acp::ElicitationContentValue::Number)
            }
        }
        Value::Array(items) => {
            let strings: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect();
            Some(acp::ElicitationContentValue::StringArray(strings))
        }
        _ => None,
    }
}
