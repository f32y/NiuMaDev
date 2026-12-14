//! In-conversation match indexing and UTF-8-safe substring range finding for `ChatView`.

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use gpui::SharedString;
use nmd_ui::AnimatedDisclosureSet;

use crate::grouper::{PreparedRow, WorkStep};
use crate::markdown::{
    INITIAL_VISIBLE_CODE_LINES, INITIAL_VISIBLE_TABLE_ROWS, MarkdownBlock,
    blockquote_child_block_idx, footnote_child_block_idx, list_item_child_block_idx,
};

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

/// Scans all loaded `PreparedRow`s in render order to produce per-row match ordinals matching
/// `SelectableTextElement` paint order.
pub fn collect_row_find_matches(
    rows: &[Rc<PreparedRow>],
    expanded_code_blocks: &HashSet<SharedString>,
    expanded_work_groups: &AnimatedDisclosureSet,
    needle: FindNeedle<'_>,
) -> Vec<ChatFindMatch> {
    if needle.raw.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();

    for (row_index, row) in rows.iter().enumerate() {
        let mut ordinal = 0usize;

        match row.as_ref() {
            PreparedRow::UserMessage(user) => {
                push_text_matches(
                    &mut matches,
                    row_index,
                    &user.key,
                    &mut ordinal,
                    user.text.as_ref(),
                    needle,
                    None,
                    None,
                );
            }
            PreparedRow::AssistantMarkdown(assistant) => {
                for (block_idx, block) in assistant.blocks.iter().enumerate() {
                    scan_markdown_block(
                        &mut matches,
                        row_index,
                        &assistant.key,
                        &mut ordinal,
                        block_idx,
                        block,
                        expanded_code_blocks,
                        needle,
                    );
                }
            }
            PreparedRow::Notice(notice) => {
                push_text_matches(
                    &mut matches,
                    row_index,
                    &notice.key,
                    &mut ordinal,
                    notice.message.as_ref(),
                    needle,
                    None,
                    None,
                );
            }
            PreparedRow::QuestionAnswer(qa) => {
                for entry in &qa.entries {
                    push_text_matches(
                        &mut matches,
                        row_index,
                        &qa.key,
                        &mut ordinal,
                        &entry.question,
                        needle,
                        None,
                        None,
                    );

                    push_text_matches(
                        &mut matches,
                        row_index,
                        &qa.key,
                        &mut ordinal,
                        &entry.answer,
                        needle,
                        None,
                        None,
                    );
                }
            }
            PreparedRow::WorkGroup(work) => {
                let is_open = expanded_work_groups.is_open(&work.key);
                let expand_key = (!is_open).then(|| work.key.clone());

                for group in &work.semantic_groups {
                    for step in &group.steps {
                        if let WorkStep::Thought { text, .. } = step {
                            push_text_matches(
                                &mut matches,
                                row_index,
                                &work.key,
                                &mut ordinal,
                                text.as_ref(),
                                needle,
                                None,
                                expand_key.clone(),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }

    matches
}

#[allow(clippy::too_many_arguments)]
fn scan_markdown_block(
    matches: &mut Vec<ChatFindMatch>,
    row_index: usize,
    row_key: &SharedString,
    ordinal: &mut usize,
    block_idx: usize,
    block: &MarkdownBlock,
    expanded_code_blocks: &HashSet<SharedString>,
    needle: FindNeedle<'_>,
) {
    match block {
        MarkdownBlock::Heading { spans, .. } | MarkdownBlock::Paragraph(spans) => {
            push_text_matches(
                matches,
                row_index,
                row_key,
                ordinal,
                spans.text.as_ref(),
                needle,
                None,
                None,
            );
        }
        MarkdownBlock::CodeBlock {
            code,
            collapsed_preview,
            line_count,
            is_closed,
            ..
        } => {
            let block_key = SharedString::from(format!("{row_key}-code-{block_idx}"));
            let is_expanded = expanded_code_blocks.contains(&block_key);

            let is_collapsed =
                *is_closed && !is_expanded && *line_count > INITIAL_VISIBLE_CODE_LINES;

            if is_collapsed {
                let preview = collapsed_preview.as_deref().unwrap_or(code.as_ref());
                let preview_hits = find_substring_ranges_with_needle(preview, needle).len();
                let full_hits = find_substring_ranges_with_needle(code.as_ref(), needle).len();

                for idx in 0..full_hits {
                    let expand_code_block = (idx >= preview_hits).then(|| block_key.clone());

                    matches.push(ChatFindMatch {
                        row_index,
                        row_key: row_key.clone(),
                        ordinal_in_row: *ordinal,
                        expand_code_block,
                        expand_work_group: None,
                    });

                    *ordinal += 1;
                }
            } else {
                push_text_matches(
                    matches,
                    row_index,
                    row_key,
                    ordinal,
                    code.as_ref(),
                    needle,
                    None,
                    None,
                );
            }
        }
        MarkdownBlock::MathBlock { latex, .. } => {
            push_text_matches(
                matches,
                row_index,
                row_key,
                ordinal,
                latex.as_ref(),
                needle,
                None,
                None,
            );
        }
        MarkdownBlock::List { items, .. } => {
            for (item_idx, item) in items.iter().enumerate() {
                if !item.spans.is_empty() {
                    push_text_matches(
                        matches,
                        row_index,
                        row_key,
                        ordinal,
                        item.spans.text.as_ref(),
                        needle,
                        None,
                        None,
                    );
                }

                for (child_idx, child) in item.children.iter().enumerate() {
                    scan_markdown_block(
                        matches,
                        row_index,
                        row_key,
                        ordinal,
                        list_item_child_block_idx(block_idx, item_idx, child_idx),
                        child,
                        expanded_code_blocks,
                        needle,
                    );
                }
            }
        }
        MarkdownBlock::BlockQuote(children) => {
            for (child_idx, child) in children.iter().enumerate() {
                scan_markdown_block(
                    matches,
                    row_index,
                    row_key,
                    ordinal,
                    blockquote_child_block_idx(block_idx, child_idx),
                    child,
                    expanded_code_blocks,
                    needle,
                );
            }
        }
        MarkdownBlock::Table { headers, rows, .. } => {
            let table_key = SharedString::from(format!("{row_key}-table-{block_idx}"));
            let is_expanded = expanded_code_blocks.contains(&table_key);

            for header in headers {
                push_text_matches(
                    matches,
                    row_index,
                    row_key,
                    ordinal,
                    header.text.as_ref(),
                    needle,
                    None,
                    None,
                );
            }

            for (row_idx, row_cells) in rows.iter().enumerate() {
                let expand_key = (!is_expanded && row_idx >= INITIAL_VISIBLE_TABLE_ROWS)
                    .then(|| table_key.clone());

                for cell in row_cells {
                    push_text_matches(
                        matches,
                        row_index,
                        row_key,
                        ordinal,
                        cell.text.as_ref(),
                        needle,
                        expand_key.clone(),
                        None,
                    );
                }
            }
        }
        MarkdownBlock::Footnotes(items) => {
            for (item_idx, item) in items.iter().enumerate() {
                for (child_idx, child) in item.blocks.iter().enumerate() {
                    scan_markdown_block(
                        matches,
                        row_index,
                        row_key,
                        ordinal,
                        footnote_child_block_idx(block_idx, item_idx, child_idx),
                        child,
                        expanded_code_blocks,
                        needle,
                    );
                }
            }
        }
        MarkdownBlock::Image { .. } | MarkdownBlock::ThematicBreak => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn push_text_matches(
    matches: &mut Vec<ChatFindMatch>,
    row_index: usize,
    row_key: &SharedString,
    ordinal: &mut usize,
    text: &str,
    needle: FindNeedle<'_>,
    expand_code_block: Option<SharedString>,
    expand_work_group: Option<SharedString>,
) {
    let hit_count = find_substring_ranges_with_needle(text, needle).len();

    for _ in 0..hit_count {
        matches.push(ChatFindMatch {
            row_index,
            row_key: row_key.clone(),
            ordinal_in_row: *ordinal,
            expand_code_block: expand_code_block.clone(),
            expand_work_group: expand_work_group.clone(),
        });

        *ordinal += 1;
    }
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

        let mut matches = Vec::new();
        let mut ordinal = 0usize;

        let row_key = SharedString::new_static("row-math");
        let needle = FindNeedle::new("mc^2", Some("mc^2"), false);
        let expanded = HashSet::new();

        for (idx, block) in blocks.iter().enumerate() {
            scan_markdown_block(
                &mut matches,
                0,
                &row_key,
                &mut ordinal,
                idx,
                block,
                &expanded,
                needle,
            );
        }

        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].ordinal_in_row, 0);
        assert_eq!(matches[1].ordinal_in_row, 1);
    }
}
