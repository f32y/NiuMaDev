//! Precomputes compact unified diff hunks in the runtime before diffs are persisted or published.

use std::iter::Copied;
use std::ops::Range;
use std::slice;

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};
use nmd_protocol::chat::{PrecomputedToolDiff, ToolDiff, ToolDiffChangeKind, ToolDiffHunk};
use nmd_protocol::path::normalize_local_path;

/// Upper bound per side on raw file input fed into `imara-diff` to prevent OOM on huge blobs.
pub const MAX_RAW_DIFF_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// Context lines retained around each changed hunk.
pub const DIFF_CONTEXT_LINES: usize = 3;

/// Maximum number of preview lines stored across all precomputed hunks for one file.
pub const MAX_PRECOMPUTED_DIFF_LINES: usize = 4_000;

/// Maximum serialized text bytes stored across all precomputed hunks for one file.
pub const MAX_PRECOMPUTED_DIFF_BYTES: usize = 512 * 1024;

const MAX_PRECOMPUTED_LINE_BYTES: usize = 16 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const FALLBACK_HASH_PREFIX_BYTES: usize = 4 * 1024;
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

struct StrSliceSource<'a>(&'a [&'a str]);

impl<'a> TokenSource for StrSliceSource<'a> {
    type Token = &'a str;

    type Tokenizer = Copied<slice::Iter<'a, &'a str>>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.iter().copied()
    }

    fn estimate_tokens(&self) -> u32 {
        self.0.len().min(u32::MAX as usize) as u32
    }
}

struct RawHunk {
    before: Range<usize>,
    after: Range<usize>,
}

/// Computes `imara-diff` hunks from full `raw_old` and `raw_new` file contents and stores only the
/// bounded hunks on the returned `ToolDiff`, dropping raw file bodies.
pub fn build_precomputed_tool_diff(
    path: String,
    raw_old: Option<&str>,
    raw_new: &str,
    explicit_change_kind: Option<ToolDiffChangeKind>,
    upstream_truncated: bool,
) -> ToolDiff {
    let path = normalize_local_path(&path);

    let inferred_kind = match raw_old {
        None => ToolDiffChangeKind::Added,
        Some("") if !raw_new.is_empty() => ToolDiffChangeKind::Added,
        Some(old) if !old.is_empty() && raw_new.is_empty() => ToolDiffChangeKind::Deleted,
        _ => ToolDiffChangeKind::Edited,
    };

    let change_kind = explicit_change_kind.unwrap_or(inferred_kind);

    let old_too_large = raw_old.is_some_and(|val| val.len() > MAX_RAW_DIFF_INPUT_BYTES);
    let new_too_large = raw_new.len() > MAX_RAW_DIFF_INPUT_BYTES;
    let is_binary = raw_old.is_some_and(looks_binary) || looks_binary(raw_new);

    if old_too_large || new_too_large || is_binary {
        let content_hash = hash_fallback_summary(&path, change_kind, raw_old, raw_new);

        return ToolDiff {
            path,
            old_text: None,
            new_text: String::new(),
            change_kind: Some(change_kind),
            truncated: Some(true),
            precomputed: Some(PrecomputedToolDiff {
                added: 0,
                deleted: 0,
                content_hash,
                hunks: Vec::new(),
            }),
        };
    }

    let old_lines = raw_old.map(split_lines).unwrap_or_default();
    let new_lines = split_lines(raw_new);

    let (total_added, total_deleted, hunks, hunks_truncated) =
        compute_hunks(&old_lines, &new_lines);

    let truncated = upstream_truncated || hunks_truncated;
    let added = clamp_u32(total_added);
    let deleted = clamp_u32(total_deleted);
    let content_hash = hash_precomputed(&path, change_kind, truncated, added, deleted, &hunks);

    ToolDiff {
        path,
        old_text: None,
        new_text: String::new(),
        change_kind: Some(change_kind),
        truncated: truncated.then_some(true),
        precomputed: Some(PrecomputedToolDiff {
            added,
            deleted,
            content_hash,
            hunks,
        }),
    }
}

/// Parses a preformatted unified diff string (such as Codex `fileChange` patches) into compact
/// precomputed hunks, falling back to full-content diffing when no `@@` hunk headers are present.
pub fn build_precomputed_unified_diff(
    path: String,
    raw_diff: &str,
    change_kind: ToolDiffChangeKind,
) -> ToolDiff {
    let path = normalize_local_path(&path);

    if raw_diff.is_empty() {
        let content_hash = hash_precomputed(&path, change_kind, false, 0, 0, &[]);

        return ToolDiff {
            path,
            old_text: None,
            new_text: String::new(),
            change_kind: Some(change_kind),
            truncated: None,
            precomputed: Some(PrecomputedToolDiff {
                added: 0,
                deleted: 0,
                content_hash,
                hunks: Vec::new(),
            }),
        };
    }

    if raw_diff.len() > MAX_RAW_DIFF_INPUT_BYTES || looks_binary(raw_diff) {
        let content_hash = hash_fallback_summary(&path, change_kind, None, raw_diff);

        return ToolDiff {
            path,
            old_text: None,
            new_text: String::new(),
            change_kind: Some(change_kind),
            truncated: Some(true),
            precomputed: Some(PrecomputedToolDiff {
                added: 0,
                deleted: 0,
                content_hash,
                hunks: Vec::new(),
            }),
        };
    }

    if let Some((total_added, total_deleted, hunks, hunks_truncated)) =
        parse_unified_diff_hunks(raw_diff)
    {
        let added = clamp_u32(total_added);
        let deleted = clamp_u32(total_deleted);

        let content_hash =
            hash_precomputed(&path, change_kind, hunks_truncated, added, deleted, &hunks);

        return ToolDiff {
            path,
            old_text: None,
            new_text: String::new(),
            change_kind: Some(change_kind),
            truncated: hunks_truncated.then_some(true),
            precomputed: Some(PrecomputedToolDiff {
                added,
                deleted,
                content_hash,
                hunks,
            }),
        };
    }

    match change_kind {
        ToolDiffChangeKind::Added => build_precomputed_tool_diff(
            path,
            None,
            raw_diff,
            Some(ToolDiffChangeKind::Added),
            false,
        ),
        ToolDiffChangeKind::Deleted => build_precomputed_tool_diff(
            path,
            Some(raw_diff),
            "",
            Some(ToolDiffChangeKind::Deleted),
            false,
        ),
        ToolDiffChangeKind::Edited => build_precomputed_tool_diff(
            path,
            None,
            raw_diff,
            Some(ToolDiffChangeKind::Edited),
            false,
        ),
    }
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }

    text.lines().collect()
}

fn looks_binary(text: &str) -> bool {
    text.as_bytes()
        .iter()
        .take(BINARY_SNIFF_BYTES)
        .any(|&byte| byte == 0)
}

fn clamp_u32(value: usize) -> u32 {
    value.min(u32::MAX as usize) as u32
}

fn compute_hunks(
    old_lines: &[&str],
    new_lines: &[&str],
) -> (usize, usize, Vec<ToolDiffHunk>, bool) {
    let input = InternedInput::new(StrSliceSource(old_lines), StrSliceSource(new_lines));

    let mut diff = Diff::compute(Algorithm::Histogram, &input);

    diff.postprocess_lines(&input);

    let raw_hunks: Vec<RawHunk> = diff
        .hunks()
        .map(|hunk| RawHunk {
            before: hunk.before.start as usize..hunk.before.end as usize,
            after: hunk.after.start as usize..hunk.after.end as usize,
        })
        .collect();

    let mut total_added = 0usize;
    let mut total_deleted = 0usize;

    for hunk in &raw_hunks {
        total_deleted += hunk.before.len();
        total_added += hunk.after.len();
    }

    if raw_hunks.is_empty() {
        return (0, 0, Vec::new(), false);
    }

    // Group adjacent hunks whose unchanged gap fits within double the context window.
    let mut groups: Vec<Vec<usize>> = Vec::new();

    for (idx, hunk) in raw_hunks.iter().enumerate() {
        if let Some(last_group) = groups.last_mut()
            && let Some(&prev_idx) = last_group.last()
        {
            let prev = &raw_hunks[prev_idx];
            let gap = hunk.before.start.saturating_sub(prev.before.end);

            if gap <= DIFF_CONTEXT_LINES * 2 {
                last_group.push(idx);

                continue;
            }
        }

        groups.push(vec![idx]);
    }

    let mut hunks = Vec::with_capacity(groups.len());
    let mut stored_lines = 0usize;
    let mut stored_bytes = 0usize;
    let mut truncated = false;
    let mut prev_old_end = 0usize;

    for (group_idx, group) in groups.iter().enumerate() {
        let first = &raw_hunks[group[0]];
        let last = &raw_hunks[*group.last().expect("non-empty hunk group")];

        let group_old_start = first.before.start.saturating_sub(DIFF_CONTEXT_LINES);
        let group_new_start = first.after.start.saturating_sub(DIFF_CONTEXT_LINES);
        let group_old_end = (last.before.end + DIFF_CONTEXT_LINES).min(old_lines.len());
        let group_new_end = (last.after.end + DIFF_CONTEXT_LINES).min(new_lines.len());

        let omitted = group_old_start.saturating_sub(prev_old_end);
        let old_count = group_old_end.saturating_sub(group_old_start);
        let new_count = group_new_end.saturating_sub(group_new_start);

        let header_old_start = if old_count == 0 {
            group_old_start
        } else {
            group_old_start + 1
        };

        let header_new_start = if new_count == 0 {
            group_new_start
        } else {
            group_new_start + 1
        };

        let needs_separator = group_idx > 0 || omitted > 0;

        if needs_separator {
            if stored_lines >= MAX_PRECOMPUTED_DIFF_LINES
                || stored_bytes >= MAX_PRECOMPUTED_DIFF_BYTES
            {
                truncated = true;

                break;
            }

            stored_lines += 1;
        }

        let mut hunk_lines = Vec::new();
        let mut old_cursor = group_old_start;
        let mut new_cursor = group_new_start;
        let mut budget_hit = false;

        'group_body: {
            for &hunk_idx in group {
                let hunk = &raw_hunks[hunk_idx];

                while old_cursor < hunk.before.start && new_cursor < hunk.after.start {
                    if !push_prefixed_line(
                        ' ',
                        old_lines[old_cursor],
                        &mut hunk_lines,
                        &mut stored_lines,
                        &mut stored_bytes,
                        &mut truncated,
                    ) {
                        budget_hit = true;

                        break 'group_body;
                    }

                    old_cursor += 1;
                    new_cursor += 1;
                }

                for idx in hunk.before.clone() {
                    if !push_prefixed_line(
                        '-',
                        old_lines[idx],
                        &mut hunk_lines,
                        &mut stored_lines,
                        &mut stored_bytes,
                        &mut truncated,
                    ) {
                        budget_hit = true;

                        break 'group_body;
                    }
                }

                for idx in hunk.after.clone() {
                    if !push_prefixed_line(
                        '+',
                        new_lines[idx],
                        &mut hunk_lines,
                        &mut stored_lines,
                        &mut stored_bytes,
                        &mut truncated,
                    ) {
                        budget_hit = true;

                        break 'group_body;
                    }
                }

                old_cursor = hunk.before.end;
                new_cursor = hunk.after.end;
            }

            while old_cursor < group_old_end && new_cursor < group_new_end {
                if !push_prefixed_line(
                    ' ',
                    old_lines[old_cursor],
                    &mut hunk_lines,
                    &mut stored_lines,
                    &mut stored_bytes,
                    &mut truncated,
                ) {
                    budget_hit = true;

                    break 'group_body;
                }

                old_cursor += 1;
                new_cursor += 1;
            }
        }

        if !hunk_lines.is_empty() {
            hunks.push(ToolDiffHunk {
                old_start: clamp_u32(header_old_start),
                old_count: clamp_u32(old_count),
                new_start: clamp_u32(header_new_start),
                new_count: clamp_u32(new_count),
                omitted_before: clamp_u32(omitted),
                lines: hunk_lines,
            });
        }

        prev_old_end = group_old_end;

        if budget_hit {
            break;
        }
    }

    (total_added, total_deleted, hunks, truncated)
}

fn parse_unified_diff_hunks(raw_diff: &str) -> Option<(usize, usize, Vec<ToolDiffHunk>, bool)> {
    let mut saw_hunk_header = false;
    let mut total_added = 0usize;
    let mut total_deleted = 0usize;
    let mut hunks: Vec<ToolDiffHunk> = Vec::new();
    let mut current: Option<ToolDiffHunk> = None;
    let mut prev_old_next = 1u32;
    let mut stored_lines = 0usize;
    let mut stored_bytes = 0usize;
    let mut truncated = false;
    let mut accept_lines = true;

    for raw_line in raw_diff.lines() {
        if let Some((old_start, old_count, new_start, new_count)) = parse_hunk_header(raw_line) {
            saw_hunk_header = true;

            if let Some(done) = current.take()
                && !done.lines.is_empty()
            {
                hunks.push(done);
            }

            let omitted_before = if old_count == 0 {
                if old_start == 0 {
                    0
                } else {
                    old_start.saturating_add(1).saturating_sub(prev_old_next)
                }
            } else {
                old_start.saturating_sub(prev_old_next)
            };

            prev_old_next = if old_count == 0 {
                if old_start == 0 {
                    prev_old_next
                } else {
                    old_start.saturating_add(1)
                }
            } else {
                old_start.saturating_add(old_count)
            };

            let needs_separator = !hunks.is_empty() || omitted_before > 0;

            if accept_lines && needs_separator {
                if stored_lines >= MAX_PRECOMPUTED_DIFF_LINES
                    || stored_bytes >= MAX_PRECOMPUTED_DIFF_BYTES
                {
                    truncated = true;
                    accept_lines = false;
                } else {
                    stored_lines += 1;
                }
            }

            if accept_lines {
                current = Some(ToolDiffHunk {
                    old_start,
                    old_count,
                    new_start,
                    new_count,
                    omitted_before,
                    lines: Vec::new(),
                });
            }

            continue;
        }

        if !saw_hunk_header {
            continue;
        }

        if raw_line.starts_with("\\ ") {
            continue;
        }

        let (prefix, body) = match raw_line.as_bytes().first().copied() {
            Some(b'+') => {
                total_added += 1;

                ('+', &raw_line[1..])
            }
            Some(b'-') => {
                total_deleted += 1;

                ('-', &raw_line[1..])
            }
            Some(b' ') => (' ', &raw_line[1..]),
            None => (' ', ""),
            _ => continue,
        };

        if accept_lines
            && let Some(hunk) = current.as_mut()
            && !push_prefixed_line(
                prefix,
                body,
                &mut hunk.lines,
                &mut stored_lines,
                &mut stored_bytes,
                &mut truncated,
            )
        {
            accept_lines = false;
        }
    }

    if let Some(done) = current.take()
        && !done.lines.is_empty()
    {
        hunks.push(done);
    }

    saw_hunk_header.then_some((total_added, total_deleted, hunks, truncated))
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let (old_part, new_part) = range_spec.split_once(" +")?;

    let (old_start, old_count) = parse_hunk_range(old_part)?;
    let (new_start, new_count) = parse_hunk_range(new_part)?;

    Some((old_start, old_count, new_start, new_count))
}

fn parse_hunk_range(spec: &str) -> Option<(u32, u32)> {
    match spec.split_once(',') {
        Some((start_str, count_str)) => {
            let start = start_str.parse::<u32>().ok()?;
            let count = count_str.parse::<u32>().ok()?;

            Some((start, count))
        }
        None => {
            let start = spec.parse::<u32>().ok()?;

            Some((start, 1))
        }
    }
}

fn push_prefixed_line(
    prefix: char,
    text: &str,
    out: &mut Vec<String>,
    stored_lines: &mut usize,
    stored_bytes: &mut usize,
    truncated: &mut bool,
) -> bool {
    if *stored_lines >= MAX_PRECOMPUTED_DIFF_LINES || *stored_bytes >= MAX_PRECOMPUTED_DIFF_BYTES {
        *truncated = true;

        return false;
    }

    let formatted = if text.len() > MAX_PRECOMPUTED_LINE_BYTES {
        *truncated = true;

        let mut end = MAX_PRECOMPUTED_LINE_BYTES;

        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }

        let mut line = String::with_capacity(end + 4);

        line.push(prefix);
        line.push_str(&text[..end]);
        line.push_str("...");

        line
    } else {
        let mut line = String::with_capacity(text.len() + 1);

        line.push(prefix);
        line.push_str(text);

        line
    };

    *stored_lines += 1;
    *stored_bytes = stored_bytes.saturating_add(formatted.len());

    out.push(formatted);

    true
}

fn hash_precomputed(
    path: &str,
    change_kind: ToolDiffChangeKind,
    truncated: bool,
    added: u32,
    deleted: u32,
    hunks: &[ToolDiffHunk],
) -> u64 {
    let mut state = FNV_OFFSET_BASIS;

    fnv_mix(&mut state, path.as_bytes());

    fnv_mix(
        &mut state,
        &[0xff, change_kind_tag(change_kind), u8::from(truncated)],
    );

    fnv_mix(&mut state, &added.to_le_bytes());
    fnv_mix(&mut state, &deleted.to_le_bytes());
    fnv_mix(&mut state, &(hunks.len() as u64).to_le_bytes());

    for hunk in hunks {
        fnv_mix(&mut state, &hunk.old_start.to_le_bytes());
        fnv_mix(&mut state, &hunk.old_count.to_le_bytes());
        fnv_mix(&mut state, &hunk.new_start.to_le_bytes());
        fnv_mix(&mut state, &hunk.new_count.to_le_bytes());
        fnv_mix(&mut state, &hunk.omitted_before.to_le_bytes());

        for line in &hunk.lines {
            fnv_mix(&mut state, line.as_bytes());
            fnv_mix(&mut state, &[0x0a]);
        }

        fnv_mix(&mut state, &[0xfe]);
    }

    state
}

fn hash_fallback_summary(
    path: &str,
    change_kind: ToolDiffChangeKind,
    raw_old: Option<&str>,
    raw_new: &str,
) -> u64 {
    let mut state = FNV_OFFSET_BASIS;

    fnv_mix(&mut state, path.as_bytes());
    fnv_mix(&mut state, &[0xfd, change_kind_tag(change_kind)]);

    if let Some(old) = raw_old {
        fnv_mix(&mut state, &[1]);
        fnv_mix(&mut state, &(old.len() as u64).to_le_bytes());

        let prefix_len = old.len().min(FALLBACK_HASH_PREFIX_BYTES);

        fnv_mix(&mut state, &old.as_bytes()[..prefix_len]);
    } else {
        fnv_mix(&mut state, &[0]);
    }

    fnv_mix(&mut state, &(raw_new.len() as u64).to_le_bytes());

    let new_prefix_len = raw_new.len().min(FALLBACK_HASH_PREFIX_BYTES);

    fnv_mix(&mut state, &raw_new.as_bytes()[..new_prefix_len]);

    state
}

fn change_kind_tag(kind: ToolDiffChangeKind) -> u8 {
    match kind {
        ToolDiffChangeKind::Added => 1,
        ToolDiffChangeKind::Edited => 2,
        ToolDiffChangeKind::Deleted => 3,
    }
}

fn fnv_mix(state: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *state ^= u64::from(byte);
        *state = state.wrapping_mul(FNV_PRIME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_file_tail_edit_produces_exact_hunk_without_truncation() {
        let mut old_lines = Vec::with_capacity(4_000);

        for idx in 1..=4_000 {
            old_lines.push(format!(
                "pub const LINE_{idx:04}: &str = \"padding_content_for_large_source_file_{idx:04}\";"
            ));
        }

        let old_text = old_lines.join("\n");

        assert!(
            old_text.len() > 250_000,
            "fixture must exceed old 96K prefix limit"
        );

        let mut new_lines = old_lines.clone();

        new_lines[3_950] = "pub const LINE_3951: &str = \"updated_tail_value\";".to_string();

        new_lines.insert(
            3_951,
            "pub const LINE_EXTRA: &str = \"inserted\";".to_string(),
        );

        let new_text = new_lines.join("\n");

        let diff = build_precomputed_tool_diff(
            "src/huge_module.rs".to_string(),
            Some(&old_text),
            &new_text,
            None,
            false,
        );

        assert_eq!(diff.old_text, None);
        assert!(diff.new_text.is_empty());
        assert_eq!(diff.change_kind, Some(ToolDiffChangeKind::Edited));
        assert_eq!(diff.truncated, None);

        let pre = diff.precomputed.expect("precomputed diff must be present");

        assert_eq!(pre.added, 2);
        assert_eq!(pre.deleted, 1);
        assert_eq!(pre.hunks.len(), 1);

        let hunk = &pre.hunks[0];

        assert_eq!(hunk.old_start, 3_948);
        assert_eq!(hunk.old_count, 7);
        assert_eq!(hunk.new_start, 3_948);
        assert_eq!(hunk.new_count, 8);
        assert_eq!(hunk.omitted_before, 3_947);
        assert!(
            hunk.lines
                .iter()
                .any(|l| l.starts_with("-pub const LINE_3951"))
        );
        assert!(
            hunk.lines
                .iter()
                .any(|l| l == "+pub const LINE_3951: &str = \"updated_tail_value\";")
        );
        assert!(
            hunk.lines
                .iter()
                .any(|l| l == "+pub const LINE_EXTRA: &str = \"inserted\";")
        );
    }

    #[test]
    fn huge_addition_caps_stored_lines_while_preserving_total_stats() {
        let new_text = (1..=6_000)
            .map(|idx| format!("line {idx}"))
            .collect::<Vec<_>>()
            .join("\n");

        let diff = build_precomputed_tool_diff(
            "src/generated.rs".to_string(),
            None,
            &new_text,
            None,
            false,
        );

        assert_eq!(diff.old_text, None);
        assert!(diff.new_text.is_empty());
        assert_eq!(diff.change_kind, Some(ToolDiffChangeKind::Added));
        assert_eq!(diff.truncated, Some(true));

        let pre = diff.precomputed.expect("precomputed diff must exist");

        assert_eq!(pre.added, 6_000);
        assert_eq!(pre.deleted, 0);
        assert_eq!(pre.hunks.len(), 1);
        assert_eq!(pre.hunks[0].lines.len(), MAX_PRECOMPUTED_DIFF_LINES);
        assert_eq!(pre.hunks[0].lines[0], "+line 1");
    }

    #[test]
    fn binary_input_skips_line_diff_and_marks_truncated() {
        let diff = build_precomputed_tool_diff(
            "assets/icon.bin".to_string(),
            Some("abc\0def"),
            "abc\0xyz",
            None,
            false,
        );

        assert_eq!(diff.truncated, Some(true));

        let pre = diff.precomputed.expect("precomputed diff must exist");

        assert!(pre.hunks.is_empty());
        assert_eq!(pre.added, 0);
        assert_eq!(pre.deleted, 0);
    }

    #[test]
    fn unified_diff_parser_extracts_hunks_and_line_numbers() {
        let patch = "\
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1 @@
-old
+new
@@ -20,3 +20,4 @@ fn tail()
 ctx1
-old_tail
+new_tail_a
+new_tail_b
 ctx2
\\ No newline at end of file
";

        let diff = build_precomputed_unified_diff(
            "src/main.rs".to_string(),
            patch,
            ToolDiffChangeKind::Edited,
        );

        assert_eq!(diff.old_text, None);
        assert!(diff.new_text.is_empty());
        assert_eq!(diff.truncated, None);

        let pre = diff.precomputed.expect("precomputed diff must exist");

        assert_eq!(pre.added, 3);
        assert_eq!(pre.deleted, 2);
        assert_eq!(pre.hunks.len(), 2);

        assert_eq!(pre.hunks[0].old_start, 1);
        assert_eq!(pre.hunks[0].old_count, 1);
        assert_eq!(pre.hunks[0].omitted_before, 0);
        assert_eq!(pre.hunks[0].lines, vec!["-old", "+new"]);

        assert_eq!(pre.hunks[1].old_start, 20);
        assert_eq!(pre.hunks[1].old_count, 3);
        assert_eq!(pre.hunks[1].new_start, 20);
        assert_eq!(pre.hunks[1].new_count, 4);
        assert_eq!(pre.hunks[1].omitted_before, 18);
        assert_eq!(
            pre.hunks[1].lines,
            vec![" ctx1", "-old_tail", "+new_tail_a", "+new_tail_b", " ctx2"]
        );
    }

    #[test]
    fn unified_diff_without_hunk_headers_falls_back_by_change_kind() {
        let added = build_precomputed_unified_diff(
            "src/extra.rs".to_string(),
            "pub fn extra() {}\n",
            ToolDiffChangeKind::Added,
        );

        let pre_added = added.precomputed.expect("precomputed added diff");

        assert_eq!(pre_added.added, 1);
        assert_eq!(pre_added.deleted, 0);
        assert_eq!(pre_added.hunks[0].lines, vec!["+pub fn extra() {}"]);

        let deleted = build_precomputed_unified_diff(
            "src/old.rs".to_string(),
            "pub fn old() {}\n",
            ToolDiffChangeKind::Deleted,
        );

        let pre_deleted = deleted.precomputed.expect("precomputed deleted diff");

        assert_eq!(pre_deleted.added, 0);
        assert_eq!(pre_deleted.deleted, 1);
        assert_eq!(pre_deleted.hunks[0].lines, vec!["-pub fn old() {}"]);
    }

    #[test]
    fn crlf_and_unchanged_inputs_match_expected_hunks() {
        let diff = build_precomputed_tool_diff(
            "src/win.rs".to_string(),
            Some("a\r\nb\r\nc\r\n"),
            "a\nb\nc\n",
            None,
            false,
        );

        let pre = diff.precomputed.expect("precomputed diff");

        assert_eq!(pre.added, 0);
        assert_eq!(pre.deleted, 0);
        assert!(pre.hunks.is_empty());
        assert_eq!(diff.truncated, None);
    }
}
