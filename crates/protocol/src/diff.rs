//! Shared `imara-diff` histogram line-diff engine and unified hunk grouping helpers.

use std::iter::Copied;
use std::ops::Range;
use std::slice;

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};

use crate::chat::ToolDiffChangeKind;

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
pub fn infer_diff_change_kind(old_text: Option<&str>, new_text: &str) -> ToolDiffChangeKind {
    match old_text {
        None => ToolDiffChangeKind::Added,
        Some("") if !new_text.is_empty() => ToolDiffChangeKind::Added,
        Some(old) if !old.is_empty() && new_text.is_empty() => ToolDiffChangeKind::Deleted,
        _ => ToolDiffChangeKind::Edited,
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
