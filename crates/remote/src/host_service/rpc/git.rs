//! Workspace Git inspection and mutation RPC handlers (`WorkspaceGitStatus`, `WorkspaceGitDiff`,
//! `WorkspaceGitBranches`, `WorkspaceGitAction`).

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use gpui_tokio::run_blocking;
use nmd_base::format::truncate_utf8_bytes;
use nmd_base::id::WorkspaceId;
use nmd_platform::process::configure_no_window;
use nmd_remote_core::protocol::{
    RemoteError, RemoteErrorCode, RemoteGitActionKind, RemoteGitActionResult, RemoteGitBranchEntry,
    RemoteGitBranchesPayload, RemoteGitDiffPayload, RemoteGitFileStatus, RemoteGitStatusPayload,
};
use serde_json::Value;
use tokio::process::Command;
use tokio::time::timeout;

use crate::host_service::RemoteHostService;
use crate::host_service::rpc::fs::resolve_workspace_path;
use crate::host_service::rpc::to_json_value;

const LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(15);
const NETWORK_GIT_TIMEOUT: Duration = Duration::from_secs(45);
const DEFAULT_GIT_STATUS_FILES_LIMIT: usize = 200;
const MAX_GIT_STATUS_FILES_LIMIT: usize = 1_000;
const DEFAULT_DIFF_MAX_BYTES: usize = 128 * 1024;
const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;

struct GitCommandOutput {
    ok: bool,
    stdout: String,
    stderr: String,
}

async fn run_git(
    root: &Path,
    args: &[String],
    timeout_dur: Duration,
) -> Result<GitCommandOutput, RemoteError> {
    let mut cmd = Command::new("git");

    cmd.current_dir(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true);

    configure_no_window(cmd.as_std_mut());

    let output = timeout(timeout_dur, cmd.output())
        .await
        .map_err(|_| RemoteError::new(RemoteErrorCode::Unavailable, "Git command timed out"))?
        .map_err(|err| {
            RemoteError::new(
                RemoteErrorCode::Unavailable,
                format!("Failed to execute git: {err}"),
            )
        })?;

    Ok(GitCommandOutput {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn validate_git_ref_name(raw: &str) -> Result<String, RemoteError> {
    let trimmed = raw.trim();

    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains('\0')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return Err(RemoteError::new(
            RemoteErrorCode::BadRequest,
            "Invalid Git branch name",
        ));
    }

    Ok(trimmed.to_string())
}

fn validate_git_rel_paths(root: &Path, paths: &[String]) -> Result<Vec<String>, RemoteError> {
    let mut out = Vec::with_capacity(paths.len());

    for raw in paths {
        let trimmed = raw.trim();

        if trimmed.is_empty() || trimmed.starts_with('-') {
            return Err(RemoteError::new(
                RemoteErrorCode::BadRequest,
                "Invalid Git relative file path",
            ));
        }

        let resolved = resolve_workspace_path(root, trimmed, false)?;

        if resolved.relative_path.is_empty() {
            return Err(RemoteError::new(
                RemoteErrorCode::BadRequest,
                "Git file path must point inside workspace",
            ));
        }

        out.push(resolved.relative_path);
    }

    Ok(out)
}

fn parse_porcelain_header(line: &str) -> (Option<String>, u32, u32) {
    let rest = line.strip_prefix("## ").unwrap_or(line).trim();

    if rest.starts_with("HEAD (no branch)") {
        return (None, 0, 0);
    }

    let mut ahead = 0u32;
    let mut behind = 0u32;

    let branch_part = if let Some((before_brackets, bracket_tail)) = rest.split_once(" [") {
        let inner = bracket_tail.trim_end_matches(']');

        for segment in inner.split(',') {
            let seg = segment.trim();

            if let Some(num) = seg.strip_prefix("ahead ") {
                ahead = num.trim().parse().unwrap_or(0);
            } else if let Some(num) = seg.strip_prefix("behind ") {
                behind = num.trim().parse().unwrap_or(0);
            }
        }

        before_brackets
    } else {
        rest
    };

    let branch_raw = branch_part
        .split("...")
        .next()
        .unwrap_or(branch_part)
        .strip_prefix("No commits yet on ")
        .unwrap_or(branch_part.split("...").next().unwrap_or(branch_part))
        .trim();

    let branch = (!branch_raw.is_empty()).then(|| branch_raw.to_string());

    (branch, ahead, behind)
}

fn parse_porcelain_status(stdout: &str) -> (Option<String>, u32, u32, Vec<RemoteGitFileStatus>) {
    let mut header_branch = None;
    let mut ahead = 0u32;
    let mut behind = 0u32;
    let mut files = Vec::new();

    for line in stdout.lines() {
        if line.starts_with("## ") {
            let (b, a, bh) = parse_porcelain_header(line);
            header_branch = b;
            ahead = a;
            behind = bh;
            continue;
        }

        if line.len() < 4 {
            continue;
        }

        let mut chars = line.chars();
        let Some(x) = chars.next() else { continue };
        let Some(y) = chars.next() else { continue };
        let raw_path = line[3..].trim();

        let path = raw_path
            .rsplit_once(" -> ")
            .map(|(_, dst)| dst)
            .unwrap_or(raw_path)
            .trim_matches('"')
            .to_string();

        let untracked = x == '?' && y == '?';
        let staged = !untracked && x != ' ';
        let unstaged = untracked || y != ' ';

        files.push(RemoteGitFileStatus {
            path,
            index_status: x.to_string(),
            worktree_status: y.to_string(),
            staged,
            unstaged,
            untracked,
            added: None,
            deleted: None,
        });
    }

    (header_branch, ahead, behind, files)
}

fn accumulate_numstat(stdout: &str, counts: &mut HashMap<String, (u32, u32)>) {
    for line in stdout.lines() {
        let mut parts = line.splitn(3, '\t');

        let Some(add_raw) = parts.next() else {
            continue;
        };
        let Some(del_raw) = parts.next() else {
            continue;
        };
        let Some(path_raw) = parts.next() else {
            continue;
        };

        let Ok(added) = add_raw.trim().parse::<u32>() else {
            continue;
        };
        let Ok(deleted) = del_raw.trim().parse::<u32>() else {
            continue;
        };

        let path = path_raw.trim().trim_matches('"').to_string();
        let entry = counts.entry(path).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(added);
        entry.1 = entry.1.saturating_add(deleted);
    }
}

impl RemoteHostService {
    pub(super) async fn rpc_workspace_git_status(
        &self,
        workspace_id: WorkspaceId,
        limit: Option<u32>,
        include_numstat: Option<bool>,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;
        let branch_probe = self.inner.runtime.git_branch().get_branch(&root).await;

        let args = vec![
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "--branch".to_string(),
        ];

        let output = run_git(&root, &args, LOCAL_GIT_TIMEOUT).await?;

        if !output.ok {
            return to_json_value(RemoteGitStatusPayload {
                workspace_id,
                is_repo: false,
                branch: None,
                detached: false,
                commit_short: None,
                ahead: 0,
                behind: 0,
                files: Vec::new(),
                total_files: 0,
                truncated: false,
            });
        }

        let (header_branch, ahead, behind, mut files) = parse_porcelain_status(&output.stdout);
        let total_files = files.len().min(u32::MAX as usize) as u32;
        let max_files = limit
            .map(|n| (n as usize).clamp(1, MAX_GIT_STATUS_FILES_LIMIT))
            .unwrap_or(DEFAULT_GIT_STATUS_FILES_LIMIT);
        let truncated = files.len() > max_files;
        files.truncate(max_files);

        if include_numstat.unwrap_or(true) && !files.is_empty() {
            let unstaged_args = vec!["diff".to_string(), "--numstat".to_string()];

            let staged_args = vec![
                "diff".to_string(),
                "--cached".to_string(),
                "--numstat".to_string(),
            ];

            let (unstaged_out, staged_out) = tokio::join!(
                run_git(&root, &unstaged_args, LOCAL_GIT_TIMEOUT),
                run_git(&root, &staged_args, LOCAL_GIT_TIMEOUT),
            );

            let mut numstat: HashMap<String, (u32, u32)> = HashMap::new();

            if let Ok(out) = unstaged_out
                && out.ok
            {
                accumulate_numstat(&out.stdout, &mut numstat);
            }

            if let Ok(out) = staged_out
                && out.ok
            {
                accumulate_numstat(&out.stdout, &mut numstat);
            }

            for file in &mut files {
                if let Some(&(added, deleted)) = numstat.get(&file.path) {
                    file.added = Some(added);
                    file.deleted = Some(deleted);
                }
            }
        }

        to_json_value(RemoteGitStatusPayload {
            workspace_id,
            is_repo: true,
            branch: branch_probe.branch.or(header_branch),
            detached: branch_probe.detached,
            commit_short: branch_probe.commit_short,
            ahead,
            behind,
            files,
            total_files,
            truncated,
        })
    }

    pub(super) async fn rpc_workspace_git_diff(
        &self,
        workspace_id: WorkspaceId,
        path: Option<String>,
        staged: Option<bool>,
        max_bytes: Option<u32>,
        offset_bytes: Option<u64>,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;
        let is_staged = staged.unwrap_or(false);
        let limit = max_bytes
            .map(|val| (val as usize).clamp(1024, MAX_DIFF_BYTES))
            .unwrap_or(DEFAULT_DIFF_MAX_BYTES);
        let offset = offset_bytes.unwrap_or(0) as usize;

        let clean_path = if let Some(raw) = path.as_deref().filter(|s| !s.trim().is_empty()) {
            let root_check = root.clone();
            let raw_owned = raw.to_string();

            let validated = run_blocking(move || validate_git_rel_paths(&root_check, &[raw_owned]))
                .await
                .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??;
            validated.into_iter().next()
        } else {
            None
        };

        let mut args = vec!["diff".to_string(), "--no-color".to_string()];

        if is_staged {
            args.push("--cached".to_string());
        }

        if let Some(ref rel) = clean_path {
            args.push("--".to_string());
            args.push(rel.clone());
        }

        let output = run_git(&root, &args, LOCAL_GIT_TIMEOUT).await?;

        if !output.ok {
            return Err(RemoteError::new(
                RemoteErrorCode::BadRequest,
                output.stderr.trim().to_string(),
            ));
        }

        let full_diff = output.stdout;
        let total_bytes = full_diff.len() as u64;

        if offset >= full_diff.len() {
            return to_json_value(RemoteGitDiffPayload {
                workspace_id,
                path: clean_path,
                staged: is_staged,
                diff: String::new(),
                truncated: false,
                offset_bytes: offset as u64,
                total_bytes,
                next_offset_bytes: None,
            });
        }

        let mut start = offset;

        while start < full_diff.len() && !full_diff.is_char_boundary(start) {
            start += 1;
        }

        let slice = truncate_utf8_bytes(&full_diff[start..], limit);
        let end = start.saturating_add(slice.len());
        let diff = slice.to_string();
        let next_offset_bytes = (end < full_diff.len()).then_some(end as u64);
        let truncated = next_offset_bytes.is_some();

        to_json_value(RemoteGitDiffPayload {
            workspace_id,
            path: clean_path,
            staged: is_staged,
            diff,
            truncated,
            offset_bytes: start as u64,
            total_bytes,
            next_offset_bytes,
        })
    }

    pub(super) async fn rpc_workspace_git_branches(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;
        let args = vec![
            "branch".to_string(),
            "--format=%(HEAD)\t%(refname:short)\t%(upstream:short)".to_string(),
        ];

        let output = run_git(&root, &args, LOCAL_GIT_TIMEOUT).await?;

        if !output.ok {
            return to_json_value(RemoteGitBranchesPayload {
                workspace_id,
                branches: Vec::new(),
            });
        }

        let mut branches = Vec::new();

        for line in output.stdout.lines() {
            let mut cols = line.splitn(3, '\t');
            let head_marker = cols.next().unwrap_or("").trim();
            let name = cols.next().unwrap_or("").trim();

            let upstream = cols
                .next()
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(ToString::to_string);

            if name.is_empty() {
                continue;
            }

            branches.push(RemoteGitBranchEntry {
                name: name.to_string(),
                current: head_marker == "*",
                upstream,
            });
        }

        to_json_value(RemoteGitBranchesPayload {
            workspace_id,
            branches,
        })
    }

    pub(super) async fn rpc_workspace_git_action(
        &self,
        workspace_id: WorkspaceId,
        action: RemoteGitActionKind,
        paths: Vec<String>,
        message: Option<String>,
        branch: Option<String>,
    ) -> Result<Value, RemoteError> {
        let root = self.resolve_workspace_root(&workspace_id).await?;

        let clean_paths = if paths.is_empty() {
            Vec::new()
        } else {
            let root_check = root.clone();
            run_blocking(move || validate_git_rel_paths(&root_check, &paths))
                .await
                .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))??
        };

        let mut timeout_dur = LOCAL_GIT_TIMEOUT;

        let args = match action {
            RemoteGitActionKind::Stage => {
                if clean_paths.is_empty() {
                    vec!["add".to_string(), "-A".to_string()]
                } else {
                    let mut cmd = vec!["add".to_string(), "--".to_string()];
                    cmd.extend(clean_paths);
                    cmd
                }
            }
            RemoteGitActionKind::Unstage => {
                let mut cmd = vec!["reset".to_string(), "HEAD".to_string()];

                if !clean_paths.is_empty() {
                    cmd.push("--".to_string());
                    cmd.extend(clean_paths);
                }

                cmd
            }
            RemoteGitActionKind::Commit => {
                let msg = message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        RemoteError::new(
                            RemoteErrorCode::BadRequest,
                            "Commit message must not be empty",
                        )
                    })?
                    .to_string();

                let mut cmd = vec!["commit".to_string(), "-m".to_string(), msg];

                if !clean_paths.is_empty() {
                    cmd.push("--".to_string());
                    cmd.extend(clean_paths);
                }

                cmd
            }
            RemoteGitActionKind::Checkout => {
                let target = branch.as_deref().ok_or_else(|| {
                    RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Branch name is required for checkout",
                    )
                })?;
                let safe_branch = validate_git_ref_name(target)?;

                vec!["checkout".to_string(), safe_branch]
            }
            RemoteGitActionKind::Pull => {
                timeout_dur = NETWORK_GIT_TIMEOUT;
                vec!["pull".to_string(), "--ff-only".to_string()]
            }
            RemoteGitActionKind::Push => {
                timeout_dur = NETWORK_GIT_TIMEOUT;
                vec!["push".to_string()]
            }
        };

        let output = run_git(&root, &args, timeout_dur).await?;

        to_json_value(RemoteGitActionResult {
            ok: output.ok,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}
