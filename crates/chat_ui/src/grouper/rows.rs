//! Prepared transcript row models and grouper diff updates consumed by `ChatView`.

use std::ops::Range;
use std::sync::Arc;

use gpui::SharedString;
use nmd_base::id::{BackgroundTaskId, ChatId, TranscriptItemId};
use nmd_protocol::chat::{
    ArtifactStatus, ArtifactType, BackgroundTaskStatus, BackgroundTaskType, BlobRef, FileReference,
    HtmlRenderRef, NoticeLevel, NoticeType, PlanStep, QuestionAnswerOutcome,
    QuestionAnswerReceiptEntry, SubagentSummary, ToolCallStatus, ToolCallType, TurnOutcome,
};
use nmd_ui::FileIconId;

use crate::background_task_card::PreformattedInlineOutput;
use crate::diff_stats::FileDiffSummary;
use crate::markdown::MarkdownBlock;

#[derive(Clone, Debug)]
pub struct UserRow {
    pub key: SharedString,
    pub item_id: TranscriptItemId,
    pub turn: u32,
    pub text: SharedString,
    pub text_omitted_bytes: Option<u64>,
    pub attachments: Vec<BlobRef>,
    pub references: Vec<FileReference>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantAsyncQuestionsRow {
    pub message_id: SharedString,
    pub question_count: usize,
    pub answered: bool,
}

#[derive(Clone, Debug)]
pub struct AssistantRow {
    pub key: SharedString,
    pub item_id: TranscriptItemId,
    pub turn: u32,
    /// Bounded outline preview computed during parsing so streaming updates never clone full text.
    pub preview_text: Option<SharedString>,
    pub text_omitted_bytes: Option<u64>,
    pub blocks: Vec<Arc<MarkdownBlock>>,
    pub stable_block_count: usize,
    pub images: Vec<BlobRef>,
    pub async_questions: Option<AssistantAsyncQuestionsRow>,
    pub streaming: bool,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug)]
pub enum WorkStep {
    Thought {
        id: SharedString,
        item_id: TranscriptItemId,
        text: SharedString,
    },
    Command {
        id: SharedString,
        summary: SharedString,
        status: ToolCallStatus,
        exit_code: Option<i32>,
        input: Option<SharedString>,
        input_display: Option<SharedString>,
        output: Option<SharedString>,
        output_display: Option<SharedString>,
        images: Vec<BlobRef>,
    },
    Read {
        id: SharedString,
        path: SharedString,
        display_name: SharedString,
        line_hint: Option<SharedString>,
        icon: FileIconId,
        status: ToolCallStatus,
    },
    Edit {
        id: SharedString,
        summary: FileDiffSummary,
        status: ToolCallStatus,
    },
    GenericTool {
        id: SharedString,
        ty: ToolCallType,
        label: SharedString,
        status: ToolCallStatus,
        input: Option<SharedString>,
        input_display: Option<SharedString>,
        output: Option<SharedString>,
        output_display: Option<SharedString>,
        images: Vec<BlobRef>,
        local_image_paths: Vec<SharedString>,
    },
}

#[derive(Clone, Debug)]
pub struct SemanticWorkGroup {
    pub id: SharedString,
    pub summary: SharedString,
    pub steps: Vec<WorkStep>,
}

/// Origin of an image shown in a `WorkGroup` viewed-images strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkGroupViewedImageSource {
    Blob(BlobRef),
    LocalPath {
        path: SharedString,
        display_name: SharedString,
    },
}

/// Deduplicated image viewed or emitted by tools in a `WorkGroup`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkGroupViewedImage {
    pub source: WorkGroupViewedImageSource,
    /// True while only still-running/pending tool calls have referenced this image so the strip
    /// displays a placeholder instead of attempting a premature disk read.
    pub pending: bool,
}

#[derive(Clone, Debug)]
pub struct WorkGroupRow {
    pub key: SharedString,
    pub turn: u32,
    pub streaming: bool,
    pub waiting_approval: bool,
    pub outcome: Option<TurnOutcome>,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    pub focus_label: SharedString,
    pub semantic_groups: Vec<SemanticWorkGroup>,
    pub viewed_images: Vec<WorkGroupViewedImage>,
    pub html_renders: Vec<HtmlRenderRef>,
    pub plan_completed: usize,
    pub plan_total: usize,
    pub plan_steps: Vec<PlanStep>,
}

#[derive(Clone, Debug)]
pub struct TurnInterruptedRow {
    pub key: SharedString,
    pub turn: u32,
    pub duration_ms: u64,
}

#[derive(Clone, Debug)]
pub struct TurnFooterRow {
    pub key: SharedString,
    pub turn: u32,
    pub has_copy_text: bool,
    pub diff_files: Vec<FileDiffSummary>,
    pub total_added: usize,
    pub total_deleted: usize,
    pub ended_at_ms: u64,
    pub duration_ms: Option<u64>,
    pub outcome: Option<TurnOutcome>,
}

#[derive(Clone, Debug)]
pub struct NoticeRow {
    pub key: SharedString,
    pub turn: u32,
    pub level: NoticeLevel,
    pub notice_type: NoticeType,
    pub message: SharedString,
}

#[derive(Clone, Debug)]
pub struct QuestionAnswerRow {
    pub key: SharedString,
    pub turn: u32,
    pub title: Option<SharedString>,
    pub outcome: QuestionAnswerOutcome,
    pub entries: Vec<QuestionAnswerReceiptEntry>,
}

#[derive(Clone, Debug)]
pub struct SubagentEntry {
    pub item_id: TranscriptItemId,
    pub summary: SubagentSummary,
    pub preview_blocks: Option<Vec<MarkdownBlock>>,
}

#[derive(Clone, Debug)]
pub struct SubagentGroupRow {
    pub key: SharedString,
    pub turn: u32,
    pub entries: Vec<SubagentEntry>,
}

#[derive(Clone, Debug)]
pub struct BackgroundTaskEntry {
    pub item_id: TranscriptItemId,
    pub task_id: BackgroundTaskId,
    pub task_type: BackgroundTaskType,
    pub is_settlement: bool,
    pub label: SharedString,
    pub command: Option<SharedString>,
    pub cwd: Option<SharedString>,
    pub status: BackgroundTaskStatus,
    pub started_at_ms: u64,
    pub settled_at_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub detail: Option<SharedString>,
    pub error: Option<SharedString>,
    pub output_preview: Option<SharedString>,
    pub fallback_output: Option<PreformattedInlineOutput>,
    pub output_file: Option<SharedString>,
    pub can_stop: bool,
}

#[derive(Clone, Debug)]
pub struct BackgroundTaskGroupRow {
    pub key: SharedString,
    pub turn: u32,
    pub entries: Vec<BackgroundTaskEntry>,
}

#[derive(Clone, Debug)]
pub struct ArtifactRow {
    pub key: SharedString,
    pub item_id: TranscriptItemId,
    pub turn: u32,
    pub artifact_id: SharedString,
    pub artifact_type: ArtifactType,
    pub title: SharedString,
    pub summary: Option<SharedString>,
    pub path: Option<SharedString>,
    pub request_feedback: bool,
    pub status: ArtifactStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingStatusInput {
    pub label: Option<SharedString>,
    pub started_at_ms: Option<u64>,
    pub stopping: bool,
    pub waiting_approval: bool,
    pub waiting_input: bool,
}

#[derive(Clone, Debug)]
pub struct PlanCardRow {
    pub key: SharedString,
    pub turn: u32,
    pub steps: Vec<PlanStep>,
    pub streaming: bool,
}

#[derive(Clone, Debug)]
pub struct PlanChipRow {
    pub key: SharedString,
    pub turn: u32,
    pub steps: Vec<PlanStep>,
}

#[derive(Clone, Debug)]
pub struct PendingStatusRow {
    pub key: SharedString,
    pub label: Option<SharedString>,
    pub started_at_ms: Option<u64>,
    pub stopping: bool,
    pub waiting_approval: bool,
    pub waiting_input: bool,
}

/// Provenance metadata rendered at the top of a forked conversation and at its branch boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkBannerInfo {
    pub parent_chat_id: ChatId,
    pub parent_title: Option<SharedString>,
    pub parent_available: bool,
    pub forked_from_turn: Option<u32>,
    pub forked_from_item_id: Option<TranscriptItemId>,
}

#[derive(Clone, Debug)]
pub struct ForkBannerRow {
    pub key: SharedString,
    pub info: ForkBannerInfo,
}

#[derive(Clone, Debug)]
pub struct ForkBoundaryRow {
    pub key: SharedString,
}

#[derive(Clone, Debug)]
pub enum PreparedRow {
    ForkBanner(ForkBannerRow),
    ForkBoundary(ForkBoundaryRow),
    UserMessage(UserRow),
    PlanCard(PlanCardRow),
    PlanChip(PlanChipRow),
    AssistantMarkdown(AssistantRow),
    WorkGroup(WorkGroupRow),
    TurnInterrupted(TurnInterruptedRow),
    TurnFooter(TurnFooterRow),
    Notice(NoticeRow),
    QuestionAnswer(QuestionAnswerRow),
    SubagentGroup(SubagentGroupRow),
    BackgroundTaskGroup(BackgroundTaskGroupRow),
    Artifact(ArtifactRow),
    PendingStatus(PendingStatusRow),
}

impl PreparedRow {
    pub fn key(&self) -> &SharedString {
        match self {
            Self::ForkBanner(row) => &row.key,
            Self::ForkBoundary(row) => &row.key,
            Self::UserMessage(row) => &row.key,
            Self::PlanCard(row) => &row.key,
            Self::PlanChip(row) => &row.key,
            Self::AssistantMarkdown(row) => &row.key,
            Self::WorkGroup(row) => &row.key,
            Self::TurnInterrupted(row) => &row.key,
            Self::TurnFooter(row) => &row.key,
            Self::Notice(row) => &row.key,
            Self::QuestionAnswer(row) => &row.key,
            Self::SubagentGroup(row) => &row.key,
            Self::BackgroundTaskGroup(row) => &row.key,
            Self::Artifact(row) => &row.key,
            Self::PendingStatus(row) => &row.key,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrouperUpdate {
    NoChange,
    Remeasure(Range<usize>),
    Splice {
        old_range: Range<usize>,
        new_count: usize,
    },
}
