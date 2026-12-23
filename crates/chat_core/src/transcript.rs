//! Transcript presentation heuristics: internal progress-tool detection, focus label extraction,
//! and thought headline extraction.

use nmd_base::format::{collapse_whitespace, truncate_chars_bounded};
use nmd_protocol::chat::ToolCallItem;

use crate::interactions::{
    format_async_question_reply_display, parse_async_question_reply_message,
};

/// Trims `raw` and appends it to `entries` if non-empty and not equal to the previous entry.
///
/// Used across SQLite transcript reads, in-memory `ViewPublisher` snapshots, and composer history
/// buffers so whitespace handling and consecutive deduplication stay identical everywhere.
pub fn push_prompt_history_dedup(entries: &mut Vec<String>, raw: &str) -> bool {
    let display = parse_async_question_reply_message(raw)
        .map(|replies| format_async_question_reply_display(&replies));

    let trimmed = display.as_deref().unwrap_or(raw).trim();

    if trimmed.is_empty() || entries.last().is_some_and(|prev| prev == trimmed) {
        return false;
    }

    entries.push(trimmed.to_string());

    true
}

/// Appends `raw` using [`push_prompt_history_dedup`] and trims the oldest entries to stay within
/// `max_entries`.
pub fn push_prompt_history_entry(entries: &mut Vec<String>, raw: &str, max_entries: usize) -> bool {
    if max_entries == 0 || !push_prompt_history_dedup(entries, raw) {
        return false;
    }

    if entries.len() > max_entries {
        let excess = entries.len() - max_entries;

        entries.drain(0..excess);
    }

    true
}

/// Returns whether a tool call is an internal progress bookkeeping call (`update_focus`/`update_steps`)
/// that should be folded out of user-facing work group steps.
pub fn is_internal_progress_tool(tool: &ToolCallItem) -> bool {
    tool.name.eq_ignore_ascii_case("update_focus") || tool.name.eq_ignore_ascii_case("update_steps")
}

/// Extracts a human-readable single-line focus label from an `update_focus` tool call (checking
/// both its title and JSON/text `input_text`).
pub fn extract_focus_label(tool: &ToolCallItem) -> Option<String> {
    let title = collapse_whitespace(&tool.title);

    if !title.is_empty() && !title.eq_ignore_ascii_case("update_focus") {
        return Some(truncate_chars_bounded(&title, 120));
    }

    if let Some(input) = tool.input_text.as_deref() {
        let trimmed = input.trim();

        if let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
            && let Some(focus) = map.get("focus").and_then(serde_json::Value::as_str)
        {
            let focus = collapse_whitespace(focus);

            if !focus.is_empty() {
                return Some(truncate_chars_bounded(&focus, 120));
            }
        } else {
            let compact = collapse_whitespace(trimmed);

            if !compact.is_empty() && !compact.eq_ignore_ascii_case("update_focus") {
                return Some(truncate_chars_bounded(&compact, 120));
            }
        }
    }

    None
}

/// Extracts the first meaningful headline line (>= 4 bytes after stripping Markdown markers) from
/// a thought block, truncated to 72 characters.
pub fn extract_thought_headline(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let trimmed = raw_line.trim().trim_matches(['*', '#', '-', '`', ' ']);
        let compact = collapse_whitespace(trimmed);

        if compact.len() >= 4 {
            return Some(truncate_chars_bounded(&compact, 72));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{ToolCallItem, ToolCallKind, ToolCallStatus};

    use super::{extract_focus_label, extract_thought_headline};

    #[test]
    fn focus_and_thought_extractors_always_return_single_line() {
        let tool = ToolCallItem {
            id: TranscriptItemId::from("t1"),
            turn: 1,
            tool_call_id: ToolCallId::from("tc1"),
            name: "update_focus".to_string(),
            title: "Line one\r\n   line two\u{2028}line three".to_string(),
            tool_kind: ToolCallKind::Other,
            status: ToolCallStatus::InProgress,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: None,
            output_text: None,
            exit_code: None,
            created_at_ms: 0,
        };

        assert_eq!(
            extract_focus_label(&tool).as_deref(),
            Some("Line one line two line three")
        );
        assert_eq!(
            extract_thought_headline("## First\u{2028}headline\tpart\nsecond line").as_deref(),
            Some("First headline part")
        );
    }
}
