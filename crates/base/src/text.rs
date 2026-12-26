//! Unicode-safe substring search and CJK classification helpers.

use std::ops::Range;

/// Finds all non-overlapping exact occurrences of `needle` in `haystack`.
pub fn find_exact_ranges(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    if haystack.is_empty() || needle.is_empty() {
        return Vec::new();
    }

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

/// Finds all case-insensitive occurrences of pre-lowercased `lowered_terms` in `text`, returning
/// valid UTF-8 byte ranges in `text` even when Unicode case folding changes byte lengths.
///
/// When a single term is passed, ranges are returned in left-to-right non-overlapping order;
/// when multiple terms are passed, callers may merge overlapping ranges as needed.
pub fn find_case_insensitive_ranges(text: &str, lowered_terms: &[&str]) -> Vec<Range<usize>> {
    if text.is_empty() || lowered_terms.is_empty() {
        return Vec::new();
    }

    let lowered = text.to_lowercase();
    let direct_byte_map = lowered.len() == text.len();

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

    let mut ranges = Vec::new();

    for &term in lowered_terms {
        if term.is_empty() {
            continue;
        }

        for lower_range in find_exact_ranges(&lowered, term) {
            if direct_byte_map {
                if text.is_char_boundary(lower_range.start)
                    && text.is_char_boundary(lower_range.end)
                {
                    ranges.push(lower_range);
                }
            } else if lower_range.start < byte_map.len()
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
    }

    ranges
}

/// Returns whether `ch` belongs to a CJK ideograph, Kana, or Hangul block.
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_insensitive_search_handles_unicode_expansion() {
        // Turkish capital I with dot expands from 2 bytes to 3 bytes when lowercased.
        let text = "A \u{0130}stanbul B";
        let needle = "\u{0130}stanbul".to_lowercase();
        let ranges = find_case_insensitive_ranges(text, &[needle.as_str()]);
        assert_eq!(ranges.len(), 1);
        assert_eq!(&text[ranges[0].clone()], "\u{0130}stanbul");
    }

    #[test]
    fn cjk_classification_covers_han_kana_and_hangul() {
        assert!(is_cjk('中'));
        assert!(is_cjk('あ'));
        assert!(is_cjk('한'));
        assert!(!is_cjk('A'));
    }
}
