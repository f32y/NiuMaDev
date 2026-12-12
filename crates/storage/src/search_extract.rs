//! Pure-Rust searchable text extraction and UTF-8-safe snippet highlighting for transcript items.

use std::ops::Range;

use nmd_protocol::chat::TranscriptItem;

use crate::records::HighlightedText;

/// Primary conversation text (user/assistant messages, artifacts, Q&A receipts, notices).
pub const SEARCH_TIER_PRIMARY: u8 = 0;

/// Secondary technical details (thoughts, tool calls, background tasks, subagents, plans).
pub const SEARCH_TIER_SECONDARY: u8 = 1;

const MAX_PRIMARY_TEXT_BYTES: usize = 64 * 1024;
const MAX_ARTIFACT_TEXT_BYTES: usize = 16 * 1024;
const MAX_NOTICE_TEXT_BYTES: usize = 8 * 1024;
const MAX_THOUGHT_TEXT_BYTES: usize = 16 * 1024;
const MAX_TOOL_TEXT_BYTES: usize = 8 * 1024;
const MAX_SECONDARY_TEXT_BYTES: usize = 8 * 1024;
const MAX_PLAN_TEXT_BYTES: usize = 4 * 1024;
const MAX_TOOL_IO_PART_BYTES: usize = 3 * 1024;

pub const DEFAULT_SNIPPET_MAX_CHARS: usize = 112;
const SNIPPET_LEAD_IN_CHARS: usize = 26;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedSearchDoc {
    pub tier: u8,
    pub text: String,
}

/// Extracts normalized searchable text and relevance tier from a `TranscriptItem`.
/// Returns `None` for items with no meaningful user-visible text.
pub fn extract_searchable_doc(item: &TranscriptItem) -> Option<ExtractedSearchDoc> {
    let (tier, raw, max_bytes) = match item {
        TranscriptItem::UserMessage(msg) => {
            let mut buf = String::new();

            push_segment(&mut buf, &msg.text);

            if let Some(refs) = &msg.references {
                for file_ref in refs {
                    push_segment(&mut buf, &file_ref.relative_path);
                }
            }

            (SEARCH_TIER_PRIMARY, buf, MAX_PRIMARY_TEXT_BYTES)
        }
        TranscriptItem::AssistantMessage(msg) => (
            SEARCH_TIER_PRIMARY,
            msg.text.trim().to_string(),
            MAX_PRIMARY_TEXT_BYTES,
        ),
        TranscriptItem::Artifact(artifact) => {
            let mut buf = String::new();

            push_segment(&mut buf, &artifact.title);

            if let Some(summary) = &artifact.summary {
                push_segment(&mut buf, summary);
            }

            if let Some(path) = &artifact.path {
                push_segment(&mut buf, path);
            }

            (SEARCH_TIER_PRIMARY, buf, MAX_ARTIFACT_TEXT_BYTES)
        }
        TranscriptItem::QuestionAnswer(qa) => {
            let mut buf = String::new();

            if let Some(title) = &qa.title {
                push_segment(&mut buf, title);
            }

            for entry in &qa.entries {
                push_segment(&mut buf, &entry.question);
                push_segment(&mut buf, &entry.answer);
            }

            (SEARCH_TIER_PRIMARY, buf, MAX_ARTIFACT_TEXT_BYTES)
        }
        TranscriptItem::Notice(notice) => (
            SEARCH_TIER_PRIMARY,
            notice.message.trim().to_string(),
            MAX_NOTICE_TEXT_BYTES,
        ),
        TranscriptItem::Thought(thought) => (
            SEARCH_TIER_SECONDARY,
            thought.text.trim().to_string(),
            MAX_THOUGHT_TEXT_BYTES,
        ),
        TranscriptItem::ToolCall(tool) => {
            let mut buf = String::new();

            push_segment(&mut buf, &tool.title);

            if !tool.name.eq_ignore_ascii_case(&tool.title) {
                push_segment(&mut buf, &tool.name);
            }

            for loc in &tool.locations {
                push_segment(&mut buf, &loc.path);
            }

            if let Some(input) = &tool.input_text {
                push_segment(&mut buf, truncate_utf8_bytes(input, MAX_TOOL_IO_PART_BYTES));
            }

            if let Some(output) = &tool.output_text {
                push_segment(
                    &mut buf,
                    truncate_utf8_bytes(output, MAX_TOOL_IO_PART_BYTES),
                );
            }

            (SEARCH_TIER_SECONDARY, buf, MAX_TOOL_TEXT_BYTES)
        }
        TranscriptItem::BackgroundTask(task) => {
            let mut buf = String::new();

            push_segment(&mut buf, &task.label);

            if let Some(command) = &task.command {
                push_segment(&mut buf, command);
            }

            if let Some(summary) = &task.summary {
                push_segment(&mut buf, summary);
            }

            if let Some(error) = &task.error {
                push_segment(&mut buf, error);
            }

            (SEARCH_TIER_SECONDARY, buf, MAX_SECONDARY_TEXT_BYTES)
        }
        TranscriptItem::Subagent(sub) => {
            let mut buf = String::new();

            push_segment(&mut buf, &sub.summary.label);

            if let Some(last_msg) = &sub.summary.last_message {
                push_segment(&mut buf, last_msg);
            }

            if let Some(error) = &sub.summary.error {
                push_segment(&mut buf, error);
            }

            (SEARCH_TIER_SECONDARY, buf, MAX_SECONDARY_TEXT_BYTES)
        }
        TranscriptItem::TurnStatus(status) => {
            let mut buf = String::new();

            if let Some(plan) = &status.plan {
                for step in plan {
                    push_segment(&mut buf, &step.content);
                }
            }

            (SEARCH_TIER_SECONDARY, buf, MAX_PLAN_TEXT_BYTES)
        }
    };

    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    let capped = truncate_utf8_bytes(trimmed, max_bytes).to_string();

    Some(ExtractedSearchDoc { tier, text: capped })
}

/// Decodes a persisted `transcript_items.payload_json` row and extracts its searchable document.
pub fn extract_searchable_doc_from_json(payload_json: &str) -> Option<ExtractedSearchDoc> {
    let item: TranscriptItem = serde_json::from_str(payload_json).ok()?;

    extract_searchable_doc(&item)
}

/// Splits a raw user query into deduplicated non-empty lowercase terms.
pub fn tokenize_query_terms(raw_query: &str) -> Vec<String> {
    let mut terms = Vec::new();

    for token in raw_query.split_whitespace() {
        let lowered = token.to_lowercase();

        if !lowered.is_empty() && !terms.contains(&lowered) {
            terms.push(lowered);
        }
    }

    terms
}

/// Returns `true` when `text` contains every lowercase term in `terms` (Unicode case-insensitive).
pub fn text_matches_all_terms(text: &str, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }

    let lowered = text.to_lowercase();

    terms.iter().all(|term| lowered.contains(term.as_str()))
}

/// Finds all case-insensitive occurrences of `terms` in `text`, returning sorted, non-overlapping
/// UTF-8 byte ranges valid for indexing into `text`.
pub fn find_all_match_ranges(text: &str, terms: &[String]) -> Vec<Range<usize>> {
    if text.is_empty() || terms.is_empty() {
        return Vec::new();
    }

    let lowered = text.to_lowercase();
    let direct_byte_map = lowered.len() == text.len();

    // Precompute lowered-byte -> original-byte mapping only when Unicode case folding changes byte lengths.
    let byte_map: Vec<(usize, usize)> = if direct_byte_map {
        Vec::new()
    } else {
        let mut map = Vec::with_capacity(lowered.len() + 1);

        for (orig_start, ch) in text.char_indices() {
            let orig_end = orig_start + ch.len_utf8();
            let lower_len: usize = ch.to_lowercase().map(char::len_utf8).sum();

            for _ in 0..lower_len {
                map.push((orig_start, orig_end));
            }
        }

        map
    };

    let mut ranges: Vec<Range<usize>> = Vec::new();

    for term in terms {
        if term.is_empty() {
            continue;
        }

        let mut search_from = 0usize;

        while search_from < lowered.len() {
            let Some(rel_start) = lowered[search_from..].find(term.as_str()) else {
                break;
            };

            let match_start = search_from + rel_start;
            let match_end = match_start + term.len();

            if direct_byte_map {
                if text.is_char_boundary(match_start) && text.is_char_boundary(match_end) {
                    ranges.push(match_start..match_end);
                }
            } else if match_start < byte_map.len() && match_end > 0 && match_end <= byte_map.len() {
                let orig_start = byte_map[match_start].0;
                let orig_end = byte_map[match_end - 1].1;

                if orig_start < orig_end
                    && text.is_char_boundary(orig_start)
                    && text.is_char_boundary(orig_end)
                {
                    ranges.push(orig_start..orig_end);
                }
            }

            // Advance by at least one UTF-8 character to avoid infinite loops on zero-width edge cases.
            let step = lowered[match_start..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);

            search_from = match_end.max(match_start + step);
        }
    }

    merge_overlapping_ranges(ranges)
}

/// Highlights all matches of `terms` within `text` without truncating `text`.
pub fn highlight_text(text: &str, terms: &[String]) -> HighlightedText {
    HighlightedText {
        text: text.to_string(),
        match_ranges: find_all_match_ranges(text, terms),
    }
}

/// Collapses newlines/excess whitespace into single spaces and extracts a balanced window centered
/// around the first match, returning UTF-8 byte ranges for all matches inside the resulting snippet.
pub fn extract_highlighted_snippet(
    text: &str,
    terms: &[String],
    max_chars: usize,
) -> HighlightedText {
    let normalized = collapse_whitespace(text);

    if normalized.is_empty() {
        return HighlightedText::plain(String::new());
    }

    let safe_max = max_chars.max(20);
    let all_matches = find_all_match_ranges(&normalized, terms);

    let Some(first_match) = all_matches.first() else {
        return HighlightedText::plain(truncate_chars_with_ellipsis(&normalized, safe_max));
    };

    let char_offsets: Vec<usize> = normalized
        .char_indices()
        .map(|(byte_idx, _)| byte_idx)
        .collect();

    let total_chars = char_offsets.len();

    if total_chars <= safe_max {
        return HighlightedText {
            text: normalized,
            match_ranges: all_matches,
        };
    }

    let match_start_char = char_offsets
        .binary_search(&first_match.start)
        .unwrap_or_else(|idx| idx.saturating_sub(1));

    let window_start_char = if match_start_char <= SNIPPET_LEAD_IN_CHARS {
        0
    } else {
        (match_start_char - SNIPPET_LEAD_IN_CHARS).min(total_chars.saturating_sub(safe_max))
    };

    let window_end_char = (window_start_char + safe_max).min(total_chars);

    let slice_start_byte = char_offsets[window_start_char];

    let slice_end_byte = if window_end_char < total_chars {
        char_offsets[window_end_char]
    } else {
        normalized.len()
    };

    let has_leading_ellipsis = window_start_char > 0;
    let has_trailing_ellipsis = window_end_char < total_chars;

    let mut snippet = String::with_capacity(
        (slice_end_byte - slice_start_byte)
            + usize::from(has_leading_ellipsis) * 3
            + usize::from(has_trailing_ellipsis) * 3,
    );

    if has_leading_ellipsis {
        snippet.push_str("...");
    }

    snippet.push_str(&normalized[slice_start_byte..slice_end_byte]);

    if has_trailing_ellipsis {
        snippet.push_str("...");
    }

    let match_ranges = find_all_match_ranges(&snippet, terms);

    HighlightedText {
        text: snippet,
        match_ranges,
    }
}

/// Builds a clean single-line preview snippet without query highlighting.
pub fn build_preview_snippet(text: &str, max_chars: usize) -> String {
    let normalized = collapse_whitespace(text);

    truncate_chars_with_ellipsis(&normalized, max_chars.max(16))
}

fn push_segment(buf: &mut String, segment: &str) {
    let trimmed = segment.trim();

    if trimmed.is_empty() {
        return;
    }

    if !buf.is_empty() {
        buf.push('\n');
    }

    buf.push_str(trimmed);
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }

    let mut end = max_bytes;

    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }

    &text[..end]
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(512));
    let mut prev_space = true;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');

                prev_space = true;
            }
        } else {
            out.push(ch);

            prev_space = false;
        }
    }

    if out.ends_with(' ') {
        out.pop();
    }

    out
}

fn truncate_chars_with_ellipsis(text: &str, max_chars: usize) -> String {
    let mut chars = text.char_indices();

    if let Some((byte_idx, _)) = chars.nth(max_chars) {
        let mut out = String::with_capacity(byte_idx + 3);

        out.push_str(&text[..byte_idx]);
        out.push_str("...");

        out
    } else {
        text.to_string()
    }
}

fn merge_overlapping_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    if ranges.len() <= 1 {
        return ranges;
    }

    ranges.sort_by_key(|r| (r.start, r.end));

    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());

    for range in ranges {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);

            continue;
        }

        merged.push(range);
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_english_substrings_and_cjk_safely() {
        let terms = tokenize_query_terms("Test 测试");
        let text = "运行 TestFlight 与 macOS 测试编译警告检查";
        let hl = highlight_text(text, &terms);

        assert_eq!(hl.match_ranges.len(), 2);
        assert_eq!(&hl.text[hl.match_ranges[0].clone()], "Test");
        assert_eq!(&hl.text[hl.match_ranges[1].clone()], "测试");
    }

    #[test]
    fn extracts_centered_snippet_with_ellipsis_and_valid_ranges() {
        let long = "a".repeat(80)
            + " Waiting for R1 clippy and `nmd_app --tests` compile check "
            + &"b".repeat(80);

        let terms = tokenize_query_terms("test");
        let snippet = extract_highlighted_snippet(&long, &terms, 72);

        assert!(snippet.text.starts_with("..."));
        assert!(snippet.text.ends_with("..."));
        assert_eq!(snippet.match_ranges.len(), 1);
        assert_eq!(
            &snippet.text[snippet.match_ranges[0].clone()].to_lowercase(),
            "test"
        );
    }

    #[test]
    fn handles_unicode_case_folding_length_changes_without_panic() {
        // Turkish capital dotted I ('İ', 2 bytes) lowercases to "i\u{307}" (3 bytes).
        let text = "İstanbul test case";
        let terms = tokenize_query_terms("test");
        let hl = highlight_text(text, &terms);

        assert_eq!(hl.match_ranges.len(), 1);
        assert_eq!(&hl.text[hl.match_ranges[0].clone()], "test");
    }
}
