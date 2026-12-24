//! In-conversation match indexing and UTF-8-safe substring range finding for `ChatView`.

use std::ops::Range;
use std::ptr;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use gpui::SharedString;
use nmd_protocol::chat::NoticeType;
use rustc_hash::FxHashMap;

use crate::grouper::{PreparedRow, WorkStep};
use crate::markdown::{
    INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS, MarkdownBlock,
    blockquote_child_block_idx, build_collapsed_code_preview, build_streaming_code_tail_preview,
    footnote_child_block_idx, list_item_child_block_idx,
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
    if text.is_empty() || needle.is_empty() {
        return Vec::new();
    }

    if case_sensitive {
        return find_exact_ranges(text, needle);
    }

    let lowered_needle = needle.to_lowercase();

    find_substring_ranges_with_needle(text, FindNeedle::new(needle, Some(&lowered_needle), false))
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

    let lowered = text.to_lowercase();

    if lowered.len() == text.len() {
        return find_exact_ranges(&lowered, needle_lower)
            .into_iter()
            .filter(|r| text.is_char_boundary(r.start) && text.is_char_boundary(r.end))
            .collect();
    }

    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(lowered.len() + 1);

    for (orig_start, ch) in text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        let lower_len: usize = ch.to_lowercase().map(char::len_utf8).sum();

        for _ in 0..lower_len {
            byte_map.push((orig_start, orig_end));
        }
    }

    let mut ranges = Vec::new();

    for lower_range in find_exact_ranges(&lowered, needle_lower) {
        if lower_range.start < byte_map.len()
            && lower_range.end > 0
            && lower_range.end <= byte_map.len()
        {
            let orig_start = byte_map[lower_range.start].0;
            let orig_end = byte_map[lower_range.end - 1].1;

            if orig_start < orig_end
                && text.is_char_boundary(orig_start)
                && text.is_char_boundary(orig_end)
            {
                ranges.push(orig_start..orig_end);
            }
        }
    }

    ranges
}

fn find_exact_ranges(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut search_from = 0usize;

    while search_from < haystack.len() {
        let Some(rel_start) = haystack[search_from..].find(needle) else {
            break;
        };

        let start = search_from + rel_start;
        let end = start + needle.len();

        ranges.push(start..end);

        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);

        search_from = end.max(start + step);
    }

    ranges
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

fn extract_row_segment_templates(row: &PreparedRow) -> Vec<FindSegmentTemplate> {
    let mut segments = Vec::new();

    match row {
        PreparedRow::UserMessage(user) => {
            if !user.text.is_empty() {
                let expand_key = user_bubble_expand_key(user.key.as_ref());

                segments.push(FindSegmentTemplate {
                    key: FindSegmentKey::user_text(),
                    text: user.text.clone(),
                    expand: FindSegmentExpandType::CodeOrTable(expand_key),
                });
            }
        }
        PreparedRow::AssistantMarkdown(assistant) => {
            for (block_idx, block) in assistant.blocks.iter().enumerate() {
                collect_markdown_block_templates(
                    &mut segments,
                    &assistant.key,
                    block_idx,
                    FindSegmentKey::markdown_root(block_idx),
                    block,
                );
            }
        }
        PreparedRow::Notice(notice) => {
            if notice.notice_type != NoticeType::ContextCompacted && !notice.message.is_empty() {
                segments.push(FindSegmentTemplate {
                    key: FindSegmentKey::notice_message(),
                    text: notice.message.clone(),
                    expand: FindSegmentExpandType::None,
                });
            }
        }
        PreparedRow::QuestionAnswer(qa) => {
            for (entry_idx, entry) in qa.entries.iter().enumerate() {
                if !entry.question.is_empty() {
                    segments.push(FindSegmentTemplate {
                        key: FindSegmentKey::qa_question(entry_idx),
                        text: SharedString::from(entry.question.clone()),
                        expand: FindSegmentExpandType::None,
                    });
                }

                if !entry.answer.is_empty() {
                    segments.push(FindSegmentTemplate {
                        key: FindSegmentKey::qa_answer(entry_idx),
                        text: SharedString::from(entry.answer.clone()),
                        expand: FindSegmentExpandType::None,
                    });
                }
            }
        }
        PreparedRow::WorkGroup(work) => {
            for (group_idx, group) in work.semantic_groups.iter().enumerate() {
                for (step_idx, step) in group.steps.iter().enumerate() {
                    if let WorkStep::Thought { text, .. } = step
                        && !text.is_empty()
                    {
                        segments.push(FindSegmentTemplate {
                            key: FindSegmentKey::work_thought(group_idx, step_idx),
                            text: text.clone(),
                            expand: FindSegmentExpandType::WorkGroup {
                                work_key: work.key.clone(),
                                semantic_group_id: group.id.clone(),
                            },
                        });
                    }
                }
            }
        }
        _ => {}
    }

    segments
}

fn collect_markdown_block_templates(
    out: &mut Vec<FindSegmentTemplate>,
    row_key: &SharedString,
    block_idx: usize,
    segment_key: FindSegmentKey,
    block: &MarkdownBlock,
) {
    match block {
        MarkdownBlock::Heading { spans, .. } | MarkdownBlock::Paragraph(spans) => {
            if !spans.text.is_empty() {
                out.push(FindSegmentTemplate {
                    key: segment_key,
                    text: spans.text.clone(),
                    expand: FindSegmentExpandType::None,
                });
            }
        }
        MarkdownBlock::CodeBlock {
            code,
            collapsed_preview,
            line_count,
            is_closed,
            ..
        } => {
            if code.is_empty() {
                return;
            }

            if *is_closed && *line_count > INITIAL_VISIBLE_CODE_LINES {
                let block_key = SharedString::from(format!("{row_key}-code-{block_idx}"));

                out.push(FindSegmentTemplate {
                    key: segment_key,
                    text: code.clone(),
                    expand: FindSegmentExpandType::CollapsedCode {
                        key: block_key,
                        preview: collapsed_preview.clone(),
                        line_count: *line_count,
                    },
                });
            } else if !*is_closed && *line_count > INITIAL_VISIBLE_CODE_LINES {
                out.push(FindSegmentTemplate {
                    key: segment_key,
                    text: code.clone(),
                    expand: FindSegmentExpandType::StreamingCodePreview {
                        preview: collapsed_preview.clone(),
                        line_count: *line_count,
                    },
                });
            } else {
                out.push(FindSegmentTemplate {
                    key: segment_key,
                    text: code.clone(),
                    expand: FindSegmentExpandType::None,
                });
            }
        }
        MarkdownBlock::MathBlock { latex, .. } => {
            if !latex.is_empty() {
                out.push(FindSegmentTemplate {
                    key: segment_key,
                    text: latex.clone(),
                    expand: FindSegmentExpandType::None,
                });
            }
        }
        MarkdownBlock::List { items, .. } => {
            for (item_idx, item) in items.iter().enumerate() {
                if !item.spans.is_empty() {
                    out.push(FindSegmentTemplate {
                        key: segment_key.list_item_spans(item_idx),
                        text: item.spans.text.clone(),
                        expand: FindSegmentExpandType::None,
                    });
                }

                for (child_idx, child) in item.children.iter().enumerate() {
                    collect_markdown_block_templates(
                        out,
                        row_key,
                        list_item_child_block_idx(block_idx, item_idx, child_idx),
                        segment_key.list_item_child(item_idx, child_idx),
                        child,
                    );
                }
            }
        }
        MarkdownBlock::BlockQuote(children) => {
            for (child_idx, child) in children.iter().enumerate() {
                collect_markdown_block_templates(
                    out,
                    row_key,
                    blockquote_child_block_idx(block_idx, child_idx),
                    segment_key.blockquote_child(child_idx),
                    child,
                );
            }
        }
        MarkdownBlock::Table { headers, rows, .. } => {
            for (col_idx, header) in headers.iter().enumerate() {
                if !header.text.is_empty() {
                    out.push(FindSegmentTemplate {
                        key: segment_key.table_header(col_idx),
                        text: header.text.clone(),
                        expand: FindSegmentExpandType::None,
                    });
                }
            }

            let overflow_table_key = (rows.len() > INITIAL_VISIBLE_TABLE_ROWS)
                .then(|| SharedString::from(format!("{row_key}-table-{block_idx}")));

            for (row_idx, row_cells) in rows.iter().enumerate() {
                let expand = if row_idx >= INITIAL_VISIBLE_TABLE_ROWS
                    && let Some(key) = &overflow_table_key
                {
                    FindSegmentExpandType::CodeOrTable(key.clone())
                } else {
                    FindSegmentExpandType::None
                };

                for (col_idx, cell) in row_cells.iter().enumerate() {
                    if !cell.text.is_empty() {
                        out.push(FindSegmentTemplate {
                            key: segment_key.table_cell(row_idx, col_idx),
                            text: cell.text.clone(),
                            expand: expand.clone(),
                        });
                    }
                }
            }
        }
        MarkdownBlock::Footnotes(items) => {
            for (item_idx, item) in items.iter().enumerate() {
                for (child_idx, child) in item.blocks.iter().enumerate() {
                    collect_markdown_block_templates(
                        out,
                        row_key,
                        footnote_child_block_idx(block_idx, item_idx, child_idx),
                        segment_key.footnote_child(item_idx, child_idx),
                        child,
                    );
                }
            }
        }
        MarkdownBlock::Image { .. } | MarkdownBlock::ThematicBreak => {}
    }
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

            match &seg.expand {
                FindSegmentExpandType::None => {
                    entries.insert(
                        seg.key,
                        SegmentFindHighlights {
                            full_ranges: full_ranges.into_boxed_slice(),
                            preview: None,
                        },
                    );

                    for match_in_segment in 0..full_hits {
                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            segment_key: seg.key,
                            match_in_segment,
                            expand_code_block: None,
                            expand_work_group: None,
                            expand_semantic_group: None,
                        });
                    }
                }
                FindSegmentExpandType::CodeOrTable(key) => {
                    entries.insert(
                        seg.key,
                        SegmentFindHighlights {
                            full_ranges: full_ranges.into_boxed_slice(),
                            preview: None,
                        },
                    );

                    for match_in_segment in 0..full_hits {
                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            segment_key: seg.key,
                            match_in_segment,
                            expand_code_block: Some(key.clone()),
                            expand_work_group: None,
                            expand_semantic_group: None,
                        });
                    }
                }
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

                    let preview_hits = preview_ranges.len();

                    entries.insert(
                        seg.key,
                        SegmentFindHighlights {
                            full_ranges: full_ranges.into_boxed_slice(),
                            preview: Some(PreviewFindHighlights {
                                ranges: preview_ranges.into_boxed_slice(),
                                base_match_index: 0,
                            }),
                        },
                    );

                    for match_in_segment in 0..full_hits {
                        let expand_code_block =
                            (match_in_segment >= preview_hits).then(|| key.clone());

                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            segment_key: seg.key,
                            match_in_segment,
                            expand_code_block,
                            expand_work_group: None,
                            expand_semantic_group: None,
                        });
                    }
                }
                FindSegmentExpandType::StreamingCodePreview {
                    preview,
                    line_count,
                } => {
                    let tail_text = preview.clone().or_else(|| {
                        build_streaming_code_tail_preview(seg.text.as_ref(), *line_count)
                    });

                    let preview_hl = tail_text.as_ref().map(|tail| {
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

                            let base_match_index = full_hits.saturating_sub(tail_ranges.len());

                            PreviewFindHighlights {
                                ranges: tail_ranges.into_boxed_slice(),
                                base_match_index,
                            }
                        }
                    });

                    entries.insert(
                        seg.key,
                        SegmentFindHighlights {
                            full_ranges: full_ranges.into_boxed_slice(),
                            preview: preview_hl,
                        },
                    );

                    for match_in_segment in 0..full_hits {
                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            segment_key: seg.key,
                            match_in_segment,
                            expand_code_block: None,
                            expand_work_group: None,
                            expand_semantic_group: None,
                        });
                    }
                }
                FindSegmentExpandType::WorkGroup {
                    work_key,
                    semantic_group_id,
                } => {
                    entries.insert(
                        seg.key,
                        SegmentFindHighlights {
                            full_ranges: full_ranges.into_boxed_slice(),
                            preview: None,
                        },
                    );

                    for match_in_segment in 0..full_hits {
                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            segment_key: seg.key,
                            match_in_segment,
                            expand_code_block: None,
                            expand_work_group: Some(work_key.clone()),
                            expand_semantic_group: Some(semantic_group_id.clone()),
                        });
                    }
                }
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
    use super::*;
    use crate::markdown::parse_markdown_blocks;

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
        let blocks = parse_markdown_blocks("Inline $E = mc^2$.\n\n$$\nE = mc^2 + p\n$$", false);

        let mut segments = Vec::new();

        let row_key = SharedString::new_static("row-math");

        for (idx, block) in blocks.iter().enumerate() {
            collect_markdown_block_templates(
                &mut segments,
                &row_key,
                idx,
                FindSegmentKey::markdown_root(idx),
                block,
            );
        }

        let result = compute_find_index(
            FindIndexSnapshot {
                rows: vec![FindRowInput {
                    row_index: 0,
                    row_key,
                    segments: segments.into(),
                }],
            },
            "mc^2",
            "mc^2",
            false,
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
        use crate::grouper::TranscriptGrouper;
        use nmd_base::id::TranscriptItemId;
        use nmd_protocol::chat::{AssistantMessageItem, TranscriptItem, UserMessageItem};

        let items = vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-find"),
                turn: 1,
                text: "Search TestFlight here".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: 1_000,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-find"),
                turn: 1,
                text: "No hits in this reply.".to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_100,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-find-2"),
                turn: 2,
                text: "Another test paragraph with TEST twice.".to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_200,
            })),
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

    #[test]
    fn collapsed_code_stores_full_and_preview_ranges_and_context_compacted_is_skipped() {
        use crate::grouper::TranscriptGrouper;
        use nmd_base::id::TranscriptItemId;
        use nmd_protocol::chat::{AssistantMessageItem, NoticeItem, NoticeLevel, TranscriptItem};

        let mut code_lines = String::from("```rust\nlet needle_head = 1;\n");

        for i in 0..INITIAL_VISIBLE_CODE_LINES {
            code_lines.push_str(&format!("let filler_{i} = {i};\n"));
        }

        code_lines.push_str("let needle_tail = 2;\n```\n\nTrailing needle paragraph.");

        let items = vec![
            TranscriptItem::Notice(Box::new(NoticeItem {
                id: TranscriptItemId::from("n-compacted"),
                turn: 1,
                level: NoticeLevel::Info,
                notice_type: NoticeType::ContextCompacted,
                message: "needle inside compacted notice".to_string(),
                created_at_ms: 1_000,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-code"),
                turn: 1,
                text: code_lines,
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_100,
            })),
        ];

        let mut grouper = TranscriptGrouper::new();

        let _ = grouper.reconcile(&items, &[], false);

        let mut cache = FindRowInputCache::default();

        let snapshot = cache.snapshot(grouper.rows());
        let result = compute_find_index(snapshot, "needle", "needle", false);

        assert_eq!(result.matches.len(), 3, "compacted notice must not match");
        assert_eq!(
            result.matches[0].segment_key,
            FindSegmentKey::markdown_root(0)
        );
        assert_eq!(result.matches[0].match_in_segment, 0);
        assert!(result.matches[0].expand_code_block.is_none());

        assert_eq!(
            result.matches[1].segment_key,
            FindSegmentKey::markdown_root(0)
        );
        assert_eq!(result.matches[1].match_in_segment, 1);
        assert!(result.matches[1].expand_code_block.is_some());

        assert_eq!(
            result.matches[2].segment_key,
            FindSegmentKey::markdown_root(1)
        );
        assert_eq!(result.matches[2].match_in_segment, 0);

        let assistant_key = grouper.rows()[1].key();

        let hl = result
            .row_highlights
            .get(assistant_key)
            .expect("assistant highlights");

        let code_hl = hl
            .get(FindSegmentKey::markdown_root(0))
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
        let mut md = String::from("```rust\nlet needle_early = 1;\n");

        for i in 0..INITIAL_VISIBLE_CODE_LINES {
            md.push_str(&format!("let filler_{i} = {i};\n"));
        }

        md.push_str("let needle_tail = 2;");

        let blocks = parse_markdown_blocks(&md, true);
        let row_key = SharedString::new_static("row-stream-code");

        let mut segments = Vec::new();

        for (idx, block) in blocks.iter().enumerate() {
            collect_markdown_block_templates(
                &mut segments,
                &row_key,
                idx,
                FindSegmentKey::markdown_root(idx),
                block,
            );
        }

        let result = compute_find_index(
            FindIndexSnapshot {
                rows: vec![FindRowInput {
                    row_index: 0,
                    row_key: row_key.clone(),
                    segments: segments.into(),
                }],
            },
            "needle",
            "needle",
            false,
        );

        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].match_in_segment, 0);
        assert_eq!(result.matches[1].match_in_segment, 1);

        let hl = result
            .row_highlights
            .get(&row_key)
            .and_then(|row| row.get(FindSegmentKey::markdown_root(0)))
            .expect("streaming code block highlights");

        let preview = hl.preview.as_ref().expect("tail preview highlights");

        assert_eq!(preview.base_match_index, 1);
        assert_eq!(preview.ranges.len(), 1);
    }
}
