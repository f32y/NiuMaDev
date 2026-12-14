use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use nmd_platform::blocking as task;
use nmd_protocol::workspace::WorkspaceGitBranch;
use parking_lot::Mutex;
use tokio::sync::watch;

const MAX_ASCEND_DEPTH: usize = 64;
const MAX_DOT_GIT_FILE_BYTES: usize = 8 * 1024;
const MAX_HEAD_FILE_BYTES: usize = 4 * 1024;
const MAX_CACHED_GIT_DIRS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedGitHead {
    pub branch: Option<String>,
    pub detached: bool,
    pub commit_short: Option<String>,
    pub commit_full: Option<String>,
}

/// Parses the first line of `.git/HEAD` into a symbolic branch name, tag, or detached commit SHA.
pub fn parse_git_head_content(raw: &str) -> ParsedGitHead {
    let first_line = raw.lines().next().map(str::trim).unwrap_or("");

    if first_line.is_empty() {
        return ParsedGitHead {
            branch: None,
            detached: false,
            commit_short: None,
            commit_full: None,
        };
    }

    if let Some(after_ref) = first_line.strip_prefix("ref:") {
        let target = after_ref.trim();

        if let Some(branch_name) = target.strip_prefix("refs/heads/") {
            let trimmed = branch_name.trim();

            return if trimmed.is_empty() {
                ParsedGitHead {
                    branch: None,
                    detached: false,
                    commit_short: None,
                    commit_full: None,
                }
            } else {
                ParsedGitHead {
                    branch: Some(trimmed.to_string()),
                    detached: false,
                    commit_short: None,
                    commit_full: None,
                }
            };
        }

        if let Some(tag_name) = target.strip_prefix("refs/tags/") {
            let trimmed = tag_name.trim();

            return if trimmed.is_empty() {
                ParsedGitHead {
                    branch: None,
                    detached: false,
                    commit_short: None,
                    commit_full: None,
                }
            } else {
                ParsedGitHead {
                    branch: Some(trimmed.to_string()),
                    detached: true,
                    commit_short: None,
                    commit_full: None,
                }
            };
        }

        if !target.is_empty() {
            return ParsedGitHead {
                branch: Some(target.to_string()),
                detached: false,
                commit_short: None,
                commit_full: None,
            };
        }

        return ParsedGitHead {
            branch: None,
            detached: false,
            commit_short: None,
            commit_full: None,
        };
    }

    if is_hex_commit_sha(first_line) {
        let full = first_line.to_ascii_lowercase();
        let short = full[..7.min(full.len())].to_string();

        return ParsedGitHead {
            branch: None,
            detached: true,
            commit_short: Some(short),
            commit_full: Some(full),
        };
    }

    ParsedGitHead {
        branch: None,
        detached: false,
        commit_short: None,
        commit_full: None,
    }
}

/// Resolves the Git metadata directory for `start_dir` by ascending parent folders,
/// supporting standard `.git/` directories as well as worktree and submodule `.git` files.
pub fn resolve_git_dir(start_dir: &Path) -> Option<PathBuf> {
    let raw = start_dir.to_string_lossy();

    if raw.trim().is_empty() {
        return None;
    }

    let mut current = if start_dir.is_absolute() {
        start_dir.to_path_buf()
    } else {
        env::current_dir().ok()?.join(start_dir)
    };

    for _ in 0..MAX_ASCEND_DEPTH {
        let candidate = current.join(".git");

        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_dir() {
                return Some(candidate);
            }

            if meta.is_file() {
                let content = read_bounded_utf8_file(&candidate, MAX_DOT_GIT_FILE_BYTES)?;
                let target = parse_gitdir_pointer(&content)?;

                let resolved = if Path::new(&target).is_absolute() {
                    PathBuf::from(target)
                } else {
                    current.join(target)
                };

                return Some(resolved);
            }
        }

        let Some(parent) = current.parent() else {
            break;
        };

        if parent == current {
            break;
        }

        current = parent.to_path_buf();
    }

    None
}

/// Reads the current Git branch or detached HEAD directly from `.git/HEAD` without
/// spawning a subprocess or keeping directory watchers open.
pub fn read_git_branch_for_dir(dir_path: &Path) -> WorkspaceGitBranch {
    let cwd = dir_path.to_string_lossy().to_string();

    let Some(git_dir) = resolve_git_dir(dir_path) else {
        return WorkspaceGitBranch {
            cwd,
            branch: None,
            detached: false,
            commit_short: None,
            commit_full: None,
        };
    };

    let head = read_bounded_utf8_file(&git_dir.join("HEAD"), MAX_HEAD_FILE_BYTES);

    to_branch_info(cwd, head.as_deref())
}

struct InFlightProbe {
    id: u64,
    rx: watch::Receiver<Option<WorkspaceGitBranch>>,
}

struct InFlightProbeGuard<'a> {
    state: &'a Mutex<BranchReaderState>,
    key: String,
    id: u64,
    armed: bool,
}

impl InFlightProbeGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightProbeGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let mut guard = self.state.lock();

        if guard
            .in_flight
            .get(&self.key)
            .is_some_and(|entry| entry.id == self.id)
        {
            guard.in_flight.remove(&self.key);
        }
    }
}

struct BranchReaderState {
    git_dir_cache: HashMap<String, PathBuf>,
    cache_order: VecDeque<String>,
    in_flight: HashMap<String, InFlightProbe>,
}

/// Deduplicates concurrent `.git/HEAD` probes per directory and caches resolved `gitdir`
/// paths with bounded LRU eviction.
pub struct GitBranchReader {
    next_probe_id: AtomicU64,
    state: Mutex<BranchReaderState>,
}

impl GitBranchReader {
    pub fn new() -> Self {
        Self {
            next_probe_id: AtomicU64::new(1),
            state: Mutex::new(BranchReaderState {
                git_dir_cache: HashMap::new(),
                cache_order: VecDeque::new(),
                in_flight: HashMap::new(),
            }),
        }
    }

    pub async fn get_branch(&self, dir_path: &Path) -> WorkspaceGitBranch {
        let key = normalize_cache_key(dir_path);

        enum ProbeAction {
            Wait(watch::Receiver<Option<WorkspaceGitBranch>>),
            Run(
                watch::Sender<Option<WorkspaceGitBranch>>,
                Option<PathBuf>,
                u64,
            ),
        }

        let action = {
            let mut guard = self.state.lock();

            if let Some(existing) = guard.in_flight.get(&key) {
                ProbeAction::Wait(existing.rx.clone())
            } else {
                let cached_dir = guard.git_dir_cache.get(&key).cloned();
                let (tx, rx) = watch::channel(None);
                let probe_id = self.next_probe_id.fetch_add(1, Ordering::Relaxed);

                guard
                    .in_flight
                    .insert(key.clone(), InFlightProbe { id: probe_id, rx });

                ProbeAction::Run(tx, cached_dir, probe_id)
            }
        };

        match action {
            ProbeAction::Wait(mut rx) => {
                loop {
                    if let Some(result) = rx.borrow().clone() {
                        return result;
                    }

                    if rx.changed().await.is_err() {
                        break;
                    }
                }

                let owned = dir_path.to_path_buf();

                task::spawn_blocking(move || read_git_branch_for_dir(&owned))
                    .await
                    .unwrap_or_else(|_| WorkspaceGitBranch {
                        cwd: dir_path.to_string_lossy().to_string(),
                        branch: None,
                        detached: false,
                        commit_short: None,
                        commit_full: None,
                    })
            }
            ProbeAction::Run(tx, cached_dir, probe_id) => {
                let mut in_flight_guard = InFlightProbeGuard {
                    state: &self.state,
                    key: key.clone(),
                    id: probe_id,
                    armed: true,
                };

                let owned_dir = dir_path.to_path_buf();

                let (result, next_git_dir) = task::spawn_blocking(move || {
                    read_with_cached_git_dir(&owned_dir, cached_dir.as_deref())
                })
                .await
                .unwrap_or_else(|_| {
                    (
                        WorkspaceGitBranch {
                            cwd: dir_path.to_string_lossy().to_string(),
                            branch: None,
                            detached: false,
                            commit_short: None,
                            commit_full: None,
                        },
                        None,
                    )
                });

                {
                    let mut guard = self.state.lock();

                    if guard
                        .in_flight
                        .get(&key)
                        .is_some_and(|entry| entry.id == probe_id)
                    {
                        guard.in_flight.remove(&key);
                    }

                    in_flight_guard.disarm();

                    if let Some(git_dir) = next_git_dir {
                        remember_git_dir(&mut guard, &key, git_dir);
                    } else {
                        guard.git_dir_cache.remove(&key);
                        guard.cache_order.retain(|k| k != &key);
                    }
                }

                let _ = tx.send(Some(result.clone()));

                result
            }
        }
    }

    pub fn cached_dir_count(&self) -> usize {
        self.state.lock().git_dir_cache.len()
    }
}

impl Default for GitBranchReader {
    fn default() -> Self {
        Self::new()
    }
}

fn read_with_cached_git_dir(
    dir_path: &Path,
    cached_git_dir: Option<&Path>,
) -> (WorkspaceGitBranch, Option<PathBuf>) {
    let cwd = dir_path.to_string_lossy().to_string();

    if let Some(cached) = cached_git_dir
        && let Some(content) = read_bounded_utf8_file(&cached.join("HEAD"), MAX_HEAD_FILE_BYTES)
    {
        return (
            to_branch_info(cwd, Some(&content)),
            Some(cached.to_path_buf()),
        );
    }

    let Some(git_dir) = resolve_git_dir(dir_path) else {
        return (
            WorkspaceGitBranch {
                cwd,
                branch: None,
                detached: false,
                commit_short: None,
                commit_full: None,
            },
            None,
        );
    };

    let head = read_bounded_utf8_file(&git_dir.join("HEAD"), MAX_HEAD_FILE_BYTES);
    let remember = head.as_ref().map(|_| git_dir);

    (to_branch_info(cwd, head.as_deref()), remember)
}

fn to_branch_info(cwd: String, head_content: Option<&str>) -> WorkspaceGitBranch {
    let Some(raw) = head_content else {
        return WorkspaceGitBranch {
            cwd,
            branch: None,
            detached: false,
            commit_short: None,
            commit_full: None,
        };
    };

    let parsed = parse_git_head_content(raw);

    WorkspaceGitBranch {
        cwd,
        branch: parsed.branch,
        detached: parsed.detached,
        commit_short: parsed.commit_short,
        commit_full: parsed.commit_full,
    }
}

fn read_bounded_utf8_file(path: &Path, max_bytes: usize) -> Option<String> {
    let file = File::open(path).ok()?;

    let mut buf = Vec::with_capacity(max_bytes.min(4096));

    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;

    String::from_utf8(buf).ok()
}

fn parse_gitdir_pointer(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();

        if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("gitdir:") {
            let target = trimmed[7..].trim();

            if !target.is_empty() {
                return Some(target.to_string());
            }
        }
    }

    None
}

fn is_hex_commit_sha(raw: &str) -> bool {
    (7..=64).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn normalize_cache_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");

    text.trim_end_matches('/').to_string()
}

fn remember_git_dir(state: &mut BranchReaderState, key: &str, git_dir: PathBuf) {
    state.git_dir_cache.insert(key.to_string(), git_dir);
    state.cache_order.retain(|existing| existing != key);
    state.cache_order.push_back(key.to_string());

    while state.git_dir_cache.len() > MAX_CACHED_GIT_DIRS {
        let Some(oldest) = state.cache_order.pop_front() else {
            break;
        };

        state.git_dir_cache.remove(&oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_probe_guard_cleans_up_on_drop_and_preserves_newer_entry() {
        let reader = GitBranchReader::new();
        let key = "repo-key".to_string();

        let (_tx1, rx1) = watch::channel(None);

        reader
            .state
            .lock()
            .in_flight
            .insert(key.clone(), InFlightProbe { id: 1, rx: rx1 });

        {
            let _guard = InFlightProbeGuard {
                state: &reader.state,
                key: key.clone(),
                id: 1,
                armed: true,
            };
        }

        assert!(
            !reader.state.lock().in_flight.contains_key(&key),
            "dropped guard must remove its own in_flight entry"
        );

        let (_tx2, rx2) = watch::channel(None);

        reader
            .state
            .lock()
            .in_flight
            .insert(key.clone(), InFlightProbe { id: 2, rx: rx2 });

        {
            let _stale_guard = InFlightProbeGuard {
                state: &reader.state,
                key: key.clone(),
                id: 1,
                armed: true,
            };
        }

        assert_eq!(
            reader.state.lock().in_flight.get(&key).map(|e| e.id),
            Some(2),
            "stale guard must not evict a newer in_flight probe"
        );
    }
}
