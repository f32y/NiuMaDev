//! Subagent status, summary, and live stream protocol types.

use nmd_base::id::SubagentId;
use nmd_base::impl_str_enum;
use nmd_base::utils::default_true;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::chat::view::{ChatPatch, ChatSnapshot};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum SubagentStatus {
    Pending,
    Running,
    Idle,
    Completed,
    Failed,
    Stopped,
    #[default]
    Unknown,
}

impl_str_enum!(SubagentStatus {
    Pending => "pending",
    Running => "running",
    Idle => "idle",
    Completed => "completed",
    Failed => "failed",
    Stopped => "stopped",
    Unknown => "unknown",
});

impl SubagentStatus {
    pub fn parse_known(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        let normalized = lower.strip_prefix("subagent_state_").unwrap_or(&lower);

        match normalized {
            "pending" | "starting" | "queued" | "pendinginit" | "pending_init" => {
                Some(Self::Pending)
            }
            "running" | "active" | "in_progress" | "inprogress" | "working" | "streaming" => {
                Some(Self::Running)
            }
            "idle" | "alive" | "waiting" | "paused" => Some(Self::Idle),
            "completed" | "done" | "succeeded" | "finished" => Some(Self::Completed),
            "failed" | "error" | "errored" => Some(Self::Failed),
            "stopped" | "killed" | "cancelled" | "canceled" | "aborted" | "terminated"
            | "shutdown" | "interrupted" | "declined" | "closed" => Some(Self::Stopped),
            _ => None,
        }
    }

    pub fn parse(raw: &str) -> Self {
        Self::parse_known(raw).unwrap_or(Self::Unknown)
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Stopped | Self::Unknown
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubagentOperation {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubagentSummary {
    pub subagent_id: SubagentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<SubagentId>,
    pub turn: u32,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub status: SubagentStatus,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_operation: Option<SubagentOperation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub is_background: bool,
    #[serde(default)]
    pub can_stop: bool,
    #[serde(default = "default_true")]
    pub has_transcript: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubagentStopOutcome {
    Stopped,
    NotRunning,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubagentViewSnapshot {
    pub subagent_id: SubagentId,
    pub summary: SubagentSummary,
    pub view: ChatSnapshot,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentStreamEvent {
    Patch {
        subagent_id: SubagentId,
        patch: ChatPatch,
    },
    SummaryUpdated(Box<SubagentSummary>),
    Rebound {
        from_subagent_id: SubagentId,
        to_subagent_id: SubagentId,
    },
}
