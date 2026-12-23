//! In-conversation match indexing and UTF-8-safe substring range finding for `ChatView`.

use std::collections::HashSet;
use std::ops::Range;
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;

use gpui::SharedString;
use nmd_ui::AnimatedDisclosureSet;
use rustc_hash::FxHashMap;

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

/// Lightweight `Send` text handle extracted from a `PreparedRow` segment for off-thread find.
pub(crate) struct FindSegmentInput {
    text: SharedString,
    collapsed_preview: Option<SharedString>,
    expand_code_block: Option<SharedString>,
    expand_work_group: Option<SharedString>,
}

/// Lightweight `Send` row snapshot holding zero-copy `SharedString` handles for off-thread find.
pub(crate) struct FindRowInput {
    row_index: usize,
    row_key: SharedString,
    segments: Vec<FindSegmentInput>,
}

/// Captures `Send` `SharedString` segment handles from loaded `PreparedRow`s on the UI thread in
/// render order without copying text buffers or performing any case-folding/substring searches.
pub(crate) fn extract_find_row_inputs(
    rows: &[Rc<PreparedRow>],
    expanded_code_blocks: &HashSet<SharedString>,
    expanded_work_groups: &AnimatedDisclosureSet,
) -> Vec<FindRowInput> {
    let mut out = Vec::with_capacity(rows.len());

    for (row_index, row) in rows.iter().enumerate() {
        let mut segments = Vec::new();

        match row.as_ref() {
            PreparedRow::UserMessage(user) => {
                if !user.text.is_empty() {
                    let expand_key = user_bubble_expand_key(user.key.as_ref());

                    let expand_code_block =
                        (!expanded_code_blocks.contains(&expand_key)).then_some(expand_key);

                    segments.push(FindSegmentInput {
                        text: user.text.clone(),
                        collapsed_preview: None,
                        expand_code_block,
                        expand_work_group: None,
                    });
                }
            }
            PreparedRow::AssistantMarkdown(assistant) => {
                for (block_idx, block) in assistant.blocks.iter().enumerate() {
                    collect_markdown_block_inputs(
                        &mut segments,
                        &assistant.key,
                        block_idx,
                        block,
                        expanded_code_blocks,
                    );
                }
            }
            PreparedRow::Notice(notice) => {
                if !notice.message.is_empty() {
                    segments.push(FindSegmentInput {
                        text: notice.message.clone(),
                        collapsed_preview: None,
                        expand_code_block: None,
                        expand_work_group: None,
                    });
                }
            }
            PreparedRow::QuestionAnswer(qa) => {
                for entry in &qa.entries {
                    if !entry.question.is_empty() {
                        segments.push(FindSegmentInput {
                            text: SharedString::from(entry.question.clone()),
                            collapsed_preview: None,
                            expand_code_block: None,
                            expand_work_group: None,
                        });
                    }

                    if !entry.answer.is_empty() {
                        segments.push(FindSegmentInput {
                            text: SharedString::from(entry.answer.clone()),
                            collapsed_preview: None,
                            expand_code_block: None,
                            expand_work_group: None,
                        });
                    }
                }
            }
            PreparedRow::WorkGroup(work) => {
                let is_open = expanded_work_groups.is_open(&work.key);
                let expand_key = (!is_open).then(|| work.key.clone());

                for group in &work.semantic_groups {
                    for step in &group.steps {
                        if let WorkStep::Thought { text, .. } = step
                            && !text.is_empty()
                        {
                            segments.push(FindSegmentInput {
                                text: text.clone(),
                                collapsed_preview: None,
                                expand_code_block: None,
                                expand_work_group: expand_key.clone(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }

        if !segments.is_empty() {
            out.push(FindRowInput {
                row_index,
                row_key: row.key().clone(),
                segments,
            });
        }
    }

    out
}

fn collect_markdown_block_inputs(
    out: &mut Vec<FindSegmentInput>,
    row_key: &SharedString,
    block_idx: usize,
    block: &MarkdownBlock,
    expanded_code_blocks: &HashSet<SharedString>,
) {
    match block {
        MarkdownBlock::Heading { spans, .. } | MarkdownBlock::Paragraph(spans) => {
            if !spans.text.is_empty() {
                out.push(FindSegmentInput {
                    text: spans.text.clone(),
                    collapsed_preview: None,
                    expand_code_block: None,
                    expand_work_group: None,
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

            let block_key = SharedString::from(format!("{row_key}-code-{block_idx}"));
            let is_expanded = expanded_code_blocks.contains(&block_key);

            let is_collapsed =
                *is_closed && !is_expanded && *line_count > INITIAL_VISIBLE_CODE_LINES;

            if is_collapsed {
                out.push(FindSegmentInput {
                    text: code.clone(),
                    collapsed_preview: Some(
                        collapsed_preview.clone().unwrap_or_else(|| code.clone()),
                    ),
                    expand_code_block: Some(block_key),
                    expand_work_group: None,
                });
            } else if !*is_closed && *line_count > INITIAL_VISIBLE_CODE_LINES {
                out.push(FindSegmentInput {
                    text: code.clone(),
                    collapsed_preview: collapsed_preview.clone(),
                    expand_code_block: None,
                    expand_work_group: None,
                });
            } else {
                out.push(FindSegmentInput {
                    text: code.clone(),
                    collapsed_preview: None,
                    expand_code_block: None,
                    expand_work_group: None,
                });
            }
        }
        MarkdownBlock::MathBlock { latex, .. } => {
            if !latex.is_empty() {
                out.push(FindSegmentInput {
                    text: latex.clone(),
                    collapsed_preview: None,
                    expand_code_block: None,
                    expand_work_group: None,
                });
            }
        }
        MarkdownBlock::List { items, .. } => {
            for (item_idx, item) in items.iter().enumerate() {
                if !item.spans.is_empty() {
                    out.push(FindSegmentInput {
                        text: item.spans.text.clone(),
                        collapsed_preview: None,
                        expand_code_block: None,
                        expand_work_group: None,
                    });
                }

                for (child_idx, child) in item.children.iter().enumerate() {
                    collect_markdown_block_inputs(
                        out,
                        row_key,
                        list_item_child_block_idx(block_idx, item_idx, child_idx),
                        child,
                        expanded_code_blocks,
                    );
                }
            }
        }
        MarkdownBlock::BlockQuote(children) => {
            for (child_idx, child) in children.iter().enumerate() {
                collect_markdown_block_inputs(
                    out,
                    row_key,
                    blockquote_child_block_idx(block_idx, child_idx),
                    child,
                    expanded_code_blocks,
                );
            }
        }
        MarkdownBlock::Table { headers, rows, .. } => {
            let table_key = SharedString::from(format!("{row_key}-table-{block_idx}"));
            let is_expanded = expanded_code_blocks.contains(&table_key);

            for header in headers {
                if !header.text.is_empty() {
                    out.push(FindSegmentInput {
                        text: header.text.clone(),
                        collapsed_preview: None,
                        expand_code_block: None,
                        expand_work_group: None,
                    });
                }
            }

            for (row_idx, row_cells) in rows.iter().enumerate() {
                let expand_key = (!is_expanded && row_idx >= INITIAL_VISIBLE_TABLE_ROWS)
                    .then(|| table_key.clone());

                for cell in row_cells {
                    if !cell.text.is_empty() {
                        out.push(FindSegmentInput {
                            text: cell.text.clone(),
                            collapsed_preview: None,
                            expand_code_block: expand_key.clone(),
                            expand_work_group: None,
                        });
                    }
                }
            }
        }
        MarkdownBlock::Footnotes(items) => {
            for (item_idx, item) in items.iter().enumerate() {
                for (child_idx, child) in item.blocks.iter().enumerate() {
                    collect_markdown_block_inputs(
                        out,
                        row_key,
                        footnote_child_block_idx(block_idx, item_idx, child_idx),
                        child,
                        expanded_code_blocks,
                    );
                }
            }
        }
        MarkdownBlock::Image { .. } | MarkdownBlock::ThematicBreak => {}
    }
}

/// Computes all `ChatFindMatch` entries and per-row highlight byte ranges off the main thread.
pub(crate) fn compute_find_index(
    inputs: Vec<FindRowInput>,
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

    for row in inputs {
        let mut ordinal = 0usize;
        let mut entries: Vec<(SharedString, Arc<[Range<usize>]>)> = Vec::new();

        for seg in row.segments {
            if let Some(preview) = seg.collapsed_preview {
                let preview_ranges = find_substring_ranges_with_needle(preview.as_ref(), needle);

                if !preview_ranges.is_empty()
                    && !entries.iter().any(|(existing, _)| existing == &preview)
                {
                    entries.push((preview, Arc::from(preview_ranges.clone())));
                }

                if let Some(block_key) = seg.expand_code_block {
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
                            expand_work_group: seg.expand_work_group.clone(),
                        });

                        ordinal += 1;
                    }
                }
            } else {
                let ranges = find_substring_ranges_with_needle(seg.text.as_ref(), needle);

                if !ranges.is_empty() {
                    let hit_count = ranges.len();

                    if !entries.iter().any(|(existing, _)| existing == &seg.text) {
                        entries.push((seg.text, Arc::from(ranges)));
                    }

                    for _ in 0..hit_count {
                        matches.push(ChatFindMatch {
                            row_index: row.row_index,
                            row_key: row.row_key.clone(),
                            ordinal_in_row: ordinal,
                            expand_code_block: seg.expand_code_block.clone(),
                            expand_work_group: seg.expand_work_group.clone(),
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

    let inputs = extract_find_row_inputs(rows, expanded_code_blocks, expanded_work_groups);

    compute_find_index(inputs, needle.raw, query_lower, needle.case_sensitive).matches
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
        let expanded = HashSet::new();

        for (idx, block) in blocks.iter().enumerate() {
            collect_markdown_block_inputs(&mut segments, &row_key, idx, block, &expanded);
        }

        let result = compute_find_index(
            vec![FindRowInput {
                row_index: 0,
                row_key,
                segments,
            }],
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

        let inputs = extract_find_row_inputs(grouper.rows(), &expanded_code, &expanded_work);
        let result = compute_find_index(inputs, "test", "test", false);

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
