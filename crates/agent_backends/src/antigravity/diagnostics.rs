//! Background task log resolution under Antigravity brain directories.

use std::collections::BTreeMap;
use std::path::PathBuf;

use nmd_agent_core::harness::HarnessDiagnostics;
use nmd_base::path::normalize_local_path;
use nmd_protocol::chat::BackgroundTask;

use crate::antigravity::background_tasks::extract_log_name_anywhere;
use crate::antigravity::paths::{is_valid_antigravity_id, resolve_antigravity_roots};

pub(crate) struct AntigravityDiagnostics;

fn resolve_task_log_in_brains(
    roots: &[PathBuf],
    conv_candidates: &[&str],
    file_name: &str,
) -> Option<PathBuf> {
    if file_name.is_empty() || file_name.contains(['/', '\\']) || file_name.contains("..") {
        return None;
    }

    for root in roots {
        for conv_id in conv_candidates {
            let candidate = root
                .join("brain")
                .join(conv_id)
                .join(".system_generated")
                .join("tasks")
                .join(file_name);

            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

impl HarnessDiagnostics for AntigravityDiagnostics {
    fn resolve_background_task_log_blocking(
        &self,
        task: &BackgroundTask,
        external_chat_id: Option<&str>,
        env: &BTreeMap<String, String>,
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

        let roots = resolve_antigravity_roots(env);

        if let Some(raw_file) = task
            .output_file
            .as_deref()
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            let normalized = normalize_local_path(raw_file);

            if !normalized.contains(['/', '\\']) {
                if let Some(found) =
                    resolve_task_log_in_brains(&roots, &conv_candidates, &normalized)
                {
                    return Some(found);
                }
            } else if let Some(extracted_name) = extract_log_name_anywhere(&normalized)
                && let Some(found) =
                    resolve_task_log_in_brains(&roots, &conv_candidates, &extracted_name)
            {
                return Some(found);
            }
        }

        // Support both `conv-id/task-N` and bare single-segment `task-N` identifiers.
        let suffix = task
            .task_id
            .as_str()
            .split_once('/')
            .map_or(task.task_id.as_str(), |(_, tail)| tail)
            .trim();

        if !suffix.is_empty() && !suffix.contains(['/', '\\']) && !suffix.contains("..") {
            let file_name = if suffix.ends_with(".log") {
                suffix.to_string()
            } else {
                format!("{suffix}.log")
            };

            if let Some(found) = resolve_task_log_in_brains(&roots, &conv_candidates, &file_name) {
                return Some(found);
            }
        }

        None
    }
}
