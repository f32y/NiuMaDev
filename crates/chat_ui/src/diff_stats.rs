//! High-performance `imara-diff` line differ, shared 128-entry LRU cache, file type badges,
//! and bounded unified diff hunk builder.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use gpui::{Hsla, SharedString};
use nmd_protocol::chat::{PrecomputedToolDiff, ToolDiff, ToolDiffChangeKind};
use nmd_protocol::diff::{
    DIFF_CONTEXT_LINES, compute_histogram_hunks, infer_diff_change_kind, split_diff_lines,
};
use nmd_protocol::path::{
    short_display_path as protocol_short_display_path,
    split_display_file_path as protocol_split_display_file_path,
};
use nmd_ui::{Theme, hex_hsla};
use rustc_hash::FxHashMap;

use crate::cache_util::{FNV_OFFSET_BASIS, fnv_mix};

pub const INITIAL_VISIBLE_DIFF_LINES: usize = 160;
pub const DIFF_CACHE_CAPACITY: usize = 128;

const MAX_STORED_DIFF_LINES: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileBadgeTone {
    Rust,
    TypeScript,
    JavaScript,
    Markup,
    Data,
    Shell,
    Neutral,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileExtBadge {
    pub label: &'static str,
    pub tone: FileBadgeTone,
}

impl FileExtBadge {
    pub fn from_path(path: &str) -> Self {
        let ext = Path::new(path)
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase);

        match ext.as_deref() {
            Some("rs") => Self {
                label: "RS",
                tone: FileBadgeTone::Rust,
            },
            Some("ts") => Self {
                label: "TS",
                tone: FileBadgeTone::TypeScript,
            },
            Some("tsx") => Self {
                label: "TSX",
                tone: FileBadgeTone::TypeScript,
            },
            Some("js" | "mjs" | "cjs") => Self {
                label: "JS",
                tone: FileBadgeTone::JavaScript,
            },
            Some("jsx") => Self {
                label: "JSX",
                tone: FileBadgeTone::JavaScript,
            },
            Some("json") => Self {
                label: "JSON",
                tone: FileBadgeTone::Data,
            },
            Some("toml") => Self {
                label: "TOML",
                tone: FileBadgeTone::Data,
            },
            Some("yaml" | "yml") => Self {
                label: "YAML",
                tone: FileBadgeTone::Data,
            },
            Some("md" | "markdown") => Self {
                label: "MD",
                tone: FileBadgeTone::Neutral,
            },
            Some("html" | "htm") => Self {
                label: "HTML",
                tone: FileBadgeTone::Markup,
            },
            Some("css" | "scss") => Self {
                label: "CSS",
                tone: FileBadgeTone::TypeScript,
            },
            Some("sh" | "bash" | "zsh") => Self {
                label: "SH",
                tone: FileBadgeTone::Shell,
            },
            Some("py") => Self {
                label: "PY",
                tone: FileBadgeTone::TypeScript,
            },
            Some("go") => Self {
                label: "GO",
                tone: FileBadgeTone::TypeScript,
            },
            Some("sql") => Self {
                label: "SQL",
                tone: FileBadgeTone::Data,
            },
            Some("swift") => Self {
                label: "SWF",
                tone: FileBadgeTone::Rust,
            },
            _ => Self {
                label: "FILE",
                tone: FileBadgeTone::Neutral,
            },
        }
    }

    pub fn color(self, theme: &Theme) -> Hsla {
        let dark = theme.is_dark();

        match self.tone {
            FileBadgeTone::Rust => {
                if dark {
                    hex_hsla(0xf59e0b)
                } else {
                    hex_hsla(0xb45309)
                }
            }
            FileBadgeTone::TypeScript => {
                if dark {
                    hex_hsla(0x60a5fa)
                } else {
                    hex_hsla(0x2563eb)
                }
            }
            FileBadgeTone::JavaScript => {
                if dark {
                    hex_hsla(0xfacc15)
                } else {
                    hex_hsla(0xa16207)
                }
            }
            FileBadgeTone::Markup => {
                if dark {
                    hex_hsla(0xf97316)
                } else {
                    hex_hsla(0xc2410c)
                }
            }
            FileBadgeTone::Data => {
                if dark {
                    hex_hsla(0x34d399)
                } else {
                    hex_hsla(0x047857)
                }
            }
            FileBadgeTone::Shell => {
                if dark {
                    hex_hsla(0x4ade80)
                } else {
                    hex_hsla(0x15803d)
                }
            }
            FileBadgeTone::Neutral => theme.fg_muted,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
    HunkSeparator { omitted: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffPreviewLine {
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub kind: DiffLineKind,
    pub text: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiffSummary {
    pub path: SharedString,
    pub display_name: SharedString,
    pub badge: FileExtBadge,
    pub change_kind: ToolDiffChangeKind,
    pub added: usize,
    pub deleted: usize,
    pub truncated: bool,
    pub content_hash: u64,
    pub total_text_bytes: usize,
    pub lines: Arc<Vec<DiffPreviewLine>>,
}

impl FileDiffSummary {
    /// Formats the cached hunk preview into a standard unified diff patch for clipboard copy.
    pub fn to_unified_patch(&self) -> String {
        let mut out = String::with_capacity(self.lines.len().saturating_mul(48) + 64);

        let old_header = if self.change_kind == ToolDiffChangeKind::Added {
            "/dev/null".to_string()
        } else {
            format!("a/{}", self.path)
        };

        let new_header = if self.change_kind == ToolDiffChangeKind::Deleted {
            "/dev/null".to_string()
        } else {
            format!("b/{}", self.path)
        };

        let _ = writeln!(out, "--- {old_header}");
        let _ = writeln!(out, "+++ {new_header}");

        for line in self.lines.iter() {
            match line.kind {
                DiffLineKind::HunkSeparator { .. } => {
                    let _ = writeln!(out, "{}", line.text);
                }
                DiffLineKind::Context => {
                    let _ = writeln!(out, " {}", line.text);
                }
                DiffLineKind::Added => {
                    let _ = writeln!(out, "+{}", line.text);
                }
                DiffLineKind::Removed => {
                    let _ = writeln!(out, "-{}", line.text);
                }
            }
        }

        out
    }
}

/// Diagnostic snapshot of the process-wide shared diff cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffCacheStats {
    pub len: usize,
    pub hits: u64,
    pub misses: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DiffCacheKey {
    sip_hash: u64,
    fnv_hash: u64,
    path_len: usize,
    old_len: usize,
    new_len: usize,
    change_kind: Option<ToolDiffChangeKind>,
    truncated: Option<bool>,
    is_precomputed: bool,
}

impl DiffCacheKey {
    fn from_tool_diff(diff: &ToolDiff) -> Self {
        if let Some(pre) = &diff.precomputed {
            let mut sip = DefaultHasher::new();

            diff.path.hash(&mut sip);
            diff.change_kind.hash(&mut sip);
            diff.truncated.hash(&mut sip);
            pre.added.hash(&mut sip);
            pre.deleted.hash(&mut sip);
            pre.content_hash.hash(&mut sip);
            pre.hunks.len().hash(&mut sip);

            return Self {
                sip_hash: sip.finish(),
                fnv_hash: pre.content_hash,
                path_len: diff.path.len(),
                old_len: pre.deleted as usize,
                new_len: pre.added as usize,
                change_kind: diff.change_kind,
                truncated: diff.truncated,
                is_precomputed: true,
            };
        }

        let mut sip = DefaultHasher::new();

        diff.path.hash(&mut sip);
        diff.old_text.hash(&mut sip);
        diff.new_text.hash(&mut sip);
        diff.change_kind.hash(&mut sip);
        diff.truncated.hash(&mut sip);

        let mut fnv = FNV_OFFSET_BASIS;

        fnv_mix(&mut fnv, diff.path.as_bytes());
        fnv_mix(&mut fnv, &[0xff]);

        if let Some(old) = &diff.old_text {
            fnv_mix(&mut fnv, &[1]);
            fnv_mix(&mut fnv, old.as_bytes());
        } else {
            fnv_mix(&mut fnv, &[0]);
        }

        fnv_mix(&mut fnv, &[0xfe]);
        fnv_mix(&mut fnv, diff.new_text.as_bytes());

        Self {
            sip_hash: sip.finish(),
            fnv_hash: fnv,
            path_len: diff.path.len(),
            old_len: diff.old_text.as_ref().map_or(0, String::len),
            new_len: diff.new_text.len(),
            change_kind: diff.change_kind,
            truncated: diff.truncated,
            is_precomputed: false,
        }
    }
}

#[derive(Default)]
struct SharedDiffCache {
    entries: FxHashMap<DiffCacheKey, FileDiffSummary>,
    order: VecDeque<DiffCacheKey>,
    hits: u64,
    misses: u64,
}

impl SharedDiffCache {
    fn get(&mut self, key: &DiffCacheKey) -> Option<FileDiffSummary> {
        if let Some(summary) = self.entries.get(key) {
            let hit = summary.clone();

            self.hits = self.hits.saturating_add(1);

            if self.order.back() != Some(key)
                && let Some(pos) = self.order.iter().position(|existing| existing == key)
            {
                self.order.remove(pos);
                self.order.push_back(*key);
            }

            return Some(hit);
        }

        self.misses = self.misses.saturating_add(1);

        None
    }

    fn insert(&mut self, key: DiffCacheKey, summary: FileDiffSummary) {
        if self.entries.insert(key, summary).is_some()
            && let Some(pos) = self.order.iter().position(|existing| existing == &key)
        {
            self.order.remove(pos);
        }

        self.order.push_back(key);

        while self.entries.len() > DIFF_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn stats(&self) -> DiffCacheStats {
        DiffCacheStats {
            len: self.entries.len(),
            hits: self.hits,
            misses: self.misses,
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();

        self.hits = 0;
        self.misses = 0;
    }
}

thread_local! {
    // All diff summary callers run on the UI thread, so thread-local storage avoids global mutex traffic.
    static SHARED_DIFF_CACHE: RefCell<SharedDiffCache> =
        RefCell::new(SharedDiffCache::default());
}

/// Returns current entry count, hits, and misses for the shared `128`-entry diff cache.
pub fn diff_cache_stats() -> DiffCacheStats {
    SHARED_DIFF_CACHE.with(|cache| cache.borrow().stats())
}

/// Clears the shared diff cache and resets hit/miss counters (useful for deterministic tests).
pub fn clear_diff_cache() {
    SHARED_DIFF_CACHE.with(|cache| cache.borrow_mut().clear());
}

pub(crate) fn short_display_path(raw: &str) -> SharedString {
    SharedString::from(protocol_short_display_path(raw))
}

/// Splits a file path into `(basename, optional_dir)` for diff rows, stripping `workspace_root`
/// when present and normalizing separators to forward slashes.
pub(crate) fn split_display_file_path(
    raw: &str,
    workspace_root: Option<&str>,
) -> (SharedString, Option<SharedString>) {
    let (base, dir) = protocol_split_display_file_path(raw, workspace_root);

    (SharedString::from(base), dir.map(SharedString::from))
}

/// Computes (or retrieves from the shared 128-entry LRU cache) the diff line summary and
/// collapsed hunk preview for `diff`, projecting precomputed runtime hunks without re-diffing.
pub fn compute_tool_diff_summary(diff: &ToolDiff) -> FileDiffSummary {
    let key = DiffCacheKey::from_tool_diff(diff);

    if let Some(cached) = SHARED_DIFF_CACHE.with(|cache| cache.borrow_mut().get(&key)) {
        return cached;
    }

    let summary = compute_tool_diff_uncached(diff, key.fnv_hash);

    SHARED_DIFF_CACHE.with(|cache| cache.borrow_mut().insert(key, summary.clone()));

    summary
}

fn compute_tool_diff_uncached(diff: &ToolDiff, content_hash: u64) -> FileDiffSummary {
    if let Some(pre) = &diff.precomputed {
        return materialize_precomputed_summary(diff, pre);
    }

    let old_lines: Vec<&str> = diff
        .old_text
        .as_deref()
        .map(split_diff_lines)
        .unwrap_or_default();

    let new_lines: Vec<&str> = split_diff_lines(&diff.new_text);

    let change_kind = diff
        .change_kind
        .unwrap_or_else(|| infer_diff_change_kind(diff.old_text.as_deref(), &diff.new_text));

    let (added, deleted, preview_lines, lines_truncated) =
        compute_histogram_diff(&old_lines, &new_lines);

    let total_text_bytes: usize = preview_lines.iter().map(|line| line.text.len()).sum();

    FileDiffSummary {
        path: SharedString::from(diff.path.clone()),
        display_name: short_display_path(&diff.path),
        badge: FileExtBadge::from_path(&diff.path),
        change_kind,
        added,
        deleted,
        truncated: diff.truncated.unwrap_or(false) || lines_truncated,
        content_hash,
        total_text_bytes,
        lines: Arc::new(preview_lines),
    }
}

fn materialize_precomputed_summary(diff: &ToolDiff, pre: &PrecomputedToolDiff) -> FileDiffSummary {
    let change_kind = diff.change_kind.unwrap_or_else(|| {
        if pre.added > 0 && pre.deleted == 0 && pre.hunks.iter().all(|hunk| hunk.old_count == 0) {
            ToolDiffChangeKind::Added
        } else if pre.deleted > 0
            && pre.added == 0
            && pre.hunks.iter().all(|hunk| hunk.new_count == 0)
        {
            ToolDiffChangeKind::Deleted
        } else {
            ToolDiffChangeKind::Edited
        }
    });

    let capacity: usize = pre
        .hunks
        .iter()
        .map(|hunk| hunk.lines.len().saturating_add(1))
        .sum();

    let mut preview_lines = Vec::with_capacity(capacity);

    for (hunk_idx, hunk) in pre.hunks.iter().enumerate() {
        let omitted = hunk.omitted_before as usize;

        if hunk_idx > 0 || omitted > 0 {
            preview_lines.push(DiffPreviewLine {
                old_line: None,
                new_line: None,
                kind: DiffLineKind::HunkSeparator { omitted },
                text: SharedString::from(format!(
                    "@@ -{},{} +{},{} @@",
                    hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
                )),
            });
        }

        let mut old_cursor = hunk.old_start.max(1) as usize;
        let mut new_cursor = hunk.new_start.max(1) as usize;

        for raw_line in &hunk.lines {
            match raw_line.as_bytes().first().copied() {
                Some(b'+') => {
                    preview_lines.push(DiffPreviewLine {
                        old_line: None,
                        new_line: Some(new_cursor),
                        kind: DiffLineKind::Added,
                        text: SharedString::from(raw_line[1..].to_string()),
                    });

                    new_cursor = new_cursor.saturating_add(1);
                }
                Some(b'-') => {
                    preview_lines.push(DiffPreviewLine {
                        old_line: Some(old_cursor),
                        new_line: None,
                        kind: DiffLineKind::Removed,
                        text: SharedString::from(raw_line[1..].to_string()),
                    });

                    old_cursor = old_cursor.saturating_add(1);
                }
                Some(b' ') => {
                    preview_lines.push(DiffPreviewLine {
                        old_line: Some(old_cursor),
                        new_line: Some(new_cursor),
                        kind: DiffLineKind::Context,
                        text: SharedString::from(raw_line[1..].to_string()),
                    });

                    old_cursor = old_cursor.saturating_add(1);
                    new_cursor = new_cursor.saturating_add(1);
                }
                _ => {
                    preview_lines.push(DiffPreviewLine {
                        old_line: Some(old_cursor),
                        new_line: Some(new_cursor),
                        kind: DiffLineKind::Context,
                        text: SharedString::from(raw_line.clone()),
                    });

                    old_cursor = old_cursor.saturating_add(1);
                    new_cursor = new_cursor.saturating_add(1);
                }
            }
        }
    }

    let total_text_bytes: usize = preview_lines.iter().map(|line| line.text.len()).sum();

    FileDiffSummary {
        path: SharedString::from(diff.path.clone()),
        display_name: short_display_path(&diff.path),
        badge: FileExtBadge::from_path(&diff.path),
        change_kind,
        added: pre.added as usize,
        deleted: pre.deleted as usize,
        truncated: diff.truncated.unwrap_or(false),
        content_hash: pre.content_hash,
        total_text_bytes,
        lines: Arc::new(preview_lines),
    }
}

fn compute_histogram_diff(
    old_lines: &[&str],
    new_lines: &[&str],
) -> (usize, usize, Vec<DiffPreviewLine>, bool) {
    let computed = compute_histogram_hunks(old_lines, new_lines, DIFF_CONTEXT_LINES);

    if computed.groups.is_empty() {
        return (0, 0, Vec::new(), false);
    }

    let mut preview = Vec::new();
    let mut truncated = false;

    let mut push_line = |line: DiffPreviewLine| {
        if preview.len() < MAX_STORED_DIFF_LINES {
            preview.push(line);
        } else {
            truncated = true;
        }
    };

    for (group_idx, group) in computed.groups.iter().enumerate() {
        if group_idx > 0 || group.omitted_before > 0 {
            push_line(DiffPreviewLine {
                old_line: None,
                new_line: None,
                kind: DiffLineKind::HunkSeparator {
                    omitted: group.omitted_before,
                },
                text: SharedString::from(group.format_header()),
            });
        }

        let mut old_cursor = group.old_start;
        let mut new_cursor = group.new_start;

        for hunk in &group.changes {
            while old_cursor < hunk.before.start && new_cursor < hunk.after.start {
                push_line(DiffPreviewLine {
                    old_line: Some(old_cursor + 1),
                    new_line: Some(new_cursor + 1),
                    kind: DiffLineKind::Context,
                    text: SharedString::from(old_lines[old_cursor].to_string()),
                });

                old_cursor += 1;
                new_cursor += 1;
            }

            for idx in hunk.before.clone() {
                push_line(DiffPreviewLine {
                    old_line: Some(idx + 1),
                    new_line: None,
                    kind: DiffLineKind::Removed,
                    text: SharedString::from(old_lines[idx].to_string()),
                });
            }

            for idx in hunk.after.clone() {
                push_line(DiffPreviewLine {
                    old_line: None,
                    new_line: Some(idx + 1),
                    kind: DiffLineKind::Added,
                    text: SharedString::from(new_lines[idx].to_string()),
                });
            }

            old_cursor = hunk.before.end;
            new_cursor = hunk.after.end;
        }

        while old_cursor < group.old_end && new_cursor < group.new_end {
            push_line(DiffPreviewLine {
                old_line: Some(old_cursor + 1),
                new_line: Some(new_cursor + 1),
                kind: DiffLineKind::Context,
                text: SharedString::from(old_lines[old_cursor].to_string()),
            });

            old_cursor += 1;
            new_cursor += 1;
        }
    }

    (
        computed.total_added,
        computed.total_deleted,
        preview,
        truncated,
    )
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::ToolDiffHunk;

    use super::*;

    #[test]
    fn precomputed_diff_materializes_exact_lines_and_caches_in_o1() {
        let diff = ToolDiff {
            path: "src/huge.rs".to_string(),
            old_text: None,
            new_text: String::new(),
            change_kind: Some(ToolDiffChangeKind::Edited),
            truncated: None,
            precomputed: Some(PrecomputedToolDiff {
                added: 2,
                deleted: 1,
                content_hash: 0xdead_beef_cafe_babe,
                hunks: vec![ToolDiffHunk {
                    old_start: 3_948,
                    old_count: 3,
                    new_start: 3_948,
                    new_count: 4,
                    omitted_before: 3_947,
                    lines: vec![
                        " ctx_before".to_string(),
                        "-old_line".to_string(),
                        "+new_line_1".to_string(),
                        "+new_line_2".to_string(),
                        " ctx_after".to_string(),
                    ],
                }],
            }),
        };

        let first = compute_tool_diff_summary(&diff);
        let second = compute_tool_diff_summary(&diff);

        assert_eq!(first, second);
        assert_eq!(first.added, 2);
        assert_eq!(first.deleted, 1);
        assert!(!first.truncated);
        assert_eq!(first.content_hash, 0xdead_beef_cafe_babe);
        assert_eq!(first.lines.len(), 6);
        assert_eq!(
            first.lines[0].kind,
            DiffLineKind::HunkSeparator { omitted: 3_947 }
        );
        assert_eq!(first.lines[0].text.as_ref(), "@@ -3948,3 +3948,4 @@");
        assert_eq!(first.lines[1].old_line, Some(3_948));
        assert_eq!(first.lines[1].new_line, Some(3_948));
        assert_eq!(first.lines[2].old_line, Some(3_949));
        assert_eq!(first.lines[2].new_line, None);
        assert_eq!(first.lines[3].old_line, None);
        assert_eq!(first.lines[3].new_line, Some(3_949));
        assert_eq!(first.lines[4].new_line, Some(3_950));
        assert_eq!(first.lines[5].old_line, Some(3_950));
        assert_eq!(first.lines[5].new_line, Some(3_951));

        let patch = first.to_unified_patch();

        assert!(patch.contains("--- a/src/huge.rs\n+++ b/src/huge.rs\n"));
        assert!(patch.contains("@@ -3948,3 +3948,4 @@\n"));
        assert!(patch.contains("-old_line\n+new_line_1\n+new_line_2\n"));
    }

    #[test]
    fn split_display_file_path_strips_windows_leading_slash_and_file_uri() {
        assert_eq!(
            split_display_file_path(
                "/C:/Projects/Demo/crates/chat_ui/src/diff_stats.rs",
                Some("C:\\Projects\\Demo")
            ),
            (
                SharedString::from("diff_stats.rs"),
                Some(SharedString::from("crates/chat_ui/src")),
            )
        );

        assert_eq!(
            split_display_file_path(
                "file:///c%3A/Projects/Demo/crates/chat_ui/src/diff_stats.rs",
                Some("C:\\Projects\\Demo")
            ),
            (
                SharedString::from("diff_stats.rs"),
                Some(SharedString::from("crates/chat_ui/src")),
            )
        );
    }
}
