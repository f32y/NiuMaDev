//! Shared display formatting, text truncation, and FNV-1a fingerprinting helpers.

use std::time::Duration;

/// 64-bit FNV-1a offset basis.
pub const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

const FNV_PRIME: u64 = 0x0100_0000_01b3;

/// Mixes `bytes` into an ongoing 64-bit FNV-1a hash state.
pub fn fnv_mix(state: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *state ^= u64::from(byte);
        *state = state.wrapping_mul(FNV_PRIME);
    }
}

/// Computes a 64-bit FNV-1a hash of `bytes`.
pub fn fnv_hash(bytes: &[u8]) -> u64 {
    let mut state = FNV_OFFSET_BASIS;
    fnv_mix(&mut state, bytes);
    state
}

/// Formats a byte count using compact binary-scaled labels (`512 B`, `12.4 KB`, `3.2 MB`).
pub fn format_byte_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a byte count using IEC units (`512 B`, `12.4 KiB`, `3.25 MiB`, `1.42 GiB`).
pub fn format_iec_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

    let value = bytes as f64;

    if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.2} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats token counts in compact notation (`850`, `1.2k`, `150k`, `1.5M`).
pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        format!("{tokens}")
    } else if tokens < 100_000 {
        let tenths = (tokens + 50) / 100;

        if tenths.is_multiple_of(10) {
            format!("{}k", tenths / 10)
        } else {
            format!("{}.{}k", tenths / 10, tenths % 10)
        }
    } else if tokens < 1_000_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else {
        let tenths = (tokens + 50_000) / 100_000;

        if tenths.is_multiple_of(10) {
            format!("{}M", tenths / 10)
        } else {
            format!("{}.{}M", tenths / 10, tenths % 10)
        }
    }
}

/// Formats an unsigned integer with ASCII thousands separators (e.g. `1,234,567`).
pub fn format_integer_grouped(value: u64) -> String {
    let raw = value.to_string();
    let len = raw.len();

    if len <= 3 {
        return raw;
    }

    let mut out = String::with_capacity(len + (len - 1) / 3);

    for (idx, ch) in raw.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }

    out
}

/// Formats an elapsed duration in compact human form (`<1s`, `14s`, `3m`, `1h 12m`).
pub fn format_elapsed_duration_ms(duration_ms: u64) -> String {
    let secs = duration_ms / 1000;

    if secs == 0 {
        "<1s".to_string()
    } else if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;

        if rem == 0 || mins >= 5 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    } else {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        format!("{hours}h {mins}m")
    }
}

/// Formats a sub-second-aware command duration (`120ms`, `1.2s`, `2m05s`).
pub fn format_subsec_duration(duration: Duration) -> String {
    let secs = duration.as_secs();

    if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs >= 1 {
        format!("{:.1}s", duration.as_secs_f32())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

/// Collapses contiguous Unicode whitespace runs into single ASCII spaces and trims both ends.
pub fn collapse_whitespace(text: &str) -> String {
    let mut output = String::with_capacity(text.len().min(256));
    let mut last_was_space = true;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                output.push(' ');
                last_was_space = true;
            }
        } else {
            output.push(ch);
            last_was_space = false;
        }
    }

    output.trim_end().to_string()
}

/// Collapses contiguous Unicode whitespace runs into single ASCII spaces, trims both ends,
/// and stops after collecting at most `max_chars` Unicode scalar values.
///
/// Matches `truncate_chars_plain(&collapse_whitespace(text), max_chars)` while avoiding
/// full-string scans and allocations on multi-megabyte inputs.
pub fn collapse_whitespace_truncated(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let mut output = String::with_capacity(text.len().min(max_chars.saturating_mul(4).min(256)));
    let mut last_was_space = true;
    let mut char_count = 0usize;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                if char_count >= max_chars {
                    break;
                }
                output.push(' ');
                char_count += 1;
                last_was_space = true;
            }
        } else {
            if char_count >= max_chars {
                break;
            }
            output.push(ch);
            char_count += 1;
            last_was_space = false;
        }
    }

    while output.ends_with(' ') {
        output.pop();
    }

    output
}

/// Core Unicode-scalar truncation helper returning the slice prefix up to `max_chars`
/// (`None` if `text` already fits within `max_chars`).
fn char_prefix_if_exceeds(text: &str, max_chars: usize) -> Option<&str> {
    text.char_indices()
        .nth(max_chars)
        .map(|(byte_idx, _)| &text[..byte_idx])
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `…` when truncated.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    match char_prefix_if_exceeds(text, max_chars) {
        None => text.to_string(),
        Some(prefix) => format!("{}…", prefix.trim_end()),
    }
}

/// Truncates `text` so the returned string (including the trailing `…`) is at most `max_chars`
/// Unicode scalar values.
pub fn truncate_chars_bounded(text: &str, max_chars: usize) -> String {
    if char_prefix_if_exceeds(text, max_chars).is_none() {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }

    let keep = max_chars.saturating_sub(1);
    let prefix = char_prefix_if_exceeds(text, keep).unwrap_or(text);
    format!("{}…", prefix.trim_end())
}

/// Truncates `text` to at most `max_chars` Unicode scalar values without appending an ellipsis.
pub fn truncate_chars_plain(text: &str, max_chars: usize) -> String {
    match char_prefix_if_exceeds(text, max_chars) {
        None => text.to_string(),
        Some(prefix) => prefix.trim_end().to_string(),
    }
}

/// Truncates `text` to at most `max_chars` Unicode scalar values, appending `"..."` when truncated.
pub fn truncate_chars_ascii_ellipsis(text: &str, max_chars: usize) -> String {
    match char_prefix_if_exceeds(text, max_chars) {
        None => text.to_string(),
        Some(prefix) => format!("{}...", prefix.trim_end()),
    }
}

/// Converts `raw` to a lowercase ASCII slug, collapsing non-alphanumeric runs to `sep` and
/// trimming leading or trailing separators.
pub fn slugify_ascii(raw: &str, sep: char) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = true;

    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !prev_sep {
            out.push(sep);
            prev_sep = true;
        }
    }

    out.trim_matches(sep).to_string()
}

/// Bounded variant of [`slugify_ascii`] capping the generated slug at `max_len` ASCII bytes and
/// falling back to `fallback` when the trimmed result is empty.
pub fn slugify_ascii_bounded(raw: &str, sep: char, max_len: usize, fallback: &str) -> String {
    let mut slug = slugify_ascii(raw, sep);

    if slug.len() > max_len {
        slug.truncate(max_len);
        slug = slug.trim_matches(sep).to_string();
    }

    if slug.is_empty() {
        fallback.to_string()
    } else {
        slug
    }
}

/// Formats a signed byte-count delta (`+1.2 KB`, `-512 B`).
pub fn format_byte_delta(delta: i64) -> String {
    let sign = if delta >= 0 { "+" } else { "-" };
    format!("{sign}{}", format_byte_size(delta.unsigned_abs()))
}

/// Computes an active or settled elapsed duration in milliseconds, returning `None` when no
/// start time is available or a settled duration is shorter than `min_settled_ms`.
pub fn resolve_active_or_settled_elapsed_ms(
    started_at_ms: u64,
    settled_at_ms: Option<u64>,
    duration_ms: Option<u64>,
    is_active: bool,
    now_ms: u64,
    min_settled_ms: u64,
) -> Option<u64> {
    if is_active {
        return (started_at_ms > 0).then(|| now_ms.saturating_sub(started_at_ms));
    }

    let elapsed = duration_ms.or_else(|| {
        settled_at_ms
            .filter(|&end| started_at_ms > 0 && end >= started_at_ms)
            .map(|end| end.saturating_sub(started_at_ms))
    })?;

    (elapsed >= min_settled_ms).then_some(elapsed)
}

/// Replaces any character outside `[A-Za-z0-9_-]` with `replacement`, preserving original case.
pub fn sanitize_ascii_ident(raw: &str, replacement: char) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                replacement
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_and_token_formatters_match_expected_ranges() {
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(2048), "2.0 KB");
        assert_eq!(format_byte_size(3 * 1024 * 1024), "3.0 MB");

        assert_eq!(format_iec_bytes(512), "512 B");
        assert_eq!(format_iec_bytes(1536), "1.5 KiB");
        assert_eq!(format_iec_bytes(2 * 1024 * 1024), "2.00 MiB");

        assert_eq!(format_compact_tokens(850), "850");
        assert_eq!(format_compact_tokens(1_240), "1.2k");
        assert_eq!(format_compact_tokens(150_000), "150k");
        assert_eq!(format_compact_tokens(1_500_000), "1.5M");

        assert_eq!(format_integer_grouped(0), "0");
        assert_eq!(format_integer_grouped(999), "999");
        assert_eq!(format_integer_grouped(1_000), "1,000");
        assert_eq!(format_integer_grouped(1_234_567), "1,234,567");
        assert_eq!(
            format_integer_grouped(u64::MAX),
            "18,446,744,073,709,551,615"
        );
    }

    #[test]
    fn duration_and_truncation_helpers_work_cleanly() {
        assert_eq!(format_elapsed_duration_ms(400), "<1s");
        assert_eq!(format_elapsed_duration_ms(14_000), "14s");
        assert_eq!(format_elapsed_duration_ms(185_000), "3m 5s");
        assert_eq!(format_elapsed_duration_ms(305_000), "5m");
        assert_eq!(format_elapsed_duration_ms(4_320_000), "1h 12m");

        assert_eq!(format_subsec_duration(Duration::from_millis(120)), "120ms");
        assert_eq!(format_subsec_duration(Duration::from_millis(1250)), "1.2s");
        assert_eq!(format_subsec_duration(Duration::from_secs(125)), "2m05s");

        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("hello world", 5), "hello…");

        assert_eq!(
            slugify_ascii("Claude 3.7 Sonnet!", '_'),
            "claude_3_7_sonnet"
        );
        assert_eq!(slugify_ascii("  ---  ", '-'), "");
        assert_eq!(sanitize_ascii_ident("srv/my.mcp:1", '-'), "srv-my-mcp-1");
    }

    #[test]
    fn collapse_whitespace_truncated_matches_unbounded_composition() {
        let cases = [
            "   hello    world   from   rust  ",
            "  \n\t  ",
            "你好\n\n  世界   测试",
            "a b c d e f",
            "   leading_only",
        ];

        for text in cases {
            for limit in [0, 1, 2, 5, 6, 7, 12, 64] {
                assert_eq!(
                    collapse_whitespace_truncated(text, limit),
                    truncate_chars_plain(&collapse_whitespace(text), limit),
                    "mismatch for text={text:?}, limit={limit}"
                );
            }
        }
    }
}
