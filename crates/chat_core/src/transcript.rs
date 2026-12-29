//! Transcript presentation heuristics: internal progress-tool detection, focus label extraction,
//! and thought headline extraction.

use nmd_base::format::{collapse_whitespace_truncated, truncate_chars_bounded};
use nmd_protocol::chat::{AssistantMessageItem, AsyncQuestionAnswer, ToolCallItem, TranscriptItem};

use crate::interactions::{
    async_question_answers_to_reply_entries, format_async_question_reply_display,
};
use crate::legacy_compat::{
    extract_legacy_focus_label, is_legacy_focus_tool_name, is_legacy_internal_progress_tool,
    is_suppressed_legacy_subagent_tool, parse_async_question_reply_message,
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

/// Returns whether a settled `AssistantMessageItem` has no renderable body content.
pub fn is_empty_settled_assistant_message(msg: &AssistantMessageItem) -> bool {
    !msg.streaming
        && msg.text.is_empty()
        && msg.images.as_ref().is_none_or(Vec::is_empty)
        && msg.async_questions.is_none()
}

/// Returns whether a `Thought` or `ToolCall` transcript item produces no visible work-group step
/// on its own (settled whitespace-only thoughts, internal progress bookkeeping tools, or legacy
/// subagent-spawn calls superseded by `Subagent` cards in the same turn).
pub fn is_invisible_work_item(item: &TranscriptItem, turn_has_subagent: bool) -> bool {
    match item {
        TranscriptItem::Thought(thought) => !thought.streaming && thought.text.trim().is_empty(),
        TranscriptItem::ToolCall(tool) => {
            !tool.status.is_active()
                && (is_internal_progress_tool(tool)
                    || is_suppressed_legacy_subagent_tool(tool, turn_has_subagent))
                && tool.diffs.as_deref().is_none_or(<[_]>::is_empty)
                && tool.images.as_deref().is_none_or(<[_]>::is_empty)
                && tool.html_render.is_none()
        }
        _ => false,
    }
}

/// Returns whether `item` is an invisible gap item in `turn` that can be bridged without
/// splitting a run of consecutive `TranscriptItem::Subagent` entries.
pub fn is_subagent_bridge_item(item: &TranscriptItem, turn: u32, turn_has_subagent: bool) -> bool {
    if item.turn() != turn {
        return false;
    }

    match item {
        TranscriptItem::AssistantMessage(msg) => is_empty_settled_assistant_message(msg),
        TranscriptItem::Thought(_) | TranscriptItem::ToolCall(_) => {
            is_invisible_work_item(item, turn_has_subagent)
        }
        _ => false,
    }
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
