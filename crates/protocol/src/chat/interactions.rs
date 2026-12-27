//! Permission, structured question, and URL elicitation prompts and decisions.

use std::collections::BTreeMap;

use nmd_base::id::{SubagentId, ToolCallId};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::chat::transcript::ToolCallType;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QuestionAnswerReceiptEntry {
    pub question: String,
    pub answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum QuestionAnswerRequestType {
    Form,
    Url,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionType {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub option_type: PermissionOptionType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PermissionPrompt {
    pub permission_request_id: String,
    pub tool_call_id: ToolCallId,
    pub title: String,
    pub tool_type: ToolCallType,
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

impl PermissionPrompt {
    /// Selects the standard non-MCP quick-approve option (`AllowOnce`, falling back to
    /// `AllowAlways`).
    pub fn quick_approve_option_id(&self) -> Option<&str> {
        self.options
            .iter()
            .find(|opt| {
                opt.option_type == PermissionOptionType::AllowOnce
                    && !is_client_mcp_approval_option_id(&opt.option_id)
            })
            .or_else(|| {
                self.options.iter().find(|opt| {
                    opt.option_type == PermissionOptionType::AllowAlways
                        && !is_client_mcp_approval_option_id(&opt.option_id)
                })
            })
            .map(|opt| opt.option_id.as_str())
    }

    /// Selects the standard quick-deny decision (`RejectOnce` / `RejectAlways`, falling back to
    /// `Cancelled`).
    pub fn quick_deny_decision(&self) -> PermissionDecision {
        self.options
            .iter()
            .find(|opt| {
                matches!(
                    opt.option_type,
                    PermissionOptionType::RejectOnce | PermissionOptionType::RejectAlways
                )
            })
            .map(|opt| PermissionDecision::Selected {
                option_id: opt.option_id.clone(),
            })
            .unwrap_or(PermissionDecision::Cancelled)
    }
}

/// Structured MCP server/tool attribution shared between `PermissionPrompt` and `ToolCallItem`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct McpPermissionTarget {
    pub server_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

pub type McpToolTarget = McpPermissionTarget;

impl McpPermissionTarget {
    pub fn new(server_name: impl Into<String>, tool_name: Option<String>) -> Option<Self> {
        let trimmed_server = server_name.into().trim().to_string();

        if trimmed_server.is_empty() {
            return None;
        }

        let cleaned_tool = tool_name
            .map(|tool| tool.trim().to_string())
            .filter(|tool| !tool.is_empty());

        Some(Self {
            server_name: trimmed_server,
            tool_name: cleaned_tool,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QuestionFieldType {
    SingleSelect,
    MultiSelect,
    Text,
    Number,
    Integer,
    Boolean,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QuestionField {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub prompt: String,
    pub input_type: QuestionFieldType,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QuestionPromptDeliveryMode {
    #[default]
    Blocking,
    /// Synchronous RPC request with `isBlocking: false` that can be skipped or auto-resolved.
    Optional,
    /// Asynchronous question embedded in an assistant message; does not block the turn and
    /// survives turn completion so the user can answer later via `turn/steer` or `turn/start`.
    Async,
}

impl QuestionPromptDeliveryMode {
    pub fn is_async(self) -> bool {
        matches!(self, Self::Async)
    }

    pub fn is_optional(self) -> bool {
        matches!(self, Self::Optional)
    }

    pub fn is_blocking(self) -> bool {
        matches!(self, Self::Blocking)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QuestionPromptSource {
    ElicitationForm,
    AsyncMessage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AsyncQuestionAttachment {
    pub message_id: String,
    pub questions: Vec<QuestionField>,
}

/// Protocol-neutral structured answer to an asynchronous assistant question, stored alongside
/// outbound queued prompts and user messages so UI, queue, preview, and history stay backend-independent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AsyncQuestionAnswer {
    pub source_message_id: String,
    pub question_index: usize,
    pub question: String,
    pub answer: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QuestionPrompt {
    pub question_request_id: String,
    pub source: QuestionPromptSource,
    #[serde(default)]
    pub delivery_mode: QuestionPromptDeliveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<String>,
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

impl QuestionPrompt {
    pub fn is_async(&self) -> bool {
        self.delivery_mode.is_async() || self.source == QuestionPromptSource::AsyncMessage
    }

    pub fn is_optional(&self) -> bool {
        self.delivery_mode.is_optional()
    }

    pub fn blocks_turn(&self) -> bool {
        !self.is_async()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
