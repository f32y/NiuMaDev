//! Background task metadata, resource links, and output streaming protocol types.

use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId, ToolCallId};
use nmd_base::impl_str_enum;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum BackgroundTaskType {
    Command,
    Workflow,
    Monitor,
    #[default]
    Unknown,
}

impl_str_enum!(BackgroundTaskType, parse => Unknown {
    Command => "command",
    Workflow => "workflow",
    Monitor => "monitor",
    Unknown => "unknown",
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum BackgroundTaskStatus {
    Pending,
    Running,
    Stopping,
    Completed,
    Failed,
    Stopped,
    #[default]
    Unknown,
}

impl_str_enum!(BackgroundTaskStatus, parse => Unknown {
    Pending => "pending",
    Running => "running",
    Stopping => "stopping",
    Completed => "completed",
    Failed => "failed",
    Stopped => "stopped",
    Unknown => "unknown",
});

impl BackgroundTaskStatus {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Running | Self::Stopping)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum BackgroundTaskOutputChannel {
    Stdout,
    Stderr,
    Log,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskOutputChunk {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<BackgroundTaskOutputChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_before: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskResourceLink {
    pub name: String,
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTask {
    pub task_id: BackgroundTaskId,
    pub group_id: String,
    pub turn: u32,
    pub task_type: BackgroundTaskType,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub status: BackgroundTaskStatus,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_links: Option<Vec<BackgroundTaskResourceLink>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<ToolCallId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<SubagentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_stop: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_output: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_daemon: Option<bool>,
}

impl BackgroundTask {
    /// Returns whether this background task is still running and expected to finish
    /// (excluding long-lived daemons such as dev servers or standing cron jobs).
    pub fn is_active_awaited(&self) -> bool {
        self.is_daemon != Some(true) && self.status.is_active()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskOutputSnapshot {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub task_id: BackgroundTaskId,
    pub summary: BackgroundTask,
    pub chunks: Vec<BackgroundTaskOutputChunk>,
    pub truncated: bool,
    pub streaming: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_refresh: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskOutputDelta {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub task_id: BackgroundTaskId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<BackgroundTask>,
    pub chunks: Vec<BackgroundTaskOutputChunk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<bool>,
}
