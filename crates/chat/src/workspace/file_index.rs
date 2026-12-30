use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use gpui_tokio::spawn_blocking;
use nmd_base::id::WorkspaceId;
use nmd_base::path::normalize_local_path;
use nmd_platform::path::to_native_path_buf;
use nmd_platform::process_stdio::spawn_with_async_stdio;
use nmd_protocol::chat::{FileReference, FileReferenceType};
use nmd_storage::records::WorkspaceConfig;
use parking_lot::Mutex;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::runtime::Handle as TokioHandle;
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::workspace::build_additional_dir_labels;
use crate::workspace::singleflight_cache::SingleflightLruCache;

pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(15);
pub const DEFAULT_MAX_CACHED_WORKSPACES: usize = 4;
pub const DEFAULT_MAX_INDEX_FILES: usize = 20_000;
pub const DEFAULT_MAX_INDEX_ENTRIES: usize = 25_000;
const MAX_WALK_DEPTH: usize = 14;
const GIT_MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;
const REAPER_SLEEP_FLOOR: Duration = Duration::from_millis(50);

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "dist",
    "out",
    "build",
    "target",
    ".next",
    ".nuxt",
    ".turbo",
    ".cache",
    "__pycache__",
    ".venv",
    "venv",
    "coverage",
];

#[derive(Clone, Debug)]
pub struct WorkspaceFileIndexOptions {
    pub cache_ttl: Duration,
    pub max_cached_workspaces: usize,
    pub max_index_files: usize,
    pub max_index_entries: usize,
}

impl Default for WorkspaceFileIndexOptions {
    fn default() -> Self {
        Self {
            cache_ttl: DEFAULT_CACHE_TTL,
            max_cached_workspaces: DEFAULT_MAX_CACHED_WORKSPACES,
            max_index_files: DEFAULT_MAX_INDEX_FILES,
            max_index_entries: DEFAULT_MAX_INDEX_ENTRIES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceFileSearchResult {
    pub files: Vec<FileReference>,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
struct IndexedRoot {
    root_dir: PathBuf,
    prefix_len: usize,
}

#[derive(Clone, Debug)]
struct IndexedEntry {
    relative_path: String,
    /// Allocated only when `relative_path` differs from its lowercased form.
    lower_path: Option<String>,
    lower_base_offset: u32,
    root_idx: u16,
    depth: u16,
    reference_type: FileReferenceType,
}

impl IndexedEntry {
    fn lower_path(&self) -> &str {
        self.lower_path.as_deref().unwrap_or(&self.relative_path)
    }

    fn lower_base(&self) -> &str {
        let lower = self.lower_path();
        lower
            .get(self.lower_base_offset as usize..)
            .unwrap_or(lower)
            .trim_end_matches('/')
    }

    fn to_file_reference(&self, roots: &[IndexedRoot]) -> FileReference {
        let absolute_path = roots
            .get(self.root_idx as usize)
            .map(|root| {
                let rel_in_root = self
                    .relative_path
                    .get(root.prefix_len..)
                    .unwrap_or(self.relative_path.as_str());
                clean_display_path(&root.root_dir.join(rel_in_root))
            })
            .unwrap_or_else(|| self.relative_path.clone());

        FileReference {
            relative_path: self.relative_path.clone(),
            absolute_path,
            reference_type: self.reference_type,
        }
    }
}

#[derive(Clone, Debug)]
struct WorkspaceCacheEntry {
    expires_at: Instant,
    roots: Arc<[IndexedRoot]>,
    entries: Arc<[IndexedEntry]>,
    truncated: bool,
}

struct FileIndexInner {
    cache: SingleflightLruCache<WorkspaceId, WorkspaceCacheEntry, WorkspaceCacheEntry>,
    reaper_task: Mutex<Option<JoinHandle<()>>>,
}

/// Indexes workspace roots using `git ls-files` (falling back to a bounded directory walk),
/// deduplicates concurrent cold builds, guards commits against `invalidate()` races with a
/// generation counter, and ranks matches using a bounded top-K heap.
pub struct WorkspaceFileIndex {
    options: WorkspaceFileIndexOptions,
    build_count: AtomicU64,
    inner: Arc<FileIndexInner>,
}

impl Drop for WorkspaceFileIndex {
    fn drop(&mut self) {
        if let Some(handle) = self.inner.reaper_task.lock().take() {
            handle.abort();
        }
    }
}

impl WorkspaceFileIndex {
    pub fn new(options: WorkspaceFileIndexOptions) -> Self {
        let max_index_files = options.max_index_files.max(1);
        let max_index_entries = options.max_index_entries.max(max_index_files);
        let max_cached_workspaces = options.max_cached_workspaces.max(1);

        Self {
            options: WorkspaceFileIndexOptions {
                cache_ttl: options.cache_ttl,
                max_cached_workspaces,
                max_index_files,
                max_index_entries,
            },
            build_count: AtomicU64::new(0),
            inner: Arc::new(FileIndexInner {
                cache: SingleflightLruCache::new(max_cached_workspaces),
                reaper_task: Mutex::new(None),
            }),
        }
    }

    pub fn build_count(&self) -> u64 {
        self.build_count.load(AtomicOrdering::SeqCst)
    }

    pub fn cached_workspace_count(&self) -> usize {
        self.inner.cache.len()
    }

    pub fn invalidate(&self, workspace_id: Option<&WorkspaceId>) {
        self.inner.cache.invalidate(workspace_id);
    }

    pub async fn search(
        &self,
        workspace: &WorkspaceConfig,
        query: &str,
        limit: usize,
    ) -> WorkspaceFileSearchResult {
        let cached = self.get_or_build_index(workspace).await;
        let normalized_query = query.trim().to_lowercase().replace('\\', "/");
        let terms: Vec<&str> = normalized_query
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .collect();
        let safe_limit = limit.clamp(1, 100);
        let files = rank_top_k(&cached.entries, &cached.roots, &terms, safe_limit);
        WorkspaceFileSearchResult {
            files,
            truncated: cached.truncated,
        }
    }

    pub async fn resolve_file_ref(
        &self,
        workspace: &WorkspaceConfig,
        raw_file_path: &str,
    ) -> Option<FileReference> {
        let normalized = normalize_local_path(raw_file_path);

        if normalized.is_empty() {
            return None;
        }

        let input_path = to_native_path_buf(&normalized);

        let candidate = if input_path.is_absolute() {
            input_path
        } else {
            Path::new(&workspace.root_path).join(input_path)
        };

        let meta = {
            let probe = candidate.clone();
            spawn_blocking(move || fs::metadata(probe))
                .await
                .ok()?
                .ok()?
        };

        let ty = if meta.is_dir() {
            FileReferenceType::Directory
        } else if meta.is_file() {
            FileReferenceType::File
        } else {
            return None;
        };

        let normalized_abs = clean_display_path(&candidate);

        if let Some(rel) = relative_if_inside(Path::new(&workspace.root_path), &candidate) {
            let relative_path = if rel.is_empty() {
                Path::new(&workspace.root_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(".")
                    .to_string()
            } else {
                rel
            };

            return Some(FileReference {
                relative_path,
                absolute_path: normalized_abs,
                reference_type: ty,
            });
        }

        let additional_labels = build_additional_dir_labels(&workspace.additional_dirs);

        for (extra_dir, prefix) in workspace.additional_dirs.iter().zip(additional_labels) {
            if extra_dir.trim().is_empty() {
                continue;
            }

            if let Some(rel) = relative_if_inside(Path::new(extra_dir), &candidate) {
                let relative_path = if rel.is_empty() {
                    prefix
                } else {
                    format!("{prefix}/{rel}")
                };

                return Some(FileReference {
                    relative_path,
                    absolute_path: normalized_abs,
                    reference_type: ty,
                });
            }
        }

        let rel_fallback = to_posix_relative(&normalized_abs);

        let relative_path = if rel_fallback.is_empty() {
            normalized_abs.clone()
        } else {
            rel_fallback
        };

        Some(FileReference {
            relative_path,
            absolute_path: normalized_abs,
            reference_type: ty,
        })
    }

    async fn get_or_build_index(&self, workspace: &WorkspaceConfig) -> WorkspaceCacheEntry {
        let entry = self
            .inner
            .cache
            .get_or_run(
                workspace.id.clone(),
                |entry| Some(entry.clone()),
                |entry| entry.expires_at <= Instant::now(),
                |_| async {
                    let built = self.build_index_snapshot(workspace).await;
                    (built.clone(), Some(built))
                },
                || async { self.build_index_snapshot(workspace).await },
            )
            .await;

        self.arm_expiry_reaper();

        entry
    }

    fn arm_expiry_reaper(&self) {
        if self.inner.cache.len() == 0 {
            return;
        }

        let mut reaper_guard = self.inner.reaper_task.lock();

        if reaper_guard
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
        {
            return;
        }

        let Ok(rt) = TokioHandle::try_current() else {
            return;
        };

        let weak_inner = Arc::downgrade(&self.inner);

        let handle = rt.spawn(async move {
            loop {
                let Some(inner) = weak_inner.upgrade() else {
                    break;
                };

                let now = Instant::now();
                let next_deadline = inner.cache.prune_and_next_deadline(
                    |entry| entry.expires_at <= now,
                    |entry| entry.expires_at,
                );

                if let Some(deadline) = next_deadline {
                    drop(inner);
                    let wait = deadline
                        .saturating_duration_since(Instant::now())
                        .max(REAPER_SLEEP_FLOOR);
                    sleep(wait).await;
                    continue;
                }

                // Clear the slot under lock only after confirming no concurrent insert arrived.
                let mut guard = inner.reaper_task.lock();

                if inner.cache.len() == 0 {
                    *guard = None;
                    break;
                }
            }
        });

        *reaper_guard = Some(handle);
    }

    async fn build_index_snapshot(&self, workspace: &WorkspaceConfig) -> WorkspaceCacheEntry {
        self.build_count.fetch_add(1, AtomicOrdering::SeqCst);
        let mut roots: Vec<(PathBuf, Option<String>)> =
            vec![(PathBuf::from(&workspace.root_path), None)];

        let additional_labels = build_additional_dir_labels(&workspace.additional_dirs);

        for (dir, label) in workspace.additional_dirs.iter().zip(additional_labels) {
            if !dir.trim().is_empty() && roots.len() < usize::from(u16::MAX) {
                roots.push((PathBuf::from(dir), Some(label)));
            }
        }

        let mut indexed_roots = Vec::with_capacity(roots.len());
        let mut entries = Vec::new();
        let mut seen_paths = HashSet::new();
        let mut file_count = 0_usize;
        let mut truncated = false;

        for (root_dir, prefix) in roots {
            let root_idx = indexed_roots.len() as u16;
            let prefix_len = prefix.as_ref().map_or(0, |label| label.len() + 1);
            indexed_roots.push(IndexedRoot {
                root_dir: root_dir.clone(),
                prefix_len,
            });

            let remaining_files = self
                .options
                .max_index_files
                .saturating_sub(file_count)
                .min(self.options.max_index_entries.saturating_sub(entries.len()));

            if remaining_files == 0 {
                truncated = true;
                break;
            }

            let (rel_files, root_truncated) =
                match list_files_with_git(&root_dir, remaining_files).await {
                    Some(res) => res,
                    None => list_files_with_walk(&root_dir, remaining_files).await,
                };

            if root_truncated {
                truncated = true;
            }

            let mut dirs_in_root = HashSet::new();

            for rel_file in rel_files {
                if entries.len() >= self.options.max_index_entries {
                    truncated = true;
                    break;
                }

                let display_path = match &prefix {
                    Some(label) => format!("{label}/{rel_file}"),
                    None => rel_file.clone(),
                };

                if seen_paths.insert(display_path.clone()) {
                    file_count += 1;
                    entries.push(build_indexed_entry(
                        display_path,
                        root_idx,
                        FileReferenceType::File,
                    ));
                }

                let segments: Vec<&str> = rel_file.split('/').collect();

                for idx in 1..segments.len() {
                    if dirs_in_root.len() >= self.options.max_index_entries {
                        truncated = true;
                        break;
                    }
                    dirs_in_root.insert(segments[..idx].join("/"));
                }
            }

            for rel_dir in dirs_in_root {
                if entries.len() >= self.options.max_index_entries {
                    truncated = true;
                    break;
                }

                let display_path = match &prefix {
                    Some(label) => format!("{label}/{rel_dir}"),
                    None => rel_dir.clone(),
                };

                if !seen_paths.insert(display_path.clone()) {
                    continue;
                }

                entries.push(build_indexed_entry(
                    display_path,
                    root_idx,
                    FileReferenceType::Directory,
                ));
            }
        }

        WorkspaceCacheEntry {
            expires_at: Instant::now() + self.options.cache_ttl,
            roots: Arc::from(indexed_roots),
            entries: Arc::from(entries),
            truncated,
        }
    }
}

impl Default for WorkspaceFileIndex {
    fn default() -> Self {
        Self::new(WorkspaceFileIndexOptions::default())
    }
}

#[derive(Clone, Debug)]
struct WorstFirstCandidate<'a> {
    entry: &'a IndexedEntry,
    score: i64,
}

impl WorstFirstCandidate<'_> {
    /// Returns `Ordering::Less` when `self` is a BETTER match than `other`
    /// (higher score, shallower depth, shorter path, lexicographically earlier).
    fn cmp_better(&self, other: &Self) -> Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| self.entry.depth.cmp(&other.entry.depth))
            .then_with(|| {
                self.entry
                    .relative_path
                    .len()
                    .cmp(&other.entry.relative_path.len())
            })
            .then_with(|| self.entry.lower_path().cmp(other.entry.lower_path()))
            .then_with(|| self.entry.relative_path.cmp(&other.entry.relative_path))
    }
}

impl PartialEq for WorstFirstCandidate<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_better(other) == Ordering::Equal
    }
}

impl Eq for WorstFirstCandidate<'_> {}

impl PartialOrd for WorstFirstCandidate<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Orders worse candidates as `Greater` so `BinaryHeap::peek()` always holds the worst
/// retained match in the bounded top-K heap.
impl Ord for WorstFirstCandidate<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_better(other)
    }
}

fn rank_top_k(
    entries: &[IndexedEntry],
    roots: &[IndexedRoot],
    terms: &[&str],
    limit: usize,
) -> Vec<FileReference> {
    let mut heap: BinaryHeap<WorstFirstCandidate<'_>> = BinaryHeap::with_capacity(limit + 1);

    for entry in entries {
        let Some(score) = score_entry(entry, terms) else {
            continue;
        };

        let candidate = WorstFirstCandidate { entry, score };

        if heap.len() < limit {
            heap.push(candidate);
            continue;
        }

        if let Some(worst) = heap.peek() {
            if score < worst.score {
                continue;
            }
            if candidate.cmp_better(worst) == Ordering::Less {
                heap.pop();
                heap.push(candidate);
            }
        }
    }

    let mut ranked: Vec<WorstFirstCandidate<'_>> = heap.into_vec();
    ranked.sort_by(WorstFirstCandidate::cmp_better);

    ranked
        .into_iter()
        .map(|item| item.entry.to_file_reference(roots))
        .collect()
}

fn score_entry(entry: &IndexedEntry, terms: &[&str]) -> Option<i64> {
    if terms.is_empty() {
        let file_bonus = if entry.reference_type == FileReferenceType::File {
            4
        } else {
            0
        };

        return Some(100 - i64::from(entry.depth) * 8 + file_bonus);
    }

    let lower_path = entry.lower_path();
    let lower_base = entry.lower_base();
    let mut total = 0_i64;

    for &term in terms {
        let term_score = if lower_base == term {
            160
        } else if lower_base.starts_with(term) {
            125
        } else if lower_base.contains(term) {
            95
        } else if lower_path.contains(term) {
            70
        } else {
            let sub_base = subsequence_score(lower_base, term);
            let sub_path = subsequence_score(lower_path, term);
            if sub_base == 0 && sub_path == 0 {
                return None;
            }
            (sub_base + 15).max(sub_path)
        };

        total += term_score;
    }

    let file_bonus = if entry.reference_type == FileReferenceType::File {
        5
    } else {
        0
    };

    Some(total + file_bonus - i64::from(entry.depth) * 2)
}

fn subsequence_score(target: &str, query: &str) -> i64 {
    let target_chars: Vec<char> = target.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();

    if query_chars.is_empty() {
        return 0;
    }

    let mut qi = 0_usize;
    let mut score = 0_i64;
    let mut consecutive = 0_i64;

    for (ti, &ch) in target_chars.iter().enumerate() {
        if qi >= query_chars.len() {
            break;
        }
        if ch != query_chars[qi] {
            consecutive = 0;
            continue;
        }

        let is_boundary = ti == 0 || matches!(target_chars[ti - 1], '/' | '-' | '_' | '.' | ' ');
        score += 4 + if is_boundary { 6 } else { 0 } + consecutive * 3;
        consecutive += 1;
        qi += 1;
    }

    if qi == query_chars.len() { score } else { 0 }
}

async fn list_files_with_git(dir_path: &Path, max_files: usize) -> Option<(Vec<String>, bool)> {
    if max_files == 0 {
        return Some((Vec::new(), false));
    }

    let mut cmd = Command::new("git");

    cmd.args([
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
    ])
    .current_dir(dir_path)
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    nmd_platform::configure_no_window(cmd.as_std_mut());
    let spawned = spawn_with_async_stdio(cmd, false, true, false).ok()?;
    let mut child = spawned.child;
    let mut stdout = spawned.stdout?;

    let mut files = Vec::new();
    let mut pending = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    let mut total_bytes = 0_usize;
    let mut truncated = false;

    loop {
        let read = stdout.read(&mut chunk).await.ok()?;

        if read == 0 {
            break;
        }

        total_bytes += read;
        let mut offset = 0_usize;

        while offset < read {
            if let Some(rel_nul) = chunk[offset..read].iter().position(|&b| b == 0) {
                let nul_idx = offset + rel_nul;

                let entry_bytes: &[u8] = if pending.is_empty() {
                    &chunk[offset..nul_idx]
                } else {
                    pending.extend_from_slice(&chunk[offset..nul_idx]);
                    &pending
                };

                if let Ok(raw_str) = str::from_utf8(entry_bytes) {
                    let normalized = to_posix_relative(raw_str.trim());

                    if !normalized.is_empty() {
                        if files.len() >= max_files {
                            let _ = child.kill().await;
                            return Some((files, true));
                        }
                        files.push(normalized);
                    }
                }

                pending.clear();
                offset = nul_idx + 1;
            } else {
                pending.extend_from_slice(&chunk[offset..read]);
                break;
            }
        }

        if total_bytes > GIT_MAX_BUFFER_BYTES || pending.len() > GIT_MAX_BUFFER_BYTES {
            let _ = child.kill().await;
            return if files.is_empty() {
                None
            } else {
                Some((files, true))
            };
        }
    }

    let status = child.wait().await.ok()?;

    if !status.success() {
        return None;
    }

    if !pending.is_empty()
        && let Ok(raw_str) = str::from_utf8(&pending)
    {
        let normalized = to_posix_relative(raw_str.trim());

        if !normalized.is_empty() {
            if files.len() >= max_files {
                truncated = true;
            } else {
                files.push(normalized);
            }
        }
    }

    Some((files, truncated))
}

async fn list_files_with_walk(root_dir: &Path, max_files: usize) -> (Vec<String>, bool) {
    let root = root_dir.to_path_buf();
    spawn_blocking(move || walk_directory_sync(&root, max_files))
        .await
        .unwrap_or_else(|_| (Vec::new(), false))
}

fn walk_directory_sync(root_dir: &Path, max_files: usize) -> (Vec<String>, bool) {
    let mut files = Vec::new();
    let mut truncated = false;
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root_dir.to_path_buf(), String::new(), 0)];

    while let Some((dir, prefix, depth)) = stack.pop() {
        if depth > MAX_WALK_DEPTH {
            continue;
        }
        if files.len() >= max_files {
            truncated = true;
            break;
        }
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };

        let mut subdirs = Vec::new();

        for entry in read_dir.flatten() {
            if files.len() >= max_files {
                truncated = true;
                break;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }

            let name = entry.file_name().to_string_lossy().to_string();

            if file_type.is_dir() {
                if IGNORED_DIRS.contains(&name.as_str()) {
                    continue;
                }

                let next_prefix = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };

                subdirs.push((entry.path(), next_prefix, depth + 1));
            } else if file_type.is_file() {
                let rel = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };

                files.push(rel);
            }
        }

        for subdir in subdirs.into_iter().rev() {
            stack.push(subdir);
        }
    }

    (files, truncated)
}

fn build_indexed_entry(
    relative_path: String,
    root_idx: u16,
    reference_type: FileReferenceType,
) -> IndexedEntry {
    let lower_path =
        if relative_path.is_ascii() && relative_path.bytes().all(|b| !b.is_ascii_uppercase()) {
            None
        } else {
            let lowered = relative_path.to_lowercase();
            (lowered != relative_path).then_some(lowered)
        };

    let lower = lower_path.as_deref().unwrap_or(&relative_path);
    let trimmed = lower.trim_end_matches('/');
    let lower_base_offset = trimmed
        .rfind('/')
        .map_or(0, |pos| pos.saturating_add(1))
        .min(u32::MAX as usize) as u32;

    let depth = lower
        .split('/')
        .filter(|part| !part.is_empty())
        .count()
        .min(usize::from(u16::MAX)) as u16;

    IndexedEntry {
        relative_path,
        lower_path,
        lower_base_offset,
        root_idx,
        depth,
        reference_type,
    }
}

fn to_posix_relative(raw: &str) -> String {
    raw.replace('\\', "/")
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_string()
}

fn clean_display_path(path: &Path) -> String {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }

    normalized.to_string_lossy().to_string()
}

fn relative_if_inside(root: &Path, target: &Path) -> Option<String> {
    let clean_root = PathBuf::from(clean_display_path(root));
    let clean_target = PathBuf::from(clean_display_path(target));
    let stripped = clean_target.strip_prefix(&clean_root).ok()?;
    Some(to_posix_relative(&stripped.to_string_lossy()))
}
