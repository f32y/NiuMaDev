//! High-performance `imara-diff` line differ, shared 128-entry LRU cache,
//! and bounded unified diff hunk builder.

pub use nmd_chat_core::diff::MaterializedDiffLineType as DiffLineType;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui::SharedString;
use nmd_base::path::{
    short_display_path as protocol_short_display_path,
    split_display_file_path as protocol_split_display_file_path,
};
use nmd_chat_core::diff::{format_unified_patch_lines, materialize_tool_diff};
use nmd_protocol::chat::{ToolDiff, ToolDiffChangeType};
use nmd_ui::FileIconId;
use rustc_hash::FxHashMap;

use crate::cache_util::{FNV_OFFSET_BASIS, fnv_mix};

pub const INITIAL_VISIBLE_DIFF_LINES: usize = 160;
pub const DIFF_CACHE_CAPACITY: usize = 128;

const MAX_STORED_DIFF_LINES: usize = 2_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffPreviewLine {
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub ty: DiffLineType,
    pub text: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiffSummary {
    pub path: SharedString,
    pub display_name: SharedString,
    pub icon: FileIconId,
    pub change_type: ToolDiffChangeType,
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
        format_unified_patch_lines(
            self.path.as_ref(),
            self.change_type,
            self.lines.iter().map(|line| (line.ty, line.text.as_ref())),
            self.lines.len(),
        )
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
    change_kind: Option<ToolDiffChangeType>,
    truncated: Option<bool>,
    is_precomputed: bool,
}

impl DiffCacheKey {
    fn from_tool_diff(diff: &ToolDiff) -> Self {
        if let Some(pre) = &diff.precomputed {
            let mut sip = DefaultHasher::new();
            diff.path.hash(&mut sip);
            diff.change_type.hash(&mut sip);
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
                change_kind: diff.change_type,
                truncated: diff.truncated,
                is_precomputed: true,
            };
        }

        let mut sip = DefaultHasher::new();
        diff.path.hash(&mut sip);
        diff.old_text.hash(&mut sip);
        diff.new_text.hash(&mut sip);
        diff.change_type.hash(&mut sip);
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
            change_kind: diff.change_type,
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
    let materialized = materialize_tool_diff(diff, MAX_STORED_DIFF_LINES);

    let preview_lines: Vec<DiffPreviewLine> = materialized
        .lines
        .into_iter()
        .map(|line| DiffPreviewLine {
            old_line: line.old_line,
            new_line: line.new_line,
            ty: line.ty,
            text: SharedString::from(line.text),
        })
        .collect();
    let total_text_bytes: usize = preview_lines.iter().map(|line| line.text.len()).sum();
    let effective_hash = diff
        .precomputed
        .as_ref()
        .map_or(content_hash, |pre| pre.content_hash);

    FileDiffSummary {
        path: SharedString::from(diff.path.clone()),
        display_name: short_display_path(&diff.path),
        icon: FileIconId::from_file_path(&diff.path),
        change_type: materialized.change_type,
        added: materialized.added,
        deleted: materialized.deleted,
        truncated: materialized.truncated,
        content_hash: effective_hash,
        total_text_bytes,
        lines: Arc::new(preview_lines),
    }
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{PrecomputedToolDiff, ToolCallStatus, ToolCallType, ToolDiffHunk};

    use super::*;
    use crate::grouper::tests::{assistant_item, tool_item, user_item};
    use crate::grouper::{PreparedRow, TranscriptGrouper, WorkStep};

    #[test]
    fn precomputed_diff_materializes_exact_lines_and_caches_in_o1() {
        let diff = ToolDiff {
            path: "src/huge.rs".to_string(),
            old_text: None,
            new_text: String::new(),
            change_type: Some(ToolDiffChangeType::Edited),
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
            first.lines[0].ty,
            DiffLineType::HunkSeparator { omitted: 3_947 }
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

    #[test]
    fn imara_diff_computes_hunks_separators_shared_cache_and_bounds() {
        clear_diff_cache();
        let mut old_lines = Vec::new();
        let mut new_lines = Vec::new();

        for idx in 1..=40 {
            old_lines.push(format!("line {idx}"));
            new_lines.push(format!("line {idx}"));
        }

        new_lines[2] = "line 3 edited".to_string();
        new_lines[35] = "line 36 edited".to_string();
        new_lines.push("line 41 added".to_string());

        let diff = ToolDiff {
            path: "src/engine.rs".to_string(),
            old_text: Some(old_lines.join("\n")),
            new_text: new_lines.join("\n"),
            change_type: Some(ToolDiffChangeType::Edited),
            truncated: None,
            precomputed: None,
        };
        let summary = compute_tool_diff_summary(&diff);

        assert_eq!(summary.added, 3);
        assert_eq!(summary.deleted, 2);
        assert!(
            summary.lines.iter().any(
                |line| matches!(line.ty, DiffLineType::HunkSeparator { omitted } if omitted > 15)
            ),
            "distant hunks must emit a collapsed hunk separator with omitted count"
        );

        let patch = summary.to_unified_patch();
        assert!(patch.starts_with("--- a/src/engine.rs\n+++ b/src/engine.rs\n"));
        assert!(patch.contains("@@ "));
        assert!(patch.contains("-line 3\n+line 3 edited\n"));
        assert!(patch.contains("+line 41 added\n"));

        // Grouping a turn with one edited ToolDiff computes WorkGroup and TurnDiffSummary through the
        // shared cache, reusing the exact `Arc<Vec<DiffPreviewLine>>` without recomputing.
        let before = diff_cache_stats();
        let mut grouper = TranscriptGrouper::new();

        let items = vec![
            user_item("u1", 1, "Edit engine", 1_750_000_000_000),
            tool_item(
                "t1",
                1,
                ToolCallType::Edit,
                ToolCallStatus::Completed,
                "Edit src/engine.rs",
                Some(vec![diff]),
                1_750_000_001_000,
            ),
            assistant_item("a1", 1, "Updated engine.", false, 1_750_000_002_000),
        ];
        grouper.reconcile(&items, &[], false);

        let after = diff_cache_stats();
        assert!(
            after.hits >= before.hits + 2,
            "WorkGroup and TurnDiffSummary must hit the shared diff cache"
        );

        let work_lines = grouper
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => wg
                    .semantic_groups
                    .iter()
                    .flat_map(|sg| &sg.steps)
                    .find_map(|step| match step {
                        WorkStep::Edit { summary, .. } => Some(Arc::clone(&summary.lines)),
                        _ => None,
                    }),
                _ => None,
            })
            .expect("WorkGroup edit step");

        let footer_lines = grouper
            .rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::TurnFooter(footer) => footer
                    .diff_files
                    .first()
                    .map(|file| Arc::clone(&file.lines)),
                _ => None,
            })
            .expect("TurnFooter diff file");

        assert!(
            Arc::ptr_eq(&work_lines, &footer_lines),
            "WorkGroup and TurnDiffSummary must share the cached Arc line buffer"
        );

        // Push past DIFF_CACHE_CAPACITY and verify the LRU bound holds strictly.
        for idx in 0..(DIFF_CACHE_CAPACITY + 24) {
            let unique = ToolDiff {
                path: format!("src/file_{idx}.rs"),
                old_text: Some(format!("old {idx}")),
                new_text: format!("new {idx}"),
                change_type: Some(ToolDiffChangeType::Edited),
                truncated: None,
                precomputed: None,
            };
            let _ = compute_tool_diff_summary(&unique);
        }

        assert_eq!(diff_cache_stats().len, DIFF_CACHE_CAPACITY);
    }
}
