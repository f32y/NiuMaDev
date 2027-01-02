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

    /// Merges an incoming incremental update (`self`) with a previously stored snapshot (`prev`),
    /// retaining metadata that follow-up settlement or output-only events often omit (such as
    /// `command`, `cwd`, `output_file`, `started_at_ms`, and `parent_tool_call_id`).
    pub fn merge_with_previous(mut self, prev: Self) -> Self {
        if self.group_id.trim().is_empty() {
            self.group_id = prev.group_id;
        }
        if self.turn == 0 {
            self.turn = prev.turn;
        }
        if self.task_type == BackgroundTaskType::Unknown {
            self.task_type = prev.task_type;
        }

        let incoming_label = self.label.trim();
        let prev_label = prev.label.trim();

        if incoming_label.is_empty()
            || (is_generic_background_label(incoming_label)
                && !prev_label.is_empty()
                && !is_generic_background_label(prev_label))
        {
            self.label = prev.label;
        }

        if self.status == BackgroundTaskStatus::Unknown {
            self.status = prev.status;
        }

        self.started_at_ms = match (prev.started_at_ms, self.started_at_ms) {
            (0, incoming) => incoming,
            (existing, 0) => existing,
            (existing, incoming) => existing.min(incoming),
        };

        self.command = non_empty_opt(self.command).or(prev.command);
        self.cwd = non_empty_opt(self.cwd).or(prev.cwd);
        self.exit_code = self.exit_code.or(prev.exit_code);
        self.progress = non_empty_opt(self.progress).or(prev.progress);
        self.summary = non_empty_opt(self.summary).or(prev.summary);
        self.error = non_empty_opt(self.error).or(prev.error);
        self.output_preview = non_empty_opt(self.output_preview).or(prev.output_preview);
        self.output_file = non_empty_opt(self.output_file).or(prev.output_file);

        if self.resource_links.as_ref().is_none_or(Vec::is_empty) {
            self.resource_links = prev.resource_links;
        }

        self.parent_tool_call_id = self.parent_tool_call_id.or(prev.parent_tool_call_id);
        self.parent_subagent_id = self.parent_subagent_id.or(prev.parent_subagent_id);
        self.settled_at_ms = self.settled_at_ms.or(prev.settled_at_ms);

        self.duration_ms = self.duration_ms.or(prev.duration_ms).or_else(|| {
            self.settled_at_ms
                .filter(|&end| self.started_at_ms > 0 && end >= self.started_at_ms)
                .map(|end| end - self.started_at_ms)
        });

        self.is_daemon = self.is_daemon.or(prev.is_daemon);

        self.can_stop = if !self.status.is_active() && self.can_stop.is_none() {
            if prev.can_stop == Some(true) {
                Some(false)
            } else {
                prev.can_stop
            }
        } else {
            self.can_stop.or(prev.can_stop)
        };

        let derived_has_output = self.output_file.is_some()
            || self
                .output_preview
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self
                .summary
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self.error.as_deref().is_some_and(|s| !s.trim().is_empty());

        self.has_output =
            if derived_has_output || self.has_output == Some(true) || prev.has_output == Some(true)
            {
                Some(true)
            } else {
                self.has_output.or(prev.has_output)
            };

        self
    }
}

fn non_empty_opt(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

fn is_generic_background_label(label: &str) -> bool {
    label.eq_ignore_ascii_case("background task") || label.eq_ignore_ascii_case("background job")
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
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_zero_u64")]
    pub total_bytes: u64,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_zero_u64")]
    pub window_start_bytes: u64,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub has_earlier: bool,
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
