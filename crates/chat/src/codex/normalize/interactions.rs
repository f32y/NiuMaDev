//! Codex server request normalization (approvals, user input, MCP elicitation) and responses.

use std::collections::BTreeMap;

use nmd_base::id::ToolCallId;
use nmd_protocol::chat::{
    PermissionOption, PermissionOptionKind, PermissionPrompt, QuestionField, QuestionFieldKind,
    QuestionOption, QuestionPrompt, QuestionPromptSource, ToolCallKind, UrlPrompt,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::MAX_RAW_INPUT_PREVIEW_CHARS;
use crate::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use crate::normalize_common::{
    ParsedMcpElicitation, parse_mcp_elicitation_request, truncate_chars, truncate_single_line,
};

pub enum CodexNormalizedServerRequest {
    Permission {
        prompt: PermissionPrompt,
        decision_map: BTreeMap<String, Value>,
        kind: CodexApprovalKind,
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
pub enum CodexApprovalKind {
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
                tool_kind: ToolCallKind::Execute,
                is_question: false,
                raw_input_preview: Some(truncate_chars(command, MAX_RAW_INPUT_PREVIEW_CHARS)),
                options: vec![
                    PermissionOption {
                        option_id: "accept".to_string(),
                        name: "Allow once".to_string(),
                        kind: PermissionOptionKind::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "accept_session".to_string(),
                        name: "Allow for session".to_string(),
                        kind: PermissionOptionKind::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        kind: PermissionOptionKind::RejectOnce,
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
                kind: CodexApprovalKind::CommandOrFile,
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
                tool_kind: ToolCallKind::Edit,
                is_question: false,
                raw_input_preview: obj
                    .get("grantRoot")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                options: vec![
                    PermissionOption {
                        option_id: "accept".to_string(),
                        name: "Allow once".to_string(),
                        kind: PermissionOptionKind::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "accept_session".to_string(),
                        name: "Allow for session".to_string(),
                        kind: PermissionOptionKind::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        kind: PermissionOptionKind::RejectOnce,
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
                kind: CodexApprovalKind::CommandOrFile,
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
                tool_kind: ToolCallKind::Other,
                is_question: false,
                raw_input_preview: serde_json::to_string_pretty(&requested_permissions)
                    .ok()
                    .map(|val| truncate_chars(&val, MAX_RAW_INPUT_PREVIEW_CHARS)),
                options: vec![
                    PermissionOption {
                        option_id: "allow_turn".to_string(),
                        name: "Allow for turn".to_string(),
                        kind: PermissionOptionKind::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "allow_session".to_string(),
                        name: "Allow for session".to_string(),
                        kind: PermissionOptionKind::AllowAlways,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "decline".to_string(),
                        name: "Deny".to_string(),
                        kind: PermissionOptionKind::RejectOnce,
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
                kind: CodexApprovalKind::Permissions {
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
    kind: &CodexApprovalKind,
) -> Value {
    match kind {
        CodexApprovalKind::CommandOrFile => match decision {
            PermissionDecision::Selected { option_id } => {
                let mapped = decision_map
                    .get(&option_id)
                    .cloned()
                    .unwrap_or_else(|| Value::String("decline".to_string()));

                json!({ "decision": mapped })
            }
            PermissionDecision::Cancelled => json!({ "decision": "cancel" }),
        },
        CodexApprovalKind::Permissions {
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
            QuestionFieldKind::Text
        } else {
            QuestionFieldKind::SingleSelect
        };

        question_ids.push(id.clone());

        fields.push(QuestionField {
            id,
            header,
            prompt,
            input_kind,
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

    let prompt = QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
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
