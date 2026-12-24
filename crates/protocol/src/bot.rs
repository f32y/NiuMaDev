//! Shared protocol types for persistent Bots, Bot Items, Automations, and Memory audit history.

use nmd_base::FieldPatch;
use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, ProviderId, WorkspaceId,
};
use nmd_base::utils::is_false;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Default precheck command timeout in seconds.
pub const DEFAULT_BOT_PRECHECK_TIMEOUT_SECS: u32 = 60;

/// Default missed-run grace window in milliseconds (30 minutes).
pub const DEFAULT_BOT_MISSED_RUN_GRACE_MS: u64 = 30 * 60 * 1000;

/// Execution mode enforced on a Bot session's built-in MCP grant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotSessionMode {
    #[default]
    Normal,
    ReadOnly,
    ReplyOnly,
}

impl BotSessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::ReadOnly => "read_only",
            Self::ReplyOnly => "reply_only",
        }
    }

    pub fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("read_only") => Self::ReadOnly,
            Some("reply_only") => Self::ReplyOnly,
            _ => Self::Normal,
        }
    }

    pub const fn allows_writes(self) -> bool {
        matches!(self, Self::Normal)
    }

    pub const fn allows_any_tools(self) -> bool {
        !matches!(self, Self::ReplyOnly)
    }
}

/// Metadata stored inside `ChatBackendMeta` for sessions belonging to a Bot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotSessionMeta {
    pub bot_id: BotId,
    #[serde(default)]
    pub mode: BotSessionMode,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_home_chat: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<BotAutomationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_run_id: Option<BotAutomationRunId>,
}

/// Actor discriminator for Bot item events and memory history records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotActorType {
    Owner,
    Bot,
    System,
}

impl BotActorType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Bot => "bot",
            Self::System => "system",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "owner" => Self::Owner,
            "bot" => Self::Bot,
            _ => Self::System,
        }
    }
}

fn default_bot_config() -> Value {
    json!({})
}

/// Persisted configuration and identity record for one Bot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotRecord {
    pub id: BotId,
    pub name: String,
    pub slug: String,
    pub workspace_id: WorkspaceId,
    pub provider_id: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_level_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_emoji: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_chat_id: Option<ChatId>,
    #[serde(default)]
    pub first_run: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paused: bool,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default = "default_bot_config")]
    pub config: Value,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Partial update patch for an existing `BotRecord`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotRecordPatch {
    pub name: Option<String>,
    pub provider_id: Option<ProviderId>,
    pub model_override: FieldPatch<String>,
    pub thought_level_override: FieldPatch<String>,
    pub permission_mode: FieldPatch<String>,
    pub avatar_emoji: FieldPatch<String>,
    pub avatar_color: FieldPatch<String>,
    pub home_chat_id: FieldPatch<ChatId>,
    pub first_run: Option<bool>,
    pub paused: Option<bool>,
    pub sort_order: Option<i64>,
    pub config: Option<Value>,
}

/// Derived Bot summary published to UI views over `watch` snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotSummary {
    pub bot: BotRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specialty_preview: Option<String>,
    #[serde(default)]
    pub needs_you_count: u32,
    #[serde(default)]
    pub active_run_count: u32,
}

/// Lifecycle state of a tracked Bot work item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotItemStatus {
    #[default]
    Planned,
    Working,
    Waiting,
    NeedsYou,
    Done,
    Canceled,
}

impl BotItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::NeedsYou => "needs_you",
            Self::Done => "done",
            Self::Canceled => "canceled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "planned" => Some(Self::Planned),
            "working" => Some(Self::Working),
            "waiting" => Some(Self::Waiting),
            "needs_you" => Some(Self::NeedsYou),
            "done" => Some(Self::Done),
            "canceled" => Some(Self::Canceled),
            _ => None,
        }
    }

    pub const fn is_open(self) -> bool {
        matches!(
            self,
            Self::Planned | Self::Working | Self::Waiting | Self::NeedsYou
        )
    }
}

/// Target discriminator for links attached to a `BotItemRecord`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotItemLinkType {
    Chat,
    Worktree,
    Pr,
    Url,
    File,
    Automation,
}

impl BotItemLinkType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Worktree => "worktree",
            Self::Pr => "pr",
            Self::Url => "url",
            Self::File => "file",
            Self::Automation => "automation",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "chat" => Some(Self::Chat),
            "worktree" => Some(Self::Worktree),
            "pr" => Some(Self::Pr),
            "url" => Some(Self::Url),
            "file" => Some(Self::File),
            "automation" => Some(Self::Automation),
            _ => None,
        }
    }
}

/// Reference linked to a Bot work item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotItemLink {
    pub link_type: BotItemLinkType,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Structured owner question attached to a `NeedsYou` Bot work item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotItemQuestion {
    pub ask: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at_ms: Option<u64>,
}

/// Event discriminator for `bot_item_events` timeline entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotItemEventType {
    Created,
    StatusChanged,
    Comment,
    Asked,
    Answered,
    Linked,
    Updated,
}

impl BotItemEventType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::StatusChanged => "status_changed",
            Self::Comment => "comment",
            Self::Asked => "asked",
            Self::Answered => "answered",
            Self::Linked => "linked",
            Self::Updated => "updated",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "created" => Self::Created,
            "status_changed" => Self::StatusChanged,
            "comment" => Self::Comment,
            "asked" => Self::Asked,
            "answered" => Self::Answered,
            "linked" => Self::Linked,
            _ => Self::Updated,
        }
    }
}

/// Persisted timeline event belonging to a Bot work item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotItemEventRecord {
    pub id: i64,
    pub item_id: BotItemId,
    pub event_type: BotItemEventType,
    pub actor_type: BotActorType,
    #[serde(default = "default_bot_config")]
    pub payload: Value,
    pub created_at_ms: u64,
}

/// Persisted Bot work item record with per-bot sequential number and optimistic-lock version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotItemRecord {
    pub id: BotItemId,
    pub bot_id: BotId,
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_chat_id: Option<ChatId>,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub done_means: String,
    pub status: BotItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<BotItemQuestion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<BotItemLink>,
    pub version: u64,
    pub last_activity_at_ms: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Input payload for creating a new Bot work item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotItemCreateInput {
    pub id: BotItemId,
    pub bot_id: BotId,
    pub origin_chat_id: Option<ChatId>,
    pub title: String,
    pub description: String,
    pub done_means: String,
    pub status: BotItemStatus,
    pub wait_note: Option<String>,
    pub question: Option<BotItemQuestion>,
    pub links: Vec<BotItemLink>,
    pub actor_type: BotActorType,
    pub now_ms: u64,
}

/// Optimistic-lock update input for mutating a Bot work item and recording its timeline events.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotItemUpdateInput {
    pub expected_version: Option<u64>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub done_means: Option<String>,
    pub status: Option<BotItemStatus>,
    pub wait_note: FieldPatch<String>,
    pub question: FieldPatch<BotItemQuestion>,
    pub append_links: Vec<BotItemLink>,
    pub comment: Option<String>,
    pub actor_type: Option<BotActorType>,
    pub now_ms: u64,
}

/// Schedule specification for a Bot automation or one-shot reminder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BotAutomationSchedule {
    Hourly {
        minute: u8,
    },
    Daily {
        hour: u8,
        minute: u8,
    },
    Weekdays {
        hour: u8,
        minute: u8,
    },
    Weekly {
        /// Day of week where `0 = Sunday .. 6 = Saturday`.
        day_of_week: u8,
        hour: u8,
        minute: u8,
    },
    Cron {
        expression: String,
    },
    Once {
        run_at_ms: u64,
    },
}

impl BotAutomationSchedule {
    pub const fn is_once(&self) -> bool {
        matches!(self, Self::Once { .. })
    }
}

/// Target chat routing mode for a Bot automation run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BotAutomationTargetMode {
    #[default]
    NewChat,
    HomeChat,
    SpecificChat {
        chat_id: ChatId,
    },
}

/// Optional shell command check evaluated before a scheduled automation launches an agent turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotAutomationPrecheck {
    pub command: String,
    #[serde(default = "default_precheck_timeout_secs")]
    pub timeout_secs: u32,
}

fn default_precheck_timeout_secs() -> u32 {
    DEFAULT_BOT_PRECHECK_TIMEOUT_SECS
}

/// Outcome captured from running a `BotAutomationPrecheck` shell command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotAutomationPrecheckResult {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub timed_out: bool,
    pub duration_ms: u64,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Trigger origin for an automation run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotAutomationTriggerType {
    Scheduled,
    Manual,
    CatchUp,
}

impl BotAutomationTriggerType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Manual => "manual",
            Self::CatchUp => "catch_up",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "manual" => Self::Manual,
            "catch_up" => Self::CatchUp,
            _ => Self::Scheduled,
        }
    }
}

/// Lifecycle state of one automation execution record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotAutomationRunStatus {
    #[default]
    Pending,
    Prechecking,
    SkippedPrecheck,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    SkippedUnavailable,
}

impl BotAutomationRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Prechecking => "prechecking",
            Self::SkippedPrecheck => "skipped_precheck",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::SkippedUnavailable => "skipped_unavailable",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "prechecking" => Self::Prechecking,
            "skipped_precheck" => Self::SkippedPrecheck,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "skipped_unavailable" => Self::SkippedUnavailable,
            _ => Self::Pending,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::SkippedPrecheck
                | Self::Succeeded
                | Self::Failed
                | Self::Cancelled
                | Self::SkippedUnavailable
        )
    }
}

/// Persisted scheduled automation or one-shot reminder owned by a Bot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotAutomationRecord {
    pub id: BotAutomationId,
    pub bot_id: BotId,
    pub name: String,
    pub prompt: String,
    pub schedule: BotAutomationSchedule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default)]
    pub target_mode: BotAutomationTargetMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precheck: Option<BotAutomationPrecheck>,
    pub enabled: bool,
    pub once: bool,
    pub missed_run_grace_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at_ms: Option<u64>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Partial update patch for an existing `BotAutomationRecord`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotAutomationPatch {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub schedule: Option<BotAutomationSchedule>,
    pub timezone: FieldPatch<String>,
    pub target_mode: Option<BotAutomationTargetMode>,
    pub precheck: FieldPatch<BotAutomationPrecheck>,
    pub enabled: Option<bool>,
    pub once: Option<bool>,
    pub missed_run_grace_ms: Option<u64>,
    pub next_run_at_ms: FieldPatch<u64>,
    pub last_run_at_ms: FieldPatch<u64>,
}

/// Persisted execution history row for one Bot automation run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotAutomationRunRecord {
    pub id: BotAutomationRunId,
    pub automation_id: BotAutomationId,
    pub bot_id: BotId,
    pub trigger_type: BotAutomationTriggerType,
    pub status: BotAutomationRunStatus,
    pub scheduled_for_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<ChatId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precheck: Option<BotAutomationPrecheckResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    pub created_at_ms: u64,
}

/// Partial update patch for transitioning a `BotAutomationRunRecord`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotAutomationRunPatch {
    pub status: Option<BotAutomationRunStatus>,
    pub started_at_ms: FieldPatch<u64>,
    pub finished_at_ms: FieldPatch<u64>,
    pub chat_id: FieldPatch<ChatId>,
    pub precheck: FieldPatch<BotAutomationPrecheckResult>,
    pub summary_text: FieldPatch<String>,
    pub error_text: FieldPatch<String>,
}

/// Persisted audit record for a `MEMORY.md` change supporting one-click Undo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotMemoryHistoryEntry {
    pub id: i64,
    pub bot_id: BotId,
    pub author_type: BotActorType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_chat_id: Option<ChatId>,
    pub summary: String,
    pub before_text: String,
    pub after_text: String,
    pub created_at_ms: u64,
}

/// Immutable snapshot of all bots broadcast via `tokio::sync::watch`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotCatalogSnapshot {
    pub bots: Vec<BotSummary>,
}

/// Immutable snapshot of bot items broadcast via `tokio::sync::watch`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotItemsSnapshot {
    pub items: Vec<BotItemRecord>,
}

/// Immutable snapshot of bot automations and recent runs broadcast via `tokio::sync::watch`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotAutomationsSnapshot {
    pub automations: Vec<BotAutomationRecord>,
    pub recent_runs: Vec<BotAutomationRunRecord>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_automation_schedule_round_trips_with_type_tag() {
        let cases = [
            BotAutomationSchedule::Hourly { minute: 15 },
            BotAutomationSchedule::Daily { hour: 9, minute: 0 },
            BotAutomationSchedule::Weekdays {
                hour: 8,
                minute: 30,
            },
            BotAutomationSchedule::Weekly {
                day_of_week: 1,
                hour: 10,
                minute: 0,
            },
            BotAutomationSchedule::Cron {
                expression: "0 18 * * 1-5".to_string(),
            },
            BotAutomationSchedule::Once {
                run_at_ms: 1_700_000_000_000,
            },
        ];

        for schedule in cases {
            let encoded = serde_json::to_value(&schedule).expect("serialize schedule");

            assert!(
                encoded.get("type").is_some(),
                "expected `type` tag: {encoded}"
            );

            let decoded: BotAutomationSchedule =
                serde_json::from_value(encoded).expect("deserialize schedule");

            assert_eq!(decoded, schedule);
        }
    }

    #[test]
    fn bot_session_mode_permissions() {
        assert!(BotSessionMode::Normal.allows_writes());
        assert!(BotSessionMode::Normal.allows_any_tools());
        assert!(!BotSessionMode::ReadOnly.allows_writes());
        assert!(BotSessionMode::ReadOnly.allows_any_tools());
        assert!(!BotSessionMode::ReplyOnly.allows_writes());
        assert!(!BotSessionMode::ReplyOnly.allows_any_tools());
    }

    #[test]
    fn bot_item_and_run_status_helpers() {
        assert!(BotItemStatus::Planned.is_open());
        assert!(BotItemStatus::Working.is_open());
        assert!(BotItemStatus::Waiting.is_open());
        assert!(BotItemStatus::NeedsYou.is_open());
        assert!(!BotItemStatus::Done.is_open());
        assert!(!BotItemStatus::Canceled.is_open());

        assert!(!BotAutomationRunStatus::Pending.is_terminal());
        assert!(!BotAutomationRunStatus::Prechecking.is_terminal());
        assert!(!BotAutomationRunStatus::Running.is_terminal());
        assert!(BotAutomationRunStatus::SkippedPrecheck.is_terminal());
        assert!(BotAutomationRunStatus::Succeeded.is_terminal());
        assert!(BotAutomationRunStatus::Failed.is_terminal());
        assert!(BotAutomationRunStatus::Cancelled.is_terminal());
        assert!(BotAutomationRunStatus::SkippedUnavailable.is_terminal());
    }
}
