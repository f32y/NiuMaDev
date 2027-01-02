//! Chat transcript item variants, tool diffs, artifacts, and attachment references.

#![cfg_attr(feature = "schemars", allow(clippy::absolute_paths))]

use std::collections::HashSet;
use std::sync::Arc;

use nmd_base::id::{
    BackgroundTaskId, BlobId, HtmlRenderId, SubagentId, ToolCallId, TranscriptItemId,
    is_valid_sha256_hex,
};
use nmd_base::impl_str_enum;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::chat::background_tasks::{
    BackgroundTask, BackgroundTaskResourceLink, BackgroundTaskStatus, BackgroundTaskType,
};
use crate::chat::html_render::extract_html_render_ref_from_tool_output;
use crate::chat::interactions::{
    AsyncQuestionAnswer, AsyncQuestionAttachment, McpToolTarget, QuestionAnswerOutcome,
    QuestionAnswerReceiptEntry, QuestionAnswerRequestType, QuestionField,
};
use crate::chat::session::PlanStep;
use crate::chat::subagents::SubagentSummary;
use crate::json_de::{deserialize_with_map, from_object, take_tag, unknown_variant};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BlobRef {
    pub blob_id: BlobId,
    pub media_type: String,
    pub byte_length: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HtmlRenderRef {
    pub render_id: HtmlRenderId,
    pub title: String,
    pub height: u32,
    pub byte_length: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum FileReferenceType {
    File,
    Directory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FileReference {
    pub relative_path: String,
    pub absolute_path: String,
    pub reference_type: FileReferenceType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

impl_str_enum!(ToolCallStatus, parse => Pending {
    Pending => "pending",
    InProgress => "in_progress",
    Completed => "completed",
    Failed => "failed",
    Cancelled => "cancelled",
});

impl ToolCallStatus {
    /// Returns `true` while the tool call has not finished executing.
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::InProgress)
    }

    /// Returns `true` when the tool call ended unsuccessfully or was cancelled.
    pub const fn is_failed(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ToolCallType {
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

impl_str_enum!(ToolCallType, parse => Other {
    Read => "read",
    Edit => "edit",
    Delete => "delete",
    Move => "move",
    Search => "search",
    Execute => "execute",
    Think => "think",
    Fetch => "fetch",
    SwitchMode => "switch_mode",
    Other => "other",
});

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ToolLocation {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ToolDiffChangeType {
    Added,
    Edited,
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ToolDiffHunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_zero_u32")]
    pub omitted_before: u32,

    /// Lines prefixed with `' '` (context), `'+'` (added), or `'-'` (removed).
    pub lines: Vec<String>,
}

mod js_safe_u64 {
    use std::fmt;

    use serde::de::{self, Visitor};
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        struct U64Visitor;

        impl Visitor<'_> for U64Visitor {
            type Value = u64;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a u64 integer or decimal string")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<u64, E> {
                Ok(value)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<u64, E> {
                u64::try_from(value)
                    .map_err(|_| E::custom(format!("negative u64 integer: {value}")))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<u64, E> {
                if !value.is_finite() || value < 0.0 {
                    return Err(E::custom(format!("invalid u64 float: {value}")));
                }

                Ok(value.min(u64::MAX as f64) as u64)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<u64, E> {
                value.trim().parse::<u64>().map_err(E::custom)
            }
        }

        deserializer.deserialize_any(U64Visitor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PrecomputedToolDiff {
    pub added: u32,
    pub deleted: u32,
    #[serde(with = "js_safe_u64")]
    #[cfg_attr(
        feature = "schemars",
        schemars(with = "String", extend("x-swift-decode-u64-fallback" = true))
    )]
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ToolDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    #[serde(default)]
    pub new_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_type: Option<ToolDiffChangeType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precomputed: Option<PrecomputedToolDiff>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub detail_omitted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum NoticeType {
    #[default]
    General,
    ContextCompacted,
}

impl NoticeType {
    pub fn is_general(&self) -> bool {
        matches!(self, Self::General)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Error,
}

impl_str_enum!(TurnOutcome, parse => Option {
    Completed => "completed",
    Cancelled => "cancelled",
    Error => "error",
});

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct UserMessageItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub text_omitted: bool,
    #[serde(default)]
    pub attachments: Vec<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<FileReference>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessageItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub text_omitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<BlobRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub async_questions: Option<AsyncQuestionAttachment>,
    pub streaming: bool,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ThoughtItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub text_omitted: bool,
    pub streaming: bool,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ToolCallItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub tool_call_id: ToolCallId,
    pub name: String,
    pub title: String,
    pub tool_type: ToolCallType,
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
    pub input_text: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub input_omitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub output_omitted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_image_paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_target: Option<McpToolTarget>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub is_internal_progress: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_label: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QuestionAnswerItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub request_type: QuestionAnswerRequestType,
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct NoticeItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub level: NoticeLevel,
    #[serde(default, skip_serializing_if = "NoticeType::is_general")]
    pub notice_type: NoticeType,
    pub message: String,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SubagentItem {
    pub id: TranscriptItemId,
    #[serde(flatten)]
    pub summary: SubagentSummary,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub task_id: BackgroundTaskId,
    pub group_id: String,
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
            task_type: self.task_type,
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ArtifactType {
    #[default]
    Plan,
    Document,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ArtifactStatus {
    #[default]
    Draft,
    AwaitingReview,
    Approved,
    Dismissed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ArtifactItem {
    pub id: TranscriptItemId,
    pub turn: u32,
    pub artifact_id: String,
    #[serde(default)]
    pub artifact_type: ArtifactType,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscriptItem {
    UserMessage(Box<UserMessageItem>),
    AssistantMessage(Box<AssistantMessageItem>),
    Thought(Box<ThoughtItem>),
    ToolCall(Arc<ToolCallItem>),
    QuestionAnswer(Box<QuestionAnswerItem>),
    Notice(Box<NoticeItem>),
    TurnStatus(Box<TurnStatusItem>),
    Subagent(Box<SubagentItem>),
    BackgroundTask(Box<BackgroundTaskItem>),
    Artifact(Box<ArtifactItem>),
}

impl<'de> Deserialize<'de> for TranscriptItem {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserialize_with_map(deserializer, Self::from_json_map)
    }
}

impl TranscriptItem {
    #[inline(never)]
    fn from_json_map(
        mut map: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Self, serde_json::Error> {
        let kind = take_tag(&mut map, "kind")?;

        match kind.as_str() {
            "user_message" => from_object(map).map(Box::new).map(Self::UserMessage),
            "assistant_message" => from_object(map).map(Box::new).map(Self::AssistantMessage),
            "thought" => from_object(map).map(Box::new).map(Self::Thought),
            "tool_call" => from_object(map).map(Arc::new).map(Self::ToolCall),
            "question_answer" => from_object(map).map(Box::new).map(Self::QuestionAnswer),
            "notice" => from_object(map).map(Box::new).map(Self::Notice),
            "turn_status" => from_object(map).map(Box::new).map(Self::TurnStatus),
            "subagent" => from_object(map).map(Box::new).map(Self::Subagent),
            "background_task" => from_object(map).map(Box::new).map(Self::BackgroundTask),
            "artifact" => from_object(map).map(Box::new).map(Self::Artifact),
            other => Err(unknown_variant(
                other,
                &[
                    "user_message",
                    "assistant_message",
                    "thought",
                    "tool_call",
                    "question_answer",
                    "notice",
                    "turn_status",
                    "subagent",
                    "background_task",
                    "artifact",
                ],
            )),
        }
    }

    /// Decodes a `TranscriptItem` from a JSON string through a single monomorphized entry point.
    #[inline(never)]
    pub fn from_json_str(raw: &str) -> Result<Self, serde_json::Error> {
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(raw.as_bytes())?;
        Self::from_json_map(map)
    }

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

    /// Estimates owned heap + boxed struct bytes for this transcript item.
    pub fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;

        fn opt_str_cap(value: &Option<String>) -> usize {
            value.as_ref().map_or(0, String::capacity)
        }

        fn opt_arc_str_len(value: &Option<Arc<str>>) -> usize {
            value.as_deref().map_or(0, str::len)
        }

        fn blobs_bytes(blobs: &[BlobRef]) -> usize {
            blobs
                .iter()
                .map(|b| size_of::<BlobRef>() + b.media_type.capacity())
                .sum()
        }

        fn tool_diff_bytes(diff: &ToolDiff) -> usize {
            size_of::<ToolDiff>()
                + diff.path.capacity()
                + opt_str_cap(&diff.old_text)
                + diff.new_text.capacity()
                + diff
                    .precomputed
                    .as_ref()
                    .map_or(0, PrecomputedToolDiff::estimated_bytes)
        }

        match self {
            Self::UserMessage(item) => {
                let refs = item.references.as_ref().map_or(0, |list| {
                    list.iter()
                        .map(|r| {
                            size_of::<FileReference>()
                                + r.relative_path.capacity()
                                + r.absolute_path.capacity()
                        })
                        .sum()
                });

                let replies = item.async_question_replies.as_ref().map_or(0, |list| {
                    list.iter()
                        .map(|r| {
                            size_of::<AsyncQuestionAnswer>()
                                + r.source_message_id.capacity()
                                + r.question.capacity()
                                + r.answer.capacity()
                        })
                        .sum()
                });

                size_of::<UserMessageItem>()
                    + item.text.capacity()
                    + blobs_bytes(&item.attachments)
                    + refs
                    + replies
            }
            Self::AssistantMessage(item) => {
                let async_q_bytes = item.async_questions.as_ref().map_or(0, |aq| {
                    size_of::<AsyncQuestionAttachment>()
                        + aq.message_id.capacity()
                        + aq.questions
                            .iter()
                            .map(|q| {
                                size_of::<QuestionField>() + q.id.capacity() + q.prompt.capacity()
                            })
                            .sum::<usize>()
                });

                size_of::<AssistantMessageItem>()
                    + item.text.capacity()
                    + item.images.as_deref().map_or(0, blobs_bytes)
                    + async_q_bytes
            }
            Self::Thought(item) => size_of::<ThoughtItem>() + item.text.capacity(),
            Self::ToolCall(item) => {
                let locs: usize = item
                    .locations
                    .iter()
                    .map(|l| size_of::<ToolLocation>() + l.path.capacity())
                    .sum();

                let diffs: usize = item
                    .diffs
                    .as_ref()
                    .map_or(0, |d| d.iter().map(tool_diff_bytes).sum());
                let render = item
                    .html_render
                    .as_ref()
                    .map_or(0, |r| size_of::<HtmlRenderRef>() + r.title.capacity());

                let local_imgs = item.local_image_paths.as_ref().map_or(0, |paths| {
                    paths
                        .iter()
                        .map(|p| size_of::<String>() + p.capacity())
                        .sum()
                });

                let mcp = item.mcp_target.as_ref().map_or(0, |target| {
                    target.server_name.capacity() + opt_str_cap(&target.tool_name)
                });

                size_of::<ToolCallItem>()
                    + item.name.capacity()
                    + item.title.capacity()
                    + locs
                    + diffs
                    + item.images.as_deref().map_or(0, blobs_bytes)
                    + render
                    + opt_arc_str_len(&item.input_text)
                    + opt_arc_str_len(&item.output_text)
                    + opt_str_cap(&item.input_summary)
                    + local_imgs
                    + mcp
                    + opt_str_cap(&item.focus_label)
            }
            Self::QuestionAnswer(item) => {
                let entries: usize = item
                    .entries
                    .iter()
                    .map(|e| {
                        size_of::<QuestionAnswerReceiptEntry>()
                            + e.question.capacity()
                            + e.answer.capacity()
                    })
                    .sum();

                size_of::<QuestionAnswerItem>()
                    + opt_str_cap(&item.title)
                    + entries
                    + opt_str_cap(&item.url)
                    + opt_str_cap(&item.display_host)
                    + opt_str_cap(&item.elicitation_id)
            }
            Self::Notice(item) => size_of::<NoticeItem>() + item.message.capacity(),
            Self::TurnStatus(item) => {
                let plan = item.plan.as_ref().map_or(0, |steps| {
                    steps
                        .iter()
                        .map(|s| size_of::<PlanStep>() + s.content.capacity())
                        .sum()
                });

                size_of::<TurnStatusItem>() + plan
            }
            Self::Subagent(item) => {
                size_of::<SubagentItem>()
                    + item.summary.label.capacity()
                    + opt_str_cap(&item.summary.agent_type)
                    + opt_str_cap(&item.summary.model)
                    + opt_str_cap(&item.summary.effort)
                    + opt_str_cap(&item.summary.last_message)
                    + opt_str_cap(&item.summary.error)
            }
            Self::BackgroundTask(item) => {
                let links = item.resource_links.as_ref().map_or(0, |list| {
                    list.iter()
                        .map(|l| {
                            size_of::<BackgroundTaskResourceLink>()
                                + l.uri.capacity()
                                + l.name.capacity()
                                + opt_str_cap(&l.title)
                        })
                        .sum()
                });

                size_of::<BackgroundTaskItem>()
                    + item.group_id.capacity()
                    + item.label.capacity()
                    + opt_str_cap(&item.command)
                    + opt_str_cap(&item.cwd)
                    + opt_str_cap(&item.progress)
                    + opt_str_cap(&item.summary)
                    + opt_str_cap(&item.error)
                    + opt_str_cap(&item.output_preview)
                    + opt_str_cap(&item.output_file)
                    + links
            }
            Self::Artifact(item) => {
                size_of::<ArtifactItem>()
                    + item.artifact_id.capacity()
                    + item.title.capacity()
                    + opt_str_cap(&item.summary)
                    + opt_str_cap(&item.path)
            }
        }
    }
}
