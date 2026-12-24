//! Codex server request normalization (approvals, user input, MCP elicitation) and responses.

use std::collections::BTreeMap;

use nmd_base::id::ToolCallId;
use nmd_chat_core::{async_question_request_id, parse_async_question_reply_message};
use nmd_protocol::chat::{
    PermissionOption, PermissionOptionType, PermissionPrompt, QuestionField, QuestionFieldType,
    QuestionOption, QuestionPrompt, QuestionPromptDeliveryMode, QuestionPromptSource, ToolCallType,
    UrlPrompt,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::MAX_RAW_INPUT_PREVIEW_CHARS;
use crate::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use crate::normalize_common::{
    ParsedMcpElicitation, parse_mcp_elicitation_request, truncate_chars, truncate_single_line,
};
use crate::utils::extract_str_any;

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

pub fn normalize_codex_server_request(
    method: &str,
    params: &Value,
) -> CodexNormalizedServerRequest {
    let Some(obj) = params.as_object() else {
        return CodexNormalizedServerRequest::Unsupported;
    };

    match method {
        "item/commandExecution/requestApproval" => {
            let item_id = obj
                .get("itemId")
                .or_else(|| obj.get("callId"))
                .and_then(Value::as_str)
                .unwrap_or("cmd-approval");

            let command = obj
                .get("command")
                .and_then(Value::as_str)
                .or_else(|| obj.get("reason").and_then(Value::as_str))
                .unwrap_or("Execute shell command");

            let mut decision_map = BTreeMap::new();

            decision_map.insert("accept".to_string(), Value::String("accept".to_string()));

            decision_map.insert(
                "accept_session".to_string(),
                Value::String("acceptForSession".to_string()),
            );

            decision_map.insert("decline".to_string(), Value::String("decline".to_string()));

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(item_id),
                title: format!("Run {}", truncate_single_line(command, 80)),
                tool_type: ToolCallType::Execute,
                is_question: false,
                raw_input_preview: Some(truncate_chars(command, MAX_RAW_INPUT_PREVIEW_CHARS)),
                options: vec![
                    PermissionOption {
                        option_id: "accept".to_string(),
                        name: "Allow once".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "accept_session".to_string(),
                        name: "Allow for session".to_string(),
                        option_type: PermissionOptionType::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        option_type: PermissionOptionType::RejectOnce,
                        warning: None,
                    },
                ],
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
        "item/fileChange/requestApproval" => {
            let item_id = obj
                .get("itemId")
                .or_else(|| obj.get("callId"))
                .and_then(Value::as_str)
                .unwrap_or("file-approval");

            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Apply file edits");

            let mut decision_map = BTreeMap::new();

            decision_map.insert("accept".to_string(), Value::String("accept".to_string()));

            decision_map.insert(
                "accept_session".to_string(),
                Value::String("acceptForSession".to_string()),
            );

            decision_map.insert("decline".to_string(), Value::String("decline".to_string()));

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(item_id),
                title: truncate_chars(reason, 80),
                tool_type: ToolCallType::Edit,
                is_question: false,
                raw_input_preview: obj
                    .get("grantRoot")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                options: vec![
                    PermissionOption {
                        option_id: "accept".to_string(),
                        name: "Allow once".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "accept_session".to_string(),
                        name: "Allow for session".to_string(),
                        option_type: PermissionOptionType::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        option_type: PermissionOptionType::RejectOnce,
                        warning: None,
                    },
                ],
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
            let item_id = obj
                .get("itemId")
                .and_then(Value::as_str)
                .unwrap_or("perm-approval");

            let reason = obj
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Grant additional sandbox permissions");

            let requested_permissions = obj
                .get("permissions")
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(item_id),
                title: truncate_chars(reason, 80),
                tool_type: ToolCallType::Other,
                is_question: false,
                raw_input_preview: serde_json::to_string_pretty(&requested_permissions)
                    .ok()
                    .map(|val| truncate_chars(&val, MAX_RAW_INPUT_PREVIEW_CHARS)),
                options: vec![
                    PermissionOption {
                        option_id: "allow_turn".to_string(),
                        name: "Allow for turn".to_string(),
                        option_type: PermissionOptionType::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "allow_session".to_string(),
                        name: "Allow for session".to_string(),
                        option_type: PermissionOptionType::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        option_type: PermissionOptionType::RejectOnce,
                        warning: None,
                    },
                ],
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
    match decision {
        QuestionDecision::Accepted { answers } => {
            let content: Map<String, Value> = answers.into_iter().collect();

            json!({
                "action": "accept",
                "content": Value::Object(content),
                "_meta": Value::Null,
            })
        }
        QuestionDecision::Declined => json!({
            "action": "decline",
            "content": Value::Null,
            "_meta": Value::Null,
        }),
        QuestionDecision::Cancelled => json!({
            "action": "cancel",
            "content": Value::Null,
            "_meta": Value::Null,
        }),
    }
}

pub fn build_codex_mcp_url_response(decision: UrlDecision) -> Value {
    let action = match decision {
        UrlDecision::Accepted => "accept",
        UrlDecision::Declined => "decline",
        UrlDecision::Cancelled => "cancel",
    };

    json!({
        "action": action,
        "content": Value::Null,
        "_meta": Value::Null,
    })
}

fn parse_codex_user_input_request(obj: &Map<String, Value>) -> CodexNormalizedServerRequest {
    let Some(raw_questions) = obj.get("questions").and_then(Value::as_array) else {
        return CodexNormalizedServerRequest::Unsupported;
    };

    let mut fields = Vec::new();
    let mut question_ids = Vec::new();

    for (idx, raw) in raw_questions.iter().enumerate() {
        let Some(q) = raw.as_object() else {
            continue;
        };

        let id = q
            .get("id")
            .and_then(Value::as_str)
            .filter(|val| !val.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("q_{idx}"));

        let prompt = q
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();

        let header = q.get("header").and_then(Value::as_str).map(str::to_string);

        let options: Vec<QuestionOption> = q
            .get("options")
            .and_then(Value::as_array)
            .map(|opts| {
                opts.iter()
                    .filter_map(|opt| {
                        let opt_obj = opt.as_object()?;
                        let label = opt_obj.get("label")?.as_str()?.trim();

                        if label.is_empty() {
                            return None;
                        }

                        Some(QuestionOption {
                            id: label.to_string(),
                            label: label.to_string(),
                            description: opt_obj
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            recommended: None,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let input_kind = if options.is_empty() {
            QuestionFieldType::Text
        } else {
            QuestionFieldType::SingleSelect
        };

        question_ids.push(id.clone());

        fields.push(QuestionField {
            id,
            header,
            prompt,
            input_type: input_kind,
            options,
            required: true,
            allow_other: q.get("isOther").and_then(Value::as_bool).unwrap_or(true),
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    if fields.is_empty() {
        return CodexNormalizedServerRequest::Unsupported;
    }

    let is_blocking = obj
        .get("isBlocking")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let delivery_mode = if is_blocking {
        QuestionPromptDeliveryMode::Blocking
    } else {
        QuestionPromptDeliveryMode::Optional
    };

    let prompt = QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        delivery_mode,
        source_message_id: None,
        tool_call_id: obj
            .get("itemId")
            .and_then(Value::as_str)
            .map(ToolCallId::from),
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

/// Builds an async `QuestionPrompt` associated with a Codex `agentMessage` item ID.
pub fn build_codex_async_question_prompt(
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
    let mut ids = Vec::new();

    if let Some(text) = item.get("text").and_then(Value::as_str)
        && let Some(replies) = parse_async_question_reply_message(text)
    {
        ids.extend(replies.into_iter().map(|entry| entry.question_item_id));
    }

    if let Some(content) = item.get("content").and_then(Value::as_array) {
        for block in content {
            let Some(obj) = block.as_object() else {
                continue;
            };

            let block_type = obj.get("type").and_then(Value::as_str).unwrap_or("");

            if matches!(block_type, "text" | "input_text" | "inputText")
                && let Some(text) = obj.get("text").and_then(Value::as_str)
                && let Some(replies) = parse_async_question_reply_message(text)
            {
                ids.extend(replies.into_iter().map(|entry| entry.question_item_id));
            }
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
