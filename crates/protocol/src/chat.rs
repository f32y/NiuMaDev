use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::id::{
    BackgroundTaskId, BlobId, ChatId, HtmlRenderId, SubagentId, ToolCallId, TranscriptItemId,
    is_valid_sha256_hex,
};
use crate::mcp::McpPermissionTarget;
use crate::provider::ProviderKind;
use crate::workspace::ExternalChatSource;

pub const OUTLINE_PREVIEW_MAX_CHARS: usize = 240;
pub const HTML_RENDER_MIN_HEIGHT: u32 = 80;
pub const HTML_RENDER_MAX_HEIGHT: u32 = 4000;
pub const HTML_RENDER_DEFAULT_HEIGHT: u32 = 360;
pub const HTML_RENDER_MAX_TITLE_LENGTH: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobRef {
    pub blob_id: BlobId,
    pub media_type: String,
    pub byte_length: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HtmlRenderRef {
    pub render_id: HtmlRenderId,
    pub title: String,
    pub height: u32,
    pub byte_length: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileReferenceKind {
    File,
    Directory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileReference {
    pub relative_path: String,
    pub absolute_path: String,
    pub kind: FileReferenceKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolLocation {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolDiffChangeKind {
    Added,
    Edited,
    Deleted,
}

fn is_zero_u32(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDiffHunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub omitted_before: u32,

    /// Lines prefixed with `' '` (context), `'+'` (added), or `'-'` (removed).
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrecomputedToolDiff {
    pub added: u32,
    pub deleted: u32,
    pub content_hash: u64,
    pub hunks: Vec<ToolDiffHunk>,
}

impl PrecomputedToolDiff {
    pub fn estimated_bytes(&self) -> usize {
        let hunk_bytes: usize = self
            .hunks
            .iter()
            .map(|hunk| 32 + hunk.lines.iter().map(|line| 24 + line.len()).sum::<usize>())
            .sum();

        48 + hunk_bytes
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    #[serde(default)]
    pub new_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_kind: Option<ToolDiffChangeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precomputed: Option<PrecomputedToolDiff>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionAnswerReceiptEntry {
    pub question: String,
    pub answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<bool>,
}

const OPTIONAL_FREEFORM_PREFIX: &str = "Optional free-form answer to:";

/// Collapses companion optional free-form elicitation fields (`Optional free-form answer to: <q>`)
/// into their parent question entry and strips whitespace-only answers so answered question cards
/// match AGY's compact Q&A presentation for both new and previously persisted receipts.
pub fn normalize_question_receipt_entries(
    entries: &[QuestionAnswerReceiptEntry],
) -> Vec<QuestionAnswerReceiptEntry> {
    let mut normalized: Vec<QuestionAnswerReceiptEntry> = Vec::with_capacity(entries.len());

    for entry in entries {
        let trimmed_answer = entry.answer.trim();

        if let Some(target_question) = entry
            .question
            .strip_prefix(OPTIONAL_FREEFORM_PREFIX)
            .map(str::trim)
            && !target_question.is_empty()
            && let Some(parent) = normalized
                .iter_mut()
                .rev()
                .find(|existing| existing.question.trim() == target_question)
        {
            if !trimmed_answer.is_empty() {
                let write_in = format!("{trimmed_answer} (write-in)");

                if parent.answer.is_empty() {
                    parent.answer = write_in;
                } else {
                    parent.answer = format!("{}, {write_in}", parent.answer);
                }

                parent.skipped = None;
            }

            continue;
        }

        normalized.push(QuestionAnswerReceiptEntry {
            question: entry.question.clone(),
            answer: trimmed_answer.to_string(),
            skipped: entry.skipped,
        });
    }

    normalized
}

fn extract_optional_freeform_target(field: &QuestionField) -> Option<&str> {
    if field.input_kind != QuestionFieldKind::Text || field.required || !field.options.is_empty() {
        return None;
    }

    field
        .prompt
        .trim()
        .strip_prefix(OPTIONAL_FREEFORM_PREFIX)
        .or_else(|| {
            field
                .header
                .as_deref()
                .and_then(|header| header.trim().strip_prefix(OPTIONAL_FREEFORM_PREFIX))
        })
        .map(str::trim)
        .filter(|target| !target.is_empty())
}

/// Folds companion optional free-form text fields (`Optional free-form answer to: <q>`)
/// into their parent choice field (`allow_other = true`, `other_field_id = Some(companion_id)`)
/// so multi-question forms present one step per logical question instead of duplicating steps.
pub fn fold_optional_freeform_fields(fields: Vec<QuestionField>) -> Vec<QuestionField> {
    let mut folded: Vec<QuestionField> = Vec::with_capacity(fields.len());
    let mut deferred_companions: Vec<(String, String)> = Vec::new();

    for field in fields {
        if let Some(target_question) = extract_optional_freeform_target(&field) {
            if let Some(parent) = folded.iter_mut().rev().find(|existing| {
                matches!(
                    existing.input_kind,
                    QuestionFieldKind::SingleSelect | QuestionFieldKind::MultiSelect
                ) && existing.other_field_id.is_none()
                    && (existing.prompt.trim() == target_question
                        || existing.header.as_deref().map(str::trim) == Some(target_question))
            }) {
                parent.allow_other = true;
                parent.other_field_id = Some(field.id);

                continue;
            }

            deferred_companions.push((target_question.to_string(), field.id.clone()));
            folded.push(field);

            continue;
        }

        folded.push(field);
    }

    if deferred_companions.is_empty() {
        return folded;
    }

    let mut absorbed_ids: HashSet<String> = HashSet::new();

    for (target_question, companion_id) in deferred_companions {
        if let Some(parent) = folded.iter_mut().find(|existing| {
            existing.id != companion_id
                && matches!(
                    existing.input_kind,
                    QuestionFieldKind::SingleSelect | QuestionFieldKind::MultiSelect
                )
                && existing.other_field_id.is_none()
                && (existing.prompt.trim() == target_question
                    || existing.header.as_deref().map(str::trim) == Some(target_question.as_str()))
        }) {
            parent.allow_other = true;
            parent.other_field_id = Some(companion_id.clone());

            absorbed_ids.insert(companion_id);
        }
    }

    if !absorbed_ids.is_empty() {
        folded.retain(|field| !absorbed_ids.contains(&field.id));
    }

    folded
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionAnswerRequestKind {
    Form,
    Url,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionAnswerOutcome {
    Answered,
    Accepted,
    Declined,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    #[default]
    General,
    ContextCompacted,
}

impl NoticeKind {
    pub fn is_general(&self) -> bool {
        matches!(self, Self::General)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

impl SubagentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        let normalized = lower.strip_prefix("subagent_state_").unwrap_or(&lower);

        match normalized {
            "pending" | "starting" | "queued" => Self::Pending,
            "running" | "active" | "in_progress" | "working" => Self::Running,
            "idle" | "alive" | "waiting" => Self::Idle,
            "completed" | "done" | "succeeded" | "finished" => Self::Completed,
            "failed" | "error" => Self::Failed,
            "stopped" | "killed" | "cancelled" | "canceled" | "terminated" => Self::Stopped,
            _ => Self::Unknown,
        }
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

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentOperation {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundTaskKind {
    Command,
    Workflow,
    Monitor,
    #[default]
    Unknown,
}

impl BackgroundTaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Workflow => "workflow",
            Self::Monitor => "monitor",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "command" => Self::Command,
            "workflow" => Self::Workflow,
            "monitor" => Self::Monitor,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

impl BackgroundTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "stopping" => Self::Stopping,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundTaskOutputChannel {
    Stdout,
    Stderr,
    Log,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[serde(rename_all = "camelCase")]
pub struct BackgroundTask {
    pub task_id: BackgroundTaskId,
    pub group_id: String,
    pub turn: u32,
    pub task_kind: BackgroundTaskKind,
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
        self.is_daemon != Some(true)
            && matches!(
                self.status,
                BackgroundTaskStatus::Pending
                    | BackgroundTaskStatus::Running
                    | BackgroundTaskStatus::Stopping
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessageItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<FileReference>>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessageItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<BlobRef>>,
    pub streaming: bool,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThoughtItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub text: String,
    pub streaming: bool,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub tool_call_id: ToolCallId,
    pub name: String,
    pub title: String,
    pub tool_kind: ToolCallKind,
    pub status: ToolCallStatus,
    #[serde(default)]
    pub locations: Vec<ToolLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diffs: Option<Vec<ToolDiff>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<BlobRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_render: Option<HtmlRenderRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionAnswerItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub request_kind: QuestionAnswerRequestKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub entries: Vec<QuestionAnswerReceiptEntry>,
    pub outcome: QuestionAnswerOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<u64>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub level: NoticeLevel,
    #[serde(default, skip_serializing_if = "NoticeKind::is_general")]
    pub notice_kind: NoticeKind,
    pub message: String,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnStatusItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub status: TurnOutcome,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Vec<PlanStep>>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentItem {
    pub id: TranscriptItemId,
    #[serde(flatten)]
    pub summary: SubagentSummary,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub task_id: BackgroundTaskId,
    pub group_id: String,
    pub task_kind: BackgroundTaskKind,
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
    pub created_at_ms: u64,
}

/// Item ID prefix used for the separate transcript entry appended when a background task settles
/// after intervening conversation items have already appeared.
pub const BACKGROUND_TASK_SETTLED_ID_PREFIX: &str = "bgtask-done-";

impl BackgroundTaskItem {
    /// Returns whether this transcript item is the completion/settlement entry for a background task.
    pub fn is_settlement_entry(&self) -> bool {
        self.id
            .as_str()
            .starts_with(BACKGROUND_TASK_SETTLED_ID_PREFIX)
    }

    /// Projects this transcript item into a `BackgroundTask` summary record.
    pub fn to_background_task(&self) -> BackgroundTask {
        BackgroundTask {
            task_id: self.task_id.clone(),
            group_id: self.group_id.clone(),
            turn: self.turn,
            task_kind: self.task_kind,
            label: self.label.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            status: self.status,
            started_at_ms: self.started_at_ms,
            settled_at_ms: self.settled_at_ms,
            duration_ms: self.duration_ms,
            exit_code: self.exit_code,
            progress: self.progress.clone(),
            summary: self.summary.clone(),
            error: self.error.clone(),
            output_preview: self.output_preview.clone(),
            output_file: self.output_file.clone(),
            resource_links: self.resource_links.clone(),
            parent_tool_call_id: self.parent_tool_call_id.clone(),
            parent_subagent_id: self.parent_subagent_id.clone(),
            can_stop: self.can_stop,
            has_output: self.has_output,
            is_daemon: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    #[default]
    Plan,
    Document,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactStatus {
    #[default]
    Draft,
    AwaitingReview,
    Approved,
    Dismissed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub artifact_id: String,
    #[serde(default)]
    pub artifact_kind: ArtifactKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub request_feedback: bool,
    #[serde(default)]
    pub status: ArtifactStatus,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscriptItem {
    UserMessage(Box<UserMessageItem>),
    AssistantMessage(Box<AssistantMessageItem>),
    Thought(Box<ThoughtItem>),
    ToolCall(Box<ToolCallItem>),
    QuestionAnswer(Box<QuestionAnswerItem>),
    Notice(Box<NoticeItem>),
    TurnStatus(Box<TurnStatusItem>),
    Subagent(Box<SubagentItem>),
    BackgroundTask(Box<BackgroundTaskItem>),
    Artifact(Box<ArtifactItem>),
}

impl TranscriptItem {
    pub fn id(&self) -> &TranscriptItemId {
        match self {
            Self::UserMessage(item) => &item.id,
            Self::AssistantMessage(item) => &item.id,
            Self::Thought(item) => &item.id,
            Self::ToolCall(item) => &item.id,
            Self::QuestionAnswer(item) => &item.id,
            Self::Notice(item) => &item.id,
            Self::TurnStatus(item) => &item.id,
            Self::Subagent(item) => &item.id,
            Self::BackgroundTask(item) => &item.id,
            Self::Artifact(item) => &item.id,
        }
    }

    pub fn turn(&self) -> u32 {
        match self {
            Self::UserMessage(item) => item.turn,
            Self::AssistantMessage(item) => item.turn,
            Self::Thought(item) => item.turn,
            Self::ToolCall(item) => item.turn,
            Self::QuestionAnswer(item) => item.turn,
            Self::Notice(item) => item.turn,
            Self::TurnStatus(item) => item.turn,
            Self::Subagent(item) => item.summary.turn,
            Self::BackgroundTask(item) => item.turn,
            Self::Artifact(item) => item.turn,
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::UserMessage(_) => "user_message",
            Self::AssistantMessage(_) => "assistant_message",
            Self::Thought(_) => "thought",
            Self::ToolCall(_) => "tool_call",
            Self::QuestionAnswer(_) => "question_answer",
            Self::Notice(_) => "notice",
            Self::TurnStatus(_) => "turn_status",
            Self::Subagent(_) => "subagent",
            Self::BackgroundTask(_) => "background_task",
            Self::Artifact(_) => "artifact",
        }
    }

    pub fn created_at_ms(&self) -> u64 {
        match self {
            Self::UserMessage(item) => item.created_at_ms,
            Self::AssistantMessage(item) => item.created_at_ms,
            Self::Thought(item) => item.created_at_ms,
            Self::ToolCall(item) => item.created_at_ms,
            Self::QuestionAnswer(item) => item.created_at_ms,
            Self::Notice(item) => item.created_at_ms,
            Self::TurnStatus(item) => item.created_at_ms,
            Self::Subagent(item) => item.created_at_ms,
            Self::BackgroundTask(item) => item.created_at_ms,
            Self::Artifact(item) => item.created_at_ms,
        }
    }

    pub fn without_streaming(&self) -> Self {
        match self {
            Self::AssistantMessage(item) if item.streaming => {
                let mut cloned = item.as_ref().clone();

                cloned.streaming = false;

                Self::AssistantMessage(Box::new(cloned))
            }
            Self::Thought(item) if item.streaming => {
                let mut cloned = item.as_ref().clone();

                cloned.streaming = false;

                Self::Thought(Box::new(cloned))
            }
            other => other.clone(),
        }
    }

    pub fn collect_blob_ids(&self, out: &mut HashSet<BlobId>) {
        match self {
            Self::UserMessage(item) => {
                for attachment in &item.attachments {
                    if is_valid_sha256_hex(attachment.blob_id.as_str()) {
                        out.insert(attachment.blob_id.clone());
                    }
                }
            }
            Self::AssistantMessage(item) => {
                if let Some(images) = &item.images {
                    for image in images {
                        if is_valid_sha256_hex(image.blob_id.as_str()) {
                            out.insert(image.blob_id.clone());
                        }
                    }
                }
            }
            Self::ToolCall(item) => {
                if let Some(images) = &item.images {
                    for image in images {
                        if is_valid_sha256_hex(image.blob_id.as_str()) {
                            out.insert(image.blob_id.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub fn collect_html_render_ids(&self, out: &mut HashSet<HtmlRenderId>) {
        let Self::ToolCall(item) = self else {
            return;
        };

        if let Some(render) = &item.html_render
            && is_valid_sha256_hex(render.render_id.as_str())
        {
            out.insert(render.render_id.clone());
        }

        if let Some(output_text) = &item.output_text
            && let Some(render) = extract_html_render_ref_from_tool_output(output_text)
        {
            out.insert(render.render_id);
        }
    }
}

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
    pub source_provider_kind: ProviderKind,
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
}

impl ChatBackendMeta {
    pub fn is_empty(&self) -> bool {
        self.turn_checkpoints.is_empty()
            && self.pending_native_fork.is_none()
            && self.last_turn_metrics.is_none()
            && self.external_import.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatConfigOptionType {
    Select,
    Boolean,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub option_type: ChatConfigOptionType,
    pub current_value: String,
    #[serde(default)]
    pub options: Vec<ConfigSelectOption>,
}

impl ChatConfigOption {
    /// Builds a select-type `ChatConfigOption` with category defaulting to `id`.
    pub fn select(
        id: impl Into<String>,
        name: impl Into<String>,
        current_value: impl Into<String>,
        options: Vec<ConfigSelectOption>,
    ) -> Self {
        let id = id.into();
        Self {
            category: Some(id.clone()),
            id,
            name: name.into(),
            description: None,
            option_type: ChatConfigOptionType::Select,
            current_value: current_value.into(),
            options,
        }
    }

    /// Returns whether this config option represents the reasoning / thinking effort selector.
    pub fn is_thought_level(&self) -> bool {
        is_thought_level_option_id(&self.id)
            || self
                .category
                .as_deref()
                .is_some_and(|cat| cat.eq_ignore_ascii_case("thought_level"))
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
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionPrompt {
    pub permission_request_id: String,
    pub tool_call_id: ToolCallId,
    pub title: String,
    pub tool_kind: ToolCallKind,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[serde(rename_all = "snake_case")]
pub enum QuestionFieldKind {
    SingleSelect,
    MultiSelect,
    Text,
    Number,
    Integer,
    Boolean,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionField {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub prompt: String,
    pub input_kind: QuestionFieldKind,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionPromptSource {
    ElicitationForm,
    PermissionInteraction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionPrompt {
    pub question_request_id: String,
    pub source: QuestionPromptSource,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanStepPriority {
    Low,
    Medium,
    High,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[serde(rename_all = "lowercase")]
pub enum SlashCommandKind {
    #[default]
    Command,
    Skill,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub kind: SlashCommandKind,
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
            kind: SlashCommandKind::Command,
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
            kind: SlashCommandKind::Skill,
            argument_hint: None,
            path,
        }
    }

    pub fn with_argument_hint(mut self, argument_hint: Option<String>) -> Self {
        self.argument_hint = argument_hint;

        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub window_tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedPromptItem {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<FileReference>>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editing: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuePauseReason {
    Cancelled,
    Error,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteeringMode {
    PromptInject,
    Extension,
    CancelRestart,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

    pub const fn for_provider_kind(kind: ProviderKind) -> Self {
        match kind {
            ProviderKind::Claude => Self {
                conversation: true,
                files: true,
            },
            ProviderKind::Codex => Self {
                conversation: true,
                files: false,
            },
            ProviderKind::Acp | ProviderKind::Antigravity | ProviderKind::Dsh => Self {
                conversation: false,
                files: false,
            },
        }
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

impl ChatPhase {
    /// Returns `true` when the chat is actively running or starting a turn, during which
    /// permission mode changes and native fork/rewind actions are blocked.
    pub fn is_working(self) -> bool {
        matches!(
            self,
            Self::Starting
                | Self::Replaying
                | Self::Prompting
                | Self::AwaitingPermission
                | Self::Cancelling
        )
    }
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewoundPromptDraft {
    pub text: String,
    pub attachments: Vec<BlobRef>,
    pub references: Vec<FileReference>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindRuntimeOutcome {
    pub scope: RewindScope,
    pub target_turn: u32,
    pub restored_prompt: Option<RewoundPromptDraft>,
    pub files_changed: Option<Vec<String>>,
    pub insertions: Option<u64>,
    pub deletions: Option<u64>,
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStopOutcome {
    Stopped,
    NotRunning,
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineEntry {
    pub item_id: TranscriptItemId,
    pub seq: usize,
    pub turn: u32,
    pub user_preview: String,
    pub assistant_preview: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationOutline {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub total_items: usize,
    pub entries: Vec<OutlineEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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

/// Returns the most recent activity timestamp represented by a single transcript item.
pub fn transcript_item_activity_at_ms(item: &TranscriptItem) -> u64 {
    match item {
        TranscriptItem::TurnStatus(status) => status.ended_at_ms.max(status.created_at_ms),
        TranscriptItem::Subagent(subagent) => subagent
            .summary
            .settled_at_ms
            .unwrap_or(subagent.summary.started_at_ms)
            .max(subagent.created_at_ms),
        TranscriptItem::BackgroundTask(task) => task
            .settled_at_ms
            .unwrap_or(task.started_at_ms)
            .max(task.created_at_ms),
        _ => item.created_at_ms(),
    }
}

/// Derives the most recent message or reply activity timestamp across transcript items
/// (including user prompts, assistant replies, tool calls, and settled turns) for recency display.
pub fn derive_last_chat_activity_at_ms(items: &[TranscriptItem]) -> Option<u64> {
    items
        .iter()
        .map(transcript_item_activity_at_ms)
        .filter(|&ts| ts > 0)
        .max()
}

pub fn derive_last_model_activity_at_ms(items: &[TranscriptItem]) -> Option<u64> {
    for item in items.iter().rev() {
        match item {
            TranscriptItem::TurnStatus(status) if status.status != TurnOutcome::Error => {
                return Some(status.ended_at_ms);
            }
            TranscriptItem::Subagent(subagent) => {
                return Some(
                    subagent
                        .summary
                        .settled_at_ms
                        .unwrap_or(subagent.summary.started_at_ms),
                );
            }
            TranscriptItem::BackgroundTask(task) => {
                return Some(task.settled_at_ms.unwrap_or(task.started_at_ms));
            }
            TranscriptItem::Artifact(artifact) => return Some(artifact.created_at_ms),
            TranscriptItem::AssistantMessage(message) => return Some(message.created_at_ms),
            TranscriptItem::Thought(thought) => return Some(thought.created_at_ms),
            TranscriptItem::ToolCall(tool) => return Some(tool.created_at_ms),
            _ => {}
        }
    }

    None
}

pub fn truncate_preview_text(text: &str, max_chars: usize) -> String {
    let mut end_byte = text.len();

    for (char_count, (byte_index, _)) in text.char_indices().enumerate() {
        if char_count == max_chars {
            end_byte = byte_index;

            break;
        }
    }

    if end_byte == text.len() {
        text.to_string()
    } else {
        text[..end_byte].trim_end().to_string()
    }
}

fn collapse_whitespace(text: &str) -> String {
    let mut output = String::with_capacity(text.len().min(OUTLINE_PREVIEW_MAX_CHARS + 16));
    let mut last_was_space = true;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                output.push(' ');

                last_was_space = true;
            }
        } else {
            output.push(ch);

            last_was_space = false;
        }
    }

    output.trim().to_string()
}

fn strip_markdown_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();

    if let Some(rest) = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix('>'))
    {
        let after_markers = rest.trim_start_matches(['#', '>']);

        if let Some(after_space) = after_markers.strip_prefix(char::is_whitespace) {
            return after_space.trim_start();
        }
    }

    if let Some(first) = trimmed.chars().next()
        && matches!(first, '-' | '*' | '+')
    {
        let rest = &trimmed[first.len_utf8()..];

        if let Some(after_space) = rest.strip_prefix(char::is_whitespace) {
            return after_space.trim_start();
        }
    }

    let digit_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();

    if digit_len > 0 {
        let rest = &trimmed[digit_len..];

        if let Some(after_punct) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))
            && let Some(after_space) = after_punct.strip_prefix(char::is_whitespace)
        {
            return after_space.trim_start();
        }
    }

    trimmed
}

fn strip_inline_markdown(line: &str) -> String {
    let mut out = String::with_capacity(line.len());

    let chars: Vec<char> = line.chars().collect();

    let mut index = 0;

    while index < chars.len() {
        if chars[index] == '!' && index + 1 < chars.len() && chars[index + 1] == '[' {
            if let Some((label, next_index)) = parse_markdown_link(&chars, index + 1) {
                out.push_str(&label);

                index = next_index;

                continue;
            }
        } else if chars[index] == '['
            && let Some((label, next_index)) = parse_markdown_link(&chars, index)
        {
            out.push_str(&label);

            index = next_index;

            continue;
        }

        let ch = chars[index];

        if !matches!(ch, '`' | '*' | '_' | '~') {
            out.push(ch);
        }

        index += 1;
    }

    collapse_whitespace(&out)
}

fn parse_markdown_link(chars: &[char], open_bracket: usize) -> Option<(String, usize)> {
    let mut close_bracket = open_bracket + 1;

    while close_bracket < chars.len() && chars[close_bracket] != ']' {
        close_bracket += 1;
    }

    if close_bracket + 1 >= chars.len() || chars[close_bracket + 1] != '(' {
        return None;
    }

    let mut close_paren = close_bracket + 2;

    while close_paren < chars.len() && chars[close_paren] != ')' {
        close_paren += 1;
    }

    if close_paren >= chars.len() {
        return None;
    }

    let label: String = chars[open_bracket + 1..close_bracket].iter().collect();

    Some((label, close_paren + 1))
}

pub fn format_assistant_reply_preview(markdown: &str, max_chars: usize) -> Option<String> {
    if markdown.is_empty() {
        return None;
    }

    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut lines = Vec::new();
    let mut collected = 0usize;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let marker = trimmed.chars().next().unwrap_or('`');

            if !in_fence {
                in_fence = true;
                fence_char = marker;
            } else if marker == fence_char {
                in_fence = false;
                fence_char = '\0';
            }

            continue;
        }

        if in_fence || trimmed.is_empty() {
            continue;
        }

        let plain = strip_inline_markdown(strip_markdown_prefix(trimmed));

        if plain.chars().any(char::is_alphanumeric) {
            collected += plain.chars().count() + 1;

            lines.push(plain);

            if collected > max_chars {
                break;
            }
        }
    }

    if lines.is_empty() {
        return None;
    }

    let compact = truncate_preview_text(&lines.join(" "), max_chars);

    if compact.is_empty() {
        None
    } else {
        Some(compact)
    }
}

pub fn format_user_message_preview(
    text: &str,
    attachment_count: usize,
    references: &[FileReference],
    max_chars: usize,
) -> String {
    let collapsed = collapse_whitespace(text);

    if !collapsed.is_empty() {
        return truncate_preview_text(&collapsed, max_chars);
    }

    if !references.is_empty() {
        let names: Vec<String> = references
            .iter()
            .take(3)
            .map(|item| format!("@{}", item.relative_path))
            .collect();

        let joined = names.join(", ");

        let label = if references.len() > 3 {
            format!("{joined} +{}", references.len() - 3)
        } else {
            joined
        };

        return truncate_preview_text(&label, max_chars);
    }

    if attachment_count == 1 {
        return "Image attachment".to_string();
    }

    if attachment_count > 1 {
        return format!("{attachment_count} image attachments");
    }

    "User message".to_string()
}

pub fn build_conversation_outline_entries(items: &[(usize, &TranscriptItem)]) -> Vec<OutlineEntry> {
    let mut entries = Vec::new();
    let mut index = 0;

    while index < items.len() {
        let (seq, item) = items[index];

        let TranscriptItem::UserMessage(user) = item else {
            index += 1;

            continue;
        };

        let mut turn_end = index + 1;

        while turn_end < items.len() && !matches!(items[turn_end].1, TranscriptItem::UserMessage(_))
        {
            turn_end += 1;
        }

        let mut assistant_preview = None;

        for &(_, candidate) in items[index + 1..turn_end].iter().rev() {
            if let TranscriptItem::AssistantMessage(message) = candidate
                && let Some(preview) =
                    format_assistant_reply_preview(&message.text, OUTLINE_PREVIEW_MAX_CHARS)
            {
                assistant_preview = Some(preview);

                break;
            }
        }

        entries.push(OutlineEntry {
            item_id: user.id.clone(),
            seq,
            turn: user.turn,
            user_preview: format_user_message_preview(
                &user.text,
                user.attachments.len(),
                user.references.as_deref().unwrap_or(&[]),
                OUTLINE_PREVIEW_MAX_CHARS,
            ),
            assistant_preview,
            created_at_ms: user.created_at_ms,
        });

        index = turn_end;
    }

    entries
}

pub fn clamp_html_render_height(height: u32) -> u32 {
    height.clamp(HTML_RENDER_MIN_HEIGHT, HTML_RENDER_MAX_HEIGHT)
}

pub fn is_builtin_html_render_tool_name(name: &str) -> bool {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();

    if lower == "html_render" {
        return true;
    }

    lower
        .strip_suffix("html_render")
        .is_some_and(|prefix| prefix.ends_with(['_', '/', '.', ':', '-']))
}

pub fn parse_html_render_ref(value: &Value) -> Option<HtmlRenderRef> {
    let object = value.as_object()?;
    let render_id = object.get("renderId")?.as_str()?;

    if !is_valid_sha256_hex(render_id) {
        return None;
    }

    let raw_title = object.get("title")?.as_str()?;
    let raw_height = object.get("height")?.as_f64()?;

    if !raw_height.is_finite() {
        return None;
    }

    let byte_length = object.get("byteLength")?.as_u64()?;
    let clean_title = truncate_preview_text(raw_title.trim(), HTML_RENDER_MAX_TITLE_LENGTH);

    let title = if clean_title.is_empty() {
        "HTML".to_string()
    } else {
        clean_title
    };

    Some(HtmlRenderRef {
        render_id: HtmlRenderId::from(render_id),
        title,
        height: clamp_html_render_height(raw_height.round().max(0.0) as u32),
        byte_length,
    })
}

pub fn extract_html_render_ref_from_tool_output(output_text: &str) -> Option<HtmlRenderRef> {
    if !output_text.contains("\"htmlRender\"") {
        return None;
    }

    let try_parse = |candidate: &str| -> Option<HtmlRenderRef> {
        let parsed: Value = serde_json::from_str(candidate).ok()?;
        let render = parsed.get("htmlRender")?;

        parse_html_render_ref(render)
    };

    let trimmed = output_text.trim();

    if let Some(found) = try_parse(trimmed) {
        return Some(found);
    }

    let first_brace = trimmed.find('{')?;
    let last_brace = trimmed.rfind('}')?;

    if last_brace > first_brace {
        return try_parse(&trimmed[first_brace..=last_brace]);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::{PlanStep, PlanStepStatus, SlashCommand, SlashCommandKind, has_active_plan};

    #[test]
    fn slash_command_serde_roundtrip_and_legacy_defaults() {
        let legacy: SlashCommand =
            serde_json::from_str(r#"{"name":"compact","description":"Summarize conversation"}"#)
                .expect("deserialize legacy slash command");

        assert_eq!(legacy.name, "compact");
        assert_eq!(legacy.description, "Summarize conversation");
        assert_eq!(legacy.kind, SlashCommandKind::Command);
        assert_eq!(legacy.argument_hint, None);
        assert_eq!(legacy.path, None);

        let skill = SlashCommand::skill(
            "review-pr",
            "Review pull request",
            Some("/skills/review-pr/SKILL.md".to_string()),
        )
        .with_argument_hint(Some("<pr-number>".to_string()));

        let encoded = serde_json::to_value(&skill).expect("serialize skill");

        assert_eq!(encoded["kind"], "skill");
        assert_eq!(encoded["argumentHint"], "<pr-number>");
        assert_eq!(encoded["path"], "/skills/review-pr/SKILL.md");

        let decoded: SlashCommand =
            serde_json::from_value(encoded).expect("deserialize skill roundtrip");

        assert_eq!(decoded, skill);
    }

    #[test]
    fn has_active_plan_hides_empty_and_all_completed_plans() {
        assert!(!has_active_plan(&[]));

        let all_completed = vec![
            PlanStep {
                content: "Step 1".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            },
            PlanStep {
                content: "Step 2".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            },
        ];

        assert!(!has_active_plan(&all_completed));

        let with_pending = vec![
            PlanStep {
                content: "Step 1".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            },
            PlanStep {
                content: "Step 2".to_string(),
                status: PlanStepStatus::Pending,
                priority: None,
            },
        ];

        assert!(has_active_plan(&with_pending));

        let with_in_progress = vec![PlanStep {
            content: "Step 1".to_string(),
            status: PlanStepStatus::InProgress,
            priority: None,
        }];

        assert!(has_active_plan(&with_in_progress));
    }

    #[test]
    fn settle_turn_plan_steps_promotes_trailing_in_progress_only_on_completed_turn_without_pending()
    {
        use std::borrow::Cow;

        use super::{TurnOutcome, settle_turn_plan_steps};

        let trailing_in_progress = vec![
            PlanStep {
                content: "Step 1".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            },
            PlanStep {
                content: "Step 2".to_string(),
                status: PlanStepStatus::InProgress,
                priority: None,
            },
        ];

        let settled = settle_turn_plan_steps(&trailing_in_progress, TurnOutcome::Completed);

        assert!(matches!(settled, Cow::Owned(_)));
        assert!(
            settled
                .iter()
                .all(|step| step.status == PlanStepStatus::Completed)
        );

        // Parallel final steps with no pending work also settle cleanly.
        let parallel_final = vec![
            PlanStep {
                content: "Step 1".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            },
            PlanStep {
                content: "Step 2a".to_string(),
                status: PlanStepStatus::InProgress,
                priority: None,
            },
            PlanStep {
                content: "Step 2b".to_string(),
                status: PlanStepStatus::InProgress,
                priority: None,
            },
        ];

        let settled_parallel = settle_turn_plan_steps(&parallel_final, TurnOutcome::Completed);

        assert!(
            settled_parallel
                .iter()
                .all(|step| step.status == PlanStepStatus::Completed)
        );

        // Cancelled and errored turns keep InProgress unchanged.
        for outcome in [TurnOutcome::Cancelled, TurnOutcome::Error] {
            let unchanged = settle_turn_plan_steps(&trailing_in_progress, outcome);

            assert!(matches!(unchanged, Cow::Borrowed(_)));
            assert_eq!(unchanged[1].status, PlanStepStatus::InProgress);
        }

        // Plans with remaining Pending steps are left untouched even on Completed turns.
        let with_pending = vec![
            PlanStep {
                content: "Step 1".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            },
            PlanStep {
                content: "Step 2".to_string(),
                status: PlanStepStatus::InProgress,
                priority: None,
            },
            PlanStep {
                content: "Step 3".to_string(),
                status: PlanStepStatus::Pending,
                priority: None,
            },
        ];

        let paused = settle_turn_plan_steps(&with_pending, TurnOutcome::Completed);

        assert!(matches!(paused, Cow::Borrowed(_)));
        assert_eq!(paused[1].status, PlanStepStatus::InProgress);
        assert_eq!(paused[2].status, PlanStepStatus::Pending);

        // Already-completed plans borrow without reallocating.
        let already_done = vec![PlanStep {
            content: "Step 1".to_string(),
            status: PlanStepStatus::Completed,
            priority: None,
        }];

        assert!(matches!(
            settle_turn_plan_steps(&already_done, TurnOutcome::Completed),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn derive_last_chat_activity_at_ms_tracks_user_assistant_and_settled_turns() {
        use super::{
            AssistantMessageItem, TranscriptItem, TurnOutcome, TurnStatusItem, UserMessageItem,
            derive_last_chat_activity_at_ms,
        };
        use crate::id::TranscriptItemId;

        assert_eq!(derive_last_chat_activity_at_ms(&[]), None);

        let items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-1"),
                turn: 1,
                text: "First".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 10_000,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-1"),
                turn: 1,
                text: "Reply 1".to_string(),
                images: None,
                streaming: false,
                created_at_ms: 12_000,
            })),
            TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                id: TranscriptItemId::from("ts-1"),
                turn: 1,
                status: TurnOutcome::Completed,
                started_at_ms: 10_000,
                ended_at_ms: 15_000,
                duration_ms: 5_000,
                plan: None,
                created_at_ms: 15_000,
            })),
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-2"),
                turn: 2,
                text: "Second".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 45_000,
            })),
        ];

        assert_eq!(derive_last_chat_activity_at_ms(&items), Some(45_000));
    }

    #[test]
    fn fold_optional_freeform_fields_collapses_companion_inputs_and_preserves_standalone() {
        use super::{
            QuestionField, QuestionFieldKind, QuestionOption, fold_optional_freeform_fields,
        };

        let q1_prompt = "Which region should be scaled?";
        let q2_prompt = "How should secondary labels scale?";

        let raw = vec![
            QuestionField {
                id: "q1".to_string(),
                header: Some(q1_prompt.to_string()),
                prompt: q1_prompt.to_string(),
                input_kind: QuestionFieldKind::SingleSelect,
                options: vec![QuestionOption {
                    id: "opt1".to_string(),
                    label: "Option 1".to_string(),
                    description: None,
                    recommended: Some(true),
                }],
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "q1_freeform".to_string(),
                header: None,
                prompt: format!("Optional free-form answer to: {q1_prompt}"),
                input_kind: QuestionFieldKind::Text,
                options: Vec::new(),
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "q2".to_string(),
                header: Some(q2_prompt.to_string()),
                prompt: q2_prompt.to_string(),
                input_kind: QuestionFieldKind::MultiSelect,
                options: vec![QuestionOption {
                    id: "opt2".to_string(),
                    label: "Option 2".to_string(),
                    description: None,
                    recommended: None,
                }],
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "q2_freeform".to_string(),
                header: None,
                prompt: format!("Optional free-form answer to: {q2_prompt}"),
                input_kind: QuestionFieldKind::Text,
                options: Vec::new(),
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
            QuestionField {
                id: "notes".to_string(),
                header: Some("Notes".to_string()),
                prompt: "Additional optional notes".to_string(),
                input_kind: QuestionFieldKind::Text,
                options: Vec::new(),
                required: false,
                allow_other: false,
                other_field_id: None,
                other_placeholder: None,
                default_value: None,
                min_length: None,
                min_items: None,
                max_items: None,
            },
        ];

        let folded = fold_optional_freeform_fields(raw);

        assert_eq!(folded.len(), 3);
        assert_eq!(folded[0].id, "q1");
        assert!(folded[0].allow_other);
        assert_eq!(folded[0].other_field_id.as_deref(), Some("q1_freeform"));
        assert_eq!(folded[1].id, "q2");
        assert!(folded[1].allow_other);
        assert_eq!(folded[1].other_field_id.as_deref(), Some("q2_freeform"));
        assert_eq!(folded[2].id, "notes");
        assert_eq!(folded[2].other_field_id, None);
    }
}
