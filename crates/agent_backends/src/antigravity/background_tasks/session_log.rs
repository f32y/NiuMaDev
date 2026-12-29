//! Disk tail-reader for Antigravity session JSONL notification logs.

use std::path::PathBuf;

use nmd_agent_core::jsonl::{for_each_jsonl_tail_line, parse_jsonl_bytes};
use nmd_agent_core::utils::extract_str_ref_any;
use serde_json::Value;

use crate::antigravity::background_tasks::SESSION_LOG_TAIL_BYTES;
use crate::antigravity::subagent_loader::{find_antigravity_brain_log, is_valid_antigravity_id};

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
    let Some(log_path) = find_antigravity_brain_log(roots, sid, false) else {
        return Vec::new();
    };

    let mut notifications = Vec::new();

    let _ = for_each_jsonl_tail_line(&log_path, SESSION_LOG_TAIL_BYTES, |raw_line| {
        let Some(rec) = parse_jsonl_bytes(raw_line) else {
            return true;
        };

        let record_type = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let source = rec.get("source").and_then(Value::as_str).unwrap_or("");

        let is_system = record_type == "SYSTEM_MESSAGE" || source == "SYSTEM";
        let is_generic = record_type == "GENERIC" || record_type == "TOOL_RESULT";

        if !is_system && !is_generic {
            return true;
        }
        let Some(content) = rec
            .as_object()
            .and_then(|obj| extract_str_ref_any(obj, &["content", "text"]))
        else {
            return true;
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

        true
    });

    notifications
}
