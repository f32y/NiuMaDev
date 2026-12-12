//! Live chat view projection slots, snapshots, and incremental patch payloads.

use serde::{Deserialize, Serialize};

use super::background_tasks::BackgroundTask;
use super::interactions::{PermissionPrompt, QuestionPrompt, UrlPrompt};
use super::session::{
    ChatConfigOption, ChatPhase, ChatTurnMetrics, ContextUsage, PlanStep, QueuePauseReason,
    QueuedPromptItem, RewindCapabilities, SlashCommand, SteeringMode,
};
use super::subagents::SubagentSummary;
use super::transcript::{ArtifactItem, TranscriptItem};
use crate::id::{ChatId, TranscriptItemId};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewSlots {
    pub phase: ChatPhase,
    pub title: String,
    #[serde(default)]
    pub config_options: Vec<ChatConfigOption>,
    #[serde(default)]
    pub commands: Vec<SlashCommand>,
    #[serde(default)]
    pub plan: Vec<PlanStep>,
    #[serde(default)]
    pub pending_permissions: Vec<PermissionPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_questions: Option<Vec<QuestionPrompt>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_url_elicitations: Option<Vec<UrlPrompt>>,
    pub usage: Option<ContextUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_metrics: Option<ChatTurnMetrics>,
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_prompts: Option<Vec<QueuedPromptItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_paused_reason: Option<QueuePauseReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_mode: Option<SteeringMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_activity_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Vec<SubagentSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_tasks: Option<Vec<BackgroundTask>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_plan_artifact: Option<ArtifactItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_background_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewind_capabilities: Option<RewindCapabilities>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewCursor {
    pub revision: u64,
    pub start_index: usize,
    pub end_index: usize,
    pub total_items: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSnapshot {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub cursor: ViewCursor,
    pub items: Vec<TranscriptItem>,
    pub slots: ViewSlots,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "key", content = "value", rename_all = "camelCase")]
pub enum ViewSlotPatch {
    Phase(ChatPhase),
    Title(String),
    ConfigOptions(Vec<ChatConfigOption>),
    Commands(Vec<SlashCommand>),
    Plan(Vec<PlanStep>),
    PendingPermissions(Vec<PermissionPrompt>),
    PendingQuestions(Vec<QuestionPrompt>),
    PendingUrlElicitations(Vec<UrlPrompt>),
    Usage(Option<ContextUsage>),
    TurnMetrics(Option<ChatTurnMetrics>),
    LastError(Option<String>),
    SupportsImages(bool),
    QueuedPrompts(Vec<QueuedPromptItem>),
    QueuePausedReason(Option<QueuePauseReason>),
    SteeringMode(SteeringMode),
    ActiveTurnStartedAtMs(Option<u64>),
    LastModelActivityAtMs(Option<u64>),
    Subagents(Vec<SubagentSummary>),
    BackgroundTasks(Vec<BackgroundTask>),
    LatestPlanArtifact(Option<ArtifactItem>),
    CanBackgroundTools(bool),
    RewindCapabilities(RewindCapabilities),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ViewOp {
    #[serde(rename_all = "camelCase")]
    AppendText {
        item_id: TranscriptItemId,
        delta: String,
    },
    #[serde(rename_all = "camelCase")]
    SetStreaming {
        item_id: TranscriptItemId,
        streaming: bool,
    },
    #[serde(rename_all = "camelCase")]
    SpliceItems {
        from_index: usize,
        delete_count: usize,
        items: Vec<TranscriptItem>,
    },
    ReplaceSlot {
        slot: ViewSlotPatch,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPatch {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub from_revision: u64,
    pub to_revision: u64,
    pub ops: Vec<ViewOp>,
}
