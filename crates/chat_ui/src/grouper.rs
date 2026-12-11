//! Incremental transcript grouping and reference reconciliation for `ListState`.

use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use gpui::SharedString;
use nmd_protocol::chat::{
    ArtifactItem, ArtifactKind, ArtifactStatus, AssistantMessageItem, BackgroundTaskItem,
    BackgroundTaskKind, BackgroundTaskStatus, BlobRef, FileReference, NoticeItem, NoticeKind,
    NoticeLevel, PlanStep, PlanStepStatus, QuestionAnswerItem, QuestionAnswerOutcome,
    QuestionAnswerReceiptEntry, SubagentItem, SubagentSummary, ThoughtItem, ToolCallItem,
    ToolCallKind, ToolCallStatus, TranscriptItem, TurnOutcome, UserMessageItem,
    normalize_question_receipt_entries, settle_turn_plan_steps,
};
use nmd_protocol::id::{BackgroundTaskId, ChatId, TranscriptItemId};

use crate::diff_stats::{
    FileDiffSummary, FileExtBadge, compute_tool_diff_summary, short_display_path,
};
use crate::image_cache::is_previewable_image_path;
use crate::markdown::{MarkdownBlock, find_stable_markdown_split, parse_markdown_blocks};

const IMAGE_VIEW_TOOL_NAMES: &[&str] = &[
    "view_image",
    "read_image",
    "read_file",
    "read",
    "view_file",
    "read_media",
];

#[derive(Clone, Debug)]
pub struct UserRow {
    pub key: SharedString,
    pub item_id: TranscriptItemId,
    pub turn: u32,
    pub text: SharedString,
    pub attachments: Vec<BlobRef>,
    pub references: Vec<FileReference>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct AssistantRow {
    pub key: SharedString,
    pub item_id: TranscriptItemId,
    pub turn: u32,
    pub raw_text: SharedString,
    pub blocks: Arc<Vec<MarkdownBlock>>,
    pub stable_block_count: usize,
    pub images: Vec<BlobRef>,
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
        output: Option<SharedString>,
        images: Vec<BlobRef>,
    },
    Read {
        id: SharedString,
        path: SharedString,
        display_name: SharedString,
        line_hint: Option<SharedString>,
        badge: FileExtBadge,
        status: ToolCallStatus,
    },
    Edit {
        id: SharedString,
        summary: FileDiffSummary,
        status: ToolCallStatus,
    },
    GenericTool {
        id: SharedString,
        kind: ToolCallKind,
        label: SharedString,
        status: ToolCallStatus,
        input: Option<SharedString>,
        output: Option<SharedString>,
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
    pub copy_text: SharedString,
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
    pub notice_kind: NoticeKind,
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
    pub preview_blocks: Option<Arc<Vec<MarkdownBlock>>>,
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
    pub task_kind: BackgroundTaskKind,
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
    pub output_file: Option<SharedString>,
    pub can_stop: bool,
    pub is_daemon: bool,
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
    pub turn: u32,
    pub artifact_id: SharedString,
    pub artifact_kind: ArtifactKind,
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

struct CachedRow {
    key: SharedString,
    fingerprint: u64,
    row: Arc<PreparedRow>,
}

struct AssistantStreamCache {
    item_id: TranscriptItemId,
    stable_prefix_len: usize,
    prefix_blocks: Vec<MarkdownBlock>,
}

/// Groups raw `TranscriptItem` records into immutable `Arc<PreparedRow>` entries while keeping
/// pointer identity for untouched historical rows across streaming updates and history pagination.
#[derive(Default)]
pub struct TranscriptGrouper {
    cached: Vec<CachedRow>,
    rows: Vec<Arc<PreparedRow>>,
    stream_cache: Option<AssistantStreamCache>,
}

impl TranscriptGrouper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rows(&self) -> &[Arc<PreparedRow>] {
        &self.rows
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&Arc<PreparedRow>> {
        self.rows.get(index)
    }

    pub fn clear(&mut self) {
        self.cached.clear();
        self.rows.clear();

        self.stream_cache = None;
    }

    pub fn reconcile(
        &mut self,
        items: &[TranscriptItem],
        plan: &[PlanStep],
        turn_active: bool,
    ) -> GrouperUpdate {
        self.reconcile_with_pending(items, &[], None, plan, turn_active)
    }

    pub fn reconcile_with_pending(
        &mut self,
        items: &[TranscriptItem],
        pending_users: &[UserMessageItem],
        pending_status: Option<&PendingStatusInput>,
        plan: &[PlanStep],
        turn_active: bool,
    ) -> GrouperUpdate {
        self.reconcile_with_context(
            items,
            pending_users,
            pending_status,
            plan,
            turn_active,
            None,
        )
    }

    pub fn reconcile_with_context(
        &mut self,
        items: &[TranscriptItem],
        pending_users: &[UserMessageItem],
        pending_status: Option<&PendingStatusInput>,
        plan: &[PlanStep],
        turn_active: bool,
        fork_info: Option<&ForkBannerInfo>,
    ) -> GrouperUpdate {
        let mut prev_by_key: HashMap<SharedString, (u64, Arc<PreparedRow>)> =
            HashMap::with_capacity(self.cached.len());

        for entry in &self.cached {
            prev_by_key.insert(
                entry.key.clone(),
                (entry.fingerprint, Arc::clone(&entry.row)),
            );
        }

        let mut turn_outcomes: HashMap<u32, TurnOutcome> = HashMap::new();
        let mut turn_plans: BTreeMap<u32, Cow<'_, [PlanStep]>> = BTreeMap::new();

        for item in items {
            if let TranscriptItem::TurnStatus(status) = item {
                turn_outcomes.insert(status.turn, status.status);

                if let Some(steps) = status.plan.as_deref()
                    && !steps.is_empty()
                {
                    turn_plans.insert(status.turn, settle_turn_plan_steps(steps, status.status));
                }
            }
        }

        let last_item_turn = items.last().map(TranscriptItem::turn);

        let latest_turn = pending_users
            .last()
            .map(|user| user.turn)
            .or(last_item_turn);

        let latest_turn_settled =
            !turn_active || latest_turn.is_some_and(|turn| turn_outcomes.contains_key(&turn));

        // Keep the live plan card mounted throughout the active turn (even once every step
        // reaches Completed while final prose streams), and withhold it while an optimistic
        // pending user message has not yet cleared the prior turn's plan slot.
        let show_live_plan_card =
            !latest_turn_settled && pending_users.is_empty() && !plan.is_empty();

        // Fallback for persisted chats recorded before per-turn TurnStatus.plan snapshots existed.
        if !plan.is_empty()
            && let Some(settled_turn) = last_item_turn
            && (!turn_active || turn_outcomes.contains_key(&settled_turn))
        {
            let settled = match turn_outcomes.get(&settled_turn).copied() {
                Some(outcome) => settle_turn_plan_steps(plan, outcome),
                None => Cow::Borrowed(plan),
            };

            turn_plans.entry(settled_turn).or_insert(settled);
        }

        let active_plan_step = if show_live_plan_card {
            plan.iter()
                .find(|step| step.status == PlanStepStatus::InProgress)
                .map(|step| step.content.as_str())
        } else {
            None
        };

        let mut turn_plan_attached: HashSet<u32> = HashSet::new();

        let mut next_cached: Vec<CachedRow> = Vec::with_capacity(items.len() + 2);

        if let Some(info) = fork_info
            && (!items.is_empty() || !pending_users.is_empty())
        {
            next_cached.push(build_or_reuse_fork_banner(info, &prev_by_key));
        }

        let target_fork_item = fork_info.and_then(|info| info.forked_from_item_id.as_ref());

        let target_fork_turn = if target_fork_item.is_none() {
            fork_info.and_then(|info| info.forked_from_turn)
        } else {
            None
        };

        let mut fork_boundary_pos: Option<usize> = None;
        let mut fork_boundary_turn: Option<u32> = None;
        let mut fork_item_was_last_in_turn = false;
        let mut index = 0usize;
        let mut current_turn: Option<u32> = None;
        let mut turn_copy_parts: Vec<String> = Vec::new();
        let mut turn_diffs: Vec<(String, usize, usize, Option<FileDiffSummary>)> = Vec::new();
        let mut turn_diff_indices: HashMap<String, usize> = HashMap::new();
        let mut turn_last_ts: u64 = 0;
        let mut turn_has_streaming = false;
        let mut turn_footer_emitted = false;
        let mut active_stream_item_id: Option<TranscriptItemId> = None;

        let flush_turn_footer =
            |next_cached: &mut Vec<CachedRow>,
             prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
             turn: u32,
             copy_parts: &mut Vec<String>,
             diffs: &mut Vec<(String, usize, usize, Option<FileDiffSummary>)>,
             diff_indices: &mut HashMap<String, usize>,
             ended_at_ms: u64,
             duration_ms: Option<u64>,
             outcome: Option<TurnOutcome>| {
                if copy_parts.is_empty() && diffs.is_empty() {
                    return;
                }

                let key = SharedString::from(format!("turn-footer-{turn}"));

                let mut hasher = DefaultHasher::new();

                turn.hash(&mut hasher);
                ended_at_ms.hash(&mut hasher);
                duration_ms.hash(&mut hasher);
                outcome.hash(&mut hasher);

                for part in copy_parts.iter() {
                    part.hash(&mut hasher);
                }

                for (path, added, deleted, _) in diffs.iter() {
                    path.hash(&mut hasher);
                    added.hash(&mut hasher);
                    deleted.hash(&mut hasher);
                }

                let fp = hasher.finish();

                let row = if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
                    && *prev_fp == fp
                {
                    Arc::clone(prev_row)
                } else {
                    let mut total_added = 0usize;
                    let mut total_deleted = 0usize;
                    let mut files = Vec::with_capacity(diffs.len());

                    for (_, added, deleted, summary) in diffs.drain(..) {
                        total_added += added;
                        total_deleted += deleted;

                        if let Some(summary) = summary {
                            files.push(summary);
                        }
                    }

                    Arc::new(PreparedRow::TurnFooter(TurnFooterRow {
                        key: key.clone(),
                        turn,
                        copy_text: SharedString::from(copy_parts.join("\n\n")),
                        diff_files: files,
                        total_added,
                        total_deleted,
                        ended_at_ms,
                        duration_ms,
                        outcome,
                    }))
                };

                copy_parts.clear();
                diffs.clear();
                diff_indices.clear();

                next_cached.push(CachedRow {
                    key,
                    fingerprint: fp,
                    row,
                });
            };

        while index < items.len() {
            let item = &items[index];
            let item_turn = item.turn();

            if let Some(prev_turn) = current_turn
                && prev_turn != item_turn
            {
                if !turn_footer_emitted && !turn_has_streaming {
                    flush_turn_footer(
                        &mut next_cached,
                        &prev_by_key,
                        prev_turn,
                        &mut turn_copy_parts,
                        &mut turn_diffs,
                        &mut turn_diff_indices,
                        turn_last_ts,
                        None,
                        None,
                    );

                    if fork_boundary_turn == Some(prev_turn) && fork_item_was_last_in_turn {
                        fork_boundary_pos = Some(next_cached.len());
                    }
                } else {
                    turn_copy_parts.clear();
                    turn_diffs.clear();
                    turn_diff_indices.clear();
                }

                turn_has_streaming = false;
                turn_footer_emitted = false;
                turn_last_ts = 0;
            }

            current_turn = Some(item_turn);
            turn_last_ts = turn_last_ts.max(item.created_at_ms());

            let item_start = index;
            let is_turn_status = matches!(item, TranscriptItem::TurnStatus(_));

            match item {
                TranscriptItem::UserMessage(user) => {
                    let cached = build_or_reuse_user_row(user, &prev_by_key);

                    next_cached.push(cached);

                    index += 1;
                }
                TranscriptItem::AssistantMessage(msg) => {
                    if msg.streaming {
                        turn_has_streaming = true;
                        active_stream_item_id = Some(msg.id.clone());
                    }

                    if !msg.text.is_empty() {
                        turn_copy_parts.push(msg.text.clone());
                    }

                    let has_images = msg.images.as_ref().is_some_and(|imgs| !imgs.is_empty());

                    if !msg.text.is_empty() || msg.streaming || has_images {
                        let cached = self.build_or_reuse_assistant_row(msg, &prev_by_key);

                        next_cached.push(cached);
                    }

                    index += 1;
                }
                TranscriptItem::Thought(_) | TranscriptItem::ToolCall(_) => {
                    let start = index;

                    while index < items.len()
                        && items[index].turn() == item_turn
                        && matches!(
                            items[index],
                            TranscriptItem::Thought(_) | TranscriptItem::ToolCall(_)
                        )
                    {
                        index += 1;
                    }

                    let slice = &items[start..index];

                    let next_item_ts = items
                        .get(index)
                        .filter(|next| next.turn() == item_turn)
                        .map(TranscriptItem::created_at_ms);

                    let is_last_work_in_turn = !items[index..].iter().any(|later| {
                        later.turn() == item_turn
                            && matches!(
                                later,
                                TranscriptItem::Thought(_) | TranscriptItem::ToolCall(_)
                            )
                    });

                    let is_latest_turn = latest_turn == Some(item_turn);
                    let turn_is_live_latest = is_latest_turn && show_live_plan_card;

                    let attached_turn_plan = if is_last_work_in_turn && !turn_is_live_latest {
                        turn_plans.get(&item_turn).map(Cow::as_ref)
                    } else {
                        None
                    };

                    let (show_plan_done, show_plan_total, work_plan_steps) =
                        if let Some(steps) = attached_turn_plan {
                            turn_plan_attached.insert(item_turn);

                            let completed = steps
                                .iter()
                                .filter(|step| step.status == PlanStepStatus::Completed)
                                .count();

                            (completed, steps.len(), steps)
                        } else if is_last_work_in_turn && turn_is_live_latest {
                            let completed = plan
                                .iter()
                                .filter(|step| step.status == PlanStepStatus::Completed)
                                .count();

                            (completed, plan.len(), &[][..])
                        } else {
                            (0, 0, &[][..])
                        };

                    for entry in slice {
                        match entry {
                            TranscriptItem::Thought(thought) if thought.streaming => {
                                turn_has_streaming = true;
                            }
                            TranscriptItem::ToolCall(tool) => {
                                if matches!(
                                    tool.status,
                                    ToolCallStatus::Pending | ToolCallStatus::InProgress
                                ) {
                                    turn_has_streaming = true;
                                }

                                if let Some(diffs) = &tool.diffs {
                                    for diff in diffs {
                                        let summary = compute_tool_diff_summary(diff);
                                        let path_key = diff.path.clone();

                                        if let Some(&pos) = turn_diff_indices.get(&path_key) {
                                            turn_diffs[pos] = (
                                                path_key,
                                                summary.added,
                                                summary.deleted,
                                                Some(summary),
                                            );
                                        } else {
                                            let pos = turn_diffs.len();

                                            turn_diff_indices.insert(path_key.clone(), pos);

                                            turn_diffs.push((
                                                path_key,
                                                summary.added,
                                                summary.deleted,
                                                Some(summary),
                                            ));
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    let turn_outcome = turn_outcomes.get(&item_turn).copied();

                    let has_following_content = items[index..].iter().any(|later| {
                        later.turn() == item_turn && !matches!(later, TranscriptItem::TurnStatus(_))
                    });

                    let is_active_tail = turn_active
                        && turn_outcome.is_none()
                        && !has_following_content
                        && pending_users.is_empty();

                    let group_waiting_approval = is_active_tail
                        && pending_status.is_some_and(|status| status.waiting_approval);

                    let group_outcome = (!has_following_content).then_some(turn_outcome).flatten();

                    let work_active_plan_step =
                        is_latest_turn.then_some(active_plan_step).flatten();

                    let cached = build_or_reuse_work_group(
                        slice,
                        item_turn,
                        next_item_ts,
                        is_active_tail,
                        group_waiting_approval,
                        group_outcome,
                        show_plan_done,
                        show_plan_total,
                        work_plan_steps,
                        work_active_plan_step,
                        &prev_by_key,
                    );

                    next_cached.push(cached);
                }
                TranscriptItem::Notice(notice) => {
                    next_cached.push(build_or_reuse_notice(notice, &prev_by_key));

                    index += 1;
                }
                TranscriptItem::QuestionAnswer(qa) => {
                    next_cached.push(build_or_reuse_question_answer(qa, &prev_by_key));

                    index += 1;
                }
                TranscriptItem::Subagent(first) => {
                    let turn = first.summary.turn;
                    let parent_id = first.summary.parent_subagent_id.clone();
                    let anchor_id = first.id.clone();
                    let start = index;

                    while index < items.len() {
                        if let TranscriptItem::Subagent(sub) = &items[index]
                            && sub.summary.turn == turn
                            && sub.summary.parent_subagent_id == parent_id
                        {
                            index += 1;
                        } else {
                            break;
                        }
                    }

                    next_cached.push(build_or_reuse_subagent_group(
                        &items[start..index],
                        &anchor_id,
                        turn,
                        &prev_by_key,
                    ));
                }
                TranscriptItem::BackgroundTask(first) => {
                    let group_id = first.group_id.clone();
                    let anchor_id = first.id.clone();
                    let turn = first.turn;
                    let start = index;

                    while index < items.len() {
                        if let TranscriptItem::BackgroundTask(task) = &items[index]
                            && task.group_id == group_id
                        {
                            index += 1;
                        } else {
                            break;
                        }
                    }

                    next_cached.push(build_or_reuse_background_group(
                        &items[start..index],
                        &anchor_id,
                        &group_id,
                        turn,
                        &prev_by_key,
                    ));
                }
                TranscriptItem::Artifact(artifact) => {
                    next_cached.push(build_or_reuse_artifact_row(artifact, &prev_by_key));

                    index += 1;
                }
                TranscriptItem::TurnStatus(status) => {
                    if status.status == TurnOutcome::Cancelled {
                        next_cached.push(build_or_reuse_turn_interrupted(
                            status.turn,
                            status.duration_ms,
                            &prev_by_key,
                        ));
                    }

                    flush_turn_footer(
                        &mut next_cached,
                        &prev_by_key,
                        status.turn,
                        &mut turn_copy_parts,
                        &mut turn_diffs,
                        &mut turn_diff_indices,
                        status.ended_at_ms,
                        Some(status.duration_ms),
                        Some(status.status),
                    );

                    turn_footer_emitted = true;
                    index += 1;
                }
            }

            let processed = &items[item_start..index];

            if !is_turn_status
                && fork_boundary_turn == Some(item_turn)
                && fork_item_was_last_in_turn
            {
                fork_item_was_last_in_turn = false;
            }

            if let Some(target_id) = target_fork_item {
                if processed.iter().any(|entry| entry.id() == target_id) {
                    fork_boundary_pos = Some(next_cached.len());
                    fork_boundary_turn = Some(item_turn);
                    fork_item_was_last_in_turn = true;
                }
            } else if target_fork_turn == Some(item_turn) {
                fork_boundary_pos = Some(next_cached.len());
                fork_boundary_turn = Some(item_turn);
                fork_item_was_last_in_turn = true;
            }

            if is_turn_status && fork_boundary_turn == Some(item_turn) && fork_item_was_last_in_turn
            {
                fork_boundary_pos = Some(next_cached.len());
            }
        }

        if let Some(last_turn) = current_turn
            && !turn_footer_emitted
            && !turn_has_streaming
            && !turn_active
        {
            flush_turn_footer(
                &mut next_cached,
                &prev_by_key,
                last_turn,
                &mut turn_copy_parts,
                &mut turn_diffs,
                &mut turn_diff_indices,
                turn_last_ts,
                None,
                None,
            );

            if fork_boundary_turn == Some(last_turn) && fork_item_was_last_in_turn {
                fork_boundary_pos = Some(next_cached.len());
            }
        }

        if let Some(insert_pos) = fork_boundary_pos {
            next_cached.insert(insert_pos, build_or_reuse_fork_boundary(&prev_by_key));
        }

        if active_stream_item_id.is_none() {
            self.stream_cache = None;
        }

        for pending in pending_users {
            next_cached.push(build_or_reuse_user_row(pending, &prev_by_key));
        }

        // Splice the live checklist card above the trailing active work group or trailing
        // assistant prose so it advances down the turn as earlier work and commentary settle.
        if show_live_plan_card && let Some(plan_turn) = latest_turn {
            let plan_cached = build_or_reuse_plan_card(plan_turn, plan, true, &prev_by_key);
            let insert_pos = find_live_plan_card_insert_index(&next_cached, plan_turn);

            next_cached.insert(insert_pos, plan_cached);
        }

        // Settled turns that recorded a plan without any WorkGroup still surface a standalone
        // collapsible plan chip above their trailing assistant reply.
        for (&turn, steps) in &turn_plans {
            if turn_plan_attached.contains(&turn) {
                continue;
            }

            let chip_cached = build_or_reuse_plan_chip(turn, steps.as_ref(), &prev_by_key);
            let insert_pos = find_settled_plan_chip_insert_index(&next_cached, turn);

            next_cached.insert(insert_pos, chip_cached);
        }

        let tail_is_streaming_work_group = pending_users.is_empty()
            && matches!(
                next_cached.last().map(|entry| entry.row.as_ref()),
                Some(PreparedRow::WorkGroup(work)) if work.streaming
            );

        if let Some(status) = pending_status
            && (!tail_is_streaming_work_group || status.stopping)
        {
            let key = SharedString::from("pending-agent-status");

            let mut hasher = DefaultHasher::new();

            status.label.hash(&mut hasher);
            status.started_at_ms.hash(&mut hasher);
            status.stopping.hash(&mut hasher);
            status.waiting_approval.hash(&mut hasher);
            status.waiting_input.hash(&mut hasher);

            let fp = hasher.finish();

            let row = if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
                && *prev_fp == fp
            {
                Arc::clone(prev_row)
            } else {
                Arc::new(PreparedRow::PendingStatus(PendingStatusRow {
                    key: key.clone(),
                    label: status.label.clone(),
                    started_at_ms: status.started_at_ms,
                    stopping: status.stopping,
                    waiting_approval: status.waiting_approval,
                    waiting_input: status.waiting_input,
                }))
            };

            next_cached.push(CachedRow {
                key,
                fingerprint: fp,
                row,
            });
        }

        let next_rows: Vec<Arc<PreparedRow>> = next_cached
            .iter()
            .map(|entry| Arc::clone(&entry.row))
            .collect();

        let update = diff_row_lists(&self.rows, &next_rows);

        self.cached = next_cached;
        self.rows = next_rows;

        update
    }

    fn build_or_reuse_assistant_row(
        &mut self,
        msg: &AssistantMessageItem,
        prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
    ) -> CachedRow {
        let key = SharedString::from(format!("assistant-{}", msg.id.as_str()));

        let mut hasher = DefaultHasher::new();

        msg.id.hash(&mut hasher);
        msg.text.hash(&mut hasher);
        msg.streaming.hash(&mut hasher);

        if let Some(images) = &msg.images {
            images.len().hash(&mut hasher);

            for blob in images {
                blob.blob_id.hash(&mut hasher);
            }
        }

        let fp = hasher.finish();

        if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
            && *prev_fp == fp
        {
            return CachedRow {
                key,
                fingerprint: fp,
                row: Arc::clone(prev_row),
            };
        }

        let (blocks, stable_block_count) = if msg.streaming {
            self.parse_streaming_assistant_blocks(&msg.id, &msg.text)
        } else {
            if self
                .stream_cache
                .as_ref()
                .is_some_and(|cache| cache.item_id == msg.id)
            {
                self.stream_cache = None;
            }

            let parsed = parse_markdown_blocks(&msg.text, false);
            let count = parsed.len();

            (parsed, count)
        };

        let row = Arc::new(PreparedRow::AssistantMarkdown(AssistantRow {
            key: key.clone(),
            item_id: msg.id.clone(),
            turn: msg.turn,
            raw_text: SharedString::from(msg.text.clone()),
            blocks: Arc::new(blocks),
            stable_block_count,
            images: msg.images.clone().unwrap_or_default(),
            streaming: msg.streaming,
            created_at_ms: msg.created_at_ms,
        }));

        CachedRow {
            key,
            fingerprint: fp,
            row,
        }
    }

    fn parse_streaming_assistant_blocks(
        &mut self,
        item_id: &TranscriptItemId,
        text: &str,
    ) -> (Vec<MarkdownBlock>, usize) {
        let reuse = self.stream_cache.as_ref().is_some_and(|cache| {
            cache.item_id == *item_id && text.len() >= cache.stable_prefix_len
        });

        if !reuse {
            let split = find_stable_markdown_split(text);

            let prefix_blocks = if split > 0 {
                parse_markdown_blocks(&text[..split], false)
            } else {
                Vec::new()
            };

            let stable_count = prefix_blocks.len();
            let tail_blocks = parse_markdown_blocks(&text[split..], true);

            let mut combined = Vec::with_capacity(prefix_blocks.len() + tail_blocks.len());

            combined.extend(prefix_blocks.iter().cloned());
            combined.extend(tail_blocks);

            self.stream_cache = Some(AssistantStreamCache {
                item_id: item_id.clone(),
                stable_prefix_len: split,
                prefix_blocks,
            });

            return (combined, stable_count);
        }

        let cache = self
            .stream_cache
            .as_mut()
            .expect("stream cache present when reuse is true");

        let unparsed = &text[cache.stable_prefix_len..];
        let additional_split = find_stable_markdown_split(unparsed);

        if additional_split > 0 {
            let newly_closed = &unparsed[..additional_split];

            cache
                .prefix_blocks
                .extend(parse_markdown_blocks(newly_closed, false));

            cache.stable_prefix_len += additional_split;
        }

        let stable_count = cache.prefix_blocks.len();
        let tail = &text[cache.stable_prefix_len..];
        let tail_blocks = parse_markdown_blocks(tail, true);

        let mut combined = Vec::with_capacity(cache.prefix_blocks.len() + tail_blocks.len());

        combined.extend(cache.prefix_blocks.iter().cloned());
        combined.extend(tail_blocks);

        (combined, stable_count)
    }
}

fn diff_row_lists(old: &[Arc<PreparedRow>], new: &[Arc<PreparedRow>]) -> GrouperUpdate {
    let old_len = old.len();
    let new_len = new.len();

    let mut prefix = 0usize;

    while prefix < old_len && prefix < new_len && Arc::ptr_eq(&old[prefix], &new[prefix]) {
        prefix += 1;
    }

    if prefix == old_len && prefix == new_len {
        return GrouperUpdate::NoChange;
    }

    let mut suffix = 0usize;

    while suffix + prefix < old_len
        && suffix + prefix < new_len
        && Arc::ptr_eq(&old[old_len - 1 - suffix], &new[new_len - 1 - suffix])
    {
        suffix += 1;
    }

    let old_range = prefix..(old_len - suffix);
    let new_count = new_len - prefix - suffix;

    if old_range.len() == new_count {
        GrouperUpdate::Remeasure(old_range)
    } else {
        GrouperUpdate::Splice {
            old_range,
            new_count,
        }
    }
}

fn build_or_reuse_fork_banner(
    info: &ForkBannerInfo,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from("fork-context-banner");

    let mut hasher = DefaultHasher::new();

    info.parent_chat_id.hash(&mut hasher);
    info.parent_title.hash(&mut hasher);
    info.parent_available.hash(&mut hasher);
    info.forked_from_turn.hash(&mut hasher);

    let fp = hasher.finish();

    let row = if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        Arc::clone(prev_row)
    } else {
        Arc::new(PreparedRow::ForkBanner(ForkBannerRow {
            key: key.clone(),
            info: info.clone(),
        }))
    };

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn build_or_reuse_fork_boundary(
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from("fork-boundary-divider");
    let fp = 1u64;

    let row = if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        Arc::clone(prev_row)
    } else {
        Arc::new(PreparedRow::ForkBoundary(ForkBoundaryRow {
            key: key.clone(),
        }))
    };

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn build_or_reuse_user_row(
    user: &UserMessageItem,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("user-{}", user.id.as_str()));

    let mut hasher = DefaultHasher::new();

    user.id.hash(&mut hasher);
    user.text.hash(&mut hasher);
    user.attachments.len().hash(&mut hasher);

    user.references
        .as_ref()
        .map_or(0, Vec::len)
        .hash(&mut hasher);

    user.created_at_ms.hash(&mut hasher);

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let row = Arc::new(PreparedRow::UserMessage(UserRow {
        key: key.clone(),
        item_id: user.id.clone(),
        turn: user.turn,
        text: SharedString::from(user.text.clone()),
        attachments: user.attachments.clone(),
        references: user.references.clone().unwrap_or_default(),
        created_at_ms: user.created_at_ms,
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn build_or_reuse_turn_interrupted(
    turn: u32,
    duration_ms: u64,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("turn-interrupted-{turn}"));

    let mut hasher = DefaultHasher::new();

    turn.hash(&mut hasher);
    duration_ms.hash(&mut hasher);

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let row = Arc::new(PreparedRow::TurnInterrupted(TurnInterruptedRow {
        key: key.clone(),
        turn,
        duration_ms,
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_or_reuse_work_group(
    slice: &[TranscriptItem],
    turn: u32,
    next_item_ts: Option<u64>,
    is_active_tail: bool,
    waiting_approval: bool,
    outcome: Option<TurnOutcome>,
    plan_completed: usize,
    plan_total: usize,
    plan_steps: &[PlanStep],
    active_plan_step: Option<&str>,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let first_id = slice.first().map_or("empty", |item| item.id().as_str());
    let key = SharedString::from(format!("work-{turn}-{first_id}"));

    let mut hasher = DefaultHasher::new();

    turn.hash(&mut hasher);
    next_item_ts.hash(&mut hasher);
    is_active_tail.hash(&mut hasher);
    waiting_approval.hash(&mut hasher);
    outcome.map(|status| status as u8).hash(&mut hasher);
    plan_completed.hash(&mut hasher);
    plan_total.hash(&mut hasher);
    plan_steps.len().hash(&mut hasher);

    for step in plan_steps {
        step.content.hash(&mut hasher);
        step.status.hash(&mut hasher);
        step.priority.hash(&mut hasher);
    }

    active_plan_step.hash(&mut hasher);
    slice.len().hash(&mut hasher);

    for item in slice {
        match item {
            TranscriptItem::Thought(thought) => {
                1u8.hash(&mut hasher);
                thought.id.hash(&mut hasher);
                thought.text.hash(&mut hasher);
                thought.streaming.hash(&mut hasher);
                thought.created_at_ms.hash(&mut hasher);
            }
            TranscriptItem::ToolCall(tool) => {
                2u8.hash(&mut hasher);
                tool.id.hash(&mut hasher);
                tool.title.hash(&mut hasher);
                tool.name.hash(&mut hasher);
                tool.tool_kind.hash(&mut hasher);

                if let Some(images) = &tool.images {
                    images.len().hash(&mut hasher);

                    for blob in images {
                        blob.blob_id.hash(&mut hasher);
                    }
                }

                tool.status.hash(&mut hasher);
                tool.exit_code.hash(&mut hasher);
                tool.input_text.hash(&mut hasher);
                tool.output_text.hash(&mut hasher);
                tool.locations.len().hash(&mut hasher);

                for loc in &tool.locations {
                    loc.path.hash(&mut hasher);
                }

                tool.diffs.as_ref().map_or(0, Vec::len).hash(&mut hasher);
                tool.created_at_ms.hash(&mut hasher);
            }
            _ => {}
        }
    }

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let started_at_ms = slice.first().map_or(0, TranscriptItem::created_at_ms);

    let last_item_ts = slice
        .last()
        .map_or(started_at_ms, TranscriptItem::created_at_ms);

    let has_streaming_item = slice.iter().any(|item| match item {
        TranscriptItem::Thought(thought) => thought.streaming,
        TranscriptItem::ToolCall(tool) => {
            matches!(
                tool.status,
                ToolCallStatus::Pending | ToolCallStatus::InProgress
            )
        }
        _ => false,
    });

    let streaming = outcome.is_none() && (has_streaming_item || is_active_tail);

    let ended_at_ms = if streaming {
        None
    } else {
        Some(next_item_ts.unwrap_or(last_item_ts).max(started_at_ms))
    };

    let focus_label = derive_focus_label(slice, streaming, active_plan_step);

    let semantic_groups = build_semantic_groups(&key, slice);

    let row = Arc::new(PreparedRow::WorkGroup(WorkGroupRow {
        key: key.clone(),
        turn,
        streaming,
        waiting_approval: streaming && waiting_approval,
        outcome,
        started_at_ms,
        ended_at_ms,
        focus_label,
        semantic_groups,
        plan_completed,
        plan_total,
        plan_steps: plan_steps.to_vec(),
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn build_or_reuse_plan_card(
    turn: u32,
    plan: &[PlanStep],
    streaming: bool,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("plan-card-{turn}"));

    let mut hasher = DefaultHasher::new();

    turn.hash(&mut hasher);
    streaming.hash(&mut hasher);

    for step in plan {
        step.content.hash(&mut hasher);
        step.status.hash(&mut hasher);
        step.priority.hash(&mut hasher);
    }

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let row = Arc::new(PreparedRow::PlanCard(PlanCardRow {
        key: key.clone(),
        turn,
        steps: plan.to_vec(),
        streaming,
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn build_or_reuse_plan_chip(
    turn: u32,
    steps: &[PlanStep],
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("plan-chip-{turn}"));

    let mut hasher = DefaultHasher::new();

    turn.hash(&mut hasher);

    for step in steps {
        step.content.hash(&mut hasher);
        step.status.hash(&mut hasher);
        step.priority.hash(&mut hasher);
    }

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let row = Arc::new(PreparedRow::PlanChip(PlanChipRow {
        key: key.clone(),
        turn,
        steps: steps.to_vec(),
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn turn_content_range(rows: &[CachedRow], target_turn: u32) -> Option<(usize, usize)> {
    let start = if let Some(user_pos) = rows.iter().rposition(|entry| {
        matches!(
            entry.row.as_ref(),
            PreparedRow::UserMessage(user) if user.turn == target_turn
        )
    }) {
        user_pos + 1
    } else {
        rows.iter()
            .position(|entry| row_turn(entry.row.as_ref()) == Some(target_turn))?
    };

    let mut end = start;

    while end < rows.len() {
        if let Some(turn) = row_turn(rows[end].row.as_ref())
            && turn != target_turn
        {
            break;
        }

        end += 1;
    }

    while end > start
        && matches!(
            rows[end - 1].row.as_ref(),
            PreparedRow::TurnFooter(_)
                | PreparedRow::TurnInterrupted(_)
                | PreparedRow::PendingStatus(_)
                | PreparedRow::ForkBoundary(_)
        )
    {
        end -= 1;
    }

    Some((start, end))
}

fn find_live_plan_card_insert_index(rows: &[CachedRow], plan_turn: u32) -> usize {
    let Some((start, end)) = turn_content_range(rows, plan_turn) else {
        return rows.len();
    };

    if start == end {
        return start;
    }

    match rows[end - 1].row.as_ref() {
        PreparedRow::AssistantMarkdown(_) => {
            let mut pos = end - 1;

            while pos > start
                && matches!(
                    rows[pos - 1].row.as_ref(),
                    PreparedRow::AssistantMarkdown(_)
                )
            {
                pos -= 1;
            }

            pos
        }
        PreparedRow::WorkGroup(_)
        | PreparedRow::SubagentGroup(_)
        | PreparedRow::BackgroundTaskGroup(_) => end - 1,
        _ => end,
    }
}

fn find_settled_plan_chip_insert_index(rows: &[CachedRow], target_turn: u32) -> usize {
    let Some((start, end)) = turn_content_range(rows, target_turn) else {
        return rows.len();
    };

    if start == end {
        return start;
    }

    if matches!(
        rows[end - 1].row.as_ref(),
        PreparedRow::AssistantMarkdown(_)
    ) {
        let mut pos = end - 1;

        while pos > start
            && matches!(
                rows[pos - 1].row.as_ref(),
                PreparedRow::AssistantMarkdown(_)
            )
        {
            pos -= 1;
        }

        return pos;
    }

    end
}

fn row_turn(row: &PreparedRow) -> Option<u32> {
    match row {
        PreparedRow::UserMessage(r) => Some(r.turn),
        PreparedRow::PlanCard(r) => Some(r.turn),
        PreparedRow::PlanChip(r) => Some(r.turn),
        PreparedRow::AssistantMarkdown(r) => Some(r.turn),
        PreparedRow::WorkGroup(r) => Some(r.turn),
        PreparedRow::TurnInterrupted(r) => Some(r.turn),
        PreparedRow::TurnFooter(r) => Some(r.turn),
        PreparedRow::Notice(r) => Some(r.turn),
        PreparedRow::QuestionAnswer(r) => Some(r.turn),
        PreparedRow::SubagentGroup(r) => Some(r.turn),
        PreparedRow::BackgroundTaskGroup(r) => Some(r.turn),
        PreparedRow::Artifact(r) => Some(r.turn),
        PreparedRow::ForkBanner(_)
        | PreparedRow::ForkBoundary(_)
        | PreparedRow::PendingStatus(_) => None,
    }
}

fn is_internal_progress_tool(tool: &ToolCallItem) -> bool {
    tool.name.eq_ignore_ascii_case("update_focus") || tool.name.eq_ignore_ascii_case("update_steps")
}

fn derive_focus_label(
    slice: &[TranscriptItem],
    streaming: bool,
    active_plan_step: Option<&str>,
) -> SharedString {
    let mut latest_focus_label: Option<String> = None;
    let mut latest_active_tool: Option<&ToolCallItem> = None;
    let mut latest_thought: Option<&ThoughtItem> = None;

    for item in slice.iter().rev() {
        match item {
            TranscriptItem::ToolCall(tool) => {
                if tool.name.eq_ignore_ascii_case("update_focus") {
                    if latest_focus_label.is_none() {
                        let text = tool.title.trim();

                        if !text.is_empty() && !text.eq_ignore_ascii_case("update_focus") {
                            latest_focus_label = Some(text.chars().take(120).collect());
                        }
                    }

                    continue;
                }

                if is_internal_progress_tool(tool) {
                    continue;
                }

                if latest_active_tool.is_none()
                    && matches!(
                        tool.status,
                        ToolCallStatus::Pending | ToolCallStatus::InProgress
                    )
                {
                    latest_active_tool = Some(tool);
                }
            }
            TranscriptItem::Thought(thought) if latest_thought.is_none() => {
                latest_thought = Some(thought);
            }
            _ => {}
        }
    }

    if !streaming {
        return SharedString::default();
    }

    if let Some(explicit_focus) = latest_focus_label {
        return SharedString::from(explicit_focus);
    }

    let thought_headline =
        latest_thought.and_then(|thought| extract_thought_headline(&thought.text));

    if let Some(tool) = latest_active_tool {
        let focus = thought_headline
            .or_else(|| active_plan_step.map(str::to_string))
            .unwrap_or_else(|| {
                let verb = tool_verb_label(tool.tool_kind);
                let label = compact_tool_label(tool);

                format!("{verb} {label}")
            });

        return SharedString::from(focus);
    }

    if let Some(step) = active_plan_step {
        return SharedString::from(step.to_string());
    }

    if let Some(headline) = thought_headline {
        return SharedString::from(headline);
    }

    SharedString::default()
}

fn extract_thought_headline(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let trimmed = raw_line.trim().trim_matches(['*', '#', '-', '`', ' ']);

        if trimmed.len() >= 4 {
            let clipped: String = trimmed.chars().take(72).collect();

            return Some(clipped);
        }
    }

    None
}

fn tool_verb_label(kind: ToolCallKind) -> &'static str {
    match kind {
        ToolCallKind::Execute => "Ran",
        ToolCallKind::Read => "Analyzed",
        ToolCallKind::Edit => "Edited",
        ToolCallKind::Delete => "Deleted",
        ToolCallKind::Move => "Moved",
        ToolCallKind::Search => "Searched",
        ToolCallKind::Fetch => "Fetched",
        ToolCallKind::Think => "Thought",
        ToolCallKind::SwitchMode => "Switched",
        ToolCallKind::Other => "Called",
    }
}

fn compact_tool_label(tool: &ToolCallItem) -> String {
    let title = tool.title.trim();

    if !title.is_empty() {
        return title.chars().take(120).collect();
    }

    if let Some(loc) = tool.locations.first() {
        return short_display_path(&loc.path).to_string();
    }

    tool.name.clone()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SemanticCategory {
    Explore,
    Edit,
    Think,
}

fn step_category(step: &WorkStep) -> SemanticCategory {
    match step {
        WorkStep::Thought { .. } => SemanticCategory::Think,
        WorkStep::Edit { .. } => SemanticCategory::Edit,
        WorkStep::Command { .. } | WorkStep::Read { .. } | WorkStep::GenericTool { .. } => {
            SemanticCategory::Explore
        }
    }
}

fn build_semantic_groups(group_key: &str, slice: &[TranscriptItem]) -> Vec<SemanticWorkGroup> {
    let mut flat_steps: Vec<WorkStep> = Vec::with_capacity(slice.len());

    for item in slice {
        match item {
            TranscriptItem::Thought(thought) => {
                if !thought.text.trim().is_empty() {
                    flat_steps.push(WorkStep::Thought {
                        id: SharedString::from(format!(
                            "{group_key}-thought-{}",
                            thought.id.as_str()
                        )),
                        item_id: thought.id.clone(),
                        text: SharedString::from(thought.text.trim().to_string()),
                    });
                }
            }
            TranscriptItem::ToolCall(tool) if !is_internal_progress_tool(tool) => {
                push_tool_steps(group_key, tool, &mut flat_steps);
            }
            _ => {}
        }
    }

    let mut groups: Vec<(SemanticCategory, Vec<WorkStep>)> = Vec::new();

    for step in flat_steps {
        let cat = step_category(&step);

        if let Some((last_cat, steps)) = groups.last_mut()
            && *last_cat == cat
        {
            steps.push(step);
        } else {
            groups.push((cat, vec![step]));
        }
    }

    groups
        .into_iter()
        .enumerate()
        .map(|(idx, (cat, steps))| {
            let summary = summarize_semantic_group(cat, &steps);

            SemanticWorkGroup {
                id: SharedString::from(format!("{group_key}-sg-{idx}")),
                summary: SharedString::from(summary),
                steps,
            }
        })
        .collect()
}

fn push_tool_steps(group_key: &str, tool: &ToolCallItem, out: &mut Vec<WorkStep>) {
    let base_id = format!("{group_key}-tool-{}", tool.id.as_str());

    if let Some(diffs) = &tool.diffs
        && !diffs.is_empty()
    {
        for (idx, diff) in diffs.iter().enumerate() {
            out.push(WorkStep::Edit {
                id: SharedString::from(format!("{base_id}-diff-{idx}")),
                summary: compute_tool_diff_summary(diff),
                status: tool.status,
            });
        }

        return;
    }

    let tool_images = tool.images.clone().unwrap_or_default();

    let tool_input = tool
        .input_text
        .as_ref()
        .filter(|text| !text.trim().is_empty())
        .map(|text| SharedString::from(text.clone()));

    let tool_output = tool
        .output_text
        .as_ref()
        .filter(|text| !text.trim().is_empty())
        .map(|text| SharedString::from(text.clone()));

    match tool.tool_kind {
        ToolCallKind::Execute => {
            out.push(WorkStep::Command {
                id: SharedString::from(base_id),
                summary: SharedString::from(compact_tool_label(tool)),
                status: tool.status,
                exit_code: tool.exit_code,
                input: tool_input,
                output: tool_output,
                images: tool_images,
            });
        }
        ToolCallKind::Read => {
            if tool.locations.is_empty() || !tool_images.is_empty() {
                out.push(WorkStep::GenericTool {
                    id: SharedString::from(base_id),
                    kind: tool.tool_kind,
                    label: SharedString::from(compact_tool_label(tool)),
                    status: tool.status,
                    input: tool_input,
                    output: tool_output,
                    images: tool_images,
                    local_image_paths: Vec::new(),
                });
            } else {
                for (idx, loc) in tool.locations.iter().enumerate() {
                    out.push(WorkStep::Read {
                        id: SharedString::from(format!("{base_id}-read-{idx}")),
                        path: SharedString::from(loc.path.clone()),
                        display_name: short_display_path(&loc.path),
                        line_hint: loc.line.map(|line| SharedString::from(format!("#L{line}"))),
                        badge: FileExtBadge::from_path(&loc.path),
                        status: tool.status,
                    });
                }
            }
        }
        _ => {
            let local_image_paths = if tool_images.is_empty() {
                extract_tool_local_image_paths(tool)
            } else {
                Vec::new()
            };

            out.push(WorkStep::GenericTool {
                id: SharedString::from(base_id),
                kind: tool.tool_kind,
                label: SharedString::from(compact_tool_label(tool)),
                status: tool.status,
                input: tool_input,
                output: tool_output,
                images: tool_images,
                local_image_paths,
            });
        }
    }
}

fn extract_tool_local_image_paths(tool: &ToolCallItem) -> Vec<SharedString> {
    let is_image_viewer = tool.tool_kind == ToolCallKind::Read
        || IMAGE_VIEW_TOOL_NAMES
            .iter()
            .any(|name| tool.name.eq_ignore_ascii_case(name));

    if !is_image_viewer {
        return Vec::new();
    }

    let mut seen = HashSet::new();
    let mut paths = Vec::new();

    for loc in &tool.locations {
        if is_previewable_image_path(&loc.path) && seen.insert(loc.path.as_str()) {
            paths.push(SharedString::from(loc.path.clone()));
        }
    }

    paths
}

fn summarize_semantic_group(category: SemanticCategory, steps: &[WorkStep]) -> String {
    match category {
        SemanticCategory::Think => {
            if steps.len() == 1 {
                "Thought process".to_string()
            } else {
                format!("{} reasoning notes", steps.len())
            }
        }
        SemanticCategory::Edit => {
            if steps.len() == 1 {
                "Edited 1 file".to_string()
            } else {
                format!("Edited {} files", steps.len())
            }
        }
        SemanticCategory::Explore => {
            let mut reads = 0usize;
            let mut commands = 0usize;
            let mut others = 0usize;

            for step in steps {
                match step {
                    WorkStep::Read { .. } => reads += 1,
                    WorkStep::Command { .. } => commands += 1,
                    _ => others += 1,
                }
            }

            let mut parts = Vec::new();

            if reads > 0 {
                parts.push(if reads == 1 {
                    "Analyzed 1 file".to_string()
                } else {
                    format!("Analyzed {reads} files")
                });
            }

            if commands > 0 {
                parts.push(if commands == 1 {
                    "ran 1 command".to_string()
                } else {
                    format!("ran {commands} commands")
                });
            }

            if others > 0 {
                parts.push(if others == 1 {
                    "1 tool step".to_string()
                } else {
                    format!("{others} tool steps")
                });
            }

            if parts.is_empty() {
                "Explored workspace".to_string()
            } else {
                let mut joined = parts.join(", ");

                if let Some(first) = joined.get_mut(0..1) {
                    first.make_ascii_uppercase();
                }

                joined
            }
        }
    }
}

fn build_or_reuse_notice(
    notice: &NoticeItem,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("notice-{}", notice.id.as_str()));

    let mut hasher = DefaultHasher::new();

    notice.id.hash(&mut hasher);
    notice.turn.hash(&mut hasher);
    notice.level.hash(&mut hasher);
    notice.notice_kind.hash(&mut hasher);
    notice.message.hash(&mut hasher);

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let row = Arc::new(PreparedRow::Notice(NoticeRow {
        key: key.clone(),
        turn: notice.turn,
        level: notice.level,
        notice_kind: notice.notice_kind,
        message: SharedString::from(notice.message.clone()),
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn build_or_reuse_question_answer(
    qa: &QuestionAnswerItem,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("qa-{}", qa.id.as_str()));

    let mut hasher = DefaultHasher::new();

    qa.id.hash(&mut hasher);
    qa.turn.hash(&mut hasher);
    qa.title.hash(&mut hasher);
    qa.outcome.hash(&mut hasher);
    qa.entries.len().hash(&mut hasher);

    for entry in &qa.entries {
        entry.question.hash(&mut hasher);
        entry.answer.hash(&mut hasher);
        entry.skipped.hash(&mut hasher);
    }

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let row = Arc::new(PreparedRow::QuestionAnswer(QuestionAnswerRow {
        key: key.clone(),
        turn: qa.turn,
        title: qa.title.clone().map(SharedString::from),
        outcome: qa.outcome,
        entries: normalize_question_receipt_entries(&qa.entries),
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn build_or_reuse_subagent_group(
    slice: &[TranscriptItem],
    anchor_id: &TranscriptItemId,
    turn: u32,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("subagent-{}", anchor_id.as_str()));

    let mut hasher = DefaultHasher::new();

    anchor_id.hash(&mut hasher);
    turn.hash(&mut hasher);

    for item in slice {
        if let TranscriptItem::Subagent(sub) = item {
            let s = &sub.summary;

            sub.id.hash(&mut hasher);
            s.subagent_id.hash(&mut hasher);
            s.parent_subagent_id.hash(&mut hasher);
            s.turn.hash(&mut hasher);
            s.label.hash(&mut hasher);
            s.agent_type.hash(&mut hasher);
            s.model.hash(&mut hasher);
            s.effort.hash(&mut hasher);
            s.status.hash(&mut hasher);
            s.started_at_ms.hash(&mut hasher);
            s.settled_at_ms.hash(&mut hasher);
            s.tokens.hash(&mut hasher);
            s.tool_count.hash(&mut hasher);

            if let Some(op) = &s.current_operation {
                true.hash(&mut hasher);
                op.tool_name.hash(&mut hasher);
                op.summary.hash(&mut hasher);
            } else {
                false.hash(&mut hasher);
            }

            s.last_message.hash(&mut hasher);
            s.error.hash(&mut hasher);
            s.is_background.hash(&mut hasher);
            s.can_stop.hash(&mut hasher);
            s.has_transcript.hash(&mut hasher);
        }
    }

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let entries = slice
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::Subagent(sub) => Some(subagent_entry(sub)),
            _ => None,
        })
        .collect();

    let row = Arc::new(PreparedRow::SubagentGroup(SubagentGroupRow {
        key: key.clone(),
        turn,
        entries,
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn subagent_entry(sub: &SubagentItem) -> SubagentEntry {
    let preview_blocks = sub
        .summary
        .last_message
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| Arc::new(parse_markdown_blocks(text, false)));

    SubagentEntry {
        item_id: sub.id.clone(),
        summary: sub.summary.clone(),
        preview_blocks,
    }
}

fn build_or_reuse_background_group(
    slice: &[TranscriptItem],
    anchor_id: &TranscriptItemId,
    group_id: &str,
    turn: u32,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("bgtask-grp-{}", anchor_id.as_str()));

    let mut hasher = DefaultHasher::new();

    group_id.hash(&mut hasher);
    turn.hash(&mut hasher);

    for item in slice {
        if let TranscriptItem::BackgroundTask(task) = item {
            task.id.hash(&mut hasher);
            task.task_id.hash(&mut hasher);
            task.label.hash(&mut hasher);
            task.command.hash(&mut hasher);
            task.cwd.hash(&mut hasher);
            task.status.hash(&mut hasher);
            task.settled_at_ms.hash(&mut hasher);
            task.duration_ms.hash(&mut hasher);
            task.exit_code.hash(&mut hasher);
            task.summary.hash(&mut hasher);
            task.progress.hash(&mut hasher);
            task.error.hash(&mut hasher);
            task.output_preview.hash(&mut hasher);
            task.output_file.hash(&mut hasher);
            task.can_stop.hash(&mut hasher);
        }
    }

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let entries = slice
        .iter()
        .filter_map(|item| match item {
            TranscriptItem::BackgroundTask(task) => Some(background_task_entry(task)),
            _ => None,
        })
        .collect();

    let row = Arc::new(PreparedRow::BackgroundTaskGroup(BackgroundTaskGroupRow {
        key: key.clone(),
        turn,
        entries,
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

fn background_task_entry(task: &BackgroundTaskItem) -> BackgroundTaskEntry {
    let detail = task
        .progress
        .clone()
        .or_else(|| task.summary.clone())
        .or_else(|| task.error.clone())
        .map(SharedString::from);

    BackgroundTaskEntry {
        item_id: task.id.clone(),
        task_id: task.task_id.clone(),
        task_kind: task.task_kind,
        is_settlement: task.is_settlement_entry(),
        label: SharedString::from(task.label.clone()),
        command: task.command.clone().map(SharedString::from),
        cwd: task.cwd.clone().map(SharedString::from),
        status: task.status,
        started_at_ms: task.started_at_ms,
        settled_at_ms: task.settled_at_ms,
        duration_ms: task.duration_ms,
        exit_code: task.exit_code,
        detail,
        error: task.error.clone().map(SharedString::from),
        output_preview: task.output_preview.clone().map(SharedString::from),
        output_file: task.output_file.clone().map(SharedString::from),
        can_stop: task.can_stop.unwrap_or(false),
        is_daemon: false,
    }
}

fn build_or_reuse_artifact_row(
    artifact: &ArtifactItem,
    prev_by_key: &HashMap<SharedString, (u64, Arc<PreparedRow>)>,
) -> CachedRow {
    let key = SharedString::from(format!("artifact-{}", artifact.artifact_id));

    let mut hasher = DefaultHasher::new();

    artifact.id.hash(&mut hasher);
    artifact.turn.hash(&mut hasher);
    artifact.artifact_id.hash(&mut hasher);
    artifact.artifact_kind.hash(&mut hasher);
    artifact.title.hash(&mut hasher);
    artifact.summary.hash(&mut hasher);
    artifact.path.hash(&mut hasher);
    artifact.request_feedback.hash(&mut hasher);
    artifact.status.hash(&mut hasher);

    let fp = hasher.finish();

    if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        return CachedRow {
            key,
            fingerprint: fp,
            row: Arc::clone(prev_row),
        };
    }

    let row = Arc::new(PreparedRow::Artifact(ArtifactRow {
        key: key.clone(),
        turn: artifact.turn,
        artifact_id: SharedString::from(artifact.artifact_id.clone()),
        artifact_kind: artifact.artifact_kind,
        title: SharedString::from(artifact.title.clone()),
        summary: artifact.summary.clone().map(SharedString::from),
        path: artifact.path.clone().map(SharedString::from),
        request_feedback: artifact.request_feedback,
        status: artifact.status,
    }));

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

/// Formats an elapsed duration in compact human form (`<1s`, `14s`, `3m`, `1h 12m`).
pub fn format_elapsed_duration(duration_ms: u64) -> SharedString {
    let secs = duration_ms / 1000;

    if secs == 0 {
        SharedString::from("<1s")
    } else if secs < 60 {
        SharedString::from(format!("{secs}s"))
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;

        if rem == 0 || mins >= 5 {
            SharedString::from(format!("{mins}m"))
        } else {
            SharedString::from(format!("{mins}m {rem}s"))
        }
    } else {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;

        SharedString::from(format!("{hours}h {mins}m"))
    }
}
