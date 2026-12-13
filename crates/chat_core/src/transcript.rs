//! Transcript presentation heuristics: internal progress-tool detection, focus label extraction,
//! and thought headline extraction.

use nmd_protocol::chat::ToolCallItem;
use nmd_protocol::format::truncate_chars_bounded;

/// Returns whether a tool call is an internal progress bookkeeping call (`update_focus`/`update_steps`)
/// that should be folded out of user-facing work group steps.
pub fn is_internal_progress_tool(tool: &ToolCallItem) -> bool {
    tool.name.eq_ignore_ascii_case("update_focus") || tool.name.eq_ignore_ascii_case("update_steps")
}

/// Extracts a human-readable focus label from an `update_focus` tool call (checking both its title
/// and JSON/text `input_text`).
pub fn extract_focus_label(tool: &ToolCallItem) -> Option<String> {
    let title = tool.title.trim();

    if !title.is_empty() && !title.eq_ignore_ascii_case("update_focus") {
        return Some(truncate_chars_bounded(title, 120));
    }

    if let Some(input) = tool.input_text.as_deref() {
        let trimmed = input.trim();

        if let Ok(serde_json::Value::Object(map)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
            && let Some(focus) = map.get("focus").and_then(serde_json::Value::as_str)
        {
            let focus = focus.trim();

            if !focus.is_empty() {
                return Some(truncate_chars_bounded(focus, 120));
            }
        } else if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("update_focus") {
            return Some(truncate_chars_bounded(trimmed, 120));
        }
    }

    None
}

/// Extracts the first meaningful headline line (>= 4 bytes after stripping Markdown markers) from
/// a thought block, truncated to 72 characters.
pub fn extract_thought_headline(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let trimmed = raw_line.trim().trim_matches(['*', '#', '-', '`', ' ']);

        if trimmed.len() >= 4 {
            return Some(truncate_chars_bounded(trimmed, 72));
        }
    }

    None
}
