//! Bounded log-file reader for background task output shared between desktop and remote host.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_platform::path::to_native_path_buf;
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskOutputChannel, BackgroundTaskOutputChunk,
    BackgroundTaskOutputSnapshot,
};
use nmd_protocol::id::ChatId;
use nmd_protocol::path::normalize_local_path;

use crate::acp::subagent_loader::{is_valid_antigravity_id, resolve_antigravity_roots};
use crate::drivers::all_drivers;

pub const MAX_BG_TASK_LOG_BYTES: usize = 256 * 1024;

/// Resolves the on-disk log file for a background task if one exists.
pub fn resolve_background_task_log_path(
    task: &BackgroundTask,
    external_chat_id: Option<&str>,
) -> Option<PathBuf> {
    if let Some(raw_file) = task
        .output_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = normalize_local_path(raw_file);
        let direct = to_native_path_buf(&normalized);

        if direct.is_file() {
            return Some(direct);
        }

        if let Some(cwd) = task.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let joined = Path::new(cwd).join(&normalized);

            if joined.is_file() {
                return Some(joined);
            }
        }
    }

    all_drivers()
        .iter()
        .find_map(|driver| driver.resolve_background_task_log(task, external_chat_id))
}

/// Antigravity driver resolver for brain task logs under `.system_generated/tasks/`.
pub(crate) fn resolve_antigravity_task_log_path(
    task: &BackgroundTask,
    external_chat_id: Option<&str>,
) -> Option<PathBuf> {
    let mut conv_candidates: Vec<&str> = Vec::new();

    if let Some((prefix, _)) = task.task_id.as_str().split_once('/')
        && is_valid_antigravity_id(prefix)
    {
        conv_candidates.push(prefix);
    }

    if let Some(ext) = external_chat_id
        && is_valid_antigravity_id(ext)
        && !conv_candidates.contains(&ext)
    {
        conv_candidates.push(ext);
    }

    if conv_candidates.is_empty() {
        return None;
    }

    if let Some(raw_file) = task
        .output_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = normalize_local_path(raw_file);

        if !normalized.contains(['/', '\\']) {
            let roots = resolve_antigravity_roots(&BTreeMap::new());

            for root in &roots {
                for conv_id in &conv_candidates {
                    let candidate = root
                        .join("brain")
                        .join(conv_id)
                        .join(".system_generated")
                        .join("tasks")
                        .join(&normalized);

                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
    }

    if let Some((_, suffix)) = task.task_id.as_str().split_once('/')
        && !suffix.is_empty()
        && !suffix.contains(['/', '\\'])
    {
        let file_name = if suffix.ends_with(".log") {
            suffix.to_string()
        } else {
            format!("{suffix}.log")
        };

        let roots = resolve_antigravity_roots(&BTreeMap::new());

        for root in &roots {
            for conv_id in &conv_candidates {
                let candidate = root
                    .join("brain")
                    .join(conv_id)
                    .join(".system_generated")
                    .join("tasks")
                    .join(&file_name);

                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

/// Reads bounded tail output for a background task from disk or falls back to summary previews.
pub fn load_background_task_output_blocking(
    chat_id: ChatId,
    task: BackgroundTask,
    external_chat_id: Option<&str>,
) -> BackgroundTaskOutputSnapshot {
    let streaming = task.status.is_active();

    let mut truncated = false;
    let mut chunks = Vec::new();

    if let Some(path) = resolve_background_task_log_path(&task, external_chat_id)
        && let Ok(raw_bytes) = fs::read(&path)
    {
        let slice = if raw_bytes.len() > MAX_BG_TASK_LOG_BYTES {
            truncated = true;

            let start = raw_bytes.len() - MAX_BG_TASK_LOG_BYTES;

            let mut offset = start;

            while offset < raw_bytes.len() && raw_bytes[offset] != b'\n' {
                offset += 1;
            }

            if offset < raw_bytes.len() {
                &raw_bytes[offset + 1..]
            } else {
                &raw_bytes[start..]
            }
        } else {
            raw_bytes.as_slice()
        };

        let text = String::from_utf8_lossy(slice).into_owned();

        if !text.is_empty() {
            chunks.push(BackgroundTaskOutputChunk {
                text,
                channel: Some(BackgroundTaskOutputChannel::Stdout),
                at_ms: None,
                gap_before: truncated.then_some(true),
            });
        }
    }

    if chunks.is_empty()
        && let Some(preview) = task
            .output_preview
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        chunks.push(BackgroundTaskOutputChunk {
            text: preview.to_string(),
            channel: Some(BackgroundTaskOutputChannel::Log),
            at_ms: None,
            gap_before: None,
        });
    }

    if chunks.is_empty()
        && let Some(summary) = task
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        chunks.push(BackgroundTaskOutputChunk {
            text: summary.to_string(),
            channel: Some(BackgroundTaskOutputChannel::Log),
            at_ms: None,
            gap_before: None,
        });
    }

    if chunks.is_empty()
        && let Some(err) = task
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        chunks.push(BackgroundTaskOutputChunk {
            text: err.to_string(),
            channel: Some(BackgroundTaskOutputChannel::Stderr),
            at_ms: None,
            gap_before: None,
        });
    }

    BackgroundTaskOutputSnapshot {
        chat_id,
        task_id: task.task_id.clone(),
        summary: task,
        chunks,
        truncated,
        streaming,
        can_refresh: Some(streaming),
    }
}
