//! In-conversation match indexing and UTF-8-safe substring range finding for `ChatView`.

use std::ops::Range;
use std::ptr;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use gpui::SharedString;
use nmd_base::text::{find_case_insensitive_ranges, find_exact_ranges};
use nmd_protocol::chat::NoticeType;
use rustc_hash::FxHashMap;

use crate::grouper::{PreparedRow, WorkGroupRow, WorkStep};
use crate::markdown::{
    INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS, MarkdownTreeNode,
    build_collapsed_code_preview, build_streaming_code_tail_preview, code_block_key,
    table_block_key, walk_markdown_block_tree,
};
use crate::user_bubble::user_bubble_expand_key;

/// Stable structural identifier for a searchable text segment within a single `PreparedRow`.
///
/// Derived purely from tree indices (block/list/quote/table/footnote/group/step) so collapsing,
/// hiding, or switching a sibling block to a rasterized/preview mode never shifts the identity
/// of any other segment in the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FindSegmentKey(u64);

impl FindSegmentKey {
    const ROOT_SEED: u64 = 0x517cc1b727220a95;

    pub const fn user_text() -> Self {
        Self::derive(Self::ROOT_SEED, 1, 0)
    }

    pub const fn notice_message() -> Self {
        Self::derive(Self::ROOT_SEED, 2, 0)
    }

    pub const fn qa_question(entry_idx: usize) -> Self {
        Self::derive(Self::ROOT_SEED, 3, entry_idx)
    }

    pub const fn qa_answer(entry_idx: usize) -> Self {
        Self::derive(Self::ROOT_SEED, 4, entry_idx)
    }

    pub const fn work_thought(semantic_group_idx: usize, step_idx: usize) -> Self {
        let group = Self::derive(Self::ROOT_SEED, 5, semantic_group_idx);
        Self::derive(group.0, 6, step_idx)
    }

    pub const fn markdown_root(block_idx: usize) -> Self {
        Self::derive(Self::ROOT_SEED, 10, block_idx)
    }

    pub const fn list_item_spans(self, item_idx: usize) -> Self {
        Self::derive(self.0, 11, item_idx)
    }

    pub const fn list_item_child(self, item_idx: usize, child_idx: usize) -> Self {
        let item = Self::derive(self.0, 12, item_idx);
        Self::derive(item.0, 13, child_idx)
    }

    pub const fn blockquote_child(self, child_idx: usize) -> Self {
        Self::derive(self.0, 14, child_idx)
    }

    pub const fn table_header(self, col_idx: usize) -> Self {
        Self::derive(self.0, 15, col_idx)
    }

    pub const fn table_cell(self, row_idx: usize, col_idx: usize) -> Self {
        let row = Self::derive(self.0, 16, row_idx);
        Self::derive(row.0, 17, col_idx)
    }

    pub const fn footnote_child(self, item_idx: usize, child_idx: usize) -> Self {
        let item = Self::derive(self.0, 18, item_idx);
        Self::derive(item.0, 19, child_idx)
    }

    const fn derive(parent: u64, tag: u8, index: usize) -> Self {
        let mut x = parent.wrapping_mul(0x9e3779b97f4a7c15) ^ ((tag as u64) << 56) ^ (index as u64);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        Self(x ^ (x >> 31))
    }
}

/// Shared row-level text-segment event yielded in render order across find indexing and selection.
pub(crate) enum PreparedRowSegment<'a> {
    UserMessage {
        row_key: &'a SharedString,
        text: &'a SharedString,
    },
    Markdown {
        row_key: &'a SharedString,
        node: MarkdownTreeNode<'a>,
    },
    Notice {
        message: &'a SharedString,
    },
    QaQuestion {
        entry_idx: usize,
        text: &'a str,
    },
    QaAnswer {
        entry_idx: usize,
        text: &'a str,
    },
    WorkGroup(&'a WorkGroupRow),
}

/// Walks all text-bearing segments of a `PreparedRow` in exact render order.
pub(crate) fn visit_prepared_row_segments<'a>(
    row: &'a PreparedRow,
    mut visit: impl FnMut(PreparedRowSegment<'a>),
) {
    match row {
        PreparedRow::UserMessage(user) => {
            if !user.text.is_empty() {
                visit(PreparedRowSegment::UserMessage {
                    row_key: &user.key,
                    text: &user.text,
                });
            }
        }
        PreparedRow::AssistantMarkdown(assistant) => {
            for (block_idx, block) in assistant.blocks.iter().enumerate() {
                walk_markdown_block_tree(
                    block,
                    block_idx,
                    FindSegmentKey::markdown_root(block_idx),
                    &mut |node| {
                        visit(PreparedRowSegment::Markdown {
                            row_key: &assistant.key,
                            node,
                        });
                    },
                );
            }
        }
        PreparedRow::Notice(notice) => {
            if notice.notice_type != NoticeType::ContextCompacted && !notice.message.is_empty() {
                visit(PreparedRowSegment::Notice {
                    message: &notice.message,
                });
            }
        }
        PreparedRow::QuestionAnswer(qa) => {
            for (entry_idx, entry) in qa.entries.iter().enumerate() {
                if !entry.question.is_empty() {
                    visit(PreparedRowSegment::QaQuestion {
                        entry_idx,
                        text: &entry.question,
                    });
                }

                if !entry.answer.is_empty() {
                    visit(PreparedRowSegment::QaAnswer {
                        entry_idx,
                        text: &entry.answer,
                    });
                }
            }
        }
        PreparedRow::WorkGroup(work) => visit(PreparedRowSegment::WorkGroup(work)),
        _ => {}
    }
}

/// Single in-conversation search hit anchored to a `PreparedRow` and its stable structural segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatFindMatch {
    pub row_index: usize,
    pub row_key: SharedString,
    pub segment_key: FindSegmentKey,
    pub match_in_segment: usize,
    pub expand_code_block: Option<SharedString>,
    pub expand_work_group: Option<SharedString>,
    pub expand_semantic_group: Option<SharedString>,
}

/// Pre-folded search needle avoiding repeated `to_lowercase()` allocations across rows/segments.
#[derive(Clone, Copy, Debug)]
pub struct FindNeedle<'a> {
    pub raw: &'a str,
    pub lowered: Option<&'a str>,
    pub case_sensitive: bool,
}

impl<'a> FindNeedle<'a> {
    pub fn new(raw: &'a str, lowered: Option<&'a str>, case_sensitive: bool) -> Self {
        Self {
            raw,
            lowered,
            case_sensitive,
        }
    }
}

/// Finds all non-overlapping occurrences of `needle` inside `text`, returning valid UTF-8 byte
/// ranges in `text`. Handles Unicode case folding safely even when byte lengths change.
pub fn find_substring_ranges(text: &str, needle: &str, case_sensitive: bool) -> Vec<Range<usize>> {
    find_substring_ranges_with_needle(text, FindNeedle::new(needle, None, case_sensitive))
}

/// Variant of `find_substring_ranges` reusing a caller-supplied pre-lowercased needle.
pub fn find_substring_ranges_with_needle(text: &str, needle: FindNeedle<'_>) -> Vec<Range<usize>> {
    if text.is_empty() || needle.raw.is_empty() {
        return Vec::new();
    }
    if needle.case_sensitive {
        return find_exact_ranges(text, needle.raw);
    }

    let owned_lower;

    let needle_lower = match needle.lowered {
        Some(pre) => pre,
        None => {
            owned_lower = needle.raw.to_lowercase();
            owned_lower.as_str()
        }
    };

    if needle_lower.is_empty() {
        return Vec::new();
    }

    find_case_insensitive_ranges(text, &[needle_lower])
}

/// Precomputed highlight byte ranges for a truncated code preview (collapsed closed-block head
/// preview or streaming tail preview).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewFindHighlights {
    pub ranges: Box<[Range<usize>]>,
    /// Index in `SegmentFindHighlights::full_ranges` corresponding to `ranges[0]`.
    pub base_match_index: usize,
}

/// Precomputed highlight byte ranges for a single searchable segment in a transcript row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentFindHighlights {
    pub full_ranges: Box<[Range<usize>]>,
    pub preview: Option<PreviewFindHighlights>,
}

/// Precomputed per-segment highlight byte ranges for a single transcript row.
///
/// Keyed by [`FindSegmentKey`] so `SelectionRenderContext` performs O(1) lookups during
/// `render()` without per-frame substring scans or ordinal drift across collapsed/non-text blocks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowFindHighlights {
    entries: FxHashMap<FindSegmentKey, SegmentFindHighlights>,
}

impl RowFindHighlights {
    pub fn get(&self, key: FindSegmentKey) -> Option<&SegmentFindHighlights> {
        self.entries.get(&key)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Output of an off-thread transcript find index pass.
#[derive(Clone, Debug, Default)]
pub struct ChatFindIndexResult {
    pub matches: Vec<ChatFindMatch>,
    pub row_highlights: FxHashMap<SharedString, Arc<RowFindHighlights>>,
}

/// Static expansion target for a cached find segment evaluated on the background thread.
#[derive(Clone, Debug)]
enum FindSegmentExpandType {
    None,
    CodeOrTable(SharedString),
    CollapsedCode {
        key: SharedString,
        preview: Option<SharedString>,
        line_count: usize,
    },
    StreamingCodePreview {
        preview: Option<SharedString>,
        line_count: usize,
    },
    WorkGroup {
        work_key: SharedString,
        semantic_group_id: SharedString,
    },
}

/// Immutable `Send` segment template extracted once per `PreparedRow` identity.
#[derive(Clone, Debug)]
pub(crate) struct FindSegmentTemplate {
    key: FindSegmentKey,
    text: SharedString,
    expand: FindSegmentExpandType,
}

/// Lightweight `Send` row snapshot sharing cached `Arc<[FindSegmentTemplate]>` handles.
pub(crate) struct FindRowInput {
    row_index: usize,
    row_key: SharedString,
    segments: Arc<[FindSegmentTemplate]>,
}

/// Complete `Send` input bundle passed to `compute_find_index` after debounce/throttle settles.
pub(crate) struct FindIndexSnapshot {
    pub(crate) rows: Vec<FindRowInput>,
}

/// Weak-pointer cache reusing extracted `Send` segment templates across untouched `PreparedRow`s.
#[derive(Default)]
pub(crate) struct FindRowInputCache {
    entries: FxHashMap<SharedString, (Weak<PreparedRow>, Arc<[FindSegmentTemplate]>)>,
}

impl FindRowInputCache {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Captures a `Send` snapshot for off-thread find, reusing cached `Arc` segment slices for
    /// unchanged `PreparedRow` pointers without re-traversing Markdown trees or formatting keys.
    pub(crate) fn snapshot(&mut self, rows: &[Rc<PreparedRow>]) -> FindIndexSnapshot {
        let mut out = Vec::with_capacity(rows.len());

        for (row_index, row) in rows.iter().enumerate() {
            let key = row.key();

            let segments = if let Some((weak, cached)) = self.entries.get(key)
                && weak.strong_count() > 0
                && ptr::eq(weak.as_ptr(), Rc::as_ptr(row))
            {
                Arc::clone(cached)
            } else {
                let extracted: Arc<[FindSegmentTemplate]> =
                    extract_row_segment_templates(row.as_ref()).into();
                self.entries
                    .insert(key.clone(), (Rc::downgrade(row), Arc::clone(&extracted)));
                extracted
            };

            if !segments.is_empty() {
                out.push(FindRowInput {
                    row_index,
                    row_key: key.clone(),
                    segments,
                });
            }
        }

        if self.entries.len() > rows.len().saturating_mul(2).saturating_add(128) {
            self.entries.retain(|_, (weak, _)| weak.strong_count() > 0);
        }

        FindIndexSnapshot { rows: out }
    }
}

fn push_template(
    out: &mut Vec<FindSegmentTemplate>,
    key: FindSegmentKey,
    text: SharedString,
    expand: FindSegmentExpandType,
) {
    if !text.is_empty() {
        out.push(FindSegmentTemplate { key, text, expand });
    }
}

fn push_markdown_node_templates(
    out: &mut Vec<FindSegmentTemplate>,
    row_key: &str,
    node: MarkdownTreeNode<'_>,
) {
    match node {
        MarkdownTreeNode::HeadingOrParagraph { segment_key, spans }
        | MarkdownTreeNode::ListItemSpans { segment_key, spans } => {
            push_template(
                out,
                segment_key,
                spans.text.clone(),
                FindSegmentExpandType::None,
            );
        }
        MarkdownTreeNode::CodeBlock {
            block_idx,
            segment_key,
            code,
            collapsed_preview,
            line_count,
            is_closed,
        } => {
            let expand = if line_count <= INITIAL_VISIBLE_CODE_LINES {
                FindSegmentExpandType::None
            } else if is_closed {
                FindSegmentExpandType::CollapsedCode {
                    key: code_block_key(row_key, block_idx),
                    preview: collapsed_preview.cloned(),
                    line_count,
                }
            } else {
                FindSegmentExpandType::StreamingCodePreview {
                    preview: collapsed_preview.cloned(),
                    line_count,
                }
            };

            push_template(out, segment_key, code.clone(), expand);
        }
        MarkdownTreeNode::MathBlock { segment_key, latex } => {
            push_template(out, segment_key, latex.clone(), FindSegmentExpandType::None);
        }
        MarkdownTreeNode::Table {
            block_idx,
            segment_key,
            headers,
            rows,
        } => {
            for (col_idx, header) in headers.iter().enumerate() {
                push_template(
                    out,
                    segment_key.table_header(col_idx),
                    header.text.clone(),
                    FindSegmentExpandType::None,
                );
            }

            let overflow_key = (rows.len() > INITIAL_VISIBLE_TABLE_ROWS)
                .then(|| table_block_key(row_key, block_idx));

            for (row_idx, row_cells) in rows.iter().enumerate() {
                let expand = if row_idx >= INITIAL_VISIBLE_TABLE_ROWS
                    && let Some(key) = &overflow_key
                {
                    FindSegmentExpandType::CodeOrTable(key.clone())
                } else {
                    FindSegmentExpandType::None
                };

                for (col_idx, cell) in row_cells.iter().enumerate() {
                    push_template(
                        out,
                        segment_key.table_cell(row_idx, col_idx),
                        cell.text.clone(),
                        expand.clone(),
                    );
                }
            }
        }
        MarkdownTreeNode::Image { .. } => {}
    }
}

fn extract_row_segment_templates(row: &PreparedRow) -> Vec<FindSegmentTemplate> {
    let mut segments = Vec::new();

    visit_prepared_row_segments(row, |seg| match seg {
        PreparedRowSegment::UserMessage { row_key, text } => push_template(
            &mut segments,
            FindSegmentKey::user_text(),
            text.clone(),
            FindSegmentExpandType::CodeOrTable(user_bubble_expand_key(row_key.as_ref())),
        ),
        PreparedRowSegment::Markdown { row_key, node } => {
            push_markdown_node_templates(&mut segments, row_key.as_ref(), node);
        }
        PreparedRowSegment::Notice { message } => push_template(
            &mut segments,
            FindSegmentKey::notice_message(),
            message.clone(),
            FindSegmentExpandType::None,
        ),
        PreparedRowSegment::QaQuestion { entry_idx, text } => push_template(
            &mut segments,
            FindSegmentKey::qa_question(entry_idx),
            SharedString::from(text.to_string()),
            FindSegmentExpandType::None,
        ),
        PreparedRowSegment::QaAnswer { entry_idx, text } => push_template(
            &mut segments,
            FindSegmentKey::qa_answer(entry_idx),
            SharedString::from(text.to_string()),
            FindSegmentExpandType::None,
        ),
        PreparedRowSegment::WorkGroup(work) => {
            for (group_idx, group) in work.semantic_groups.iter().enumerate() {
                for (step_idx, step) in group.steps.iter().enumerate() {
                    if let WorkStep::Thought { text, .. } = step {
                        push_template(
                            &mut segments,
                            FindSegmentKey::work_thought(group_idx, step_idx),
                            text.clone(),
                            FindSegmentExpandType::WorkGroup {
                                work_key: work.key.clone(),
                                semantic_group_id: group.id.clone(),
                            },
                        );
                    }
                }
            }
        }
    });

    segments
}

/// Computes all `ChatFindMatch` entries and per-row highlight byte ranges off the main thread.
pub(crate) fn compute_find_index(
    snapshot: FindIndexSnapshot,
    query: &str,
    query_lower: &str,
    case_sensitive: bool,
) -> ChatFindIndexResult {
    if query.is_empty() {
        return ChatFindIndexResult::default();
    }

    let needle = FindNeedle::new(
        query,
        (!case_sensitive).then_some(query_lower),
        case_sensitive,
    );

    let mut matches = Vec::new();
    let mut row_highlights: FxHashMap<SharedString, Arc<RowFindHighlights>> = FxHashMap::default();

    for row in snapshot.rows {
        let mut entries: FxHashMap<FindSegmentKey, SegmentFindHighlights> = FxHashMap::default();

        for seg in row.segments.iter() {
            let full_ranges = find_substring_ranges_with_needle(seg.text.as_ref(), needle);

            if full_ranges.is_empty() {
                continue;
            }

            let full_hits = full_ranges.len();
            let mut preview_hl = None;
            let mut preview_hits_threshold: Option<usize> = None;
            let mut expand_code_key: Option<&SharedString> = None;
            let mut expand_work: Option<(&SharedString, &SharedString)> = None;

            match &seg.expand {
                FindSegmentExpandType::None => {}
                FindSegmentExpandType::CodeOrTable(key) => expand_code_key = Some(key),
                FindSegmentExpandType::CollapsedCode {
                    key,
                    preview,
                    line_count,
                } => {
                    let preview_text = preview
                        .clone()
                        .or_else(|| build_collapsed_code_preview(seg.text.as_ref(), *line_count))
                        .unwrap_or_else(|| seg.text.clone());
                    let preview_ranges =
                        find_substring_ranges_with_needle(preview_text.as_ref(), needle);
                    preview_hits_threshold = Some(preview_ranges.len());
                    expand_code_key = Some(key);
                    preview_hl = Some(PreviewFindHighlights {
                        ranges: preview_ranges.into_boxed_slice(),
                        base_match_index: 0,
                    });
                }
                FindSegmentExpandType::StreamingCodePreview {
                    preview,
                    line_count,
                } => {
                    let tail_text = preview.clone().or_else(|| {
                        build_streaming_code_tail_preview(seg.text.as_ref(), *line_count)
                    });

                    preview_hl = tail_text.as_ref().map(|tail| {
                        let tail_start = seg.text.len().saturating_sub(tail.len());

                        if seg.text.as_bytes().ends_with(tail.as_bytes()) {
                            let base_match_index = full_ranges
                                .iter()
                                .take_while(|r| r.start < tail_start)
                                .count();
                            let tail_ranges: Vec<Range<usize>> = full_ranges[base_match_index..]
                                .iter()
                                .map(|r| (r.start - tail_start)..(r.end - tail_start))
                                .collect();

                            PreviewFindHighlights {
                                ranges: tail_ranges.into_boxed_slice(),
                                base_match_index,
                            }
                        } else {
                            let tail_ranges =
                                find_substring_ranges_with_needle(tail.as_ref(), needle);
                            PreviewFindHighlights {
                                base_match_index: full_hits.saturating_sub(tail_ranges.len()),
                                ranges: tail_ranges.into_boxed_slice(),
                            }
                        }
                    });
                }
                FindSegmentExpandType::WorkGroup {
                    work_key,
                    semantic_group_id,
                } => expand_work = Some((work_key, semantic_group_id)),
            }

            entries.insert(
                seg.key,
                SegmentFindHighlights {
                    full_ranges: full_ranges.into_boxed_slice(),
                    preview: preview_hl,
                },
            );

            for match_in_segment in 0..full_hits {
                let expand_code_block = expand_code_key
                    .filter(|_| preview_hits_threshold.is_none_or(|n| match_in_segment >= n))
                    .cloned();

                matches.push(ChatFindMatch {
                    row_index: row.row_index,
                    row_key: row.row_key.clone(),
                    segment_key: seg.key,
                    match_in_segment,
                    expand_code_block,
                    expand_work_group: expand_work.map(|(w, _)| w.clone()),
                    expand_semantic_group: expand_work.map(|(_, s)| s.clone()),
                });
            }
        }

        if !entries.is_empty() {
            row_highlights.insert(row.row_key, Arc::new(RowFindHighlights { entries }));
        }
    }

    ChatFindIndexResult {
        matches,
        row_highlights,
    }
}

#[cfg(test)]
pub fn collect_row_find_matches(
    rows: &[Rc<PreparedRow>],
    needle: FindNeedle<'_>,
) -> Vec<ChatFindMatch> {
    if needle.raw.is_empty() {
        return Vec::new();
    }

    let owned_lower;

    let query_lower = match needle.lowered {
        Some(pre) => pre,
        None => {
            owned_lower = needle.raw.to_lowercase();
            owned_lower.as_str()
        }
    };

    let mut cache = FindRowInputCache::default();
    let snapshot = cache.snapshot(rows);
    compute_find_index(snapshot, needle.raw, query_lower, needle.case_sensitive).matches
}

#[cfg(test)]
mod tests {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{
        AssistantMessageItem, NoticeItem, NoticeLevel, TranscriptItem, UserMessageItem,
    };

    use super::*;
    use crate::grouper::TranscriptGrouper;
    use crate::markdown::parse_markdown_blocks;

    fn assistant_item(id: &str, turn: u32, text: impl Into<String>, ts: u64) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.into(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: ts,
        }))
    }

    fn find_in_markdown(
        row_key: &'static str,
        md: &str,
        streaming: bool,
        query: &str,
    ) -> ChatFindIndexResult {
        let blocks = parse_markdown_blocks(md, streaming);
        let row_key = SharedString::new_static(row_key);
        let mut segments = Vec::new();

        for (idx, block) in blocks.iter().enumerate() {
            walk_markdown_block_tree(
                block,
                idx,
                FindSegmentKey::markdown_root(idx),
                &mut |node| {
                    push_markdown_node_templates(&mut segments, row_key.as_ref(), node);
                },
            );
        }

        compute_find_index(
            FindIndexSnapshot {
                rows: vec![FindRowInput {
                    row_index: 0,
                    row_key,
                    segments: segments.into(),
                }],
            },
            query,
            &query.to_lowercase(),
            false,
        )
    }

    #[test]
    fn finds_case_insensitive_and_sensitive_matches_across_cjk_and_ascii() {
        let text = "TestFlight 与 test 脚本测试";

        let insensitive = find_substring_ranges(text, "test", false);
        assert_eq!(insensitive.len(), 2);
        assert_eq!(&text[insensitive[0].clone()], "Test");
        assert_eq!(&text[insensitive[1].clone()], "test");

        let sensitive = find_substring_ranges(text, "Test", true);
        assert_eq!(sensitive.len(), 1);
        assert_eq!(&text[sensitive[0].clone()], "Test");

        let cjk = find_substring_ranges(text, "测试", false);
        assert_eq!(cjk.len(), 1);
        assert_eq!(&text[cjk[0].clone()], "测试");
    }

    #[test]
    fn scans_display_math_block_and_inline_math_for_find_matches() {
        let result = find_in_markdown(
            "row-math",
            "Inline $E = mc^2$.\n\n$$\nE = mc^2 + p\n$$",
            false,
            "mc^2",
        );

        assert_eq!(result.matches.len(), 2);
        assert_eq!(
            result.matches[0].segment_key,
            FindSegmentKey::markdown_root(0)
        );
        assert_eq!(result.matches[0].match_in_segment, 0);
        assert_eq!(
            result.matches[1].segment_key,
            FindSegmentKey::markdown_root(1)
        );
        assert_eq!(result.matches[1].match_in_segment, 0);
    }

    #[test]
    fn compute_find_index_builds_precomputed_row_highlights_matching_sync_scan() {
        let items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-find"),
                turn: 1,
                text: "Search TestFlight here".to_string(),
                attachments: Vec::new(),
                references: None,
                async_question_replies: None,
                created_at_ms: 1_000,
            })),
            assistant_item("a-find", 1, "No hits in this reply.", 1_100),
            assistant_item(
                "a-find-2",
                2,
                "Another test paragraph with TEST twice.",
                1_200,
            ),
        ];

        let mut grouper = TranscriptGrouper::new();
        let _ = grouper.reconcile(&items, &[], false);

        let needle = FindNeedle::new("test", Some("test"), false);
        let expected = collect_row_find_matches(grouper.rows(), needle);
        let mut cache = FindRowInputCache::default();
        let snapshot_first = cache.snapshot(grouper.rows());
        let first_user_segments = Arc::clone(&snapshot_first.rows[0].segments);

        let snapshot_second = cache.snapshot(grouper.rows());
        assert!(
            Arc::ptr_eq(&first_user_segments, &snapshot_second.rows[0].segments),
            "unchanged PreparedRow pointers must reuse cached Arc segment templates"
        );
        let result = compute_find_index(snapshot_second, "test", "test", false);
        assert_eq!(result.matches, expected);
        assert_eq!(result.row_highlights.len(), 2);

        let non_matching_key = grouper.rows()[1].key();
        assert!(!result.row_highlights.contains_key(non_matching_key));

        let user_key = grouper.rows()[0].key();
        let user_hl = result
            .row_highlights
            .get(user_key)
            .expect("user row highlights");
        let expected_range = 7..11;

        assert_eq!(
            user_hl
                .get(FindSegmentKey::user_text())
                .map(|seg| seg.full_ranges.as_ref()),
            Some(&[expected_range][..])
        );
    }

    fn long_code_markdown(head: &str, tail: &str, closed: bool) -> String {
        let mut md = format!("```rust\n{head}\n");

        for i in 0..INITIAL_VISIBLE_CODE_LINES {
            md.push_str(&format!("let filler_{i} = {i};\n"));
        }

        md.push_str(tail);

        if closed {
            md.push_str("\n```\n\nTrailing needle paragraph.");
        }

        md
    }

    #[test]
    fn collapsed_code_stores_full_and_preview_ranges_and_context_compacted_is_skipped() {
        let items = vec![
            TranscriptItem::Notice(Box::new(NoticeItem {
                id: TranscriptItemId::from("n-compacted"),
                turn: 1,
                level: NoticeLevel::Info,
                notice_type: NoticeType::ContextCompacted,
                message: "needle inside compacted notice".to_string(),
                created_at_ms: 1_000,
            })),
            assistant_item(
                "a-code",
                1,
                long_code_markdown("let needle_head = 1;", "let needle_tail = 2;", true),
                1_100,
            ),
        ];

        let mut grouper = TranscriptGrouper::new();
        let _ = grouper.reconcile(&items, &[], false);
        let mut cache = FindRowInputCache::default();
        let result = compute_find_index(cache.snapshot(grouper.rows()), "needle", "needle", false);

        assert_eq!(result.matches.len(), 3, "compacted notice must not match");

        let summary: Vec<_> = result
            .matches
            .iter()
            .map(|m| {
                (
                    m.segment_key,
                    m.match_in_segment,
                    m.expand_code_block.is_some(),
                )
            })
            .collect();

        assert_eq!(
            summary,
            vec![
                (FindSegmentKey::markdown_root(0), 0, false),
                (FindSegmentKey::markdown_root(0), 1, true),
                (FindSegmentKey::markdown_root(1), 0, false),
            ]
        );

        let code_hl = result
            .row_highlights
            .get(grouper.rows()[1].key())
            .and_then(|hl| hl.get(FindSegmentKey::markdown_root(0)))
            .expect("code block highlights");

        assert_eq!(code_hl.full_ranges.len(), 2);
        assert_eq!(
            code_hl
                .preview
                .as_ref()
                .map(|p| (p.ranges.len(), p.base_match_index)),
            Some((1, 0))
        );
    }

    #[test]
    fn streaming_code_tail_preview_offsets_base_match_index_to_suffix_matches() {
        let md = long_code_markdown("let needle_early = 1;", "let needle_tail = 2;", false);
        let row_key = SharedString::new_static("row-stream-code");
        let result = find_in_markdown("row-stream-code", &md, true, "needle");

        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].match_in_segment, 0);
        assert_eq!(result.matches[1].match_in_segment, 1);

        let preview = result
            .row_highlights
            .get(&row_key)
            .and_then(|row| row.get(FindSegmentKey::markdown_root(0)))
            .and_then(|hl| hl.preview.as_ref())
            .expect("tail preview highlights");
        assert_eq!(preview.base_match_index, 1);
        assert_eq!(preview.ranges.len(), 1);
    }
}
