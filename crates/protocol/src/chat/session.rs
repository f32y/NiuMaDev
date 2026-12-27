//! Session configuration options, plans, slash commands, queue, checkpoints, rewind, and turn metrics.

use std::borrow::Cow;
use std::collections::BTreeMap;

use nmd_base::impl_str_enum;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::bot::BotSessionMeta;
use crate::chat::interactions::AsyncQuestionAnswer;
use crate::chat::transcript::{BlobRef, FileReference, TurnOutcome};
use crate::provider::ProviderType;
use crate::workspace::ExternalChatSource;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnCheckpointRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_turn_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingNativeFork {
    pub source_chat_id: String,
    pub source_external_chat_id: String,
    pub source_provider_id: String,
    pub source_provider_type: ProviderType,
    pub source_total_items: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_last_item_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalImportMeta {
    pub source: ExternalChatSource,
    pub imported_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_mtime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_mtime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismissed_size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_local_write_at_ms: Option<u64>,
}

impl ExternalImportMeta {
    /// Updates watermark state after importing or reloading from disk, clearing prior dismissal
    /// and local-write suppression timestamps.
    pub fn mark_synced_from_disk(&mut self, watermark: Option<(u64, u64)>) {
        if let Some((mtime_ms, size_bytes)) = watermark {
            self.synced_mtime_ms = Some(mtime_ms);
            self.synced_size_bytes = Some(size_bytes);
        }

        self.dismissed_mtime_ms = None;
        self.dismissed_size_bytes = None;
        self.last_local_write_at_ms = None;
    }

    /// Updates watermark state after a local NiuMaDev write, setting suppression timestamp and
    /// optionally advancing the synced file watermark while clearing any prior dismissal.
    pub fn mark_local_write(&mut self, write_now_ms: u64, watermark: Option<(u64, u64)>) {
        self.last_local_write_at_ms = Some(write_now_ms);

        if let Some((mtime_ms, size_bytes)) = watermark {
            self.synced_mtime_ms = Some(mtime_ms);
            self.synced_size_bytes = Some(size_bytes);
            self.dismissed_mtime_ms = None;
            self.dismissed_size_bytes = None;
        }
    }

    /// Marks the current on-disk file watermark as dismissed until the file changes again.
    pub fn mark_dismissed(&mut self, mtime_ms: u64, size_bytes: u64) {
        self.dismissed_mtime_ms = Some(mtime_ms);
        self.dismissed_size_bytes = Some(size_bytes);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatBackendMeta {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub turn_checkpoints: BTreeMap<u32, TurnCheckpointRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_native_fork: Option<PendingNativeFork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_metrics: Option<ChatTurnMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_import: Option<ExternalImportMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_session: Option<BotSessionMeta>,
}

impl ChatBackendMeta {
    pub fn is_empty(&self) -> bool {
        self.turn_checkpoints.is_empty()
            && self.pending_native_fork.is_none()
            && self.last_turn_metrics.is_none()
            && self.external_import.is_none()
            && self.bot_session.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct StoredComposerDraft {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<BlobRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<FileReference>,
}

impl StoredComposerDraft {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.attachments.is_empty() && self.references.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ConfigSelectOption {
    pub value: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_custom: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_favorite: Option<bool>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub is_elevated_permission: bool,
}

impl ConfigSelectOption {
    pub fn new(value: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            name: name.into(),
            ..Self::default()
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_optional_description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }

    pub fn with_elevated_permission(mut self, elevated: bool) -> Self {
        self.is_elevated_permission = elevated;
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChatConfigOptionCategory {
    Mode,
    Model,
    ThoughtLevel,
    #[default]
    Other,
}

impl ChatConfigOptionCategory {
    /// Infers semantic option category from legacy `id` / `category` strings when
    /// `option_category` was omitted by older payloads or third-party ACP servers.
    pub fn infer(id: &str, category: Option<&str>) -> Self {
        if id.eq_ignore_ascii_case("mode")
            || category.is_some_and(|cat| cat.eq_ignore_ascii_case("mode"))
        {
            return Self::Mode;
        }
        if id.eq_ignore_ascii_case("model")
            || category.is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
        {
            return Self::Model;
        }
        if is_thought_level_option_id(id)
            || category.is_some_and(|cat| cat.eq_ignore_ascii_case("thought_level"))
        {
            return Self::ThoughtLevel;
        }

        Self::Other
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ChatConfigOptionType {
    Select,
    Boolean,
}

fn default_show_in_summary_pill() -> bool {
    true
}

/// Declarative composer summary-pill presentation hints supplied by the backend for an option.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ConfigOptionPresentation {
    #[serde(default = "default_show_in_summary_pill")]
    pub show_in_summary_pill: bool,
    #[serde(default)]
    pub hide_summary_when_default: bool,
}

impl Default for ConfigOptionPresentation {
    fn default() -> Self {
        Self {
            show_in_summary_pill: true,
            hide_summary_when_default: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ChatConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub option_category: ChatConfigOptionCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub option_type: ChatConfigOptionType,
    pub current_value: String,
    #[serde(default)]
    pub options: Vec<ConfigSelectOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<ConfigOptionPresentation>,
}

impl ChatConfigOption {
    /// Builds a select-type `ChatConfigOption` with category defaulting to `id` and semantic
    /// `option_category` inferred from `id`.
    pub fn select(
        id: impl Into<String>,
        name: impl Into<String>,
        current_value: impl Into<String>,
        options: Vec<ConfigSelectOption>,
    ) -> Self {
        let id = id.into();
        let option_category = ChatConfigOptionCategory::infer(&id, Some(&id));

        Self {
            category: Some(id.clone()),
            id,
            name: name.into(),
            option_category,
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: current_value.into(),
            options,
            presentation: None,
        }
    }

    pub fn with_presentation(mut self, presentation: ConfigOptionPresentation) -> Self {
        self.presentation = Some(presentation);
        self
    }

    /// Returns the semantic category of this option, falling back to `id`/`category` inference
    /// when deserialized from payloads that omit `option_category`.
    pub fn effective_category(&self) -> ChatConfigOptionCategory {
        if self.option_category != ChatConfigOptionCategory::Other {
            self.option_category
        } else {
            ChatConfigOptionCategory::infer(&self.id, self.category.as_deref())
        }
    }

    pub fn is_mode(&self) -> bool {
        self.effective_category() == ChatConfigOptionCategory::Mode
    }

    pub fn is_model(&self) -> bool {
        self.effective_category() == ChatConfigOptionCategory::Model
    }

    /// Returns whether this config option represents the reasoning / thinking effort selector.
    pub fn is_thought_level(&self) -> bool {
        self.effective_category() == ChatConfigOptionCategory::ThoughtLevel
    }
}

/// Returns whether a config option ID denotes a reasoning / thinking effort selector across
/// ACP, Claude, Codex, and DeepSeek Harness adapters.
pub fn is_thought_level_option_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed.eq_ignore_ascii_case("thought_level")
        || trimmed.eq_ignore_ascii_case("reasoning_effort")
        || trimmed.eq_ignore_ascii_case("effort")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum PlanStepPriority {
    Low,
    Medium,
    High,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PlanStep {
    pub content: String,
    pub status: PlanStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<PlanStepPriority>,
}

/// Returns whether a plan still has at least one incomplete step to display.
/// Empty plans and plans whose steps are all `Completed` are hidden.
pub fn has_active_plan(steps: &[PlanStep]) -> bool {
    steps
        .iter()
        .any(|step| step.status != PlanStepStatus::Completed)
}

/// Promotes trailing `InProgress` steps to `Completed` when a turn finishes cleanly
/// (`TurnOutcome::Completed`) and no `Pending` steps remain.
///
/// Some agent harnesses occasionally end a turn with the final assistant reply without emitting
/// one last `update_steps` call to mark the final in-progress step(s) done. Cancelled/errored
/// turns and plans with remaining `Pending` steps are returned unchanged so paused or incomplete
/// checklists remain truthful.
pub fn settle_turn_plan_steps<'a>(
    steps: &'a [PlanStep],
    outcome: TurnOutcome,
) -> Cow<'a, [PlanStep]> {
    if outcome != TurnOutcome::Completed
        || steps.is_empty()
        || steps
            .iter()
            .any(|step| step.status == PlanStepStatus::Pending)
        || !steps
            .iter()
            .any(|step| step.status == PlanStepStatus::InProgress)
    {
        return Cow::Borrowed(steps);
    }

    let settled = steps
        .iter()
        .map(|step| {
            let mut next = step.clone();
            if next.status == PlanStepStatus::InProgress {
                next.status = PlanStepStatus::Completed;
            }
            next
        })
        .collect();

    Cow::Owned(settled)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum SlashCommandType {
    #[default]
    Command,
    Skill,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub command_type: SlashCommandType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl SlashCommand {
    pub fn command(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            command_type: SlashCommandType::Command,
            argument_hint: None,
            path: None,
        }
    }

    pub fn skill(
        name: impl Into<String>,
        description: impl Into<String>,
        path: Option<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            command_type: SlashCommandType::Skill,
            argument_hint: None,
            path,
        }
    }

    pub fn with_argument_hint(mut self, argument_hint: Option<String>) -> Self {
        self.argument_hint = argument_hint;
        self
    }
}

/// Token accounting from one provider reporting scope. `total_tokens` is the reported total;
/// optional categories describe parts of that total and stay absent when unreported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageBreakdown {
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_output_tokens: Option<u64>,
}

impl TokenUsageBreakdown {
    /// Constructs a breakdown with only a reported total (e.g. post-compaction).
    pub const fn total_only(total_tokens: u64) -> Self {
        Self {
            total_tokens,
            input_tokens: None,
            cache_read_input_tokens: None,
            cache_write_input_tokens: None,
            output_tokens: None,
            reasoning_output_tokens: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ContextUsageScope {
    Thread,
    LastTurn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ScopedTokenUsage {
    pub scope: ContextUsageScope,
    pub breakdown: TokenUsageBreakdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub window_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<TokenUsageBreakdown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cumulative: Option<ScopedTokenUsage>,
}

impl ContextUsage {
    pub const fn new(used_tokens: u64, window_tokens: u64) -> Self {
        Self {
            used_tokens,
            window_tokens,
            current: None,
            cumulative: None,
        }
    }

    pub const fn max_tokens(self) -> Option<u64> {
        if self.window_tokens > 0 {
            Some(self.window_tokens)
        } else {
            None
        }
    }

    pub fn used_ratio(self) -> Option<f32> {
        let max_tokens = self.max_tokens()?;
        Some((self.used_tokens as f32 / max_tokens as f32).clamp(0.0, 1.0))
    }

    pub fn used_percent(self) -> Option<u32> {
        let ratio = self.used_ratio()?;
        Some((ratio * 100.0).round() as u32)
    }
}

/// One labelled part of what currently fills the context window (such as system prompt,
/// tool definitions, or conversation messages).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContextSegment {
    pub label: String,
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    pub deferred: bool,
}

/// How the context window is currently filled by content categories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ContextComposition {
    pub segments: Vec<ContextSegment>,
    pub used_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold: Option<u64>,
}

/// Whole-log conversation counters folded by a backend over its full session history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ChatSessionStats {
    pub turns: u64,
    pub steps: u64,
    pub model_ms: u64,
    pub tool_ms: u64,
    #[serde(default)]
    pub decode_tokens: u64,
    #[serde(default)]
    pub decode_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QueuedPromptItem {
    pub id: String,
    pub text: String,
    /// Identifies a pending reply without parsing its message body on the UI thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub async_question_message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
    #[serde(default)]
    pub attachments: Vec<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<FileReference>>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editing: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum QueuePauseReason {
    Cancelled,
    Error,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SteeringMode {
    PromptInject,
    Extension,
    CancelRestart,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RewindCapabilities {
    #[serde(default)]
    pub conversation: bool,
    #[serde(default)]
    pub files: bool,
}

impl RewindCapabilities {
    pub const fn any(self) -> bool {
        self.conversation || self.files
    }

    pub const fn default_scope(self) -> Option<RewindScope> {
        match (self.conversation, self.files) {
            (true, true) => Some(RewindScope::ConversationAndFiles),
            (true, false) => Some(RewindScope::ConversationOnly),
            (false, true) => Some(RewindScope::FilesOnly),
            (false, false) => None,
        }
    }

    pub const fn supports_scope(self, scope: RewindScope) -> bool {
        match scope {
            RewindScope::ConversationOnly => self.conversation,
            RewindScope::FilesOnly => self.files,
            RewindScope::ConversationAndFiles => self.conversation && self.files,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RewindScope {
    ConversationOnly,
    FilesOnly,
    ConversationAndFiles,
}

impl RewindScope {
    pub const fn includes_conversation(self) -> bool {
        matches!(self, Self::ConversationOnly | Self::ConversationAndFiles)
    }

    pub const fn includes_files(self) -> bool {
        matches!(self, Self::FilesOnly | Self::ConversationAndFiles)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChatPhase {
    #[default]
    Idle,
    Starting,
    Replaying,
    Ready,
    Prompting,
    AwaitingPermission,
    Cancelling,
    AuthRequired,
    Error,
    Closed,
}

impl_str_enum!(ChatPhase {
    Idle => "idle",
    Starting => "starting",
    Replaying => "replaying",
    Ready => "ready",
    Prompting => "prompting",
    AwaitingPermission => "awaiting_permission",
    Cancelling => "cancelling",
    AuthRequired => "auth_required",
    Error => "error",
    Closed => "closed",
});

impl ChatPhase {
    /// Returns `true` when the chat is actively running or starting a turn, during which
    /// permission mode changes and native fork/rewind actions are blocked.
    pub const fn is_working(self) -> bool {
        matches!(
            self,
            Self::Starting
                | Self::Replaying
                | Self::Prompting
                | Self::AwaitingPermission
                | Self::Cancelling
        )
    }

    /// Returns `true` when an in-flight turn or startup can be cancelled by the user.
    pub const fn can_cancel(self) -> bool {
        self.is_working() && !matches!(self, Self::Cancelling)
    }

    /// Returns `true` while an active prompt turn is executing, waiting on permission, or cancelling.
    pub const fn is_active_turn(self) -> bool {
        matches!(
            self,
            Self::Prompting | Self::AwaitingPermission | Self::Cancelling
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewoundPromptDraft {
    pub text: String,
    pub attachments: Vec<BlobRef>,
    pub references: Vec<FileReference>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindChatOutcome {
    pub scope: RewindScope,
    pub target_turn: u32,
    pub restored_prompt: Option<RewoundPromptDraft>,
    pub files_changed: Option<Vec<String>>,
    pub insertions: Option<u64>,
    pub deletions: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ChatTurnMetrics {
    pub turn: u32,
    pub ttft_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_ttft_ms: Option<u64>,
    pub cache_hit_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub generation_ms: Option<u64>,
    pub tokens_per_sec: Option<f64>,
    pub tokens_per_sec_estimated: bool,
    pub streaming: bool,
    pub updated_at_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_import_meta_watermark_transitions_are_consistent() {
        let mut meta = ExternalImportMeta {
            source: ExternalChatSource::Claude,
            imported_at_ms: 100,
            source_cwd: None,
            file_path: Some("/tmp/session.jsonl".to_string()),
            synced_mtime_ms: None,
            synced_size_bytes: None,
            dismissed_mtime_ms: None,
            dismissed_size_bytes: None,
            last_local_write_at_ms: None,
        };

        meta.mark_synced_from_disk(Some((1_000, 256)));
        assert_eq!(meta.synced_mtime_ms, Some(1_000));
        assert_eq!(meta.synced_size_bytes, Some(256));
        assert_eq!(meta.dismissed_mtime_ms, None);
        assert_eq!(meta.dismissed_size_bytes, None);
        assert_eq!(meta.last_local_write_at_ms, None);

        meta.mark_dismissed(2_000, 512);
        assert_eq!(meta.dismissed_mtime_ms, Some(2_000));
        assert_eq!(meta.dismissed_size_bytes, Some(512));

        // Local write without disk watermark sets suppression while leaving watermarks untouched.
        meta.mark_local_write(2_500, None);
        assert_eq!(meta.last_local_write_at_ms, Some(2_500));
        assert_eq!(meta.synced_mtime_ms, Some(1_000));
        assert_eq!(meta.dismissed_mtime_ms, Some(2_000));

        // Local write with disk watermark advances synced state and clears dismissal.
        meta.mark_local_write(3_000, Some((3_000, 640)));
        assert_eq!(meta.last_local_write_at_ms, Some(3_000));
        assert_eq!(meta.synced_mtime_ms, Some(3_000));
        assert_eq!(meta.synced_size_bytes, Some(640));
        assert_eq!(meta.dismissed_mtime_ms, None);
        assert_eq!(meta.dismissed_size_bytes, None);

        // Reloading from disk clears local-write suppression and prior dismissal.
        meta.mark_dismissed(3_500, 700);
        meta.mark_synced_from_disk(Some((4_000, 1_024)));
        assert_eq!(meta.synced_mtime_ms, Some(4_000));
        assert_eq!(meta.synced_size_bytes, Some(1_024));
        assert_eq!(meta.dismissed_mtime_ms, None);
        assert_eq!(meta.dismissed_size_bytes, None);
        assert_eq!(meta.last_local_write_at_ms, None);
    }
}
