//! High-performance `imara-diff` line differ, shared 128-entry LRU cache,
//! and bounded unified diff hunk builder.

pub use nmd_chat_core::diff::MaterializedDiffLineType as DiffLineType;

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::SharedString;
use nmd_base::path::{
    short_display_path as protocol_short_display_path,
    split_display_file_path as protocol_split_display_file_path,
};
use nmd_chat_core::diff::{format_unified_patch_lines, materialize_tool_diff};
use nmd_protocol::chat::{ToolDiff, ToolDiffChangeType};
use nmd_ui::FileIconId;

use crate::cache_util::{BoundedLru, FNV_OFFSET_BASIS, fnv_mix};

pub const INITIAL_VISIBLE_DIFF_LINES: usize = 160;
pub const DIFF_CACHE_CAPACITY: usize = 128;
pub const MAX_DIFF_CACHE_BYTES: usize = 4 * 1024 * 1024;
pub const DIFF_CACHE_IDLE_TTL: Duration = Duration::from_secs(120);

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
    /// Estimates heap bytes retained by this cached diff preview.
    pub fn estimated_bytes(&self) -> usize {
        self.total_text_bytes
            .saturating_add(
                self.lines
                    .len()
                    .saturating_mul(size_of::<DiffPreviewLine>()),
            )
            .saturating_add(self.path.len())
            .saturating_add(self.display_name.len())
            .saturating_add(size_of::<Self>())
    }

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
    pub total_bytes: usize,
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
        let mut sip = DefaultHasher::new();
        diff.path.hash(&mut sip);
        diff.change_type.hash(&mut sip);
        diff.truncated.hash(&mut sip);

        if let Some(pre) = &diff.precomputed {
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

        diff.old_text.hash(&mut sip);
        diff.new_text.hash(&mut sip);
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

struct SharedDiffCache {
    lru: BoundedLru<DiffCacheKey, FileDiffSummary>,
    hits: u64,
    misses: u64,
}

impl Default for SharedDiffCache {
    fn default() -> Self {
        Self {
            lru: BoundedLru::with_byte_limit(DIFF_CACHE_CAPACITY, MAX_DIFF_CACHE_BYTES),
            hits: 0,
            misses: 0,
        }
    }
}

impl SharedDiffCache {
    fn get(&mut self, key: &DiffCacheKey) -> Option<FileDiffSummary> {
        if let Some(summary) = self.lru.get_lru(key) {
            self.hits = self.hits.saturating_add(1);
            return Some(summary.clone());
        }
        self.misses = self.misses.saturating_add(1);
        None
    }

    fn clear(&mut self) {
        let _ = self.lru.clear();
        self.hits = 0;
        self.misses = 0;
    }
}

thread_local! {
    static SHARED_DIFF_CACHE: RefCell<SharedDiffCache> =
        RefCell::new(SharedDiffCache::default());
}

/// Returns current entry count, retained bytes, hits, and misses for the shared diff cache.
pub fn diff_cache_stats() -> DiffCacheStats {
    SHARED_DIFF_CACHE.with(|cache| {
        let cache = cache.borrow();

        DiffCacheStats {
            len: cache.lru.len(),
            total_bytes: cache.lru.total_bytes(),
            hits: cache.hits,
            misses: cache.misses,
        }
    })
}

pub(crate) fn has_cached_diffs() -> bool {
    SHARED_DIFF_CACHE.with(|cache| !cache.borrow().lru.is_empty())
}

pub(crate) fn evict_stale_diffs(now: Instant, max_age: Duration) -> Option<Duration> {
    SHARED_DIFF_CACHE.with(|cache| {
        let mut state = cache.borrow_mut();
        let (_, next_retry) = state.lru.evict_unpinned_older_than(now, max_age, |_| false);
        next_retry
    })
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
    let estimated_bytes = summary.estimated_bytes();

    SHARED_DIFF_CACHE.with(|cache| {
        let _ = cache
            .borrow_mut()
            .lru
            .insert(key, summary.clone(), estimated_bytes);
    });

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
    let total_text_bytes = preview_lines.iter().map(|line| line.text.len()).sum();

    FileDiffSummary {
        path: SharedString::from(diff.path.clone()),
        display_name: short_display_path(&diff.path),
        icon: FileIconId::from_file_path(&diff.path),
        change_type: materialized.change_type,
        added: materialized.added,
        deleted: materialized.deleted,
        truncated: materialized.truncated,
        content_hash: diff
            .precomputed
            .as_ref()
            .map_or(content_hash, |pre| pre.content_hash),
        total_text_bytes,
        lines: Arc::new(preview_lines),
    }
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{ToolCallStatus, ToolCallType};

    use super::*;
    use crate::grouper::tests::{assistant_item, tool_item, user_item};
    use crate::grouper::{PreparedRow, TranscriptGrouper, WorkStep};

    #[test]
    fn imara_diff_computes_hunks_separators_shared_cache_and_bounds() {
        clear_diff_cache();
        let old_lines: Vec<String> = (1..=40).map(|idx| format!("line {idx}")).collect();
        let mut new_lines = old_lines.clone();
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
            detail_omitted: false,
        };
        let summary = compute_tool_diff_summary(&diff);

        assert_eq!((summary.added, summary.deleted), (3, 2));
        assert!(summary.lines.iter().any(
            |line| matches!(line.ty, DiffLineType::HunkSeparator { omitted } if omitted > 15)
        ));

        let patch = summary.to_unified_patch();
        assert!(patch.starts_with("--- a/src/engine.rs\n+++ b/src/engine.rs\n"));
        assert!(patch.contains("@@ "));
        assert!(patch.contains("-line 3\n+line 3 edited\n"));
        assert!(patch.contains("+line 41 added\n"));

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
        assert!(diff_cache_stats().hits >= before.hits + 2);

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
                PreparedRow::TurnFooter(footer) => {
                    footer.diff_files.first().map(|f| Arc::clone(&f.lines))
                }
                _ => None,
            })
            .expect("TurnFooter diff file");
        assert!(Arc::ptr_eq(&work_lines, &footer_lines));

        for idx in 0..(DIFF_CACHE_CAPACITY + 24) {
            let _ = compute_tool_diff_summary(&ToolDiff {
                path: format!("src/file_{idx}.rs"),
                old_text: Some(format!("old {idx}")),
                new_text: format!("new {idx}"),
                change_type: Some(ToolDiffChangeType::Edited),
                truncated: None,
                precomputed: None,
                detail_omitted: false,
            });
        }

        assert_eq!(diff_cache_stats().len, DIFF_CACHE_CAPACITY);
    }

    #[test]
    fn diff_cache_enforces_byte_budget_and_evicts_stale_entries() {
        clear_diff_cache();
        let large_chunk = "x".repeat(400);
        let large_new: String = (0..1_500)
            .map(|idx| format!("{idx:04} {large_chunk}"))
            .collect::<Vec<_>>()
            .join("\n");

        for idx in 0..16 {
            let _ = compute_tool_diff_summary(&ToolDiff {
                path: format!("src/big_{idx}.rs"),
                old_text: Some(format!("old {idx}")),
                new_text: format!("// file {idx}\n{large_new}"),
                change_type: Some(ToolDiffChangeType::Edited),
                truncated: None,
                precomputed: None,
                detail_omitted: false,
            });
        }

        let stats = diff_cache_stats();
        assert!(stats.len < 16);
        assert!(stats.total_bytes <= MAX_DIFF_CACHE_BYTES);

        let future = Instant::now() + DIFF_CACHE_IDLE_TTL + Duration::from_secs(1);
        assert!(evict_stale_diffs(future, DIFF_CACHE_IDLE_TTL).is_none());
        assert_eq!(diff_cache_stats().len, 0);
    }
}
