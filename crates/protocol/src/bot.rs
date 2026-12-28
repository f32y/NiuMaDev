//! Shared protocol types for persistent Bots, Bot Items, Automations, and Memory audit history.

use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, ProviderId, WorkspaceId,
};
use nmd_base::utils::{default_true, is_false};
use nmd_base::{FieldPatch, impl_str_enum};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Default precheck command timeout in seconds.
pub const DEFAULT_BOT_PRECHECK_TIMEOUT_SECS: u32 = 60;

/// Maximum precheck / trigger script timeout in seconds (30 minutes).
pub const MAX_BOT_PRECHECK_TIMEOUT_SECS: u32 = 1800;

/// Default per-target harness timeout in a Fan-out pipeline (30 minutes).
pub const DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS: u32 = 1800;

/// Minimum allowed per-target harness timeout in a Fan-out pipeline (30 seconds).
pub const MIN_BOT_PIPELINE_TASK_TIMEOUT_SECS: u32 = 30;

/// Maximum allowed per-target harness timeout in a Fan-out pipeline (2 hours).
pub const MAX_BOT_PIPELINE_TASK_TIMEOUT_SECS: u32 = 7200;

/// Default concurrent items processed in parallel by a Fan-out pipeline.
pub const DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS: u32 = 1;

/// Maximum concurrent items allowed in a Fan-out pipeline.
pub const MAX_BOT_PIPELINE_CONCURRENT_ITEMS: u32 = 8;

/// Maximum harness targets configured per Fan-out pipeline.
pub const MAX_BOT_PIPELINE_TARGETS: usize = 8;

/// Current JSON schema version expected from structured `JsonFanOut` trigger scripts.
pub const BOT_SCRIPT_SCHEMA_VERSION: u32 = 1;

/// Default missed-run grace window in milliseconds (30 minutes).
pub const DEFAULT_BOT_MISSED_RUN_GRACE_MS: u64 = 30 * 60 * 1000;

/// Execution mode enforced on a Bot session's built-in MCP grant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotSessionMode {
    #[default]
    Normal,
    ReadOnly,
    ReplyOnly,
}

impl_str_enum!(BotSessionMode, parse_opt => Normal {
    Normal => "normal",
    ReadOnly => "read_only",
    ReplyOnly => "reply_only",
});

impl BotSessionMode {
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
    /// Marks a delegated worker session (e.g. Fan-out pipeline harness run) executing in a target
    /// directory. Worker sessions belong to the Bot for sidebar navigation and cleanup, but skip
    /// Bot Home `SOUL.md`/`MEMORY.md` preamble injection, memory-guard reconciliation, and Bot
    /// built-in MCP write tools.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_worker_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<BotAutomationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_run_id: Option<BotAutomationRunId>,
}

/// Actor discriminator for Bot item events and memory history records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotActorType {
    Owner,
    Bot,
    System,
}

impl_str_enum!(BotActorType, parse => System {
    Owner => "owner",
    Bot => "bot",
    System => "system",
});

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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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

impl_str_enum!(BotItemStatus, parse => Option {
    Planned => "planned",
    Working => "working",
    Waiting => "waiting",
    NeedsYou => "needs_you",
    Done => "done",
    Canceled => "canceled",
});

impl BotItemStatus {
    pub const fn is_open(self) -> bool {
        matches!(
            self,
            Self::Planned | Self::Working | Self::Waiting | Self::NeedsYou
        )
    }
}

/// Target discriminator for links attached to a `BotItemRecord`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotItemLinkType {
    Chat,
    Worktree,
    Pr,
    Url,
    File,
    Automation,
}

impl_str_enum!(BotItemLinkType, parse => Option {
    Chat => "chat",
    Worktree => "worktree",
    Pr => "pr",
    Url => "url",
    File => "file",
    Automation => "automation",
});

/// Reference linked to a Bot work item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BotItemLink {
    pub link_type: BotItemLinkType,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Structured owner question attached to a `NeedsYou` Bot work item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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

impl_str_enum!(BotItemEventType, parse => Updated {
    Created => "created",
    StatusChanged => "status_changed",
    Comment => "comment",
    Asked => "asked",
    Answered => "answered",
    Linked => "linked",
    Updated => "updated",
});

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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BotAutomationTargetMode {
    #[default]
    NewChat,
    HomeChat,
    SpecificChat {
        #[cfg_attr(feature = "schemars", schemars(with = "String"))]
        chat_id: ChatId,
    },
}

/// Output interpretation mode for a `BotAutomationPrecheck` trigger script.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotScriptMode {
    /// Exit code `0` runs the automation prompt; non-zero skips.
    #[default]
    ExitCode,
    /// Parses structured JSON (`BotScriptOutput`) from stdout to decide `noop`, `dispatch`
    /// (`items` Fan-out), or `error`. Exit code `2` is treated as a `noop`.
    JsonFanOut,
}

impl_str_enum!(BotScriptMode, parse_opt => ExitCode {
    ExitCode => "exit_code",
    JsonFanOut => "json_fan_out",
});

impl BotScriptMode {
    pub const fn is_exit_code(&self) -> bool {
        matches!(self, Self::ExitCode)
    }
}

/// Optional shell command check or structured trigger script evaluated before an automation runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BotAutomationPrecheck {
    pub command: String,
    #[serde(default = "default_precheck_timeout_secs")]
    pub timeout_secs: u32,
    /// Optional working directory override for executing the script (defaults to Bot Home).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// How script stdout and exit codes are interpreted (`exit_code` or `json_fan_out`).
    #[serde(default, skip_serializing_if = "BotScriptMode::is_exit_code")]
    pub mode: BotScriptMode,
}

fn default_precheck_timeout_secs() -> u32 {
    DEFAULT_BOT_PRECHECK_TIMEOUT_SECS
}

fn default_pipeline_max_concurrent_items() -> u32 {
    DEFAULT_BOT_PIPELINE_MAX_CONCURRENT_ITEMS
}

fn default_pipeline_task_timeout_secs() -> u32 {
    DEFAULT_BOT_PIPELINE_TASK_TIMEOUT_SECS
}

fn default_script_schema_version() -> u32 {
    BOT_SCRIPT_SCHEMA_VERSION
}

/// Action discriminator returned by a `BotScriptMode::JsonFanOut` script on stdout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotScriptAction {
    Dispatch,
    Noop,
    Error,
}

impl_str_enum!(BotScriptAction, parse => Option {
    Dispatch => "dispatch",
    Noop => "noop",
    Error => "error",
});

/// Single work item emitted by a `BotScriptMode::JsonFanOut` trigger script.
/// Arbitrary extra JSON properties are captured in `fields` for `{{item.<field>}}` interpolation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotScriptItem {
    pub key: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

/// Structured error entry reported in a `BotScriptOutput` payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotScriptErrorEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    pub message: String,
}

/// Structured JSON output emitted on stdout by a `BotScriptMode::JsonFanOut` script.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotScriptOutput {
    #[serde(default = "default_script_schema_version")]
    pub schema_version: u32,
    pub action: BotScriptAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<BotScriptItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<BotScriptErrorEntry>,
}

/// How Fan-in results are reported back to the Bot message stream after all targets finish.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotSummaryMode {
    /// Invoke a summary turn in the Bot's Home Chat with collected target reports/outputs.
    #[default]
    LlmToHomeChat,
    /// Post a formatted summary directly to the Bot's Home Chat without calling an LLM.
    DirectToHomeChat,
    /// Skip automatic summary posting.
    None,
}

impl_str_enum!(BotSummaryMode, parse_opt => LlmToHomeChat {
    LlmToHomeChat => "llm_to_home_chat",
    DirectToHomeChat => "direct_to_home_chat",
    None => "none",
});

/// Single Harness execution target inside a declarative Fan-out pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BotPipelineTarget {
    /// Stable short identifier (e.g. `neon`, `astra`) exposed as `{{target.id}}`.
    pub id: String,
    /// Display name (e.g. `Neon`, `Astra`) exposed as `{{target.name}}`.
    pub name: String,
    #[cfg_attr(feature = "schemars", schemars(with = "String"))]
    pub provider_id: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_level_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// Prompt template rendered per `(item, target)` pair.
    pub prompt_template: String,
    /// Optional report file path template (e.g. `{{item.dir}}/{{target.id}}.md`) read during Fan-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path_template: Option<String>,
}

/// Fan-in summary configuration executed after all targets settle for an item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BotPipelineSummaryConfig {
    #[serde(default)]
    pub mode: BotSummaryMode,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt_template: String,
    #[serde(default = "default_true")]
    pub alert_on_script_error: bool,
}

impl Default for BotPipelineSummaryConfig {
    fn default() -> Self {
        Self {
            mode: BotSummaryMode::LlmToHomeChat,
            prompt_template: String::new(),
            alert_on_script_error: true,
        }
    }
}

/// Declarative Fan-out / Fan-in execution pipeline attached to a `BotAutomationRecord`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BotAutomationPipeline {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schemars", schemars(with = "Option<String>"))]
    pub workspace_id: Option<WorkspaceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default = "default_pipeline_max_concurrent_items")]
    pub max_concurrent_items: u32,
    #[serde(default = "default_pipeline_task_timeout_secs")]
    pub task_timeout_secs: u32,
    pub targets: Vec<BotPipelineTarget>,
    #[serde(default)]
    pub summary: BotPipelineSummaryConfig,
}

/// Lifecycle state of one Fan-out target harness invocation inside a pipeline item run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotPipelineTaskStatus {
    #[default]
    Pending,
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
}

impl_str_enum!(BotPipelineTaskStatus, parse => Pending {
    Pending => "pending",
    Running => "running",
    Succeeded => "succeeded",
    Failed => "failed",
    TimedOut => "timed_out",
    Cancelled => "cancelled",
});

impl BotPipelineTaskStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::TimedOut | Self::Cancelled
        )
    }
}

/// Persisted execution details for one target harness session in a Fan-out pipeline item run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotPipelineTaskRun {
    pub target_id: String,
    pub target_name: String,
    pub provider_id: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_level_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<ChatId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    pub status: BotPipelineTaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
}

/// Lifecycle state of one script-emitted item across all of its Fan-out targets and Fan-in summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotPipelineItemStatus {
    #[default]
    Pending,
    Running,
    Summarizing,
    Succeeded,
    PartialSucceeded,
    Failed,
    Cancelled,
}

impl_str_enum!(BotPipelineItemStatus, parse => Pending {
    Pending => "pending",
    Running => "running",
    Summarizing => "summarizing",
    Succeeded => "succeeded",
    PartialSucceeded => "partial_succeeded",
    Failed => "failed",
    Cancelled => "cancelled",
});

impl BotPipelineItemStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::PartialSucceeded | Self::Failed | Self::Cancelled
        )
    }
}

/// Persisted Fan-out / Fan-in execution record for a single script-emitted item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotPipelineItemRun {
    pub item_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub status: BotPipelineItemStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<BotPipelineTaskRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_chat_id: Option<ChatId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotAutomationTriggerType {
    Scheduled,
    Manual,
    CatchUp,
}

impl_str_enum!(BotAutomationTriggerType, parse => Scheduled {
    Scheduled => "scheduled",
    Manual => "manual",
    CatchUp => "catch_up",
});

/// Lifecycle state of one automation execution record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BotAutomationRunStatus {
    #[default]
    Pending,
    Prechecking,
    SkippedPrecheck,
    Running,
    Succeeded,
    PartialSucceeded,
    Failed,
    Cancelled,
    SkippedUnavailable,
}

impl_str_enum!(BotAutomationRunStatus, parse => Pending {
    Pending => "pending",
    Prechecking => "prechecking",
    SkippedPrecheck => "skipped_precheck",
    Running => "running",
    Succeeded => "succeeded",
    PartialSucceeded => "partial_succeeded",
    Failed => "failed",
    Cancelled => "cancelled",
    SkippedUnavailable => "skipped_unavailable",
});

impl BotAutomationRunStatus {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::SkippedPrecheck
                | Self::Succeeded
                | Self::PartialSucceeded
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
    #[serde(default)]
    pub prompt: String,
    pub schedule: BotAutomationSchedule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default)]
    pub target_mode: BotAutomationTargetMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precheck: Option<BotAutomationPrecheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<BotAutomationPipeline>,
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
    pub pipeline: FieldPatch<BotAutomationPipeline>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item_runs: Vec<BotPipelineItemRun>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_errors: Vec<String>,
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
    pub item_runs: Option<Vec<BotPipelineItemRun>>,
    pub script_errors: Option<Vec<String>>,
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
        assert!(BotAutomationRunStatus::PartialSucceeded.is_terminal());
        assert!(BotAutomationRunStatus::Failed.is_terminal());
        assert!(BotAutomationRunStatus::Cancelled.is_terminal());
        assert!(BotAutomationRunStatus::SkippedUnavailable.is_terminal());

        assert!(!BotPipelineTaskStatus::Pending.is_terminal());
        assert!(!BotPipelineTaskStatus::Running.is_terminal());
        assert!(BotPipelineTaskStatus::Succeeded.is_terminal());
        assert!(BotPipelineTaskStatus::Failed.is_terminal());
        assert!(BotPipelineTaskStatus::TimedOut.is_terminal());
        assert!(BotPipelineTaskStatus::Cancelled.is_terminal());

        assert!(!BotPipelineItemStatus::Pending.is_terminal());
        assert!(!BotPipelineItemStatus::Running.is_terminal());
        assert!(!BotPipelineItemStatus::Summarizing.is_terminal());
        assert!(BotPipelineItemStatus::Succeeded.is_terminal());
        assert!(BotPipelineItemStatus::PartialSucceeded.is_terminal());
        assert!(BotPipelineItemStatus::Failed.is_terminal());
        assert!(BotPipelineItemStatus::Cancelled.is_terminal());
    }

    #[test]
    fn bot_pipeline_and_script_output_round_trip_and_preserve_legacy_compat() {
        // Legacy pre-Stage-1 JSON payloads omit new optional fields and must deserialize cleanly.
        let legacy_meta: BotSessionMeta = serde_json::from_value(json!({
            "botId": "bot-1",
            "mode": "normal",
            "isHomeChat": true
        }))
        .expect("deserialize legacy BotSessionMeta");
        assert!(!legacy_meta.is_worker_session);

        let legacy_precheck: BotAutomationPrecheck = serde_json::from_value(json!({
            "command": "git status -s",
            "timeoutSecs": 45
        }))
        .expect("deserialize legacy BotAutomationPrecheck");
        assert_eq!(legacy_precheck.cwd, None);
        assert_eq!(legacy_precheck.mode, BotScriptMode::ExitCode);

        // Structured JSON output emitted by scripts like `download_dumps.py --json`.
        let script_out: BotScriptOutput = serde_json::from_value(json!({
            "schemaVersion": 1,
            "action": "dispatch",
            "root": "F:/Temp/DumpAnalysis",
            "items": [{
                "key": "win/1322465",
                "id": 1322465,
                "platform": "win",
                "rel_dir": "win/1322465",
                "dir": "F:/Temp/DumpAnalysis/win/1322465",
                "subject": "D3D12 crash"
            }],
            "errors": [{
                "id": 9999,
                "stage": "download",
                "message": "transient error"
            }]
        }))
        .expect("deserialize BotScriptOutput");

        assert_eq!(script_out.action, BotScriptAction::Dispatch);
        assert_eq!(script_out.items.len(), 1);
        assert_eq!(script_out.items[0].key, "win/1322465");
        assert_eq!(
            script_out.items[0].fields.get("rel_dir"),
            Some(&json!("win/1322465"))
        );
        assert_eq!(script_out.errors.len(), 1);

        // Full Fan-out / Fan-in pipeline definition round-trip.
        let pipeline = BotAutomationPipeline {
            workspace_id: None,
            cwd: Some("F:/Temp/DumpAnalysis".to_string()),
            max_concurrent_items: 1,
            task_timeout_secs: 1800,
            targets: vec![
                BotPipelineTarget {
                    id: "neon".to_string(),
                    name: "Neon".to_string(),
                    provider_id: ProviderId::from("antigravity"),
                    model_override: Some("gemini-4-neon".to_string()),
                    thought_level_override: Some("xhigh".to_string()),
                    permission_mode: Some("auto".to_string()),
                    prompt_template: "Analyze {{item.rel_dir}} into {{item.rel_dir}}/neon.md"
                        .to_string(),
                    report_path_template: Some("{{item.dir}}/neon.md".to_string()),
                },
                BotPipelineTarget {
                    id: "astra".to_string(),
                    name: "Astra".to_string(),
                    provider_id: ProviderId::from("codex"),
                    model_override: Some("gpt-6.3-astra".to_string()),
                    thought_level_override: Some("xhigh".to_string()),
                    permission_mode: Some("full-access".to_string()),
                    prompt_template: "Analyze {{item.rel_dir}} into {{item.rel_dir}}/astra.md"
                        .to_string(),
                    report_path_template: Some("{{item.dir}}/astra.md".to_string()),
                },
            ],
            summary: BotPipelineSummaryConfig {
                mode: BotSummaryMode::LlmToHomeChat,
                prompt_template: "Summarize {{item.rel_dir}}".to_string(),
                alert_on_script_error: true,
            },
        };

        let encoded = serde_json::to_value(&pipeline).expect("serialize pipeline");
        let decoded: BotAutomationPipeline =
            serde_json::from_value(encoded).expect("deserialize pipeline");
        assert_eq!(decoded, pipeline);
    }
}
