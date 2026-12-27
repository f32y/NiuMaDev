//! Codex server request normalization (approvals, user input, MCP elicitation) and responses.

use std::collections::BTreeMap;

use nmd_agent_core::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use nmd_agent_core::json_serde::{lenient_opt_bool, lossy_vec, parse_map_ref, parse_value_ref};
use nmd_agent_core::normalize_common::{
    ParsedMcpElicitation, build_question_field, encode_mcp_elicitation_question_response,
    encode_mcp_elicitation_url_response, parse_labeled_question_options,
    parse_mcp_elicitation_request, standard_permission_options, truncate_chars,
    truncate_single_line,
};
use nmd_agent_core::utils::extract_str_any;
use nmd_base::id::ToolCallId;
use nmd_chat_core::{build_async_question_prompt, parse_async_question_reply_message};
use nmd_protocol::chat::{
    PermissionPrompt, QuestionField, QuestionFieldType, QuestionOption, QuestionPrompt,
    QuestionPromptDeliveryMode, QuestionPromptSource, ToolCallType, UrlPrompt,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::MAX_RAW_INPUT_PREVIEW_CHARS;

/// Parses Codex `request_user_input_async` `questions` payloads (`[{ title, options? }]`) into
/// normalized `QuestionField`s. Returns `None` if empty or malformed.
pub fn parse_codex_async_question_fields(raw_questions: &Value) -> Option<Vec<QuestionField>> {
    let entries = raw_questions.as_array()?;

    if entries.is_empty() {
        return None;
    }

    let mut fields = Vec::with_capacity(entries.len());

    for (idx, entry) in entries.iter().enumerate() {
        let obj = entry.as_object()?;

        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .filter(|val| !val.trim().is_empty())?
            .to_string();

        let options = match obj.get("options") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(raw_opts)) => {
                if raw_opts.is_empty() {
                    return None;
                }

                let mut parsed = Vec::with_capacity(raw_opts.len().min(32));

                for opt in raw_opts.iter().take(32) {
                    let label = opt
                        .as_str()
                        .map(str::trim)
                        .filter(|val| !val.is_empty())?
                        .to_string();

                    parsed.push(QuestionOption {
                        id: label.clone(),
                        label,
                        description: None,
                        recommended: None,
                    });
                }

                parsed
            }
            Some(_) => return None,
        };

        let input_kind = if options.is_empty() {
            QuestionFieldType::Text
        } else {
            QuestionFieldType::SingleSelect
        };

        fields.push(QuestionField {
            id: format!("q_{idx}"),
            header: None,
            prompt: title,
            input_type: input_kind,
            options,
            required: true,
            allow_other: true,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    Some(fields)
}

/// Formats normalized async `QuestionField`s into Codex's standard fallback message text.
pub fn format_codex_async_question_fields_text(fields: &[QuestionField]) -> String {
    fields
        .iter()
        .map(|field| {
            let mut lines = vec![field.prompt.clone()];
            for opt in &field.options {
                lines.push(format!("- {}", opt.label));
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub enum CodexNormalizedServerRequest {
    Permission {
        prompt: PermissionPrompt,
        decision_map: BTreeMap<String, Value>,
        ty: CodexApprovalType,
    },
    UserInput {
        prompt: QuestionPrompt,
        question_ids: Vec<String>,
    },
    McpElicitationForm(QuestionPrompt),
    McpElicitationUrl(UrlPrompt),
    Unsupported,
}

#[derive(Clone, Debug)]
pub enum CodexApprovalType {
    CommandOrFile,
    Permissions { requested_permissions: Value },
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexApprovalParamsDto {
    item_id: Option<String>,
    call_id: Option<String>,
    command: Option<String>,
    reason: Option<String>,
    grant_root: Option<String>,
    permissions: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexUserInputRequestDto {
    item_id: Option<String>,
    #[serde(deserialize_with = "lenient_opt_bool")]
    is_blocking: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CodexUserInputQuestionDto {
    id: Option<String>,
    question: Option<String>,
    header: Option<String>,
    #[serde(deserialize_with = "lenient_opt_bool")]
    is_other: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexUserContentBlockDto {
    #[serde(rename = "type")]
    block_type: Option<String>,
    text: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexUserMessageItemDto {
    text: Option<String>,
    #[serde(deserialize_with = "lossy_vec")]
    content: Vec<CodexUserContentBlockDto>,
}

pub fn normalize_codex_server_request(
    method: &str,
    params: &Value,
) -> CodexNormalizedServerRequest {
    let Some(obj) = params.as_object() else {
        return CodexNormalizedServerRequest::Unsupported;
    };

    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            let dto = parse_map_ref::<CodexApprovalParamsDto>(obj).unwrap_or_default();
            let is_cmd = method == "item/commandExecution/requestApproval";

            let item_id = dto.item_id.or(dto.call_id).unwrap_or_else(|| {
                if is_cmd {
                    "cmd-approval".to_string()
                } else {
                    "file-approval".to_string()
                }
            });

            let (title, tool_type, raw_input_preview) = if is_cmd {
                let command = dto
                    .command
                    .as_deref()
                    .or(dto.reason.as_deref())
                    .unwrap_or("Execute shell command");

                (
                    format!("Run {}", truncate_single_line(command, 80)),
                    ToolCallType::Execute,
                    Some(truncate_chars(command, MAX_RAW_INPUT_PREVIEW_CHARS)),
                )
            } else {
                let reason = dto.reason.as_deref().unwrap_or("Apply file edits");

                (
                    truncate_chars(reason, 80),
                    ToolCallType::Edit,
                    dto.grant_root,
                )
            };

            let decision_map = BTreeMap::from([
                ("accept".to_string(), Value::String("accept".to_string())),
                (
                    "accept_session".to_string(),
                    Value::String("acceptForSession".to_string()),
                ),
                ("decline".to_string(), Value::String("decline".to_string())),
            ]);

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(item_id),
                title,
                tool_type,
                is_question: false,
                raw_input_preview,
                options: standard_permission_options(
                    ("accept", "Allow once"),
                    Some(("accept_session", "Allow for session")),
                    ("decline", "Deny"),
                ),
                subagent_id: None,
                subagent_label: None,
                mcp_target: None,
            };

            CodexNormalizedServerRequest::Permission {
                prompt,
                decision_map,
                ty: CodexApprovalType::CommandOrFile,
            }
        }
        "item/permissions/requestApproval" => {
            let dto = parse_map_ref::<CodexApprovalParamsDto>(obj).unwrap_or_default();
            let item_id = dto.item_id.unwrap_or_else(|| "perm-approval".to_string());
            let reason = dto
                .reason
                .as_deref()
                .unwrap_or("Grant additional sandbox permissions");
            let requested_permissions =
                dto.permissions.unwrap_or_else(|| Value::Object(Map::new()));

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(item_id),
                title: truncate_chars(reason, 80),
                tool_type: ToolCallType::Other,
                is_question: false,
                raw_input_preview: serde_json::to_string_pretty(&requested_permissions)
                    .ok()
                    .map(|val| truncate_chars(&val, MAX_RAW_INPUT_PREVIEW_CHARS)),
                options: standard_permission_options(
                    ("allow_turn", "Allow for turn"),
                    Some(("allow_session", "Allow for session")),
                    ("decline", "Deny"),
                ),
                subagent_id: None,
                subagent_label: None,
                mcp_target: None,
            };

            CodexNormalizedServerRequest::Permission {
                prompt,
                decision_map: BTreeMap::new(),
                ty: CodexApprovalType::Permissions {
                    requested_permissions,
                },
            }
        }
        "item/tool/requestUserInput" => parse_codex_user_input_request(obj),
        "mcpServer/elicitation/request" => parse_codex_mcp_elicitation(obj),
        _ => CodexNormalizedServerRequest::Unsupported,
    }
}

pub fn build_codex_approval_response(
    decision: PermissionDecision,
    decision_map: &BTreeMap<String, Value>,
    ty: &CodexApprovalType,
) -> Value {
    match ty {
        CodexApprovalType::CommandOrFile => match decision {
            PermissionDecision::Selected { option_id } => {
                let mapped = decision_map
                    .get(&option_id)
                    .cloned()
                    .unwrap_or_else(|| Value::String("decline".to_string()));
                json!({ "decision": mapped })
            }
            PermissionDecision::Cancelled => json!({ "decision": "cancel" }),
        },
        CodexApprovalType::Permissions {
            requested_permissions,
        } => match decision {
            PermissionDecision::Selected { option_id } if option_id == "allow_turn" => json!({
                "permissions": requested_permissions,
                "scope": "turn",
            }),
            PermissionDecision::Selected { option_id } if option_id == "allow_session" => json!({
                "permissions": requested_permissions,
                "scope": "session",
            }),
            _ => json!({
                "permissions": {},
                "scope": "turn",
            }),
        },
    }
}

pub fn build_codex_user_input_response(
    decision: QuestionDecision,
    question_ids: &[String],
) -> Value {
    let mut answers_obj = Map::new();

    if let QuestionDecision::Accepted { answers } = decision {
        for qid in question_ids {
            if let Some(raw) = answers.get(qid) {
                let values: Vec<Value> = match raw {
                    Value::String(s) if !s.trim().is_empty() => vec![Value::String(s.clone())],
                    Value::Array(items) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| Value::String(s.to_string()))
                        .collect(),
                    other if !other.is_null() => vec![Value::String(other.to_string())],
                    _ => Vec::new(),
                };

                answers_obj.insert(qid.clone(), json!({ "answers": values }));
            }
        }
    }

    json!({ "answers": Value::Object(answers_obj) })
}

pub fn build_codex_mcp_question_response(decision: QuestionDecision) -> Value {
    encode_mcp_elicitation_question_response(decision, true)
}

pub fn build_codex_mcp_url_response(decision: UrlDecision) -> Value {
    encode_mcp_elicitation_url_response(decision, true)
}

fn parse_codex_user_input_request(obj: &Map<String, Value>) -> CodexNormalizedServerRequest {
    let Some(raw_questions) = obj.get("questions").and_then(Value::as_array) else {
        return CodexNormalizedServerRequest::Unsupported;
    };

    let req = parse_map_ref::<CodexUserInputRequestDto>(obj).unwrap_or_default();
    let mut fields = Vec::new();
    let mut question_ids = Vec::new();

    for (idx, raw) in raw_questions.iter().enumerate() {
        let Some(q) = parse_value_ref::<CodexUserInputQuestionDto>(raw) else {
            continue;
        };

        let id =
            q.id.filter(|val| !val.trim().is_empty())
                .unwrap_or_else(|| format!("q_{idx}"));
        let prompt = q.question.unwrap_or_else(|| id.clone());
        let (options, _) = parse_labeled_question_options(raw.get("options"), true, false);

        question_ids.push(id.clone());

        fields.push(build_question_field(
            id,
            q.header,
            prompt,
            options,
            false,
            q.is_other.unwrap_or(true),
        ));
    }

    if fields.is_empty() {
        return CodexNormalizedServerRequest::Unsupported;
    }

    let delivery_mode = if req.is_blocking.unwrap_or(true) {
        QuestionPromptDeliveryMode::Blocking
    } else {
        QuestionPromptDeliveryMode::Optional
    };

    let prompt = QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode,
        source_message_id: None,
        tool_call_id: req.item_id.map(ToolCallId::from),
        message: None,
        questions: fields,
        subagent_id: None,
        subagent_label: None,
    };

    CodexNormalizedServerRequest::UserInput {
        prompt,
        question_ids,
    }
}

/// Builds an async `QuestionPrompt` associated with a Codex `agentMessage` item ID.
pub fn build_codex_async_question_prompt(
    message_id: &str,
    questions: Vec<QuestionField>,
) -> QuestionPrompt {
    build_async_question_prompt(message_id, questions)
}

/// Extracts `(message_id, text, QuestionPrompt)` from a Codex `agentMessage` item with
/// `delivery: "async"` and non-empty `questions`.
pub fn parse_codex_async_question_message(
    item: &Map<String, Value>,
) -> Option<(String, String, QuestionPrompt)> {
    if item.get("delivery").and_then(Value::as_str) != Some("async") {
        return None;
    }

    let message_id = extract_str_any(item, &["id"])?;

    let raw_questions = item.get("questions")?;
    let fields = parse_codex_async_question_fields(raw_questions)?;
    let text = extract_str_any(item, &["text"])
        .unwrap_or_else(|| format_codex_async_question_fields_text(&fields));
    let prompt = build_codex_async_question_prompt(&message_id, fields);
    Some((message_id, text, prompt))
}

/// Extracts answered `questionItemId`s from a Codex `userMessage` item's `content` array when it
/// contains a `<send_user_message_question_reply>` block.
pub fn extract_codex_user_message_answered_ids(item: &Map<String, Value>) -> Vec<String> {
    let dto = parse_map_ref::<CodexUserMessageItemDto>(item).unwrap_or_default();
    let mut ids = Vec::new();

    if let Some(text) = dto.text.as_deref()
        && let Some(replies) = parse_async_question_reply_message(text)
    {
        ids.extend(replies.into_iter().map(|entry| entry.question_item_id));
    }

    for block in dto.content {
        if matches!(
            block.block_type.as_deref(),
            Some("text" | "input_text" | "inputText")
        ) && let Some(text) = block.text.as_deref()
            && let Some(replies) = parse_async_question_reply_message(text)
        {
            ids.extend(replies.into_iter().map(|entry| entry.question_item_id));
        }
    }

    ids
}

fn parse_codex_mcp_elicitation(obj: &Map<String, Value>) -> CodexNormalizedServerRequest {
    match parse_mcp_elicitation_request(obj) {
        ParsedMcpElicitation::Form(prompt) => {
            CodexNormalizedServerRequest::McpElicitationForm(prompt)
        }
        ParsedMcpElicitation::Url(prompt) => {
            CodexNormalizedServerRequest::McpElicitationUrl(prompt)
        }
        ParsedMcpElicitation::Unsupported => CodexNormalizedServerRequest::Unsupported,
    }
}
