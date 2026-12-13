//! Chat transcript item variants, tool diffs, artifacts, and attachment references.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::background_tasks::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskResourceLink, BackgroundTaskStatus,
};
use super::html_render::extract_html_render_ref_from_tool_output;
use super::interactions::{
    QuestionAnswerOutcome, QuestionAnswerReceiptEntry, QuestionAnswerRequestKind,
};
use super::session::PlanStep;
use super::subagents::SubagentSummary;
use crate::id::{
    BackgroundTaskId, BlobId, HtmlRenderId, SubagentId, ToolCallId, TranscriptItemId,
    is_valid_sha256_hex,
};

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

/// Returns whether a tool call is an internal progress bookkeeping call (`update_focus`/`update_steps`)
/// that should be folded out of user-facing work group steps.
pub fn is_internal_progress_tool(tool: &ToolCallItem) -> bool {
    tool.name.eq_ignore_ascii_case("update_focus") || tool.name.eq_ignore_ascii_case("update_steps")
}

/// Extracts a human-readable focus label from an `update_focus` tool call (checking both its title
/// and JSON/text `input_text`).
pub fn extract_focus_label(tool: &ToolCallItem) -> Option<String> {
    let title = tool.title.trim();

    if !title.is_empty() && !title.eq_ignore_ascii_case("update_focus") {
        return Some(crate::format::truncate_chars_bounded(title, 120));
    }

    if let Some(input) = tool.input_text.as_deref() {
        let trimmed = input.trim();

        if let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
            && let Some(focus) = map.get("focus").and_then(serde_json::Value::as_str)
        {
            let focus = focus.trim();

            if !focus.is_empty() {
                return Some(crate::format::truncate_chars_bounded(focus, 120));
            }
        } else if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("update_focus") {
            return Some(crate::format::truncate_chars_bounded(trimmed, 120));
        }
    }

    None
}

/// Extracts the first meaningful headline line (>= 4 bytes after stripping Markdown markers) from
/// a thought block, truncated to 72 characters.
pub fn extract_thought_headline(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let trimmed = raw_line.trim().trim_matches(['*', '#', '-', '`', ' ']);

        if trimmed.len() >= 4 {
            return Some(crate::format::truncate_chars_bounded(trimmed, 72));
        }
    }

    None
}
