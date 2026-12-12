//! Disk tail-reader for Antigravity session JSONL notification logs.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;

use serde_json::Value;

use super::SESSION_LOG_TAIL_BYTES;
use crate::acp::subagent_loader::{find_antigravity_brain_log, is_valid_antigravity_id};
use crate::external_sessions::jsonl::parse_jsonl_bytes;

/// Reads recent `SYSTEM_MESSAGE` and task-control settlement entries from the tail of an
/// Antigravity session's `transcript.jsonl` (falling back to `transcript_full.jsonl`) so tasks
/// that settled without an ACP `user_message_chunk` notification are still reconciled.
pub fn read_antigravity_session_notification_texts(
    roots: &[PathBuf],
    session_id: &str,
) -> Vec<String> {
    let sid = session_id.trim();

    if !is_valid_antigravity_id(sid) {
        return Vec::new();
    }

    let Some(log_path) = find_antigravity_brain_log(roots, sid) else {
        return Vec::new();
    };

    let Ok(mut file) = File::open(&log_path) else {
        return Vec::new();
    };

    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };

    let file_len = meta.len();

    if file_len == 0 {
        return Vec::new();
    }

    let seek_pos = file_len.saturating_sub(SESSION_LOG_TAIL_BYTES);

    if file.seek(SeekFrom::Start(seek_pos)).is_err() {
        return Vec::new();
    }

    let mut tail_buf = Vec::new();

    if file.read_to_end(&mut tail_buf).is_err() {
        return Vec::new();
    }

    let tail_slice = if seek_pos > 0 {
        match tail_buf.iter().position(|&b| b == b'\n') {
            Some(nl) => &tail_buf[nl + 1..],
            None => &tail_buf[..],
        }
    } else {
        &tail_buf[..]
    };

    let mut notifications = Vec::new();

    for raw_line in tail_slice.split(|&b| b == b'\n') {
        if raw_line.is_empty() {
            continue;
        }

        let Some(rec) = parse_jsonl_bytes(raw_line) else {
            continue;
        };

        let record_type = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let source = rec.get("source").and_then(Value::as_str).unwrap_or("");

        let is_system = record_type == "SYSTEM_MESSAGE" || source == "SYSTEM";
        let is_generic = record_type == "GENERIC" || record_type == "TOOL_RESULT";

        if !is_system && !is_generic {
            continue;
        }

        let Some(content) = rec
            .get("content")
            .or_else(|| rec.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        if is_system {
            notifications.push(content.to_string());
        } else {
            let lower = content.to_ascii_lowercase();

            if (lower.contains("task \"") || lower.contains("task id "))
                && !lower.contains("showing lines ")
            {
                notifications.push(content.to_string());
            }
        }
    }

    notifications
}
