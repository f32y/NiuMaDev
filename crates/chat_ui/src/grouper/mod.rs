//! Incremental transcript grouping and reference reconciliation for `ListState`.

pub use self::rows::*;

pub(crate) use self::row_builders::format_elapsed_duration;

mod plan_placement;
mod row_builders;
mod rows;
mod work_group;

#[cfg(test)]
pub(crate) mod tests;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::SharedString;
use nmd_base::format::truncate_chars_plain;
use nmd_base::id::TranscriptItemId;
use nmd_chat_core::{
    ASYNC_QUESTION_REPLY_CLOSE_TAG, AnsweredAsyncQuestionIndex, AnsweredAsyncQuestionKey,
    AsyncQuestionReplyEntry, OUTLINE_PREVIEW_MAX_CHARS, TurnDiffAccumulator,
    async_question_answers_to_reply_entries, extract_focus_label, extract_thought_headline,
    format_assistant_reply_preview, is_empty_settled_assistant_message, is_internal_progress_tool,
    is_invisible_work_item, is_subagent_bridge_item, is_suppressed_legacy_subagent_tool,
    parse_answered_async_question_key, parse_async_question_reply_message,
    parse_user_message_async_question_replies,
};
use nmd_protocol::chat::{
    AssistantMessageItem, AsyncQuestionAnswer, ChatSnapshot, PlanStep, PlanStepStatus, ThoughtItem,
    ToolDiff, TranscriptItem, TurnOutcome, UserMessageItem, settle_turn_plan_steps,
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

/// Controls whether unparsed `AssistantMessage` rows fall back to synchronous parsing or defer
/// to the background markdown parser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AssistantParseMode {
    SyncFallback,
    DeferStreaming,
    DeferAll,
}

/// Reusable immutable prefix state preserved across incremental streaming markdown parses.
#[derive(Clone, Debug, Default)]
pub(crate) struct AssistantStreamPrefix {
    pub(crate) stable_prefix_len: usize,
    pub(crate) prefix_blocks: Vec<Arc<MarkdownBlock>>,
    pub(crate) prefix_has_footnote_marker: bool,
    pub(crate) preview_raw: String,
    pub(crate) preview_saturated: bool,
    pub(crate) saturated_preview: Option<SharedString>,
}

/// Output produced off the UI thread for a streaming or finalized `AssistantMessage`.
#[derive(Clone, Debug)]
pub(crate) struct AssistantParsedResult {
    pub(crate) item_id: TranscriptItemId,
    pub(crate) item_version: u64,
    pub(crate) streaming: bool,
    pub(crate) text_len: usize,
    pub(crate) blocks: Vec<Arc<MarkdownBlock>>,
    pub(crate) stable_block_count: usize,
    pub(crate) preview_text: Option<SharedString>,
    pub(crate) next_prefix: Option<AssistantStreamPrefix>,
}

/// Self-contained background job parsing either an incremental streaming tail or a settled reply.
pub(crate) struct AssistantParseJob {
    pub(crate) item_id: TranscriptItemId,
    pub(crate) item_version: u64,
    pub(crate) streaming: bool,
    pub(crate) full_text_len: usize,
    unparsed_tail: String,
    prefix: Option<AssistantStreamPrefix>,
}

fn parse_arc_blocks(text: &str, streaming: bool) -> Vec<Arc<MarkdownBlock>> {
    parse_markdown_blocks(text, streaming)
        .into_iter()
        .map(Arc::new)
        .collect()
}

fn scan_run(
    items: &[TranscriptItem],
    start: usize,
    pred: impl Fn(&TranscriptItem) -> bool,
) -> usize {
    let mut end = start;
    while end < items.len() && pred(&items[end]) {
        end += 1;
    }
    end
}

impl AssistantParseJob {
    pub(crate) fn prepare(
        msg: &AssistantMessageItem,
        item_version: u64,
        existing_prefix: Option<&AssistantStreamPrefix>,
    ) -> Self {
        let reusable_prefix = existing_prefix.filter(|prefix| {
            prefix.stable_prefix_len <= msg.text.len()
                && msg.text.is_char_boundary(prefix.stable_prefix_len)
                && (msg.streaming || !prefix.prefix_has_footnote_marker)
        });

        let (unparsed_tail, prefix) = match reusable_prefix {
            Some(prefix) => (
                msg.text[prefix.stable_prefix_len..].to_string(),
                Some(prefix.clone()),
            ),
            None => (msg.text.clone(), None),
        };

        Self {
            item_id: msg.id.clone(),
            item_version,
            streaming: msg.streaming,
            full_text_len: msg.text.len(),
            unparsed_tail,
            prefix,
        }
    }

    pub(crate) fn run(self) -> AssistantParsedResult {
        let (blocks, stable_block_count, preview_text, next_prefix) = if self.streaming {
            let mut prefix = self.prefix.unwrap_or_default();
            let additional_split = find_stable_markdown_split(&self.unparsed_tail);

            if additional_split > 0 {
                let newly_closed = &self.unparsed_tail[..additional_split];
                prefix.prefix_has_footnote_marker |= newly_closed.contains("[^");
                prefix
                    .prefix_blocks
                    .extend(parse_arc_blocks(newly_closed, false));
                advance_prefix_preview(&mut prefix, newly_closed);
                prefix.stable_prefix_len += additional_split;
            }

            let stable_count = prefix.prefix_blocks.len();
            let tail = &self.unparsed_tail[additional_split..];
            let tail_blocks = parse_arc_blocks(tail, true);
            let preview = compose_preview_with_tail(&prefix, tail);
            let mut blocks = Vec::with_capacity(prefix.prefix_blocks.len() + tail_blocks.len());
            blocks.extend(prefix.prefix_blocks.iter().map(Arc::clone));
            blocks.extend(tail_blocks);

            (blocks, stable_count, preview, Some(prefix))
        } else if let Some(prefix) = self.prefix {
            let preview = compose_preview_with_tail(&prefix, &self.unparsed_tail);
            let mut blocks = prefix.prefix_blocks;

            if !self.unparsed_tail.is_empty() {
                blocks.extend(parse_arc_blocks(&self.unparsed_tail, false));
            }

            let stable_count = blocks.len();
            (blocks, stable_count, preview, None)
        } else {
            let blocks = parse_arc_blocks(&self.unparsed_tail, false);
            let preview =
                format_assistant_reply_preview(&self.unparsed_tail, OUTLINE_PREVIEW_MAX_CHARS)
                    .map(SharedString::from);
            let stable_count = blocks.len();
            (blocks, stable_count, preview, None)
        };

        AssistantParsedResult {
            item_id: self.item_id,
            item_version: self.item_version,
            streaming: self.streaming,
            text_len: self.full_text_len,
            blocks,
            stable_block_count,
            preview_text,
            next_prefix,
        }
    }
}

fn advance_prefix_preview(prefix: &mut AssistantStreamPrefix, newly_closed: &str) {
    if prefix.preview_saturated || newly_closed.is_empty() {
        return;
    }
    let Some(chunk_preview) =
        format_assistant_reply_preview(newly_closed, OUTLINE_PREVIEW_MAX_CHARS + 1)
    else {
        return;
    };
    if !prefix.preview_raw.is_empty() {
        prefix.preview_raw.push(' ');
    }

    prefix.preview_raw.push_str(&chunk_preview);

    if prefix.preview_raw.chars().count() > OUTLINE_PREVIEW_MAX_CHARS {
        let truncated = truncate_chars_plain(&prefix.preview_raw, OUTLINE_PREVIEW_MAX_CHARS);
        prefix.preview_raw = truncated.clone();
        prefix.saturated_preview = Some(SharedString::from(truncated));
        prefix.preview_saturated = true;
    }
}

fn compose_preview_with_tail(prefix: &AssistantStreamPrefix, tail: &str) -> Option<SharedString> {
    if prefix.preview_saturated {
        return prefix.saturated_preview.clone();
    }

    let tail_preview = (!tail.is_empty())
        .then(|| format_assistant_reply_preview(tail, OUTLINE_PREVIEW_MAX_CHARS + 1))
        .flatten();

    let raw: Cow<'_, str> = match (prefix.preview_raw.is_empty(), tail_preview) {
        (true, None) => return None,
        (true, Some(tail_str)) => Cow::Owned(tail_str),
        (false, None) => Cow::Borrowed(&prefix.preview_raw),
        (false, Some(tail_str)) => Cow::Owned(format!("{} {tail_str}", prefix.preview_raw)),
    };

    Some(SharedString::from(truncate_chars_plain(
        &raw,
        OUTLINE_PREVIEW_MAX_CHARS,
    )))
}

#[derive(Clone, Debug)]
struct PreparsedAssistantMarkdown {
    text_len: usize,
    digest: Option<ContentDigest>,
    streaming: bool,
    blocks: Vec<Arc<MarkdownBlock>>,
    stable_block_count: usize,
    preview_text: Option<SharedString>,
    stream_prefix: Option<AssistantStreamPrefix>,
}

#[derive(Clone, Debug)]
struct PreparsedAsyncUserReply {
    text_len: usize,
    digest: Option<ContentDigest>,
    structured_fp: u64,
    replies: Option<Arc<[AsyncQuestionReplyEntry]>>,
    answered_keys: Arc<[AnsweredAsyncQuestionKey]>,
}

pub(super) fn hash_async_question_answers(
    hasher: &mut DefaultHasher,
    answers: Option<&[AsyncQuestionAnswer]>,
) {
    let Some(list) = answers.filter(|list| !list.is_empty()) else {
        0usize.hash(hasher);
        return;
    };

    list.len().hash(hasher);

    for entry in list {
        entry.source_message_id.hash(hasher);
        entry.question_index.hash(hasher);
        entry.question.hash(hasher);
        entry.answer.hash(hasher);
    }
}

fn structured_async_replies_fp(answers: Option<&[AsyncQuestionAnswer]>) -> u64 {
    if answers.is_none_or(<[AsyncQuestionAnswer]>::is_empty) {
        return 0;
    }

    fingerprint_of(|h| hash_async_question_answers(h, answers))
}

fn has_async_question_reply_payload(user: &UserMessageItem) -> bool {
    user.async_question_replies
        .as_deref()
        .is_some_and(|list| !list.is_empty())
        || user
            .text
            .trim_end()
            .ends_with(ASYNC_QUESTION_REPLY_CLOSE_TAG)
}

fn decode_async_reply_payload(
    user: &UserMessageItem,
) -> (
    Option<Arc<[AsyncQuestionReplyEntry]>>,
    Arc<[AnsweredAsyncQuestionKey]>,
) {
    let parsed = user
        .async_question_replies
        .as_deref()
        .filter(|list| !list.is_empty())
        .map(async_question_answers_to_reply_entries)
        .or_else(|| parse_async_question_reply_message(&user.text));

    let answered_keys: Arc<[AnsweredAsyncQuestionKey]> = if let Some(ref replies) = parsed {
        let mut seen = FxHashSet::default();
        let mut keys = Vec::with_capacity(replies.len());

        for reply in replies {
            if let Some(key) = parse_answered_async_question_key(&reply.question_item_id)
                && seen.insert(key.clone())
            {
                keys.push(key);
            }
        }

        keys.into()
    } else {
        Arc::from([])
    };

    (parsed.map(Arc::from), answered_keys)
}

/// Pre-parsed markdown blocks and decoded async-question replies computed off the main thread
/// for `AssistantMessage`, `Subagent` preview, and `UserMessage` entries in a snapshot or page.
#[derive(Clone, Debug, Default)]
pub struct PreparsedTranscriptMarkdown {
    trusted_item_range: Option<Range<usize>>,
    assistant_blocks: FxHashMap<TranscriptItemId, PreparsedAssistantMarkdown>,
    subagent_previews:
        FxHashMap<TranscriptItemId, (usize, Option<ContentDigest>, Vec<MarkdownBlock>)>,
    async_user_replies: FxHashMap<TranscriptItemId, PreparsedAsyncUserReply>,
}

/// Immutable `ChatSnapshot` sealed with its off-thread `PreparsedTranscriptMarkdown` so the UI
/// thread can consume matching blocks in O(1) without recomputing `ContentDigest` over full text.
#[derive(Clone, Debug)]
pub struct PreparsedChatSnapshot {
    snapshot: ChatSnapshot,
    preparsed: PreparsedTranscriptMarkdown,
}

impl PreparsedChatSnapshot {
    pub fn new(snapshot: ChatSnapshot) -> Self {
        let preparsed = preparse_transcript_markdown_trusted(&snapshot.items);
        Self {
            snapshot,
            preparsed,
        }
    }

    pub fn snapshot(&self) -> &ChatSnapshot {
        &self.snapshot
    }

    pub(crate) fn into_parts(self) -> (ChatSnapshot, PreparsedTranscriptMarkdown) {
        (self.snapshot, self.preparsed)
    }
}

/// Immutable history page `Vec<TranscriptItem>` sealed with its off-thread
/// `PreparsedTranscriptMarkdown` so prepending skips UI-thread `ContentDigest` re-hashing.
#[derive(Clone, Debug)]
pub struct PreparsedHistoryItems {
    items: Vec<TranscriptItem>,
    preparsed: PreparsedTranscriptMarkdown,
}

impl PreparsedHistoryItems {
    pub fn new(items: Vec<TranscriptItem>) -> Self {
        let preparsed = preparse_transcript_markdown_trusted(&items);
        Self { items, preparsed }
    }

    pub fn items(&self) -> &[TranscriptItem] {
        &self.items
    }

    pub(crate) fn into_parts(self) -> (Vec<TranscriptItem>, PreparsedTranscriptMarkdown) {
        (self.items, self.preparsed)
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<PreparsedTranscriptMarkdown>();
    assert_send_sync::<PreparsedChatSnapshot>();
    assert_send_sync::<PreparsedHistoryItems>();
    assert_send_sync::<AssistantParseJob>();
    assert_send_sync::<AssistantParsedResult>();
};

impl PreparsedTranscriptMarkdown {
    pub fn is_empty(&self) -> bool {
        self.assistant_blocks.is_empty()
            && self.subagent_previews.is_empty()
            && self.async_user_replies.is_empty()
    }

    pub(crate) fn clamp_trusted_len(&mut self, max_len: usize) {
        if let Some(range) = &mut self.trusted_item_range {
            range.end = range.end.min(max_len);
        }
    }

    fn is_trusted_index(&self, item_idx: usize) -> bool {
        self.trusted_item_range
            .as_ref()
            .is_some_and(|range| range.contains(&item_idx))
    }

    fn take_assistant(
        &mut self,
        item_idx: usize,
        item_id: &TranscriptItemId,
        text: &str,
        streaming: bool,
    ) -> Option<PreparsedAssistantMarkdown> {
        let trusted = self.is_trusted_index(item_idx);
        take_matching(&mut self.assistant_blocks, item_id, |entry| {
            entry.streaming == streaming
                && matches_preparsed_text(trusted, entry.text_len, entry.digest, text)
        })
    }

    pub(super) fn take_subagent_preview(
        &mut self,
        item_idx: usize,
        item_id: &TranscriptItemId,
        trimmed_text: &str,
    ) -> Option<Vec<MarkdownBlock>> {
        let trusted = self.is_trusted_index(item_idx);
        take_matching(&mut self.subagent_previews, item_id, |(len, digest, _)| {
            matches_preparsed_text(trusted, *len, *digest, trimmed_text)
        })
        .map(|(_, _, blocks)| blocks)
    }

    fn take_async_user_reply(
        &mut self,
        item_idx: usize,
        user: &UserMessageItem,
        structured_fp: u64,
    ) -> Option<PreparsedAsyncUserReply> {
        let trusted = self.is_trusted_index(item_idx);
        take_matching(&mut self.async_user_replies, &user.id, |entry| {
            entry.structured_fp == structured_fp
                && matches_preparsed_text(trusted, entry.text_len, entry.digest, &user.text)
        })
    }
}

fn matches_preparsed_text(
    trusted: bool,
    len: usize,
    digest: Option<ContentDigest>,
    text: &str,
) -> bool {
    len == text.len() && (trusted || digest == Some(ContentDigest::of_str(text)))
}

fn take_matching<V>(
    map: &mut FxHashMap<TranscriptItemId, V>,
    item_id: &TranscriptItemId,
    pred: impl FnOnce(&V) -> bool,
) -> Option<V> {
    if map.get(item_id).is_some_and(pred) {
        map.remove(item_id)
    } else {
        None
    }
}

fn preparse_transcript_markdown_impl(
    items: &[TranscriptItem],
    trusted: bool,
) -> PreparsedTranscriptMarkdown {
    let mut out = PreparsedTranscriptMarkdown {
        trusted_item_range: trusted.then_some(0..items.len()),
        ..PreparsedTranscriptMarkdown::default()
    };

    for item in items {
        match item {
            TranscriptItem::AssistantMessage(msg) if !msg.text.is_empty() => {
                let digest = (!trusted).then(|| ContentDigest::of_str(&msg.text));
                let parsed = AssistantParseJob::prepare(msg, 0, None).run();

                out.assistant_blocks.insert(
                    msg.id.clone(),
                    PreparsedAssistantMarkdown {
                        text_len: msg.text.len(),
                        digest,
                        streaming: msg.streaming,
                        blocks: parsed.blocks,
                        stable_block_count: parsed.stable_block_count,
                        preview_text: parsed.preview_text,
                        stream_prefix: parsed.next_prefix,
                    },
                );
            }
            TranscriptItem::Subagent(sub) => {
                if let Some(trimmed) = sub
                    .summary
                    .last_message
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                {
                    let digest = (!trusted).then(|| ContentDigest::of_str(trimmed));
                    let blocks = parse_markdown_blocks(trimmed, false);
                    out.subagent_previews
                        .insert(sub.id.clone(), (trimmed.len(), digest, blocks));
                }
            }
            TranscriptItem::UserMessage(user) if has_async_question_reply_payload(user) => {
                let digest = (!trusted).then(|| ContentDigest::of_str(&user.text));
                let structured_fp =
                    structured_async_replies_fp(user.async_question_replies.as_deref());
                let (replies, answered_keys) = decode_async_reply_payload(user);

                out.async_user_replies.insert(
                    user.id.clone(),
                    PreparsedAsyncUserReply {
                        text_len: user.text.len(),
                        digest,
                        structured_fp,
                        replies,
                        answered_keys,
                    },
                );
            }
            _ => {}
        }
    }

    out
}

fn preparse_transcript_markdown_trusted(items: &[TranscriptItem]) -> PreparsedTranscriptMarkdown {
    preparse_transcript_markdown_impl(items, true)
}

/// Parses `AssistantMessage` (settled and active streaming) and `Subagent` preview markdown blocks
/// off the UI thread with `ContentDigest` verification for unpaired callers.
pub fn preparse_transcript_markdown(items: &[TranscriptItem]) -> PreparsedTranscriptMarkdown {
    preparse_transcript_markdown_impl(items, false)
}

const PENDING_ASSISTANT_FP_SALT: u64 = 0x9e37_79b9_7f4a_7c15;

pub(super) struct CachedRow {
    key: SharedString,
    pub(super) fingerprint: u64,
    pub(super) row: Rc<PreparedRow>,
    pub(super) parsed_assistant_state: Option<(u64, bool)>,
}

struct AssistantStreamCache {
    item_id: TranscriptItemId,
    prefix: AssistantStreamPrefix,
}

struct CachedAsyncUserReply {
    version: Option<u64>,
    text_len: usize,
    text_digest: Option<ContentDigest>,
    structured_fp: u64,
    replies: Option<Arc<[AsyncQuestionReplyEntry]>>,
    answered_keys: Arc<[AnsweredAsyncQuestionKey]>,
}

type PrevRowsByKey = FxHashMap<SharedString, (u64, Rc<PreparedRow>)>;

type PrevAssistantStatesByKey = FxHashMap<SharedString, (u64, bool)>;

pub(super) fn fingerprint_of(write: impl FnOnce(&mut DefaultHasher)) -> u64 {
    let mut hasher = DefaultHasher::new();
    write(&mut hasher);
    hasher.finish()
}

pub(super) fn hash_versioned_item<Id: Hash>(
    hasher: &mut DefaultHasher,
    id: &Id,
    version: Option<u64>,
    fallback: impl FnOnce(&mut DefaultHasher),
) {
    if let Some(ver) = version {
        1u8.hash(hasher);
        id.hash(hasher);
        ver.hash(hasher);
    } else {
        0u8.hash(hasher);
        id.hash(hasher);
        fallback(hasher);
    }
}

pub(super) fn hash_versioned_slice(
    hasher: &mut DefaultHasher,
    versions: Option<&[u64]>,
    fallback: impl FnOnce(&mut DefaultHasher),
) {
    if let Some(vers) = versions {
        1u8.hash(hasher);
        vers.hash(hasher);
    } else {
        0u8.hash(hasher);
        fallback(hasher);
    }
}

pub(super) fn hash_plan_steps(steps: &[PlanStep], hasher: &mut DefaultHasher) {
    for step in steps {
        step.content.hash(hasher);
        step.status.hash(hasher);
        step.priority.hash(hasher);
    }
}

pub(crate) fn count_completed_plan_steps(steps: &[PlanStep]) -> usize {
    steps
        .iter()
        .filter(|step| step.status == PlanStepStatus::Completed)
        .count()
}

struct TurnFooterAccumulator<'a> {
    use_versions: bool,
    has_copy_text: bool,
    diffs: TurnDiffAccumulator<&'a ToolDiff, (u64, usize)>,
    last_ts: u64,
    has_streaming: bool,
    emitted: bool,
}

impl<'a> TurnFooterAccumulator<'a> {
    fn new(use_versions: bool) -> Self {
        Self {
            use_versions,
            has_copy_text: false,
            diffs: TurnDiffAccumulator::new(),
            last_ts: 0,
            has_streaming: false,
            emitted: false,
        }
    }

    fn record_diffs(&mut self, diffs: &'a [ToolDiff], entry_version: u64) {
        for (diff_idx, diff) in diffs.iter().enumerate() {
            let meta = if self.use_versions {
                (entry_version, diff_idx)
            } else {
                (0, 0)
            };

            self.diffs.record_with_meta(diff, meta);
        }
    }

    fn clear_payload(&mut self) {
        self.has_copy_text = false;
        self.diffs.clear();
    }

    fn reset_turn(&mut self) {
        self.clear_payload();
        self.has_streaming = false;
        self.emitted = false;
        self.last_ts = 0;
    }

    #[allow(clippy::too_many_arguments)]
    fn flush_implicit_turn(
        &mut self,
        next_cached: &mut Vec<CachedRow>,
        prev_by_key: &PrevRowsByKey,
        turn: u32,
        fork_boundary_turn: Option<u32>,
        fork_item_was_last_in_turn: bool,
        fork_boundary_pos: &mut Option<usize>,
    ) {
        let ended_at_ms = self.last_ts;
        self.flush(next_cached, prev_by_key, turn, ended_at_ms, None, None);

        if fork_boundary_turn == Some(turn) && fork_item_was_last_in_turn {
            *fork_boundary_pos = Some(next_cached.len());
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn flush(
        &mut self,
        next_cached: &mut Vec<CachedRow>,
        prev_by_key: &PrevRowsByKey,
        turn: u32,
        ended_at_ms: u64,
        duration_ms: Option<u64>,
        outcome: Option<TurnOutcome>,
    ) {
        if !self.has_copy_text && self.diffs.is_empty() {
            return;
        }

        let key = SharedString::from(format!("turn-footer-{turn}"));

        let fp = fingerprint_of(|hasher| {
            turn.hash(hasher);
            self.has_copy_text.hash(hasher);
            ended_at_ms.hash(hasher);
            duration_ms.hash(hasher);
            outcome.hash(hasher);

            if self.use_versions {
                1u8.hash(hasher);
                self.diffs.len().hash(hasher);
                for (_, version) in self.diffs.entries() {
                    version.hash(hasher);
                }
            } else {
                0u8.hash(hasher);
                self.diffs.len().hash(hasher);
                for (diff, _) in self.diffs.entries() {
                    hash_tool_diff_identity(diff, hasher);
                }
            }
        });

        let row_has_copy_text = self.has_copy_text;

        let cached = reuse_or_build(key, fp, prev_by_key, |key| {
            let mut total_added = 0usize;
            let mut total_deleted = 0usize;
            let mut files = Vec::with_capacity(self.diffs.len());

            for (diff, _) in self.diffs.entries() {
                let summary = compute_tool_diff_summary(diff);
                total_added += summary.added;
                total_deleted += summary.deleted;
                files.push(summary);
            }

            PreparedRow::TurnFooter(TurnFooterRow {
                key: key.clone(),
                turn,
                has_copy_text: row_has_copy_text,
                diff_files: files,
                total_added,
                total_deleted,
                ended_at_ms,
                duration_ms,
                outcome,
            })
        });

        self.clear_payload();
        next_cached.push(cached);
    }
}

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
        parsed_assistant_state: None,
    }
}

pub(super) fn hash_tool_diff_identity(diff: &ToolDiff, hasher: &mut DefaultHasher) {
    diff.path.hash(hasher);
    diff.change_type.hash(hasher);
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
    ready_background_parses: FxHashMap<TranscriptItemId, AssistantParsedResult>,
    async_reply_cache: FxHashMap<TranscriptItemId, CachedAsyncUserReply>,
    answered_async_index: AnsweredAsyncQuestionIndex,
    answered_async_index_dirty: bool,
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

    fn sync_async_user_reply(
        &mut self,
        item_idx: usize,
        user: &UserMessageItem,
        item_version: Option<u64>,
        preparsed: Option<&mut PreparsedTranscriptMarkdown>,
    ) -> bool {
        if !has_async_question_reply_payload(user) {
            // A replacement may keep the transcript ID but cease to be a reply.
            if self.async_reply_cache.remove(&user.id).is_some() {
                self.answered_async_index_dirty = true;
            }
            return false;
        }

        let structured_fp = structured_async_replies_fp(user.async_question_replies.as_deref());

        let needs_parse = match self.async_reply_cache.get(&user.id) {
            Some(existing) => {
                if let (Some(prev_ver), Some(cur_ver)) = (existing.version, item_version) {
                    prev_ver != cur_ver
                } else {
                    existing.structured_fp != structured_fp
                        || existing.text_len != user.text.len()
                        || existing.text_digest != Some(ContentDigest::of_str(&user.text))
                }
            }
            None => true,
        };

        if needs_parse {
            let (replies, answered_keys) = if let Some(pre) = preparsed
                .and_then(|cache| cache.take_async_user_reply(item_idx, user, structured_fp))
            {
                (pre.replies, pre.answered_keys)
            } else {
                decode_async_reply_payload(user)
            };

            let text_digest = item_version
                .is_none()
                .then(|| ContentDigest::of_str(&user.text));

            let entry = CachedAsyncUserReply {
                version: item_version,
                text_len: user.text.len(),
                text_digest,
                structured_fp,
                replies,
                answered_keys,
            };
            self.async_reply_cache.insert(user.id.clone(), entry);
            self.answered_async_index_dirty = true;
        }

        true
    }

    fn ensure_answered_async_index(&mut self) {
        if !self.answered_async_index_dirty {
            return;
        }

        self.answered_async_index.clear();

        for entry in self.async_reply_cache.values() {
            for key in entry.answered_keys.iter() {
                self.answered_async_index.insert(key);
            }
        }

        self.answered_async_index_dirty = false;
    }

    pub fn reconcile(
        &mut self,
        items: &[TranscriptItem],
        plan: &[PlanStep],
        turn_active: bool,
    ) -> GrouperUpdate {
        self.reconcile_with_context(items, &[], None, plan, turn_active, None)
    }

    /// Returns the cached immutable streaming prefix for `item_id`, if present.
    pub(crate) fn stream_prefix_for(
        &self,
        item_id: &TranscriptItemId,
    ) -> Option<&AssistantStreamPrefix> {
        self.stream_cache
            .as_ref()
            .filter(|cache| &cache.item_id == item_id)
            .map(|cache| &cache.prefix)
    }

    /// Invalidates cached streaming prefix and any staged background parse for `item_id`.
    pub(crate) fn invalidate_assistant_parse_cache(&mut self, item_id: &TranscriptItemId) {
        if self
            .stream_cache
            .as_ref()
            .is_some_and(|cache| &cache.item_id == item_id)
        {
            self.stream_cache = None;
        }

        self.ready_background_parses.remove(item_id);
    }

    /// Clears staged background parses and cached stream prefix across chat/snapshot replacement.
    pub(crate) fn clear_background_parse_state(&mut self) {
        self.stream_cache = None;
        self.ready_background_parses.clear();
    }

    /// Returns whether the tail row already represents this active streaming `AssistantMessage`
    /// and can be patched directly once its background markdown parse completes.
    pub(crate) fn can_fast_update_streaming_assistant(
        &self,
        msg: &AssistantMessageItem,
        item_version: Option<u64>,
    ) -> bool {
        if !msg.streaming {
            return false;
        }
        let Some(target_idx) = self.tail_non_ephemeral_row_index() else {
            return false;
        };

        let matches_tail = matches!(
            self.cached[target_idx].row.as_ref(),
            PreparedRow::AssistantMarkdown(prev) if prev.item_id == msg.id && prev.streaming
        );

        if !matches_tail {
            return false;
        }

        let fp = fingerprint_assistant_message(msg, item_version);
        self.cached[target_idx].fingerprint != fp
    }

    /// Returns whether the currently mounted `AssistantRow` for `item_id` was already parsed at
    /// `(item_version, streaming)`.
    pub(crate) fn assistant_row_has_parsed_state(
        &self,
        item_id: &TranscriptItemId,
        item_version: u64,
        streaming: bool,
    ) -> bool {
        self.cached.iter().rev().any(|entry| {
            matches!(
                entry.row.as_ref(),
                PreparedRow::AssistantMarkdown(row) if &row.item_id == item_id
            ) && entry.parsed_assistant_state == Some((item_version, streaming))
        })
    }

    /// Commits an off-thread `AssistantParsedResult` directly into the matching `AssistantRow`
    /// without parsing Markdown or cloning full text on the UI thread.
    ///
    /// Returns `None` if no row exists yet for `msg.id` (after staging the result in
    /// `ready_background_parses` so a follow-up reconcile consumes it in O(1)).
    pub(crate) fn apply_background_assistant_parse(
        &mut self,
        msg: &AssistantMessageItem,
        parsed: AssistantParsedResult,
    ) -> Option<GrouperUpdate> {
        self.update_stream_cache(
            &parsed.item_id,
            parsed.streaming,
            parsed.next_prefix.clone(),
        );

        let target_idx = self.cached.iter().rposition(|entry| {
            matches!(
                entry.row.as_ref(),
                PreparedRow::AssistantMarkdown(row) if row.item_id == msg.id
            )
        });

        let Some(target_idx) = target_idx else {
            self.ready_background_parses
                .insert(parsed.item_id.clone(), parsed);
            return None;
        };
        let PreparedRow::AssistantMarkdown(prev) = self.cached[target_idx].row.as_ref() else {
            return None;
        };

        let key = self.cached[target_idx].key.clone();
        let async_questions = prev.async_questions.clone();

        let fp = fingerprint_assistant_message_with_questions(
            msg,
            async_questions.as_ref(),
            Some(parsed.item_version),
        );

        let row = Rc::new(PreparedRow::AssistantMarkdown(AssistantRow {
            key: key.clone(),
            item_id: msg.id.clone(),
            turn: msg.turn,
            preview_text: parsed.preview_text,
            text_omitted_bytes: msg
                .text_omitted
                .then(|| msg.text_bytes.unwrap_or(msg.text.len() as u64)),
            blocks: parsed.blocks,
            stable_block_count: parsed.stable_block_count,
            images: msg.images.clone().unwrap_or_default(),
            async_questions,
            streaming: parsed.streaming,
            created_at_ms: msg.created_at_ms,
        }));

        self.cached[target_idx] = CachedRow {
            key,
            fingerprint: fp,
            row: Rc::clone(&row),
            parsed_assistant_state: Some((parsed.item_version, parsed.streaming)),
        };

        self.rows[target_idx] = row;

        Some(GrouperUpdate::Remeasure(target_idx..target_idx + 1))
    }

    fn tail_non_ephemeral_row_index(&self) -> Option<usize> {
        let mut tail_idx = self.cached.len();

        while tail_idx > 0 {
            match self.cached[tail_idx - 1].row.as_ref() {
                PreparedRow::PendingStatus(_) | PreparedRow::PlanCard(_) => {
                    tail_idx -= 1;
                }
                _ => break,
            }
        }

        tail_idx.checked_sub(1)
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

        let target_idx = self.tail_non_ephemeral_row_index()?;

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
            parsed_assistant_state: None,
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
        preparsed: Option<&mut PreparsedTranscriptMarkdown>,
        pending_users: &[UserMessageItem],
        pending_status: Option<&PendingStatusInput>,
        plan: &[PlanStep],
        turn_active: bool,
        fork_info: Option<&ForkBannerInfo>,
    ) -> GrouperUpdate {
        self.reconcile_with_versions_and_preparsed_mode(
            items,
            item_versions,
            preparsed,
            pending_users,
            pending_status,
            plan,
            None,
            turn_active,
            fork_info,
            AssistantParseMode::SyncFallback,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reconcile_with_versions_and_preparsed_mode(
        &mut self,
        items: &[TranscriptItem],
        item_versions: Option<&[u64]>,
        mut preparsed: Option<&mut PreparsedTranscriptMarkdown>,
        pending_users: &[UserMessageItem],
        pending_status: Option<&PendingStatusInput>,
        plan: &[PlanStep],
        turn_focus: Option<&str>,
        turn_active: bool,
        fork_info: Option<&ForkBannerInfo>,
        parse_mode: AssistantParseMode,
        needed_parses: Option<&mut Vec<TranscriptItemId>>,
    ) -> GrouperUpdate {
        let versions = item_versions.filter(|vers| vers.len() == items.len());
        let mut prev_by_key: PrevRowsByKey =
            FxHashMap::with_capacity_and_hasher(self.cached.len(), Default::default());
        let mut prev_assistant_states: PrevAssistantStatesByKey = FxHashMap::default();

        for entry in &self.cached {
            prev_by_key.insert(
                entry.key.clone(),
                (entry.fingerprint, Rc::clone(&entry.row)),
            );

            if let Some(state) = entry.parsed_assistant_state {
                prev_assistant_states.insert(entry.key.clone(), state);
            }
        }

        let mut deferred_parse_ids: Vec<TranscriptItemId> = Vec::new();

        let mut turn_outcomes: FxHashMap<u32, TurnOutcome> = FxHashMap::default();
        let mut turn_plans: BTreeMap<u32, Cow<'_, [PlanStep]>> = BTreeMap::new();
        let mut turns_with_subagents: FxHashSet<u32> = FxHashSet::default();
        let mut last_work_idx_by_turn: FxHashMap<u32, usize> = FxHashMap::default();
        let mut last_content_idx_by_turn: FxHashMap<u32, usize> = FxHashMap::default();

        let mut seen_async_reply_ids: FxHashSet<&TranscriptItemId> = FxHashSet::default();

        for item in items {
            if let TranscriptItem::Subagent(sub) = item {
                turns_with_subagents.insert(sub.summary.turn);
            }
        }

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
                    if !is_invisible_work_item(item, turns_with_subagents.contains(&turn)) {
                        last_work_idx_by_turn.insert(turn, idx);
                        last_content_idx_by_turn.insert(turn, idx);
                    }
                }
                TranscriptItem::UserMessage(user) => {
                    let item_version = versions.map(|v| v[idx]);
                    if self.sync_async_user_reply(idx, user, item_version, preparsed.as_deref_mut())
                    {
                        seen_async_reply_ids.insert(&user.id);
                    }
                    last_content_idx_by_turn.insert(turn, idx);
                }
                _ => {
                    last_content_idx_by_turn.insert(turn, idx);
                }
            }
        }

        if self.async_reply_cache.len() > seen_async_reply_ids.len() {
            if seen_async_reply_ids.is_empty() {
                self.async_reply_cache.clear();
            } else {
                self.async_reply_cache
                    .retain(|id, _| seen_async_reply_ids.contains(id));
            }

            self.answered_async_index_dirty = true;
        }

        self.ensure_answered_async_index();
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
        let mut footer = TurnFooterAccumulator::new(versions.is_some());
        let mut active_stream_item_id: Option<TranscriptItemId> = None;

        while index < items.len() {
            let item = &items[index];
            let item_turn = item.turn();

            if let Some(prev_turn) = current_turn
                && prev_turn != item_turn
            {
                if !footer.emitted && !footer.has_streaming {
                    footer.flush_implicit_turn(
                        &mut next_cached,
                        &prev_by_key,
                        prev_turn,
                        fork_boundary_turn,
                        fork_item_was_last_in_turn,
                        &mut fork_boundary_pos,
                    );
                }

                footer.reset_turn();
            }

            current_turn = Some(item_turn);
            footer.last_ts = footer.last_ts.max(item.created_at_ms());
            let item_start = index;
            let is_turn_status = matches!(item, TranscriptItem::TurnStatus(_));

            match item {
                TranscriptItem::UserMessage(user) => {
                    let has_structured = user
                        .async_question_replies
                        .as_deref()
                        .is_some_and(|list| !list.is_empty());

                    let async_replies = if !self.async_reply_cache.is_empty()
                        && (has_structured
                            || (user.attachments.is_empty()
                                && user.references.as_ref().is_none_or(Vec::is_empty)))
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
                        footer.has_streaming = true;
                        active_stream_item_id = Some(msg.id.clone());
                    }
                    if !msg.text.is_empty() {
                        footer.has_copy_text = true;
                    }

                    if !is_empty_settled_assistant_message(msg) {
                        let async_q_row = msg.async_questions.as_ref().map(|aq| {
                            let answered = self
                                .answered_async_index
                                .is_message_answered(&aq.message_id, aq.questions.len());

                            AssistantAsyncQuestionsRow {
                                message_id: SharedString::from(aq.message_id.clone()),
                                question_count: aq.questions.len(),
                                answered,
                            }
                        });

                        let cached = self.build_or_reuse_assistant_row(
                            index,
                            msg,
                            async_q_row,
                            item_version,
                            preparsed.as_deref_mut(),
                            &prev_by_key,
                            &prev_assistant_states,
                            parse_mode,
                            &mut deferred_parse_ids,
                        );
                        next_cached.push(cached);
                    }

                    index += 1;
                }
                TranscriptItem::Thought(_) | TranscriptItem::ToolCall(_) => {
                    let start = index;

                    index = scan_run(items, start, |item| {
                        item.turn() == item_turn
                            && matches!(
                                item,
                                TranscriptItem::Thought(_) | TranscriptItem::ToolCall(_)
                            )
                    });

                    let slice = &items[start..index];
                    let turn_has_subagent = turns_with_subagents.contains(&item_turn);
                    let next_item_ts = items
                        .get(index)
                        .filter(|next| next.turn() == item_turn)
                        .map(TranscriptItem::created_at_ms);

                    let is_last_work_in_turn = last_work_idx_by_turn
                        .get(&item_turn)
                        .is_none_or(|&last| last < index);
                    let is_latest_turn = latest_turn == Some(item_turn);
                    let turn_is_live_latest = is_latest_turn && show_live_plan_card;
                    let has_visible_work_item = slice
                        .iter()
                        .any(|entry| !is_invisible_work_item(entry, turn_has_subagent));

                    let attached_turn_plan =
                        if has_visible_work_item && is_last_work_in_turn && !turn_is_live_latest {
                            turn_plans.get(&item_turn).map(Cow::as_ref)
                        } else {
                            None
                        };

                    let (show_plan_done, show_plan_total, work_plan_steps) = if let Some(steps) =
                        attached_turn_plan
                    {
                        turn_plan_attached.insert(item_turn);
                        (count_completed_plan_steps(steps), steps.len(), steps)
                    } else if has_visible_work_item && is_last_work_in_turn && turn_is_live_latest {
                        (count_completed_plan_steps(plan), plan.len(), &[][..])
                    } else {
                        (0, 0, &[][..])
                    };

                    let mut has_streaming_item = false;

                    for (offset, entry) in slice.iter().enumerate() {
                        match entry {
                            TranscriptItem::Thought(thought) if thought.streaming => {
                                has_streaming_item = true;
                                footer.has_streaming = true;
                            }
                            TranscriptItem::ToolCall(tool) => {
                                if !is_suppressed_legacy_subagent_tool(tool, turn_has_subagent)
                                    && tool.status.is_active()
                                {
                                    has_streaming_item = true;
                                    footer.has_streaming = true;
                                }

                                if let Some(diffs) = &tool.diffs {
                                    let entry_version =
                                        versions.map(|v| v[start + offset]).unwrap_or(0);
                                    footer.record_diffs(diffs, entry_version);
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
                    let work_turn_focus = is_active_tail.then_some(turn_focus).flatten();

                    let has_live_focus = group_outcome.is_none()
                        && is_active_tail
                        && (work_turn_focus.is_some()
                            || work_active_plan_step.is_some()
                            || slice.iter().any(|entry| {
                                matches!(
                                    entry,
                                    TranscriptItem::ToolCall(tool)
                                        if is_internal_progress_tool(tool)
                                            && extract_focus_label(tool).is_some()
                                )
                            }));

                    if has_visible_work_item
                        || has_streaming_item
                        || !work_plan_steps.is_empty()
                        || has_live_focus
                    {
                        let cached = build_or_reuse_work_group(
                            slice,
                            versions.map(|v| &v[start..index]),
                            item_turn,
                            turn_has_subagent,
                            next_item_ts,
                            is_active_tail,
                            group_waiting_approval,
                            group_outcome,
                            show_plan_done,
                            show_plan_total,
                            work_plan_steps,
                            work_active_plan_step,
                            work_turn_focus,
                            &prev_by_key,
                        );
                        next_cached.push(cached);
                    }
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
                    let mut scan = start;
                    let mut last_subagent_end = start;

                    while scan < items.len() {
                        match &items[scan] {
                            TranscriptItem::Subagent(sub)
                                if sub.summary.turn == turn
                                    && sub.summary.parent_subagent_id == parent_id =>
                            {
                                scan += 1;
                                last_subagent_end = scan;
                            }
                            other if is_subagent_bridge_item(other, turn, true) => {
                                scan += 1;
                            }
                            _ => break,
                        }
                    }

                    index = last_subagent_end;

                    for bridged in &items[start..index] {
                        footer.last_ts = footer.last_ts.max(bridged.created_at_ms());
                    }

                    next_cached.push(build_or_reuse_subagent_group(
                        &items[start..index],
                        start,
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

                    index = scan_run(items, start, |item| {
                        matches!(
                            item,
                            TranscriptItem::BackgroundTask(task) if task.group_id == group_id
                        )
                    });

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

                    footer.flush(
                        &mut next_cached,
                        &prev_by_key,
                        status.turn,
                        status.ended_at_ms,
                        Some(status.duration_ms),
                        Some(status.status),
                    );

                    footer.emitted = true;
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

            let matched_fork = match target_fork_item {
                Some(target_id) => processed.iter().any(|entry| entry.id() == target_id),
                None => target_fork_turn == Some(item_turn),
            };

            if matched_fork {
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
            && !footer.emitted
            && !footer.has_streaming
            && !turn_active
        {
            footer.flush_implicit_turn(
                &mut next_cached,
                &prev_by_key,
                last_turn,
                fork_boundary_turn,
                fork_item_was_last_in_turn,
                &mut fork_boundary_pos,
            );
        }

        if let Some(insert_pos) = fork_boundary_pos {
            next_cached.insert(insert_pos, build_or_reuse_fork_boundary(&prev_by_key));
        }

        if active_stream_item_id.is_none()
            && self
                .stream_cache
                .as_ref()
                .is_none_or(|cache| !deferred_parse_ids.iter().any(|id| id == &cache.item_id))
        {
            self.stream_cache = None;
        }

        if let Some(out) = needed_parses {
            out.extend(deferred_parse_ids);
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

        // Settled turns that recorded a plan without any WorkGroup still show a standalone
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

            let fp = fingerprint_of(|hasher| {
                status.label.hash(hasher);
                status.started_at_ms.hash(hasher);
                status.stopping.hash(hasher);
                status.waiting_approval.hash(hasher);
                status.waiting_input.hash(hasher);
            });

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

    #[allow(clippy::too_many_arguments)]
    fn build_or_reuse_assistant_row(
        &mut self,
        item_idx: usize,
        msg: &AssistantMessageItem,
        async_questions: Option<AssistantAsyncQuestionsRow>,
        item_version: Option<u64>,
        preparsed: Option<&mut PreparsedTranscriptMarkdown>,
        prev_by_key: &PrevRowsByKey,
        prev_assistant_states: &PrevAssistantStatesByKey,
        parse_mode: AssistantParseMode,
        deferred_parse_ids: &mut Vec<TranscriptItemId>,
    ) -> CachedRow {
        let key = SharedString::from(format!("assistant-{}", msg.id.as_str()));

        let fp = fingerprint_assistant_message_with_questions(
            msg,
            async_questions.as_ref(),
            item_version,
        );

        let prev_parsed_state = prev_assistant_states.get(&key).copied();

        if let Some((prev_fp, prev_row)) = prev_by_key.get(&key)
            && *prev_fp == fp
        {
            return CachedRow {
                key,
                fingerprint: fp,
                row: Rc::clone(prev_row),
                parsed_assistant_state: prev_parsed_state,
            };
        }

        let target_parsed_state = item_version.map(|ver| (ver, msg.streaming));

        let make_row =
            |fingerprint: u64,
             blocks: Vec<Arc<MarkdownBlock>>,
             stable_block_count: usize,
             preview_text: Option<SharedString>,
             parsed_assistant_state: Option<(u64, bool)>| CachedRow {
                key: key.clone(),
                fingerprint,
                row: Rc::new(PreparedRow::AssistantMarkdown(AssistantRow {
                    key: key.clone(),
                    item_id: msg.id.clone(),
                    turn: msg.turn,
                    preview_text,
                    text_omitted_bytes: msg
                        .text_omitted
                        .then(|| msg.text_bytes.unwrap_or(msg.text.len() as u64)),
                    blocks,
                    stable_block_count,
                    images: msg.images.clone().unwrap_or_default(),
                    async_questions,
                    streaming: msg.streaming,
                    created_at_ms: msg.created_at_ms,
                })),
                parsed_assistant_state,
            };

        // Metadata-only updates keep existing blocks when item version and streaming state match.
        if let Some(target_state) = target_parsed_state
            && prev_parsed_state == Some(target_state)
            && let Some((_, prev_row)) = prev_by_key.get(&key)
            && let PreparedRow::AssistantMarkdown(prev) = prev_row.as_ref()
        {
            return make_row(
                fp,
                prev.blocks.clone(),
                prev.stable_block_count,
                prev.preview_text.clone(),
                Some(target_state),
            );
        }
        if let Some(ready) = self.take_ready_background_parse(&msg.id, item_version, msg.streaming)
        {
            self.update_stream_cache(&msg.id, ready.streaming, ready.next_prefix);

            return make_row(
                fp,
                ready.blocks,
                ready.stable_block_count,
                ready.preview_text,
                Some((ready.item_version, ready.streaming)),
            );
        }
        if let Some(pre) = preparsed
            .and_then(|cache| cache.take_assistant(item_idx, &msg.id, &msg.text, msg.streaming))
        {
            self.update_stream_cache(&msg.id, msg.streaming, pre.stream_prefix);

            return make_row(
                fp,
                pre.blocks,
                pre.stable_block_count,
                pre.preview_text,
                target_parsed_state,
            );
        }
        if msg.text.is_empty() {
            if !msg.streaming {
                self.update_stream_cache(&msg.id, false, None);
            }
            return make_row(fp, Vec::new(), 0, None, target_parsed_state);
        }

        let should_defer = match parse_mode {
            AssistantParseMode::DeferAll => true,
            AssistantParseMode::DeferStreaming => msg.streaming,
            AssistantParseMode::SyncFallback => false,
        };

        if should_defer {
            deferred_parse_ids.push(msg.id.clone());

            let (blocks, stable_block_count, preview_text) = prev_by_key
                .get(&key)
                .and_then(|(_, prev_row)| match prev_row.as_ref() {
                    PreparedRow::AssistantMarkdown(prev) => Some((
                        prev.blocks.clone(),
                        prev.stable_block_count,
                        prev.preview_text.clone(),
                    )),
                    _ => None,
                })
                .unwrap_or_else(|| (Vec::new(), 0, None));

            return make_row(
                fp ^ PENDING_ASSISTANT_FP_SALT,
                blocks,
                stable_block_count,
                preview_text,
                prev_parsed_state,
            );
        }

        let existing_prefix = self.stream_prefix_for(&msg.id);
        let parsed =
            AssistantParseJob::prepare(msg, item_version.unwrap_or(0), existing_prefix).run();
        self.update_stream_cache(&msg.id, msg.streaming, parsed.next_prefix);

        make_row(
            fp,
            parsed.blocks,
            parsed.stable_block_count,
            parsed.preview_text,
            target_parsed_state,
        )
    }

    fn update_stream_cache(
        &mut self,
        item_id: &TranscriptItemId,
        streaming: bool,
        next_prefix: Option<AssistantStreamPrefix>,
    ) {
        if streaming {
            if let Some(prefix) = next_prefix {
                self.stream_cache = Some(AssistantStreamCache {
                    item_id: item_id.clone(),
                    prefix,
                });
            }
        } else if self
            .stream_cache
            .as_ref()
            .is_some_and(|cache| &cache.item_id == item_id)
        {
            self.stream_cache = None;
        }
    }

    fn take_ready_background_parse(
        &mut self,
        item_id: &TranscriptItemId,
        item_version: Option<u64>,
        streaming: bool,
    ) -> Option<AssistantParsedResult> {
        take_matching(&mut self.ready_background_parses, item_id, |res| {
            res.streaming == streaming && item_version.is_none_or(|ver| res.item_version == ver)
        })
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
    fingerprint_of(|hasher| {
        if let Some(aq) = async_questions {
            1u8.hash(hasher);
            aq.message_id.hash(hasher);
            aq.question_count.hash(hasher);
            aq.answered.hash(hasher);
        } else {
            0u8.hash(hasher);
        }

        hash_versioned_item(hasher, &msg.id, version, |hasher| {
            msg.text.hash(hasher);
            msg.text_omitted.hash(hasher);
            msg.streaming.hash(hasher);

            if let Some(images) = &msg.images {
                images.len().hash(hasher);
                for blob in images {
                    blob.blob_id.hash(hasher);
                }
            }
        });
    })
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
