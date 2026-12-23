//! Incremental transcript grouping and reference reconciliation for `ListState`.

pub use self::rows::*;

pub(crate) use self::row_builders::format_elapsed_duration;

mod plan_placement;
mod row_builders;
mod rows;
mod work_group;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::rc::Rc;
use std::sync::Arc;

use gpui::SharedString;
use nmd_base::id::TranscriptItemId;
use nmd_chat_core::{
    ASYNC_QUESTION_REPLY_CLOSE_TAG, AsyncQuestionReplyEntry, extract_thought_headline,
    is_async_question_message_answered, parse_async_question_reply_message,
    parse_user_message_async_question_replies, record_answered_async_question_replies,
};
use nmd_protocol::chat::{
    AssistantMessageItem, PlanStep, PlanStepStatus, ThoughtItem, ToolCallStatus, ToolDiff,
    TranscriptItem, TurnOutcome, UserMessageItem, settle_turn_plan_steps,
};
use rustc_hash::{FxHashMap, FxHashSet};

use self::plan_placement::{
    build_or_reuse_plan_card, build_or_reuse_plan_chip, find_live_plan_card_insert_index,
    find_settled_plan_chip_insert_index,
};
use self::row_builders::{
    build_or_reuse_artifact_row, build_or_reuse_background_group, build_or_reuse_fork_banner,
    build_or_reuse_fork_boundary, build_or_reuse_notice, build_or_reuse_question_answer,
    build_or_reuse_subagent_group, build_or_reuse_turn_interrupted, build_or_reuse_user_row,
};
use self::work_group::build_or_reuse_work_group;
use crate::cache_util::ContentDigest;
use crate::diff_stats::compute_tool_diff_summary;
use crate::markdown::{MarkdownBlock, find_stable_markdown_split, parse_markdown_blocks};

/// Pre-parsed markdown blocks computed off the main thread for settled `AssistantMessage`
/// and `Subagent` preview entries in a snapshot or history page.
#[derive(Clone, Debug, Default)]
pub struct PreparsedTranscriptMarkdown {
    assistant_blocks: FxHashMap<TranscriptItemId, (usize, ContentDigest, Vec<MarkdownBlock>)>,
    subagent_previews: FxHashMap<TranscriptItemId, (usize, ContentDigest, Vec<MarkdownBlock>)>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<PreparsedTranscriptMarkdown>();
};

impl PreparsedTranscriptMarkdown {
    pub fn is_empty(&self) -> bool {
        self.assistant_blocks.is_empty() && self.subagent_previews.is_empty()
    }

    pub(super) fn take_assistant_blocks(
        &mut self,
        item_id: &TranscriptItemId,
        text: &str,
    ) -> Option<Vec<MarkdownBlock>> {
        let matches = self
            .assistant_blocks
            .get(item_id)
            .is_some_and(|(len, digest, _)| {
                *len == text.len() && *digest == ContentDigest::of_str(text)
            });

        if matches {
            self.assistant_blocks
                .remove(item_id)
                .map(|(_, _, blocks)| blocks)
        } else {
            None
        }
    }

    pub(super) fn take_subagent_preview(
        &mut self,
        item_id: &TranscriptItemId,
        trimmed_text: &str,
    ) -> Option<Vec<MarkdownBlock>> {
        let matches = self
            .subagent_previews
            .get(item_id)
            .is_some_and(|(len, digest, _)| {
                *len == trimmed_text.len() && *digest == ContentDigest::of_str(trimmed_text)
            });

        if matches {
            self.subagent_previews
                .remove(item_id)
                .map(|(_, _, blocks)| blocks)
        } else {
            None
        }
    }
}

/// Parses settled `AssistantMessage` and `Subagent` preview markdown blocks off the UI thread
/// so `ChatView::apply_snapshot_with_preparsed` and `prepend_history_page_with_preparsed` avoid
/// main-thread `pulldown_cmark` bursts when opening chats or paginating history.
pub fn preparse_transcript_markdown(items: &[TranscriptItem]) -> PreparsedTranscriptMarkdown {
    let mut out = PreparsedTranscriptMarkdown::default();

    for item in items {
        match item {
            TranscriptItem::AssistantMessage(msg) if !msg.streaming && !msg.text.is_empty() => {
                let digest = ContentDigest::of_str(&msg.text);
                let blocks = parse_markdown_blocks(&msg.text, false);

                out.assistant_blocks
                    .insert(msg.id.clone(), (msg.text.len(), digest, blocks));
            }
            TranscriptItem::Subagent(sub) => {
                if let Some(trimmed) = sub
                    .summary
                    .last_message
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    let digest = ContentDigest::of_str(trimmed);
                    let blocks = parse_markdown_blocks(trimmed, false);

                    out.subagent_previews
                        .insert(sub.id.clone(), (trimmed.len(), digest, blocks));
                }
            }
            _ => {}
        }
    }

    out
}

pub(super) struct CachedRow {
    key: SharedString,
    pub(super) fingerprint: u64,
    pub(super) row: Rc<PreparedRow>,
}

struct AssistantStreamCache {
    item_id: TranscriptItemId,
    stable_prefix_len: usize,
    prefix_blocks: Vec<Arc<MarkdownBlock>>,
}

struct CachedAsyncUserReply {
    version: Option<u64>,
    text_len: usize,
    text_digest: ContentDigest,
    replies: Option<Rc<[AsyncQuestionReplyEntry]>>,
    answered_ids: Rc<[String]>,
}

type PrevRowsByKey = FxHashMap<SharedString, (u64, Rc<PreparedRow>)>;

pub(super) fn reuse_or_build(
    key: SharedString,
    fp: u64,
    prev_by_key: &PrevRowsByKey,
    build: impl FnOnce(&SharedString) -> PreparedRow,
) -> CachedRow {
    let row = if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
        && *prev_fp == fp
    {
        Rc::clone(prev_row)
    } else {
        Rc::new(build(&key))
    };

    CachedRow {
        key,
        fingerprint: fp,
        row,
    }
}

pub(super) fn hash_tool_diff_identity(diff: &ToolDiff, hasher: &mut DefaultHasher) {
    diff.path.hash(hasher);
    diff.change_kind.hash(hasher);
    diff.truncated.hash(hasher);

    if let Some(pre) = &diff.precomputed {
        true.hash(hasher);
        pre.added.hash(hasher);
        pre.deleted.hash(hasher);
        pre.content_hash.hash(hasher);
        pre.hunks.len().hash(hasher);
    } else {
        false.hash(hasher);
        diff.old_text.hash(hasher);
        diff.new_text.hash(hasher);
    }
}

/// Groups raw `TranscriptItem` records into immutable `Rc<PreparedRow>` entries while keeping
/// pointer identity for untouched historical rows across streaming updates and history pagination.
#[derive(Default)]
pub struct TranscriptGrouper {
    cached: Vec<CachedRow>,
    rows: Vec<Rc<PreparedRow>>,
    stream_cache: Option<AssistantStreamCache>,
    async_reply_cache: FxHashMap<TranscriptItemId, CachedAsyncUserReply>,
}

impl TranscriptGrouper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rows(&self) -> &[Rc<PreparedRow>] {
        &self.rows
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&Rc<PreparedRow>> {
        self.rows.get(index)
    }

    /// Estimates UI-side prepared row and grouper cache bytes for diagnostics.
    pub fn estimated_bytes(&self) -> usize {
        let cached_buf = self.cached.capacity() * size_of::<CachedRow>();
        let rows_buf = self.rows.capacity() * size_of::<Rc<PreparedRow>>();
        let rows_data = self.rows.len() * size_of::<PreparedRow>();

        let stream_cache = self
            .stream_cache
            .as_ref()
            .map_or(0, |_| size_of::<AssistantStreamCache>() + 256);

        let async_reply_cache = self.async_reply_cache.capacity()
            * size_of::<(TranscriptItemId, CachedAsyncUserReply)>();

        cached_buf + rows_buf + rows_data + stream_cache + async_reply_cache
    }

    fn cached_async_user_reply(
        &mut self,
        user: &UserMessageItem,
        item_version: Option<u64>,
    ) -> Option<&CachedAsyncUserReply> {
        if !user
            .text
            .trim_end()
            .ends_with(ASYNC_QUESTION_REPLY_CLOSE_TAG)
        {
            // A replacement may keep the transcript ID but cease to be a reply.
            self.async_reply_cache.remove(&user.id);

            return None;
        }

        let needs_parse = match self.async_reply_cache.get(&user.id) {
            Some(existing) => {
                if let (Some(prev_ver), Some(cur_ver)) = (existing.version, item_version) {
                    prev_ver != cur_ver
                } else {
                    existing.text_len != user.text.len()
                        || existing.text_digest != ContentDigest::of_str(&user.text)
                }
            }
            None => true,
        };

        if needs_parse {
            let parsed = parse_async_question_reply_message(&user.text);

            let answered_ids: Rc<[String]> = if let Some(ref replies) = parsed {
                let mut ids = FxHashSet::default();

                record_answered_async_question_replies(&mut ids, replies);

                ids.into_iter().collect::<Vec<_>>().into()
            } else {
                Rc::from([])
            };

            let entry = CachedAsyncUserReply {
                version: item_version,
                text_len: user.text.len(),
                text_digest: ContentDigest::of_str(&user.text),
                replies: parsed.map(Rc::from),
                answered_ids,
            };

            self.async_reply_cache.insert(user.id.clone(), entry);
        }

        self.async_reply_cache.get(&user.id)
    }

    pub fn reconcile(
        &mut self,
        items: &[TranscriptItem],
        plan: &[PlanStep],
        turn_active: bool,
    ) -> GrouperUpdate {
        self.reconcile_with_context(items, &[], None, plan, turn_active, None)
    }

    /// O(1) tail-only fast path for streaming `AssistantMessage` `AppendText` frames.
    ///
    /// When the last item is an active streaming `AssistantMessage` whose row is already present
    /// at the tail of `self.cached` (ignoring trailing `PendingStatus`/`PlanCard`), updates ONLY
    /// that single row via the incremental `stream_cache` without scanning or SipHash-recomputing
    /// any historical messages or work groups.
    pub(crate) fn try_fast_update_streaming_assistant(
        &mut self,
        msg: &AssistantMessageItem,
        item_version: Option<u64>,
    ) -> Option<GrouperUpdate> {
        if !msg.streaming {
            return None;
        }

        let mut tail_idx = self.cached.len();

        while tail_idx > 0 {
            match self.cached[tail_idx - 1].row.as_ref() {
                PreparedRow::PendingStatus(_) | PreparedRow::PlanCard(_) => {
                    tail_idx -= 1;
                }
                _ => break,
            }
        }

        if tail_idx == 0 {
            return None;
        }

        let target_idx = tail_idx - 1;

        let matches_tail = matches!(
            self.cached[target_idx].row.as_ref(),
            PreparedRow::AssistantMarkdown(prev) if prev.item_id == msg.id && prev.streaming
        );

        if !matches_tail {
            return None;
        }

        let key = self.cached[target_idx].key.clone();
        let fp = fingerprint_assistant_message(msg, item_version);

        if self.cached[target_idx].fingerprint == fp {
            return Some(GrouperUpdate::NoChange);
        }

        let (blocks, stable_block_count) =
            self.parse_streaming_assistant_blocks(&msg.id, &msg.text);

        let row = Rc::new(PreparedRow::AssistantMarkdown(AssistantRow {
            key: key.clone(),
            item_id: msg.id.clone(),
            turn: msg.turn,
            raw_text: SharedString::from(msg.text.clone()),
            blocks,
            stable_block_count,
            images: msg.images.clone().unwrap_or_default(),
            async_questions: None,
            streaming: true,
            created_at_ms: msg.created_at_ms,
        }));

        self.cached[target_idx] = CachedRow {
            key,
            fingerprint: fp,
            row: Rc::clone(&row),
        };

        self.rows[target_idx] = row;

        Some(GrouperUpdate::Remeasure(target_idx..target_idx + 1))
    }

    /// O(1) tail-only fast path for streaming `Thought` `AppendText` frames.
    ///
    /// When the last item is an active streaming `Thought` whose step is already the trailing
    /// `WorkStep::Thought` of the tail `WorkGroup` (ignoring trailing `PendingStatus`/`PlanCard`)
    /// and its derived focus headline has not changed, updates ONLY that thought step without
    /// scanning historical items or rebuilding sibling tool steps/diffs.
    pub(crate) fn try_fast_update_streaming_thought(
        &mut self,
        thought: &ThoughtItem,
    ) -> Option<GrouperUpdate> {
        if !thought.streaming {
            return None;
        }

        let trimmed = thought.text.trim();

        if trimmed.is_empty() {
            return None;
        }

        let mut tail_idx = self.cached.len();

        while tail_idx > 0 {
            match self.cached[tail_idx - 1].row.as_ref() {
                PreparedRow::PendingStatus(_) | PreparedRow::PlanCard(_) => {
                    tail_idx -= 1;
                }
                _ => break,
            }
        }

        if tail_idx == 0 {
            return None;
        }

        let target_idx = tail_idx - 1;

        let PreparedRow::WorkGroup(prev_wg) = self.cached[target_idx].row.as_ref() else {
            return None;
        };

        if !prev_wg.streaming {
            return None;
        }

        let last_step = prev_wg
            .semantic_groups
            .last()
            .and_then(|group| group.steps.last());

        let Some(WorkStep::Thought {
            item_id,
            text: prev_text,
            ..
        }) = last_step
        else {
            return None;
        };

        if *item_id != thought.id {
            return None;
        }

        if prev_text.as_ref() == trimmed {
            return Some(GrouperUpdate::NoChange);
        }

        // If the streaming thought just formed or changed its headline, fall back once to full
        // reconciliation so `WorkGroupRow::focus_label` stays strictly in sync.
        if extract_thought_headline(prev_text.as_ref()) != extract_thought_headline(&thought.text) {
            return None;
        }

        let mut next_wg = prev_wg.clone();

        if let Some(WorkStep::Thought { text, .. }) = next_wg
            .semantic_groups
            .last_mut()
            .and_then(|group| group.steps.last_mut())
        {
            *text = SharedString::from(trimmed.to_string());
        } else {
            return None;
        }

        let row = Rc::new(PreparedRow::WorkGroup(next_wg));
        let key = self.cached[target_idx].key.clone();
        let next_fp = self.cached[target_idx].fingerprint.wrapping_add(1);

        self.cached[target_idx] = CachedRow {
            key,
            fingerprint: next_fp,
            row: Rc::clone(&row),
        };

        self.rows[target_idx] = row;

        Some(GrouperUpdate::Remeasure(target_idx..target_idx + 1))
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
        self.reconcile_with_versions_and_preparsed(
            items,
            None,
            None,
            pending_users,
            pending_status,
            plan,
            turn_active,
            fork_info,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reconcile_with_versions_and_preparsed(
        &mut self,
        items: &[TranscriptItem],
        item_versions: Option<&[u64]>,
        mut preparsed: Option<&mut PreparsedTranscriptMarkdown>,
        pending_users: &[UserMessageItem],
        pending_status: Option<&PendingStatusInput>,
        plan: &[PlanStep],
        turn_active: bool,
        fork_info: Option<&ForkBannerInfo>,
    ) -> GrouperUpdate {
        let versions = item_versions.filter(|vers| vers.len() == items.len());

        let mut prev_by_key: PrevRowsByKey =
            FxHashMap::with_capacity_and_hasher(self.cached.len(), Default::default());

        for entry in &self.cached {
            prev_by_key.insert(
                entry.key.clone(),
                (entry.fingerprint, Rc::clone(&entry.row)),
            );
        }

        let mut turn_outcomes: FxHashMap<u32, TurnOutcome> = FxHashMap::default();
        let mut turn_plans: BTreeMap<u32, Cow<'_, [PlanStep]>> = BTreeMap::new();
        let mut last_work_idx_by_turn: FxHashMap<u32, usize> = FxHashMap::default();
        let mut last_content_idx_by_turn: FxHashMap<u32, usize> = FxHashMap::default();

        let mut answered_async_ids: FxHashSet<String> = FxHashSet::default();
        let mut seen_async_reply_entries = 0usize;

        for (idx, item) in items.iter().enumerate() {
            let turn = item.turn();

            match item {
                TranscriptItem::TurnStatus(status) => {
                    turn_outcomes.insert(status.turn, status.status);

                    if let Some(steps) = status.plan.as_deref()
                        && !steps.is_empty()
                    {
                        turn_plans
                            .insert(status.turn, settle_turn_plan_steps(steps, status.status));
                    }
                }
                TranscriptItem::Thought(_) | TranscriptItem::ToolCall(_) => {
                    last_work_idx_by_turn.insert(turn, idx);
                    last_content_idx_by_turn.insert(turn, idx);
                }
                TranscriptItem::UserMessage(user) => {
                    let item_version = versions.map(|v| v[idx]);

                    if let Some(entry) = self.cached_async_user_reply(user, item_version) {
                        seen_async_reply_entries += 1;

                        for id in entry.answered_ids.iter() {
                            answered_async_ids.insert(id.clone());
                        }
                    }

                    last_content_idx_by_turn.insert(turn, idx);
                }
                _ => {
                    last_content_idx_by_turn.insert(turn, idx);
                }
            }
        }

        if self.async_reply_cache.len() > seen_async_reply_entries {
            if seen_async_reply_entries == 0 {
                self.async_reply_cache.clear();
            } else {
                self.async_reply_cache.retain(|id, _| {
                    items
                        .iter()
                        .any(|item| matches!(item, TranscriptItem::UserMessage(u) if &u.id == id))
                });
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

        let mut turn_plan_attached: FxHashSet<u32> = FxHashSet::default();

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
        let mut turn_copy_parts: Vec<&str> = Vec::new();
        let mut turn_copy_versions: Vec<u64> = Vec::new();
        let mut turn_diffs: Vec<&ToolDiff> = Vec::new();
        let mut turn_diff_versions: Vec<(u64, usize)> = Vec::new();
        let mut turn_diff_indices: FxHashMap<&str, usize> = FxHashMap::default();
        let mut turn_last_ts: u64 = 0;
        let mut turn_has_streaming = false;
        let mut turn_footer_emitted = false;
        let mut active_stream_item_id: Option<TranscriptItemId> = None;

        let use_versions = versions.is_some();

        let flush_turn_footer = |next_cached: &mut Vec<CachedRow>,
                                 prev_by_key: &PrevRowsByKey,
                                 turn: u32,
                                 copy_parts: &mut Vec<&str>,
                                 copy_versions: &mut Vec<u64>,
                                 diffs: &mut Vec<&ToolDiff>,
                                 diff_versions: &mut Vec<(u64, usize)>,
                                 diff_indices: &mut FxHashMap<&str, usize>,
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

            if use_versions {
                1u8.hash(&mut hasher);
                copy_versions.hash(&mut hasher);
                diff_versions.hash(&mut hasher);
            } else {
                0u8.hash(&mut hasher);

                for part in copy_parts.iter() {
                    part.hash(&mut hasher);
                }

                diffs.len().hash(&mut hasher);

                for diff in diffs.iter() {
                    hash_tool_diff_identity(diff, &mut hasher);
                }
            }

            let fp = hasher.finish();

            let cached = reuse_or_build(key, fp, prev_by_key, |key| {
                let mut total_added = 0usize;
                let mut total_deleted = 0usize;
                let mut files = Vec::with_capacity(diffs.len());

                for diff in diffs.iter() {
                    let summary = compute_tool_diff_summary(diff);

                    total_added += summary.added;
                    total_deleted += summary.deleted;

                    files.push(summary);
                }

                PreparedRow::TurnFooter(TurnFooterRow {
                    key: key.clone(),
                    turn,
                    copy_text: SharedString::from(copy_parts.join("\n\n")),
                    diff_files: files,
                    total_added,
                    total_deleted,
                    ended_at_ms,
                    duration_ms,
                    outcome,
                })
            });

            copy_parts.clear();
            copy_versions.clear();
            diffs.clear();
            diff_versions.clear();
            diff_indices.clear();

            next_cached.push(cached);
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
                        &mut turn_copy_versions,
                        &mut turn_diffs,
                        &mut turn_diff_versions,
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
                    turn_copy_versions.clear();
                    turn_diffs.clear();
                    turn_diff_versions.clear();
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
                    let async_replies = if !self.async_reply_cache.is_empty()
                        && user.attachments.is_empty()
                        && user.references.as_ref().is_none_or(Vec::is_empty)
                    {
                        self.async_reply_cache
                            .get(&user.id)
                            .and_then(|entry| entry.replies.as_deref())
                    } else {
                        None
                    };

                    let cached = build_or_reuse_user_row(
                        user,
                        async_replies,
                        versions.map(|v| v[index]),
                        &prev_by_key,
                    );

                    next_cached.push(cached);

                    index += 1;
                }
                TranscriptItem::AssistantMessage(msg) => {
                    let item_version = versions.map(|v| v[index]);

                    if msg.streaming {
                        turn_has_streaming = true;
                        active_stream_item_id = Some(msg.id.clone());
                    }

                    if !msg.text.is_empty() {
                        turn_copy_parts.push(msg.text.as_str());

                        if let Some(ver) = item_version {
                            turn_copy_versions.push(ver);
                        }
                    }

                    let has_images = msg.images.as_ref().is_some_and(|imgs| !imgs.is_empty());

                    if !msg.text.is_empty()
                        || msg.streaming
                        || has_images
                        || msg.async_questions.is_some()
                    {
                        let async_q_row = msg.async_questions.as_ref().map(|aq| {
                            let answered = is_async_question_message_answered(
                                &answered_async_ids,
                                &aq.message_id,
                                aq.questions.len(),
                            );

                            AssistantAsyncQuestionsRow {
                                message_id: SharedString::from(aq.message_id.clone()),
                                question_count: aq.questions.len(),
                                answered,
                            }
                        });

                        let cached = self.build_or_reuse_assistant_row(
                            msg,
                            async_q_row,
                            item_version,
                            preparsed.as_deref_mut(),
                            &prev_by_key,
                        );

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

                    let is_last_work_in_turn = last_work_idx_by_turn
                        .get(&item_turn)
                        .is_none_or(|&last| last < index);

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

                    for (offset, entry) in slice.iter().enumerate() {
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
                                    let entry_version =
                                        versions.map(|v| v[start + offset]).unwrap_or(0);

                                    for (diff_idx, diff) in diffs.iter().enumerate() {
                                        let path_key = diff.path.as_str();

                                        if let Some(&pos) = turn_diff_indices.get(path_key) {
                                            turn_diffs[pos] = diff;

                                            if use_versions {
                                                turn_diff_versions[pos] = (entry_version, diff_idx);
                                            }
                                        } else {
                                            let pos = turn_diffs.len();

                                            turn_diff_indices.insert(path_key, pos);
                                            turn_diffs.push(diff);

                                            if use_versions {
                                                turn_diff_versions.push((entry_version, diff_idx));
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    let turn_outcome = turn_outcomes.get(&item_turn).copied();

                    let has_following_content = last_content_idx_by_turn
                        .get(&item_turn)
                        .is_some_and(|&last| last >= index);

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
                        versions.map(|v| &v[start..index]),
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
                    next_cached.push(build_or_reuse_notice(
                        notice,
                        versions.map(|v| v[index]),
                        &prev_by_key,
                    ));

                    index += 1;
                }
                TranscriptItem::QuestionAnswer(qa) => {
                    next_cached.push(build_or_reuse_question_answer(
                        qa,
                        versions.map(|v| v[index]),
                        &prev_by_key,
                    ));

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
                        versions.map(|v| &v[start..index]),
                        &anchor_id,
                        turn,
                        preparsed.as_deref_mut(),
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
                        versions.map(|v| &v[start..index]),
                        &anchor_id,
                        &group_id,
                        turn,
                        &prev_by_key,
                    ));
                }
                TranscriptItem::Artifact(artifact) => {
                    next_cached.push(build_or_reuse_artifact_row(
                        artifact,
                        versions.map(|v| v[index]),
                        &prev_by_key,
                    ));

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
                        &mut turn_copy_versions,
                        &mut turn_diffs,
                        &mut turn_diff_versions,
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
                &mut turn_copy_versions,
                &mut turn_diffs,
                &mut turn_diff_versions,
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
            let async_replies = parse_user_message_async_question_replies(pending);

            next_cached.push(build_or_reuse_user_row(
                pending,
                async_replies.as_deref(),
                None,
                &prev_by_key,
            ));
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

            next_cached.push(reuse_or_build(key, fp, &prev_by_key, |key| {
                PreparedRow::PendingStatus(PendingStatusRow {
                    key: key.clone(),
                    label: status.label.clone(),
                    started_at_ms: status.started_at_ms,
                    stopping: status.stopping,
                    waiting_approval: status.waiting_approval,
                    waiting_input: status.waiting_input,
                })
            }));
        }

        let next_rows: Vec<Rc<PreparedRow>> = next_cached
            .iter()
            .map(|entry| Rc::clone(&entry.row))
            .collect();

        let update = diff_row_lists(&self.rows, &next_rows);

        self.cached = next_cached;
        self.rows = next_rows;

        update
    }

    fn build_or_reuse_assistant_row(
        &mut self,
        msg: &AssistantMessageItem,
        async_questions: Option<AssistantAsyncQuestionsRow>,
        item_version: Option<u64>,
        preparsed: Option<&mut PreparsedTranscriptMarkdown>,
        prev_by_key: &PrevRowsByKey,
    ) -> CachedRow {
        let key = SharedString::from(format!("assistant-{}", msg.id.as_str()));

        let fp = fingerprint_assistant_message_with_questions(
            msg,
            async_questions.as_ref(),
            item_version,
        );

        reuse_or_build(key, fp, prev_by_key, |key| {
            let (blocks, stable_block_count) = if msg.streaming {
                self.parse_streaming_assistant_blocks(&msg.id, &msg.text)
            } else {
                // Reuse already-parsed stable prefix blocks when finalizing a streamed response
                // (unless footnotes may span prefix and tail), avoiding a full re-parse from byte 0.
                let cached_prefix = self.stream_cache.take_if(|cache| {
                    cache.item_id == msg.id
                        && msg.text.len() >= cache.stable_prefix_len
                        && !msg.text.contains("[^")
                });

                let parsed: Vec<Arc<MarkdownBlock>> = if let Some(mut cache) = cached_prefix {
                    let tail = &msg.text[cache.stable_prefix_len..];

                    if !tail.is_empty() {
                        cache
                            .prefix_blocks
                            .extend(parse_markdown_blocks(tail, false).into_iter().map(Arc::new));
                    }

                    cache.prefix_blocks
                } else {
                    if self
                        .stream_cache
                        .as_ref()
                        .is_some_and(|cache| cache.item_id == msg.id)
                    {
                        self.stream_cache = None;
                    }

                    let blocks = preparsed
                        .and_then(|cache| cache.take_assistant_blocks(&msg.id, &msg.text))
                        .unwrap_or_else(|| parse_markdown_blocks(&msg.text, false));

                    blocks.into_iter().map(Arc::new).collect()
                };

                let count = parsed.len();

                (parsed, count)
            };

            PreparedRow::AssistantMarkdown(AssistantRow {
                key: key.clone(),
                item_id: msg.id.clone(),
                turn: msg.turn,
                raw_text: SharedString::from(msg.text.clone()),
                blocks,
                stable_block_count,
                images: msg.images.clone().unwrap_or_default(),
                async_questions,
                streaming: msg.streaming,
                created_at_ms: msg.created_at_ms,
            })
        })
    }

    fn parse_streaming_assistant_blocks(
        &mut self,
        item_id: &TranscriptItemId,
        text: &str,
    ) -> (Vec<Arc<MarkdownBlock>>, usize) {
        let reuse = self.stream_cache.as_ref().is_some_and(|cache| {
            cache.item_id == *item_id && text.len() >= cache.stable_prefix_len
        });

        if !reuse {
            let split = find_stable_markdown_split(text);

            let prefix_blocks: Vec<Arc<MarkdownBlock>> = if split > 0 {
                parse_markdown_blocks(&text[..split], false)
                    .into_iter()
                    .map(Arc::new)
                    .collect()
            } else {
                Vec::new()
            };

            let stable_count = prefix_blocks.len();
            let tail_blocks = parse_markdown_blocks(&text[split..], true);

            let mut combined = Vec::with_capacity(prefix_blocks.len() + tail_blocks.len());

            combined.extend(prefix_blocks.iter().map(Arc::clone));
            combined.extend(tail_blocks.into_iter().map(Arc::new));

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

            cache.prefix_blocks.extend(
                parse_markdown_blocks(newly_closed, false)
                    .into_iter()
                    .map(Arc::new),
            );

            cache.stable_prefix_len += additional_split;
        }

        let stable_count = cache.prefix_blocks.len();
        let tail = &text[cache.stable_prefix_len..];
        let tail_blocks = parse_markdown_blocks(tail, true);

        let mut combined = Vec::with_capacity(cache.prefix_blocks.len() + tail_blocks.len());

        combined.extend(cache.prefix_blocks.iter().map(Arc::clone));
        combined.extend(tail_blocks.into_iter().map(Arc::new));

        (combined, stable_count)
    }
}

fn fingerprint_assistant_message(msg: &AssistantMessageItem, version: Option<u64>) -> u64 {
    fingerprint_assistant_message_with_questions(msg, None, version)
}

fn fingerprint_assistant_message_with_questions(
    msg: &AssistantMessageItem,
    async_questions: Option<&AssistantAsyncQuestionsRow>,
    version: Option<u64>,
) -> u64 {
    let mut hasher = DefaultHasher::new();

    if let Some(aq) = async_questions {
        1u8.hash(&mut hasher);
        aq.message_id.hash(&mut hasher);
        aq.question_count.hash(&mut hasher);
        aq.answered.hash(&mut hasher);
    } else {
        0u8.hash(&mut hasher);
    }

    if let Some(ver) = version {
        1u8.hash(&mut hasher);
        msg.id.hash(&mut hasher);
        ver.hash(&mut hasher);

        return hasher.finish();
    }

    0u8.hash(&mut hasher);
    msg.id.hash(&mut hasher);
    msg.text.hash(&mut hasher);
    msg.streaming.hash(&mut hasher);

    if let Some(images) = &msg.images {
        images.len().hash(&mut hasher);

        for blob in images {
            blob.blob_id.hash(&mut hasher);
        }
    }

    hasher.finish()
}

fn diff_row_lists(old: &[Rc<PreparedRow>], new: &[Rc<PreparedRow>]) -> GrouperUpdate {
    let old_len = old.len();
    let new_len = new.len();

    let mut prefix = 0usize;

    while prefix < old_len && prefix < new_len && Rc::ptr_eq(&old[prefix], &new[prefix]) {
        prefix += 1;
    }

    if prefix == old_len && prefix == new_len {
        return GrouperUpdate::NoChange;
    }

    let mut suffix = 0usize;

    while suffix + prefix < old_len
        && suffix + prefix < new_len
        && Rc::ptr_eq(&old[old_len - 1 - suffix], &new[new_len - 1 - suffix])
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

#[cfg(test)]
mod tests {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{ThoughtItem, TranscriptItem, UserMessageItem};

    use super::{GrouperUpdate, PreparedRow, TranscriptGrouper, WorkStep};

    #[test]
    fn fast_update_streaming_thought_updates_tail_work_group_and_falls_back_on_headline_change() {
        let mut grouper = TranscriptGrouper::new();

        let user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-1"),
            turn: 1,
            text: "Check it".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_000,
        }));

        let mut thought = ThoughtItem {
            id: TranscriptItemId::from("t-1"),
            turn: 1,
            text: "**Inspecting files**\nLooking at step 1".to_string(),
            streaming: true,
            created_at_ms: 1_100,
        };

        let items = vec![
            user.clone(),
            TranscriptItem::Thought(Box::new(thought.clone())),
        ];

        let _ = grouper.reconcile(&items, &[], true);

        assert_eq!(grouper.len(), 2);

        // Appending body text without changing the headline hits the O(1) fast path.
        thought.text.push_str(" and step 2");

        let update = grouper.try_fast_update_streaming_thought(&thought);

        assert_eq!(update, Some(GrouperUpdate::Remeasure(1..2)));

        let PreparedRow::WorkGroup(wg) = grouper.get(1).expect("work group").as_ref() else {
            panic!("expected WorkGroup row");
        };

        assert_eq!(wg.focus_label.as_ref(), "Inspecting files");

        let Some(WorkStep::Thought { text, .. }) =
            wg.semantic_groups.last().and_then(|g| g.steps.last())
        else {
            panic!("expected trailing Thought step");
        };

        assert_eq!(
            text.as_ref(),
            "**Inspecting files**\nLooking at step 1 and step 2"
        );

        // Changing the headline falls back cleanly to full reconciliation.
        thought.text = "**Updated headline**\nLooking at step 1 and step 2".to_string();

        assert_eq!(grouper.try_fast_update_streaming_thought(&thought), None);

        // Settled thoughts never use the streaming fast path.
        thought.streaming = false;

        assert_eq!(grouper.try_fast_update_streaming_thought(&thought), None);
    }

    #[test]
    fn versioned_reconcile_and_preparsed_markdown_preserve_untouched_rows() {
        use std::rc::Rc;

        use nmd_protocol::chat::AssistantMessageItem;

        use super::preparse_transcript_markdown;

        let mut items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-1"),
                turn: 1,
                text: "First question".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 1_000,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-1"),
                turn: 1,
                text: "# Heading\n\nSettled **markdown** reply.".to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_100,
            })),
        ];

        let mut preparsed = preparse_transcript_markdown(&items);
        let mut versions = vec![10u64, 20u64];
        let mut grouper = TranscriptGrouper::new();

        let _ = grouper.reconcile_with_versions_and_preparsed(
            &items,
            Some(&versions),
            Some(&mut preparsed),
            &[],
            None,
            &[],
            false,
            None,
        );

        assert!(
            preparsed.is_empty(),
            "preparsed assistant markdown entry should be consumed by grouper"
        );

        let first_user_row = Rc::clone(&grouper.rows()[0]);
        let first_assistant_row = Rc::clone(&grouper.rows()[1]);

        items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-2"),
            turn: 2,
            text: "Follow up".to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: 2_000,
        })));

        versions.push(30u64);

        let _ = grouper.reconcile_with_versions_and_preparsed(
            &items,
            Some(&versions),
            None,
            &[],
            None,
            &[],
            false,
            None,
        );

        assert!(Rc::ptr_eq(&first_user_row, &grouper.rows()[0]));
        assert!(Rc::ptr_eq(&first_assistant_row, &grouper.rows()[1]));
    }

    #[test]
    fn replacing_one_of_two_async_replies_with_plain_text_evicts_its_cached_answer() {
        use nmd_chat_core::{
            AsyncQuestionReplyEntry, async_question_item_id, format_async_question_reply_message,
        };

        let reply = |id: &str| {
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from(id),
                turn: 1,
                text: format_async_question_reply_message(&[AsyncQuestionReplyEntry {
                    question_item_id: async_question_item_id(id, 0),
                    question: "Which?".into(),
                    answer: id.into(),
                }]),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 1,
            }))
        };

        let mut items = [reply("first"), reply("second")];
        let mut grouper = TranscriptGrouper::new();

        grouper.reconcile(&items, &[], false);

        assert!(matches!(
            grouper.rows()[0].as_ref(),
            PreparedRow::QuestionAnswer(_)
        ));

        let TranscriptItem::UserMessage(first) = &mut items[0] else {
            unreachable!()
        };

        first.text = "plain replacement".into();

        grouper.reconcile(&items, &[], false);

        assert!(
            matches!(grouper.rows()[0].as_ref(), PreparedRow::UserMessage(msg) if msg.text.as_ref() == "plain replacement")
        );
        assert!(
            matches!(grouper.rows()[1].as_ref(), PreparedRow::QuestionAnswer(qa) if qa.entries[0].answer == "second")
        );
    }

    #[test]
    fn async_question_reply_message_renders_as_qa_row_and_marks_assistant_answered() {
        use std::slice::from_ref;

        use nmd_chat_core::{
            AsyncQuestionReplyEntry, async_question_item_id, format_async_question_reply_message,
        };
        use nmd_protocol::chat::{
            AssistantMessageItem, AsyncQuestionAttachment, QuestionAnswerOutcome, QuestionField,
            QuestionFieldKind,
        };

        let mut grouper = TranscriptGrouper::new();

        let question_msg = TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from("a-q"),
            turn: 1,
            text: "Which environment?".to_string(),
            images: None,
            async_questions: Some(AsyncQuestionAttachment {
                message_id: "codex-call-1".to_string(),
                questions: vec![QuestionField {
                    id: "q_0".to_string(),
                    header: None,
                    prompt: "Which environment?".to_string(),
                    input_kind: QuestionFieldKind::Text,
                    options: Vec::new(),
                    required: true,
                    allow_other: true,
                    other_field_id: None,
                    other_placeholder: None,
                    default_value: None,
                    min_length: None,
                    min_items: None,
                    max_items: None,
                }],
            }),
            streaming: false,
            created_at_ms: 1_000,
        }));

        let _ = grouper.reconcile(from_ref(&question_msg), &[], false);

        let initial_asst = grouper
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(asst) => Some(asst),
                _ => None,
            })
            .expect("AssistantMarkdown row present");

        let aq = initial_asst
            .async_questions
            .as_ref()
            .expect("async questions meta");

        assert_eq!(aq.message_id.as_ref(), "codex-call-1");
        assert_eq!(aq.question_count, 1);
        assert!(!aq.answered);

        let reply_text = format_async_question_reply_message(&[AsyncQuestionReplyEntry {
            question_item_id: async_question_item_id("codex-call-1", 0),
            question: "Which environment?".to_string(),
            answer: "Staging".to_string(),
        }]);

        let reply_msg = TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-reply"),
            turn: 2,
            text: reply_text,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 2_000,
        }));

        let _ = grouper.reconcile(&[question_msg, reply_msg], &[], false);

        let updated_asst = grouper
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(asst) => Some(asst),
                _ => None,
            })
            .expect("updated AssistantMarkdown row present");

        assert!(
            updated_asst
                .async_questions
                .as_ref()
                .expect("async questions meta")
                .answered,
            "assistant async question bar must flip to answered once reply arrives"
        );

        let qa = grouper
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::QuestionAnswer(qa) => Some(qa),
                _ => None,
            })
            .expect("QuestionAnswer row for reply block");

        assert_eq!(qa.outcome, QuestionAnswerOutcome::Answered);
        assert_eq!(qa.entries.len(), 1);
        assert_eq!(qa.entries[0].question, "Which environment?");
        assert_eq!(qa.entries[0].answer, "Staging");
    }
}
