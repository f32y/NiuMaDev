use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use nmd_base::id::WorkspaceId;
use nmd_base::path::normalize_local_path;
use nmd_platform::blocking as task;
use nmd_platform::path::to_native_path_buf;
use nmd_protocol::chat::{FileReference, FileReferenceType};
use nmd_storage::records::WorkspaceConfig;
use parking_lot::Mutex;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;

pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(15);
pub const DEFAULT_MAX_CACHED_WORKSPACES: usize = 8;
pub const DEFAULT_MAX_INDEX_FILES: usize = 20_000;
pub const DEFAULT_MAX_INDEX_ENTRIES: usize = 25_000;
const MAX_WALK_DEPTH: usize = 14;
const GIT_MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;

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
struct IndexedEntry {
    file_ref: FileReference,
    lower_path: String,
    lower_base: String,
    depth: usize,
}

#[derive(Clone, Debug)]
struct WorkspaceCacheEntry {
    expires_at: Instant,
    entries: Arc<[IndexedEntry]>,
    truncated: bool,
}

struct InFlightBuild {
    id: u64,
    rx: watch::Receiver<Option<WorkspaceCacheEntry>>,
}

struct InFlightBuildGuard<'a> {
    state: &'a Mutex<IndexState>,
    workspace_id: WorkspaceId,
    id: u64,
    armed: bool,
}

impl InFlightBuildGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightBuildGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let mut guard = self.state.lock();

        if guard
            .in_flight
            .get(&self.workspace_id)
            .is_some_and(|entry| entry.id == self.id)
        {
            guard.in_flight.remove(&self.workspace_id);
        }
    }
}

struct IndexState {
    cache: HashMap<WorkspaceId, WorkspaceCacheEntry>,
    cache_order: VecDeque<WorkspaceId>,
    in_flight: HashMap<WorkspaceId, InFlightBuild>,
}

/// Indexes workspace roots using `git ls-files` (falling back to a bounded directory walk),
/// deduplicates concurrent cold builds, guards commits against `invalidate()` races with a
/// generation counter, and ranks matches using a bounded top-K heap.
pub struct WorkspaceFileIndex {
    options: WorkspaceFileIndexOptions,
    generation: AtomicU64,
    next_in_flight_id: AtomicU64,
    build_count: AtomicU64,
    state: Mutex<IndexState>,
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
            generation: AtomicU64::new(0),
            next_in_flight_id: AtomicU64::new(1),
            build_count: AtomicU64::new(0),
            state: Mutex::new(IndexState {
                cache: HashMap::new(),
                cache_order: VecDeque::new(),
                in_flight: HashMap::new(),
            }),
        }
    }

    pub fn build_count(&self) -> u64 {
        self.build_count.load(AtomicOrdering::SeqCst)
    }

    pub fn invalidate(&self, workspace_id: Option<&WorkspaceId>) {
        self.generation.fetch_add(1, AtomicOrdering::SeqCst);

        let (dropped_entries, dropped_in_flight) = {
            let mut guard = self.state.lock();

            if let Some(id) = workspace_id {
                let entry = guard.cache.remove(id);

                guard.cache_order.retain(|existing| existing != id);

                let in_flight = guard.in_flight.remove(id);

                (
                    entry.into_iter().collect::<Vec<_>>(),
                    in_flight.into_iter().collect::<Vec<_>>(),
                )
            } else {
                let entries: Vec<_> = guard.cache.drain().map(|(_, v)| v).collect();

                guard.cache_order.clear();

                let in_flight: Vec<_> = guard.in_flight.drain().map(|(_, v)| v).collect();

                (entries, in_flight)
            }
        };

        drop(dropped_entries);
        drop(dropped_in_flight);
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
        let files = rank_top_k(&cached.entries, &terms, safe_limit);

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

            task::spawn_blocking(move || fs::metadata(probe))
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

        for extra_dir in &workspace.additional_dirs {
            if let Some(rel) = relative_if_inside(Path::new(extra_dir), &candidate) {
                let prefix = format!("[{}]", make_additional_root_label(extra_dir));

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
        enum LookupOutcome {
            Hit(WorkspaceCacheEntry),
            Wait(watch::Receiver<Option<WorkspaceCacheEntry>>),
            Build(watch::Sender<Option<WorkspaceCacheEntry>>, u64, u64),
        }

        let (outcome, evicted) = {
            let mut guard = self.state.lock();

            let now = Instant::now();

            let evicted = prune_cache(&mut guard, now, self.options.max_cached_workspaces);

            let outcome = if let Some(entry) = guard.cache.get(&workspace.id).cloned() {
                touch_lru(&mut guard.cache_order, &workspace.id);

                LookupOutcome::Hit(entry)
            } else if let Some(existing) = guard.in_flight.get(&workspace.id) {
                LookupOutcome::Wait(existing.rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                let build_gen = self.generation.load(AtomicOrdering::SeqCst);
                let build_id = self.next_in_flight_id.fetch_add(1, AtomicOrdering::Relaxed);

                guard
                    .in_flight
                    .insert(workspace.id.clone(), InFlightBuild { id: build_id, rx });

                LookupOutcome::Build(tx, build_gen, build_id)
            };

            (outcome, evicted)
        };

        drop(evicted);

        match outcome {
            LookupOutcome::Hit(entry) => entry,
            LookupOutcome::Wait(mut rx) => {
                loop {
                    if let Some(entry) = rx.borrow().clone() {
                        return entry;
                    }

                    if rx.changed().await.is_err() {
                        break;
                    }
                }

                // Fallback build if the leader was invalidated/dropped before publishing.
                self.build_index_snapshot(workspace).await
            }
            LookupOutcome::Build(tx, build_gen, build_id) => {
                let mut in_flight_guard = InFlightBuildGuard {
                    state: &self.state,
                    workspace_id: workspace.id.clone(),
                    id: build_id,
                    armed: true,
                };

                let built = self.build_index_snapshot(workspace).await;
                let current_gen = self.generation.load(AtomicOrdering::SeqCst);

                let evicted = {
                    let mut guard = self.state.lock();

                    if guard
                        .in_flight
                        .get(&workspace.id)
                        .is_some_and(|entry| entry.id == build_id)
                    {
                        guard.in_flight.remove(&workspace.id);
                    }

                    in_flight_guard.disarm();

                    if current_gen == build_gen {
                        let replaced = guard.cache.insert(workspace.id.clone(), built.clone());

                        touch_lru(&mut guard.cache_order, &workspace.id);

                        let mut evicted = prune_cache(
                            &mut guard,
                            Instant::now(),
                            self.options.max_cached_workspaces,
                        );

                        if let Some(old) = replaced {
                            evicted.push(old);
                        }

                        evicted
                    } else {
                        Vec::new()
                    }
                };

                drop(evicted);

                let _ = tx.send(Some(built.clone()));

                built
            }
        }
    }

    async fn build_index_snapshot(&self, workspace: &WorkspaceConfig) -> WorkspaceCacheEntry {
        self.build_count.fetch_add(1, AtomicOrdering::SeqCst);

        let mut roots: Vec<(PathBuf, Option<String>)> =
            vec![(PathBuf::from(&workspace.root_path), None)];

        for dir in &workspace.additional_dirs {
            if !dir.trim().is_empty() {
                roots.push((
                    PathBuf::from(dir),
                    Some(format!("[{}]", make_additional_root_label(dir))),
                ));
            }
        }

        let mut entries = Vec::new();
        let mut seen_paths = HashSet::new();
        let mut file_count = 0_usize;
        let mut truncated = false;

        for (root_dir, prefix) in roots {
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

                    let abs_path = clean_display_path(&root_dir.join(&rel_file));

                    entries.push(build_indexed_entry(FileReference {
                        relative_path: display_path,
                        absolute_path: abs_path,
                        reference_type: FileReferenceType::File,
                    }));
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

                let abs_path = clean_display_path(&root_dir.join(&rel_dir));

                entries.push(build_indexed_entry(FileReference {
                    relative_path: display_path,
                    absolute_path: abs_path,
                    reference_type: FileReferenceType::Directory,
                }));
            }
        }

        WorkspaceCacheEntry {
            expires_at: Instant::now() + self.options.cache_ttl,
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
                    .file_ref
                    .relative_path
                    .len()
                    .cmp(&other.entry.file_ref.relative_path.len())
            })
            .then_with(|| self.entry.lower_path.cmp(&other.entry.lower_path))
            .then_with(|| {
                self.entry
                    .file_ref
                    .relative_path
                    .cmp(&other.entry.file_ref.relative_path)
            })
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

fn rank_top_k(entries: &[IndexedEntry], terms: &[&str], limit: usize) -> Vec<FileReference> {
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
        .map(|item| item.entry.file_ref.clone())
        .collect()
}

fn score_entry(entry: &IndexedEntry, terms: &[&str]) -> Option<i64> {
    if terms.is_empty() {
        let file_bonus = if entry.file_ref.reference_type == FileReferenceType::File {
            4
        } else {
            0
        };

        return Some(100 - (entry.depth as i64) * 8 + file_bonus);
    }

    let mut total = 0_i64;

    for &term in terms {
        let term_score = if entry.lower_base == term {
            160
        } else if entry.lower_base.starts_with(term) {
            125
        } else if entry.lower_base.contains(term) {
            95
        } else if entry.lower_path.contains(term) {
            70
        } else {
            let sub_base = subsequence_score(&entry.lower_base, term);
            let sub_path = subsequence_score(&entry.lower_path, term);

            if sub_base == 0 && sub_path == 0 {
                return None;
            }

            (sub_base + 15).max(sub_path)
        };

        total += term_score;
    }

    let file_bonus = if entry.file_ref.reference_type == FileReferenceType::File {
        5
    } else {
        0
    };

    Some(total + file_bonus - (entry.depth as i64) * 2)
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
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    nmd_platform::configure_no_window(cmd.as_std_mut());

    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;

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

    task::spawn_blocking(move || walk_directory_sync(&root, max_files))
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

fn build_indexed_entry(file_ref: FileReference) -> IndexedEntry {
    let lower_path = file_ref.relative_path.to_lowercase();
    let parts: Vec<&str> = lower_path.split('/').filter(|p| !p.is_empty()).collect();

    let lower_base = parts
        .last()
        .map(|s| (*s).to_string())
        .unwrap_or_else(|| lower_path.clone());

    let depth = parts.len();

    IndexedEntry {
        file_ref,
        lower_path,
        lower_base,
        depth,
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

fn make_additional_root_label(dir_path: &str) -> String {
    let trimmed = dir_path.trim_end_matches(['/', '\\']);

    Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("extra")
        .to_string()
}

fn touch_lru(order: &mut VecDeque<WorkspaceId>, id: &WorkspaceId) {
    order.retain(|existing| existing != id);
    order.push_back(id.clone());
}

fn prune_cache(
    state: &mut IndexState,
    now: Instant,
    max_entries: usize,
) -> Vec<WorkspaceCacheEntry> {
    let mut evicted = Vec::new();

    let expired_ids: Vec<WorkspaceId> = state
        .cache
        .iter()
        .filter(|(_, entry)| entry.expires_at <= now)
        .map(|(id, _)| id.clone())
        .collect();

    for id in expired_ids {
        if let Some(entry) = state.cache.remove(&id) {
            evicted.push(entry);
        }
    }

    state.cache_order.retain(|id| state.cache.contains_key(id));

    while state.cache.len() > max_entries {
        let Some(oldest) = state.cache_order.pop_front() else {
            break;
        };

        if let Some(entry) = state.cache.remove(&oldest) {
            evicted.push(entry);
        }
    }

    evicted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_build_guard_cleans_up_on_drop_and_preserves_newer_entry() {
        let index = WorkspaceFileIndex::default();
        let ws_id = WorkspaceId::from("ws-cancel");

        let (_tx1, rx1) = watch::channel(None);

        index
            .state
            .lock()
            .in_flight
            .insert(ws_id.clone(), InFlightBuild { id: 1, rx: rx1 });

        {
            let _guard = InFlightBuildGuard {
                state: &index.state,
                workspace_id: ws_id.clone(),
                id: 1,
                armed: true,
            };
        }

        assert!(
            !index.state.lock().in_flight.contains_key(&ws_id),
            "dropped guard must remove its own in_flight build"
        );

        let (_tx2, rx2) = watch::channel(None);

        index
            .state
            .lock()
            .in_flight
            .insert(ws_id.clone(), InFlightBuild { id: 2, rx: rx2 });

        {
            let _stale_guard = InFlightBuildGuard {
                state: &index.state,
                workspace_id: ws_id.clone(),
                id: 1,
                armed: true,
            };
        }

        assert_eq!(
            index.state.lock().in_flight.get(&ws_id).map(|e| e.id),
            Some(2),
            "stale guard must not evict a newer in_flight build"
        );
    }
}
