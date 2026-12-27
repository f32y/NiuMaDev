//! Transcript presentation heuristics: internal progress-tool detection, focus label extraction,
//! and thought headline extraction.

use nmd_base::format::{collapse_whitespace_truncated, truncate_chars_bounded};
use nmd_protocol::chat::{AsyncQuestionAnswer, ToolCallItem};

use crate::interactions::{
    async_question_answers_to_reply_entries, format_async_question_reply_display,
};
use crate::legacy_compat::{
    extract_legacy_focus_label, is_legacy_focus_tool_name, is_legacy_internal_progress_tool,
    parse_async_question_reply_message,
};

const MAX_FOCUS_LABEL_CHARS: usize = 120;
const MAX_THOUGHT_HEADLINE_CHARS: usize = 72;

/// Returns whether `ch` is a valid leading boundary before an inline `@` mention or `$` skill
/// token, shared between composer popup detection and provider skill submission parsing.
pub fn is_inline_sigil_boundary(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '(' | '[' | '{' | '"' | '\'' | ':' | ',' | '，' | '、' | '（' | '：'
        )
}

fn collapse_whitespace_bounded(text: &str, max_chars: usize) -> String {
    let bounded = collapse_whitespace_truncated(text, max_chars.saturating_add(2));
    truncate_chars_bounded(&bounded, max_chars)
}

/// Trims `raw` (or structured `async_question_replies` when present) and appends it to `entries`
/// if non-empty and not equal to the previous entry.
///
/// Used across SQLite transcript reads, in-memory `ViewPublisher` snapshots, and composer history
/// buffers so whitespace handling and consecutive deduplication stay identical everywhere.
pub fn push_prompt_history_dedup_with_replies(
    entries: &mut Vec<String>,
    raw: &str,
    async_question_replies: Option<&[AsyncQuestionAnswer]>,
) -> bool {
    let display = async_question_replies
        .filter(|replies| !replies.is_empty())
        .map(async_question_answers_to_reply_entries)
        .or_else(|| parse_async_question_reply_message(raw))
        .map(|replies| format_async_question_reply_display(&replies));
    let trimmed = display.as_deref().unwrap_or(raw).trim();

    if trimmed.is_empty() || entries.last().is_some_and(|prev| prev == trimmed) {
        return false;
    }

    entries.push(trimmed.to_string());

    true
}

/// Trims `raw` and appends it to `entries` if non-empty and not equal to the previous entry.
pub fn push_prompt_history_dedup(entries: &mut Vec<String>, raw: &str) -> bool {
    push_prompt_history_dedup_with_replies(entries, raw, None)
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

/// Returns whether a tool call is an internal progress bookkeeping call that should be folded
/// out of user-facing work group steps.
pub fn is_internal_progress_tool(tool: &ToolCallItem) -> bool {
    tool.is_internal_progress || is_legacy_internal_progress_tool(tool)
}

/// Collapses whitespace into a single line bounded to 120 characters, ignoring empty text and
/// generic legacy focus tool names.
pub fn normalize_focus_label_text(raw: &str) -> Option<String> {
    let compact = collapse_whitespace_bounded(raw, MAX_FOCUS_LABEL_CHARS);

    if compact.is_empty() || is_legacy_focus_tool_name(&compact) {
        None
    } else {
        Some(compact)
    }
}

/// Extracts a bounded single-line focus label from a JSON focus tool input object.
pub fn extract_focus_label_from_value(raw_input: Option<&serde_json::Value>) -> Option<String> {
    let obj = raw_input?.as_object()?;

    for key in ["focus", "summary", "status", "title"] {
        if let Some(label) = obj
            .get(key)
            .and_then(serde_json::Value::as_str)
            .and_then(normalize_focus_label_text)
        {
            return Some(label);
        }
    }

    None
}

/// Resolves a focus tool call's label off the UI thread so `focus_label` and `title` hold the
/// bounded single-line text and raw JSON `input_text` is cleared before reaching UI grouping.
pub fn normalize_update_focus_tool(tool: &mut ToolCallItem) {
    let explicit_focus = tool
        .focus_label
        .as_deref()
        .and_then(normalize_focus_label_text);
    let is_legacy_focus = is_legacy_focus_tool_name(&tool.name);

    let resolved = if explicit_focus.is_some() {
        explicit_focus
    } else if is_legacy_focus {
        normalize_focus_label_text(&tool.title).or_else(|| {
            let raw = tool.input_text.as_deref()?.trim();

            if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
                extract_focus_label_from_value(Some(&value))
            } else {
                normalize_focus_label_text(raw)
            }
        })
    } else {
        return;
    };

    if let Some(label) = resolved {
        tool.is_internal_progress = true;
        tool.focus_label = Some(label.clone());
        tool.title = label;
        tool.input_text = None;
    }
}

/// Extracts a human-readable single-line focus label from an internal progress tool call,
/// preferring the normalized `focus_label` field before legacy fallback extraction.
pub fn extract_focus_label(tool: &ToolCallItem) -> Option<String> {
    if let Some(label) = tool
        .focus_label
        .as_deref()
        .and_then(normalize_focus_label_text)
    {
        return Some(label);
    }

    extract_legacy_focus_label(tool)
}

/// Extracts the first meaningful headline line (>= 4 bytes after stripping Markdown markers) from
/// a thought block, truncated to 72 characters.
pub fn extract_thought_headline(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let trimmed = raw_line.trim().trim_matches(['*', '#', '-', '`', ' ']);
        let compact = collapse_whitespace_bounded(trimmed, MAX_THOUGHT_HEADLINE_CHARS);
        if compact.len() >= 4 {
            return Some(compact);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ToolCallId, TranscriptItemId};
    use nmd_protocol::chat::{ToolCallItem, ToolCallStatus, ToolCallType};

    use super::{extract_focus_label, extract_thought_headline, normalize_update_focus_tool};

    #[test]
    fn focus_and_thought_extractors_always_return_single_line() {
        let tool = ToolCallItem {
            id: TranscriptItemId::from("t1"),
            turn: 1,
            tool_call_id: ToolCallId::from("tc1"),
            name: "update_focus".to_string(),
            title: "Line one\r\n   line two\u{2028}line three".to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::InProgress,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: None,
            output_text: None,
            exit_code: None,
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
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

    #[test]
    fn normalize_update_focus_tool_resolves_json_off_ui_thread_and_bounds_length() {
        let long_focus = format!("  Line one\n{}\nline two  ", "a".repeat(150));

        let mut tool = ToolCallItem {
            id: TranscriptItemId::from("t2"),
            turn: 1,
            tool_call_id: ToolCallId::from("tc2"),
            name: "update_focus".to_string(),
            title: "update_focus".to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::InProgress,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: Some(serde_json::json!({ "focus": long_focus }).to_string()),
            output_text: None,
            exit_code: None,
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 0,
        };

        // UI-thread reader skips raw JSON payloads until background normalization runs.
        assert_eq!(extract_focus_label(&tool), None);
        normalize_update_focus_tool(&mut tool);
        assert!(tool.input_text.is_none());
        assert!(tool.title.starts_with("Line one aaaaa"));
        assert!(tool.title.ends_with('…'));
        assert_eq!(tool.title.chars().count(), 120);
        assert_eq!(
            extract_focus_label(&tool).as_deref(),
            Some(tool.title.as_str())
        );
    }

    #[test]
    fn normalize_update_focus_tool_ignores_non_focus_internal_progress_tools() {
        use nmd_protocol::chat::AsyncQuestionAnswer;

        use super::push_prompt_history_dedup_with_replies;

        let mut steps = ToolCallItem {
            id: TranscriptItemId::from("t3"),
            turn: 1,
            tool_call_id: ToolCallId::from("tc3"),
            name: "update_steps".to_string(),
            title: "update_steps".to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::InProgress,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: Some(r#"{"steps":[{"title":"Run tests"}]}"#.to_string()),
            output_text: None,
            exit_code: None,
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: true,
            focus_label: None,
            created_at_ms: 0,
        };

        normalize_update_focus_tool(&mut steps);
        assert_eq!(steps.focus_label, None);
        assert_eq!(extract_focus_label(&steps), None);
        assert!(steps.input_text.is_some());

        let replies = vec![AsyncQuestionAnswer {
            source_message_id: "a-1".to_string(),
            question_index: 0,
            question: "Target?".to_string(),
            answer: "Production".to_string(),
        }];

        let mut history = Vec::new();

        assert!(push_prompt_history_dedup_with_replies(
            &mut history,
            "Target? Production",
            Some(&replies),
        ));
        assert_eq!(history, vec!["> Target?\n\nProduction".to_string()]);
    }
}
