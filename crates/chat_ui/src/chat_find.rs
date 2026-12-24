//! In-conversation match indexing and UTF-8-safe substring range finding for `ChatView`.

use std::collections::HashSet;
use std::ops::Range;
use std::ptr;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use gpui::SharedString;
use nmd_ui::AnimatedDisclosureSet;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::grouper::{PreparedRow, WorkStep};
use crate::markdown::{
    INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS, MarkdownBlock,
    blockquote_child_block_idx, footnote_child_block_idx, list_item_child_block_idx,
};
use crate::user_bubble::user_bubble_expand_key;

/// Single in-conversation search hit anchored to a `PreparedRow` and its render-order match ordinal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatFindMatch {
    pub row_index: usize,
    pub row_key: SharedString,
    pub ordinal_in_row: usize,
    pub expand_code_block: Option<SharedString>,
    pub expand_work_group: Option<SharedString>,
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

/// Precomputed per-segment highlight byte ranges for a single transcript row.
///
/// Built off the UI thread by [`compute_find_index`] so `SelectionRenderContext` performs O(1)
/// lookups during `render()` without per-frame `to_lowercase()` or substring scans.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowFindHighlights {
    entries: Vec<(SharedString, Arc<[Range<usize>]>)>,
}

impl RowFindHighlights {
    pub fn ranges_for_text(&self, text: &str) -> Option<&[Range<usize>]> {
        let text_ptr = text.as_ptr();
        let text_len = text.len();

        for (cached, ranges) in &self.entries {
            if cached.len() == text_len && ptr::eq(cached.as_ptr(), text_ptr) {
                return Some(ranges);
            }
        }

        for (cached, ranges) in &self.entries {
            if cached.as_ref() == text {
                return Some(ranges);
            }
        }

        None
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

/// Expansion behavior for a cached find segment evaluated on the background thread.
#[derive(Clone, Debug)]
enum FindSegmentExpandType {
    None,
    CodeOrTable(SharedString),
    CollapsedCode {
        key: SharedString,
        preview: SharedString,
    },
    StreamingCodePreview {
        preview: Option<SharedString>,
    },
    WorkGroup(SharedString),
}

/// Immutable `Send` segment template extracted once per `PreparedRow` identity.
#[derive(Clone, Debug)]
pub(crate) struct FindSegmentTemplate {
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
    pub(crate) expanded_code_blocks: HashSet<SharedString>,
    pub(crate) open_work_groups: FxHashSet<SharedString>,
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
    pub(crate) fn snapshot(
        &mut self,
        rows: &[Rc<PreparedRow>],
        expanded_code_blocks: &HashSet<SharedString>,
        expanded_work_groups: &AnimatedDisclosureSet,
    ) -> FindIndexSnapshot {
        let mut out = Vec::with_capacity(rows.len());
        let mut open_work_groups = FxHashSet::default();

        for (row_index, row) in rows.iter().enumerate() {
            if let PreparedRow::WorkGroup(work) = row.as_ref()
                && expanded_work_groups.is_open(&work.key)
            {
                open_work_groups.insert(work.key.clone());
            }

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

        FindIndexSnapshot {
            rows: out,
            expanded_code_blocks: expanded_code_blocks.clone(),
            open_work_groups,
        }
    }
}

fn extract_row_segment_templates(row: &PreparedRow) -> Vec<FindSegmentTemplate> {
    let mut segments = Vec::new();

    match row {
        PreparedRow::UserMessage(user) => {
            if !user.text.is_empty() {
                let expand_key = user_bubble_expand_key(user.key.as_ref());

                segments.push(FindSegmentTemplate {
                    text: user.text.clone(),
                    expand: FindSegmentExpandType::CodeOrTable(expand_key),
                });
            }
        }
        PreparedRow::AssistantMarkdown(assistant) => {
            for (block_idx, block) in assistant.blocks.iter().enumerate() {
                collect_markdown_block_templates(&mut segments, &assistant.key, block_idx, block);
            }
        }
        PreparedRow::Notice(notice) => {
            if !notice.message.is_empty() {
                segments.push(FindSegmentTemplate {
                    text: notice.message.clone(),
                    expand: FindSegmentExpandType::None,
                });
            }
        }
        PreparedRow::QuestionAnswer(qa) => {
            for entry in &qa.entries {
                if !entry.question.is_empty() {
                    segments.push(FindSegmentTemplate {
                        text: SharedString::from(entry.question.clone()),
                        expand: FindSegmentExpandType::None,
                    });
                }

                if !entry.answer.is_empty() {
                    segments.push(FindSegmentTemplate {
                        text: SharedString::from(entry.answer.clone()),
                        expand: FindSegmentExpandType::None,
                    });
                }
            }
        }
        PreparedRow::WorkGroup(work) => {
            for group in &work.semantic_groups {
                for step in &group.steps {
                    if let WorkStep::Thought { text, .. } = step
                        && !text.is_empty()
                    {
                        segments.push(FindSegmentTemplate {
                            text: text.clone(),
                            expand: FindSegmentExpandType::WorkGroup(work.key.clone()),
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
    block: &MarkdownBlock,
) {
    match block {
        MarkdownBlock::Heading { spans, .. } | MarkdownBlock::Paragraph(spans) => {
            if !spans.text.is_empty() {
                out.push(FindSegmentTemplate {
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
                    text: code.clone(),
                    expand: FindSegmentExpandType::CollapsedCode {
                        key: block_key,
                        preview: collapsed_preview.clone().unwrap_or_else(|| code.clone()),
                    },
                });
            } else if !*is_closed && *line_count > INITIAL_VISIBLE_CODE_LINES {
                out.push(FindSegmentTemplate {
                    text: code.clone(),
                    expand: FindSegmentExpandType::StreamingCodePreview {
                        preview: collapsed_preview.clone(),
                    },
                });
            } else {
                out.push(FindSegmentTemplate {
                    text: code.clone(),
                    expand: FindSegmentExpandType::None,
                });
            }
        }
        MarkdownBlock::MathBlock { latex, .. } => {
            if !latex.is_empty() {
                out.push(FindSegmentTemplate {
                    text: latex.clone(),
                    expand: FindSegmentExpandType::None,
                });
            }
        }
        MarkdownBlock::List { items, .. } => {
            for (item_idx, item) in items.iter().enumerate() {
                if !item.spans.is_empty() {
                    out.push(FindSegmentTemplate {
                        text: item.spans.text.clone(),
                        expand: FindSegmentExpandType::None,
                    });
                }

                for (child_idx, child) in item.children.iter().enumerate() {
                    collect_markdown_block_templates(
                        out,
                        row_key,
                        list_item_child_block_idx(block_idx, item_idx, child_idx),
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
                    child,
                );
            }
        }
        MarkdownBlock::Table { headers, rows, .. } => {
            for header in headers {
                if !header.text.is_empty() {
                    out.push(FindSegmentTemplate {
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

                for cell in row_cells {
                    if !cell.text.is_empty() {
                        out.push(FindSegmentTemplate {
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
        let mut ordinal = 0usize;
        let mut entries: Vec<(SharedString, Arc<[Range<usize>]>)> = Vec::new();

        for seg in row.segments.iter() {
            let (collapsed_preview, expand_code_block, expand_work_group) = match &seg.expand {
                FindSegmentExpandType::None => (None, None, None),
                FindSegmentExpandType::CodeOrTable(key) => {
                    let expand =
                        (!snapshot.expanded_code_blocks.contains(key)).then(|| key.clone());

                    (None, expand, None)
                }
                FindSegmentExpandType::CollapsedCode { key, preview } => {
                    if snapshot.expanded_code_blocks.contains(key) {
                        (None, None, None)
                    } else {
                        (Some(preview.clone()), Some(key.clone()), None)
                    }
                }
                FindSegmentExpandType::StreamingCodePreview { preview } => {
                    (preview.clone(), None, None)
                }
                FindSegmentExpandType::WorkGroup(key) => {
                    let expand = (!snapshot.open_work_groups.contains(key)).then(|| key.clone());

                    (None, None, expand)
                }
            };

            if let Some(preview) = collapsed_preview {
                let preview_ranges = find_substring_ranges_with_needle(preview.as_ref(), needle);

                if !preview_ranges.is_empty()
                    && !entries.iter().any(|(existing, _)| existing == &preview)
                {
                    entries.push((preview, Arc::from(preview_ranges.clone())));
                }

                if let Some(block_key) = expand_code_block {
                    let preview_hits = preview_ranges.len();

                    let full_hits =
                        find_substring_ranges_with_needle(seg.text.as_ref(), needle).len();

                    for idx in 0..full_hits {
                        let expand_code_block = (idx >= preview_hits).then(|| block_key.clone());

                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            ordinal_in_row: ordinal,
                            expand_code_block,
                            expand_work_group: None,
                        });

                        ordinal += 1;
                    }
                } else {
                    let full_hits =
                        find_substring_ranges_with_needle(seg.text.as_ref(), needle).len();

                    for _ in 0..full_hits {
                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            ordinal_in_row: ordinal,
                            expand_code_block: None,
                            expand_work_group: expand_work_group.clone(),
                        });

                        ordinal += 1;
                    }
                }
            } else {
                let ranges = find_substring_ranges_with_needle(seg.text.as_ref(), needle);

                if !ranges.is_empty() {
                    let hit_count = ranges.len();

                    if !entries.iter().any(|(existing, _)| existing == &seg.text) {
                        entries.push((seg.text.clone(), Arc::from(ranges)));
                    }

                    for _ in 0..hit_count {
                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            ordinal_in_row: ordinal,
                            expand_code_block: expand_code_block.clone(),
                            expand_work_group: expand_work_group.clone(),
                        });

                        ordinal += 1;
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
    expanded_code_blocks: &HashSet<SharedString>,
    expanded_work_groups: &AnimatedDisclosureSet,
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

    let snapshot = cache.snapshot(rows, expanded_code_blocks, expanded_work_groups);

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
            collect_markdown_block_templates(&mut segments, &row_key, idx, block);
        }

        let result = compute_find_index(
            FindIndexSnapshot {
                rows: vec![FindRowInput {
                    row_index: 0,
                    row_key,
                    segments: segments.into(),
                }],
                expanded_code_blocks: HashSet::new(),
                open_work_groups: FxHashSet::default(),
            },
            "mc^2",
            "mc^2",
            false,
        );

        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].ordinal_in_row, 0);
        assert_eq!(result.matches[1].ordinal_in_row, 1);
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

        let expanded_code = HashSet::new();
        let expanded_work = AnimatedDisclosureSet::new();
        let needle = FindNeedle::new("test", Some("test"), false);

        let expected =
            collect_row_find_matches(grouper.rows(), &expanded_code, &expanded_work, needle);

        let mut cache = FindRowInputCache::default();

        let snapshot_first = cache.snapshot(grouper.rows(), &expanded_code, &expanded_work);
        let first_user_segments = Arc::clone(&snapshot_first.rows[0].segments);

        let snapshot_second = cache.snapshot(grouper.rows(), &expanded_code, &expanded_work);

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
            user_hl.ranges_for_text("Search TestFlight here"),
            Some(&[expected_range][..])
        );
    }
}
