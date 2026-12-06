use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use nmt_protocol::chat::{
    BackgroundTask, ChatConfigOption, ContextUsage, FileReference, PermissionPrompt, PlanStep,
    QuestionPrompt, RewindCapabilities, RewindScope, SlashCommand, SteeringMode, SubagentSummary,
    ToolCallKind, ToolCallStatus, ToolDiff, ToolLocation, UrlPrompt,
};
use nmt_protocol::id::{ExternalChatId, ToolCallId};
use nmt_protocol::mcp::McpServerConfig;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::error::RuntimeError;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientCapabilities {
    pub supports_images: bool,
    pub supports_load: bool,
    pub supports_resume: bool,
    pub supports_fork: bool,
    pub supports_list: bool,
    pub supports_rewind_conversation: bool,
    pub supports_rewind_files: bool,
    pub steering_mode: Option<SteeringMode>,
}

impl ClientCapabilities {
    pub fn rewind_capabilities(&self) -> RewindCapabilities {
        RewindCapabilities {
            conversation: self.supports_rewind_conversation,
            files: self.supports_rewind_files,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnCheckpointKind {
    UserMessage,
    AssistantMessage,
    RemoteTurn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindChatRequest {
    pub external_chat_id: ExternalChatId,
    pub cwd: String,
    pub mcp_servers: Vec<McpServerConfig>,
    pub scope: RewindScope,
    pub target_turn: u32,
    pub turns_to_rollback: usize,
    pub target_user_message_id: Option<String>,
    pub previous_assistant_message_id: Option<String>,
    pub target_remote_turn_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewindChatOutcome {
    pub new_external_chat_id: Option<ExternalChatId>,
    pub config_options: Option<Vec<ChatConfigOption>>,
    pub commands: Option<Vec<SlashCommand>>,
    pub files_changed: Option<Vec<String>>,
    pub insertions: Option<u64>,
    pub deletions: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitializeOutcome {
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub capabilities: ClientCapabilities,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatSessionStart {
    pub external_chat_id: ExternalChatId,
    pub config_options: Vec<ChatConfigOption>,
    pub commands: Vec<SlashCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedExternalChat {
    pub external_chat_id: ExternalChatId,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub updated_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptImagePayload {
    pub media_type: String,
    pub base64_data: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptSubmission {
    pub text: String,
    pub images: Vec<PromptImagePayload>,
    pub references: Vec<FileReference>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptStopReason {
    EndTurn,
    MaxTokens,
    Cancelled,
    Refusal,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptOutcome {
    pub stop_reason: PromptStopReason,
    pub usage: Option<ContextUsage>,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCallUpdateData {
    pub tool_call_id: ToolCallId,
    pub name: Option<String>,
    pub title: Option<String>,
    pub tool_kind: Option<ToolCallKind>,
    pub status: Option<ToolCallStatus>,
    pub locations: Vec<ToolLocation>,
    pub diffs: Vec<ToolDiff>,
    pub output_text: Option<String>,
    pub exit_code: Option<i32>,
}

/// Normalized runtime event stream emitted by every `AgentClient` implementation.
pub enum ClientEvent {
    AssistantTextDelta {
        delta: String,
    },
    ThoughtTextDelta {
        delta: String,
    },
    ToolCallStarted {
        tool_call_id: ToolCallId,
        name: String,
        title: String,
        tool_kind: ToolCallKind,
        status: ToolCallStatus,
        locations: Vec<ToolLocation>,
    },
    ToolCallUpdated(ToolCallUpdateData),
    PlanUpdated(Vec<PlanStep>),
    CommandsUpdated(Vec<SlashCommand>),
    ConfigOptionsUpdated(Vec<ChatConfigOption>),
    ModeChanged {
        mode_id: String,
    },
    UsageUpdated(ContextUsage),
    SubagentUpserted(SubagentSummary),
    BackgroundTaskUpserted(BackgroundTask),
    PermissionRequested {
        prompt: PermissionPrompt,
        responder: oneshot::Sender<PermissionDecision>,
    },
    QuestionRequested {
        prompt: QuestionPrompt,
        responder: oneshot::Sender<QuestionDecision>,
    },
    UrlRequested {
        prompt: UrlPrompt,
        responder: oneshot::Sender<UrlDecision>,
    },
    UrlCompleted {
        elicitation_id: String,
    },
    TurnCheckpointRecorded {
        kind: TurnCheckpointKind,
        id: String,
    },
    Disconnected {
        reason: String,
    },
}

/// Unified async interface implemented by ACP, Claude, Codex, and DSH provider clients.
pub trait AgentClient: Send + Sync {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, RuntimeError>>;

    fn start_chat(
        &self,
        cwd: String,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>>;

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>>;

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>>;

    fn fork_chat(
        &self,
        source_external_chat_id: ExternalChatId,
        cwd: String,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, RuntimeError>>;

    fn list_chats(
        &self,
        cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, RuntimeError>>;

    fn send_prompt(
        &self,
        external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, RuntimeError>>;

    fn cancel_turn(
        &self,
        external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), RuntimeError>>;

    fn set_mode(
        &self,
        external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), RuntimeError>>;

    fn set_config_option(
        &self,
        external_chat_id: ExternalChatId,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, RuntimeError>>;

    fn rewind_chat(
        &self,
        _request: RewindChatRequest,
    ) -> BoxFuture<'_, Result<RewindChatOutcome, RuntimeError>> {
        Box::pin(async move {
            Err(RuntimeError::invalid_request(
                "Native rewind is not supported by this provider",
            ))
        })
    }

    fn close(&self) -> BoxFuture<'_, ()>;
}

pub type SharedAgentClient = Arc<dyn AgentClient>;
