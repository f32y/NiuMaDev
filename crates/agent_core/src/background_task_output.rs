//! Bounded log-file reader for background task output shared between desktop and remote host.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_base::id::ChatId;
use nmd_base::path::normalize_local_path;
use nmd_platform::path::to_native_path_buf;
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskOutputChannel, BackgroundTaskOutputChunk,
    BackgroundTaskOutputSnapshot,
};
use nmd_protocol::provider::HarnessType;

use crate::harness::HarnessRegistry;

pub const MAX_BG_TASK_LOG_BYTES: usize = 256 * 1024;

fn resolve_direct_task_log_path(task: &BackgroundTask) -> Option<PathBuf> {
    let raw_file = task
        .output_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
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

    None
}

/// Resolves the on-disk log file for a background task using direct file paths only.
pub fn resolve_background_task_log_path(
    task: &BackgroundTask,
    _external_chat_id: Option<&str>,
) -> Option<PathBuf> {
    resolve_direct_task_log_path(task)
}

/// Resolves the on-disk log file for a background task via direct path lookup followed by
/// harness-specific diagnostics lookup for `harness_type` and effective provider `env`.
pub fn resolve_background_task_log_path_with_registry(
    task: &BackgroundTask,
    external_chat_id: Option<&str>,
    harness_type: Option<HarnessType>,
    env: &BTreeMap<String, String>,
    harnesses: &HarnessRegistry,
) -> Option<PathBuf> {
    if let Some(direct) = resolve_direct_task_log_path(task) {
        return Some(direct);
    }

    if let Some(ty) = harness_type {
        return harnesses
            .get(ty)
            .and_then(|h| h.diagnostics())
            .and_then(|d| d.resolve_background_task_log_blocking(task, external_chat_id, env));
    }

    harnesses.all().iter().find_map(|harness| {
        harness
            .diagnostics()
            .and_then(|d| d.resolve_background_task_log_blocking(task, external_chat_id, env))
    })
}

/// Builds an I/O-free preview snapshot from the task summary fields without reading disk logs.
pub fn background_task_output_preview_snapshot(
    chat_id: ChatId,
    task: BackgroundTask,
) -> BackgroundTaskOutputSnapshot {
    load_background_task_output_from_path(chat_id, task, None)
}

/// Reads bounded tail output for a background task from disk (direct path) or falls back to
/// summary previews.
pub fn load_background_task_output_blocking(
    chat_id: ChatId,
    task: BackgroundTask,
    external_chat_id: Option<&str>,
) -> BackgroundTaskOutputSnapshot {
    let resolved_path = resolve_background_task_log_path(&task, external_chat_id);
    load_background_task_output_from_path(chat_id, task, resolved_path.as_deref())
}

/// Reads bounded tail output for a background task using direct path lookup plus harness
/// diagnostics resolution from `harnesses`.
pub fn load_background_task_output_with_registry(
    chat_id: ChatId,
    task: BackgroundTask,
    external_chat_id: Option<&str>,
    harness_type: Option<HarnessType>,
    env: &BTreeMap<String, String>,
    harnesses: &HarnessRegistry,
) -> BackgroundTaskOutputSnapshot {
    let resolved_path = resolve_background_task_log_path_with_registry(
        &task,
        external_chat_id,
        harness_type,
        env,
        harnesses,
    );

    load_background_task_output_from_path(chat_id, task, resolved_path.as_deref())
}

fn load_background_task_output_from_path(
    chat_id: ChatId,
    task: BackgroundTask,
    log_path: Option<&Path>,
) -> BackgroundTaskOutputSnapshot {
    let streaming = task.status.is_active();
    let mut truncated = false;
    let mut chunks = Vec::new();

    if let Some(path) = log_path
        && let Ok(raw_bytes) = fs::read(path)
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
        total_bytes: 0,
        window_start_bytes: 0,
        has_earlier: false,
    }
}
