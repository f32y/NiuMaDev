//! Shared `imara-diff` histogram line-diff engine and unified hunk grouping helpers.

use std::fmt::Write as _;
use std::iter::Copied;
use std::ops::{ControlFlow, Range};
use std::slice;

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};
use nmd_protocol::chat::{PrecomputedToolDiff, ToolDiff, ToolDiffChangeType};

/// Default number of unchanged context lines retained around each changed hunk.
pub const DIFF_CONTEXT_LINES: usize = 3;

/// Splits text into line slices, returning an empty vector for empty input.
pub fn split_diff_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.lines().collect()
}

/// Infers whether a diff represents an added, deleted, or edited file from raw contents.
pub fn infer_diff_change_kind(old_text: Option<&str>, new_text: &str) -> ToolDiffChangeType {
    match old_text {
        None => ToolDiffChangeType::Added,
        Some("") if !new_text.is_empty() => ToolDiffChangeType::Added,
        Some(old) if !old.is_empty() && new_text.is_empty() => ToolDiffChangeType::Deleted,
        _ => ToolDiffChangeType::Edited,
    }
}

/// One raw changed line range `(before, after)` reported by `imara-diff`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunkRange {
    pub before: Range<usize>,
    pub after: Range<usize>,
}

/// Adjacent changed ranges merged into a single unified diff hunk with surrounding context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupedDiffHunk {
    pub old_start: usize,
    pub old_end: usize,
    pub new_start: usize,
    pub new_end: usize,
    pub omitted_before: usize,
    pub changes: Vec<DiffHunkRange>,
}

impl GroupedDiffHunk {
    /// Returns standard unified-diff header coordinates `(old_start, old_count, new_start, new_count)`.
    pub fn header_coords(&self) -> (usize, usize, usize, usize) {
        let old_count = self.old_end.saturating_sub(self.old_start);
        let new_count = self.new_end.saturating_sub(self.new_start);

        let header_old_start = if old_count == 0 {
            self.old_start
        } else {
            self.old_start + 1
        };

        let header_new_start = if new_count == 0 {
            self.new_start
        } else {
            self.new_start + 1
        };

        (header_old_start, old_count, header_new_start, new_count)
    }

    /// Formats the `@@ -a,b +c,d @@` unified diff hunk header.
    pub fn format_header(&self) -> String {
        let (os, oc, ns, nc) = self.header_coords();
        format!("@@ -{os},{oc} +{ns},{nc} @@")
    }
}

/// Output of `compute_histogram_hunks`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComputedLineDiff {
    pub total_added: usize,
    pub total_deleted: usize,
    pub groups: Vec<GroupedDiffHunk>,
}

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

/// Runs `imara-diff` (Histogram algorithm + line postprocessing) and merges nearby changes
/// within `context_lines * 2` unchanged lines into grouped unified hunks.
pub fn compute_histogram_hunks(
    old_lines: &[&str],
    new_lines: &[&str],
    context_lines: usize,
) -> ComputedLineDiff {
    if old_lines.is_empty() && new_lines.is_empty() {
        return ComputedLineDiff::default();
    }

    let input = InternedInput::new(StrSliceSource(old_lines), StrSliceSource(new_lines));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let raw_hunks: Vec<DiffHunkRange> = diff
        .hunks()
        .map(|hunk| DiffHunkRange {
            before: hunk.before.start as usize..hunk.before.end as usize,
            after: hunk.after.start as usize..hunk.after.end as usize,
        })
        .collect();

    if raw_hunks.is_empty() {
        return ComputedLineDiff::default();
    }

    let mut total_added = 0usize;
    let mut total_deleted = 0usize;

    for hunk in &raw_hunks {
        total_deleted += hunk.before.len();
        total_added += hunk.after.len();
    }

    let mut raw_groups: Vec<Vec<DiffHunkRange>> = Vec::new();

    for hunk in raw_hunks {
        if let Some(last_group) = raw_groups.last_mut()
            && let Some(prev) = last_group.last()
            && hunk.before.start.saturating_sub(prev.before.end) <= context_lines * 2
        {
            last_group.push(hunk);
            continue;
        }

        raw_groups.push(vec![hunk]);
    }

    let mut groups = Vec::with_capacity(raw_groups.len());
    let mut prev_old_end = 0usize;

    for changes in raw_groups {
        let first = &changes[0];
        let last = changes.last().expect("non-empty hunk group");

        let old_start = first.before.start.saturating_sub(context_lines);
        let new_start = first.after.start.saturating_sub(context_lines);
        let old_end = (last.before.end + context_lines).min(old_lines.len());
        let new_end = (last.after.end + context_lines).min(new_lines.len());
        let omitted_before = old_start.saturating_sub(prev_old_end);

        groups.push(GroupedDiffHunk {
            old_start,
            old_end,
            new_start,
            new_end,
            omitted_before,
            changes,
        });

        prev_old_end = old_end;
    }

    ComputedLineDiff {
        total_added,
        total_deleted,
        groups,
    }
}

/// Kind of a single materialized unified diff line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterializedDiffLineType {
    Context,
    Added,
    Removed,
    HunkSeparator { omitted: usize },
}

/// One materialized unified diff line with 1-based line numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializedDiffLine {
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub ty: MaterializedDiffLineType,
    pub text: String,
}

/// Complete materialized unified diff for a `ToolDiff` (either from precomputed hunks or histogram diff).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializedToolDiff {
    pub change_type: ToolDiffChangeType,
    pub added: usize,
    pub deleted: usize,
    pub truncated: bool,
    pub lines: Vec<MaterializedDiffLine>,
}

/// Infers whether a `ToolDiff` represents an added, deleted, or edited file,
/// honoring explicit `change_type` and precomputed hunk counts when raw text is omitted.
pub fn infer_tool_diff_change_kind(diff: &ToolDiff) -> ToolDiffChangeType {
    if let Some(ty) = diff.change_type {
        return ty;
    }

    if let Some(pre) = &diff.precomputed {
        if pre.added > 0 && pre.deleted == 0 && pre.hunks.iter().all(|hunk| hunk.old_count == 0) {
            return ToolDiffChangeType::Added;
        }
        if pre.deleted > 0 && pre.added == 0 && pre.hunks.iter().all(|hunk| hunk.new_count == 0) {
            return ToolDiffChangeType::Deleted;
        }

        return ToolDiffChangeType::Edited;
    }

    infer_diff_change_kind(diff.old_text.as_deref(), &diff.new_text)
}

/// Materializes a `ToolDiff` into render-ready unified diff lines and accurate total counts.
///
/// Prefers host-precomputed hunks when present and caps materialized output to `max_lines`
/// without corrupting `added`/`deleted` totals.
/// Single line yielded while walking a [`ComputedLineDiffGroup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffHunkLine<'a> {
    Context {
        old_line: usize,
        new_line: usize,
        text: &'a str,
    },
    Removed {
        old_line: usize,
        text: &'a str,
    },
    Added {
        new_line: usize,
        text: &'a str,
    },
}

impl GroupedDiffHunk {
    /// Walks context, removed, and added lines in display order with 1-based line numbers.
    pub fn for_each_line<'a>(
        &self,
        old_lines: &[&'a str],
        new_lines: &[&'a str],
        mut visit: impl FnMut(DiffHunkLine<'a>) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut old_cursor = self.old_start;
        let mut new_cursor = self.new_start;

        for hunk in &self.changes {
            while old_cursor < hunk.before.start && new_cursor < hunk.after.start {
                visit(DiffHunkLine::Context {
                    old_line: old_cursor + 1,
                    new_line: new_cursor + 1,
                    text: old_lines[old_cursor],
                })?;

                old_cursor += 1;
                new_cursor += 1;
            }

            for idx in hunk.before.clone() {
                visit(DiffHunkLine::Removed {
                    old_line: idx + 1,
                    text: old_lines[idx],
                })?;
            }

            for idx in hunk.after.clone() {
                visit(DiffHunkLine::Added {
                    new_line: idx + 1,
                    text: new_lines[idx],
                })?;
            }

            old_cursor = hunk.before.end;
            new_cursor = hunk.after.end;
        }

        while old_cursor < self.old_end && new_cursor < self.new_end {
            visit(DiffHunkLine::Context {
                old_line: old_cursor + 1,
                new_line: new_cursor + 1,
                text: old_lines[old_cursor],
            })?;

            old_cursor += 1;
            new_cursor += 1;
        }

        ControlFlow::Continue(())
    }
}

pub fn materialize_tool_diff(diff: &ToolDiff, max_lines: usize) -> MaterializedToolDiff {
    if let Some(pre) = &diff.precomputed {
        return materialize_precomputed_tool_diff(diff, pre, max_lines);
    }

    let old_lines: Vec<&str> = diff
        .old_text
        .as_deref()
        .map(split_diff_lines)
        .unwrap_or_default();

    let new_lines: Vec<&str> = split_diff_lines(&diff.new_text);
    let change_type = infer_tool_diff_change_kind(diff);
    let computed = compute_histogram_hunks(&old_lines, &new_lines, DIFF_CONTEXT_LINES);

    if computed.groups.is_empty() {
        return MaterializedToolDiff {
            change_type,
            added: 0,
            deleted: 0,
            truncated: diff.truncated.unwrap_or(false),
            lines: Vec::new(),
        };
    }

    let mut lines = Vec::new();
    let mut lines_truncated = false;

    let mut push_line = |line: MaterializedDiffLine| {
        if lines.len() < max_lines {
            lines.push(line);
        } else {
            lines_truncated = true;
        }
    };

    for (group_idx, group) in computed.groups.iter().enumerate() {
        if group_idx > 0 || group.omitted_before > 0 {
            push_line(MaterializedDiffLine {
                old_line: None,
                new_line: None,
                ty: MaterializedDiffLineType::HunkSeparator {
                    omitted: group.omitted_before,
                },
                text: group.format_header(),
            });
        }

        let _ = group.for_each_line(&old_lines, &new_lines, |entry| {
            let line = match entry {
                DiffHunkLine::Context {
                    old_line,
                    new_line,
                    text,
                } => MaterializedDiffLine {
                    old_line: Some(old_line),
                    new_line: Some(new_line),
                    ty: MaterializedDiffLineType::Context,
                    text: text.to_string(),
                },
                DiffHunkLine::Removed { old_line, text } => MaterializedDiffLine {
                    old_line: Some(old_line),
                    new_line: None,
                    ty: MaterializedDiffLineType::Removed,
                    text: text.to_string(),
                },
                DiffHunkLine::Added { new_line, text } => MaterializedDiffLine {
                    old_line: None,
                    new_line: Some(new_line),
                    ty: MaterializedDiffLineType::Added,
                    text: text.to_string(),
                },
            };

            push_line(line);

            ControlFlow::Continue(())
        });
    }

    MaterializedToolDiff {
        change_type,
        added: computed.total_added,
        deleted: computed.total_deleted,
        truncated: diff.truncated.unwrap_or(false) || lines_truncated,
        lines,
    }
}

fn materialize_precomputed_tool_diff(
    diff: &ToolDiff,
    pre: &PrecomputedToolDiff,
    max_lines: usize,
) -> MaterializedToolDiff {
    let change_type = infer_tool_diff_change_kind(diff);

    let capacity: usize = pre
        .hunks
        .iter()
        .map(|hunk| hunk.lines.len().saturating_add(1))
        .sum::<usize>()
        .min(max_lines);
    let mut lines = Vec::with_capacity(capacity);
    let mut lines_truncated = false;

    for (hunk_idx, hunk) in pre.hunks.iter().enumerate() {
        let omitted = hunk.omitted_before as usize;

        if hunk_idx > 0 || omitted > 0 {
            if lines.len() >= max_lines {
                lines_truncated = true;
                break;
            }

            lines.push(MaterializedDiffLine {
                old_line: None,
                new_line: None,
                ty: MaterializedDiffLineType::HunkSeparator { omitted },
                text: format!(
                    "@@ -{},{} +{},{} @@",
                    hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
                ),
            });
        }

        let mut old_cursor = hunk.old_start.max(1) as usize;
        let mut new_cursor = hunk.new_start.max(1) as usize;

        for raw_line in &hunk.lines {
            if lines.len() >= max_lines {
                lines_truncated = true;
                break;
            }

            match raw_line.as_bytes().first().copied() {
                Some(b'+') => {
                    lines.push(MaterializedDiffLine {
                        old_line: None,
                        new_line: Some(new_cursor),
                        ty: MaterializedDiffLineType::Added,
                        text: raw_line[1..].to_string(),
                    });

                    new_cursor = new_cursor.saturating_add(1);
                }
                Some(b'-') => {
                    lines.push(MaterializedDiffLine {
                        old_line: Some(old_cursor),
                        new_line: None,
                        ty: MaterializedDiffLineType::Removed,
                        text: raw_line[1..].to_string(),
                    });

                    old_cursor = old_cursor.saturating_add(1);
                }
                Some(b' ') => {
                    lines.push(MaterializedDiffLine {
                        old_line: Some(old_cursor),
                        new_line: Some(new_cursor),
                        ty: MaterializedDiffLineType::Context,
                        text: raw_line[1..].to_string(),
                    });

                    old_cursor = old_cursor.saturating_add(1);
                    new_cursor = new_cursor.saturating_add(1);
                }
                _ => {
                    lines.push(MaterializedDiffLine {
                        old_line: Some(old_cursor),
                        new_line: Some(new_cursor),
                        ty: MaterializedDiffLineType::Context,
                        text: raw_line.clone(),
                    });

                    old_cursor = old_cursor.saturating_add(1);
                    new_cursor = new_cursor.saturating_add(1);
                }
            }
        }
    }

    MaterializedToolDiff {
        change_type,
        added: pre.added as usize,
        deleted: pre.deleted as usize,
        truncated: diff.truncated.unwrap_or(false) || lines_truncated,
        lines,
    }
}

/// Formats materialized unified diff lines into a standard patch with `/dev/null` headers for
/// added or deleted files.
pub fn format_unified_patch_lines<'a>(
    path: &str,
    change_type: ToolDiffChangeType,
    lines: impl IntoIterator<Item = (MaterializedDiffLineType, &'a str)>,
    estimated_line_count: usize,
) -> String {
    let mut out = String::with_capacity(estimated_line_count.saturating_mul(48) + 64);

    let old_header = if change_type == ToolDiffChangeType::Added {
        "/dev/null".to_string()
    } else {
        format!("a/{path}")
    };

    let new_header = if change_type == ToolDiffChangeType::Deleted {
        "/dev/null".to_string()
    } else {
        format!("b/{path}")
    };

    let _ = writeln!(out, "--- {old_header}");
    let _ = writeln!(out, "+++ {new_header}");

    for (ty, text) in lines {
        match ty {
            MaterializedDiffLineType::HunkSeparator { .. } => {
                let _ = writeln!(out, "{text}");
            }
            MaterializedDiffLineType::Context => {
                let _ = writeln!(out, " {text}");
            }
            MaterializedDiffLineType::Added => {
                let _ = writeln!(out, "+{text}");
            }
            MaterializedDiffLineType::Removed => {
                let _ = writeln!(out, "-{text}");
            }
        }
    }

    out
}

/// Materializes and formats a `ToolDiff` into standard unified diff patch text.
pub fn format_tool_diff_unified_patch(diff: &ToolDiff, max_lines: usize) -> String {
    let materialized = materialize_tool_diff(diff, max_lines);

    format_unified_patch_lines(
        &diff.path,
        materialized.change_type,
        materialized
            .lines
            .iter()
            .map(|line| (line.ty, line.text.as_str())),
        materialized.lines.len(),
    )
}

/// Returns `(added, deleted)` line counts for a `ToolDiff`, using precomputed counts when present
/// and falling back to `imara-diff` histogram line diffing otherwise.
pub fn tool_diff_line_counts(diff: &ToolDiff) -> (u32, u32) {
    if let Some(pre) = &diff.precomputed {
        return (pre.added, pre.deleted);
    }

    let old_lines = diff
        .old_text
        .as_deref()
        .map(split_diff_lines)
        .unwrap_or_default();

    let new_lines = split_diff_lines(&diff.new_text);

    match diff.change_type {
        Some(ToolDiffChangeType::Added) => {
            return (u32::try_from(new_lines.len()).unwrap_or(u32::MAX), 0);
        }
        Some(ToolDiffChangeType::Deleted) => {
            return (0, u32::try_from(old_lines.len()).unwrap_or(u32::MAX));
        }
        _ => {}
    }

    if old_lines.is_empty() {
        return (u32::try_from(new_lines.len()).unwrap_or(u32::MAX), 0);
    }
    if new_lines.is_empty() {
        return (0, u32::try_from(old_lines.len()).unwrap_or(u32::MAX));
    }

    let computed = compute_histogram_hunks(&old_lines, &new_lines, 0);

    (
        u32::try_from(computed.total_added).unwrap_or(u32::MAX),
        u32::try_from(computed.total_deleted).unwrap_or(u32::MAX),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_diff_line_counts_uses_precomputed_and_histogram_for_multi_hunk_edits() {
        let pre = ToolDiff {
            path: "a.rs".to_string(),
            old_text: None,
            new_text: String::new(),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: Some(PrecomputedToolDiff {
                added: 9,
                deleted: 3,
                content_hash: 42,
                hunks: Vec::new(),
            }),
        };
        assert_eq!(tool_diff_line_counts(&pre), (9, 3));

        let multi_hunk = ToolDiff {
            path: "b.rs".to_string(),
            old_text: Some("a\nb\nc\nd\ne\nf\ng\nh\n".to_string()),
            new_text: "a\nB\nc\nd\ne\nf\nG1\nG2\nh\n".to_string(),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        };
        assert_eq!(tool_diff_line_counts(&multi_hunk), (3, 2));

        let added = ToolDiff {
            path: "new.rs".to_string(),
            old_text: None,
            new_text: "one\ntwo\n".to_string(),
            change_type: Some(ToolDiffChangeType::Added),
            truncated: None,
            precomputed: None,
        };
        assert_eq!(tool_diff_line_counts(&added), (2, 0));

        let deleted = ToolDiff {
            path: "old.rs".to_string(),
            old_text: Some("one\ntwo\nthree\n".to_string()),
            new_text: String::new(),
            change_type: Some(ToolDiffChangeType::Deleted),
            truncated: None,
            precomputed: None,
        };
        assert_eq!(tool_diff_line_counts(&deleted), (0, 3));
    }
}
