//! Conversation outline extraction, activity timestamp derivation, and markdown preview formatting.

use serde::{Deserialize, Serialize};

use super::transcript::{FileReference, TranscriptItem, TurnOutcome};
use crate::id::{ChatId, TranscriptItemId};

pub const OUTLINE_PREVIEW_MAX_CHARS: usize = 240;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineEntry {
    pub item_id: TranscriptItemId,
    pub seq: usize,
    pub turn: u32,
    pub user_preview: String,
    pub assistant_preview: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationOutline {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub total_items: usize,
    pub entries: Vec<OutlineEntry>,
}

/// Returns the most recent activity timestamp represented by a single transcript item.
pub fn transcript_item_activity_at_ms(item: &TranscriptItem) -> u64 {
    match item {
        TranscriptItem::TurnStatus(status) => status.ended_at_ms.max(status.created_at_ms),
        TranscriptItem::Subagent(subagent) => subagent
            .summary
            .settled_at_ms
            .unwrap_or(subagent.summary.started_at_ms)
            .max(subagent.created_at_ms),
        TranscriptItem::BackgroundTask(task) => task
            .settled_at_ms
            .unwrap_or(task.started_at_ms)
            .max(task.created_at_ms),
        _ => item.created_at_ms(),
    }
}

/// Derives the most recent message or reply activity timestamp across transcript items
/// (including user prompts, assistant replies, tool calls, and settled turns) for recency display.
pub fn derive_last_chat_activity_at_ms(items: &[TranscriptItem]) -> Option<u64> {
    items
        .iter()
        .map(transcript_item_activity_at_ms)
        .filter(|&ts| ts > 0)
        .max()
}

pub fn derive_last_model_activity_at_ms(items: &[TranscriptItem]) -> Option<u64> {
    for item in items.iter().rev() {
        match item {
            TranscriptItem::TurnStatus(status) if status.status != TurnOutcome::Error => {
                return Some(status.ended_at_ms);
            }
            TranscriptItem::Subagent(subagent) => {
                return Some(
                    subagent
                        .summary
                        .settled_at_ms
                        .unwrap_or(subagent.summary.started_at_ms),
                );
            }
            TranscriptItem::BackgroundTask(task) => {
                return Some(task.settled_at_ms.unwrap_or(task.started_at_ms));
            }
            TranscriptItem::Artifact(artifact) => return Some(artifact.created_at_ms),
            TranscriptItem::AssistantMessage(message) => return Some(message.created_at_ms),
            TranscriptItem::Thought(thought) => return Some(thought.created_at_ms),
            TranscriptItem::ToolCall(tool) => return Some(tool.created_at_ms),
            _ => {}
        }
    }

    None
}

pub fn truncate_preview_text(text: &str, max_chars: usize) -> String {
    let mut end_byte = text.len();

    for (char_count, (byte_index, _)) in text.char_indices().enumerate() {
        if char_count == max_chars {
            end_byte = byte_index;

            break;
        }
    }

    if end_byte == text.len() {
        text.to_string()
    } else {
        text[..end_byte].trim_end().to_string()
    }
}

fn collapse_whitespace(text: &str) -> String {
    let mut output = String::with_capacity(text.len().min(OUTLINE_PREVIEW_MAX_CHARS + 16));
    let mut last_was_space = true;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                output.push(' ');

                last_was_space = true;
            }
        } else {
            output.push(ch);

            last_was_space = false;
        }
    }

    output.trim().to_string()
}

fn strip_markdown_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();

    if let Some(rest) = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix('>'))
    {
        let after_markers = rest.trim_start_matches(['#', '>']);

        if let Some(after_space) = after_markers.strip_prefix(char::is_whitespace) {
            return after_space.trim_start();
        }
    }

    if let Some(first) = trimmed.chars().next()
        && matches!(first, '-' | '*' | '+')
    {
        let rest = &trimmed[first.len_utf8()..];

        if let Some(after_space) = rest.strip_prefix(char::is_whitespace) {
            return after_space.trim_start();
        }
    }

    let digit_len = trimmed.bytes().take_while(u8::is_ascii_digit).count();

    if digit_len > 0 {
        let rest = &trimmed[digit_len..];

        if let Some(after_punct) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))
            && let Some(after_space) = after_punct.strip_prefix(char::is_whitespace)
        {
            return after_space.trim_start();
        }
    }

    trimmed
}

fn strip_inline_markdown(line: &str) -> String {
    let mut out = String::with_capacity(line.len());

    let chars: Vec<char> = line.chars().collect();

    let mut index = 0;

    while index < chars.len() {
        if chars[index] == '!' && index + 1 < chars.len() && chars[index + 1] == '[' {
            if let Some((label, next_index)) = parse_markdown_link(&chars, index + 1) {
                out.push_str(&label);

                index = next_index;

                continue;
            }
        } else if chars[index] == '['
            && let Some((label, next_index)) = parse_markdown_link(&chars, index)
        {
            out.push_str(&label);

            index = next_index;

            continue;
        }

        let ch = chars[index];

        if !matches!(ch, '`' | '*' | '_' | '~') {
            out.push(ch);
        }

        index += 1;
    }

    collapse_whitespace(&out)
}

fn parse_markdown_link(chars: &[char], open_bracket: usize) -> Option<(String, usize)> {
    let mut close_bracket = open_bracket + 1;

    while close_bracket < chars.len() && chars[close_bracket] != ']' {
        close_bracket += 1;
    }

    if close_bracket + 1 >= chars.len() || chars[close_bracket + 1] != '(' {
        return None;
    }

    let mut close_paren = close_bracket + 2;

    while close_paren < chars.len() && chars[close_paren] != ')' {
        close_paren += 1;
    }

    if close_paren >= chars.len() {
        return None;
    }

    let label: String = chars[open_bracket + 1..close_bracket].iter().collect();

    Some((label, close_paren + 1))
}

pub fn format_assistant_reply_preview(markdown: &str, max_chars: usize) -> Option<String> {
    if markdown.is_empty() {
        return None;
    }

    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut lines = Vec::new();
    let mut collected = 0usize;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let marker = trimmed.chars().next().unwrap_or('`');

            if !in_fence {
                in_fence = true;
                fence_char = marker;
            } else if marker == fence_char {
                in_fence = false;
                fence_char = '\0';
            }

            continue;
        }

        if in_fence || trimmed.is_empty() {
            continue;
        }

        let plain = strip_inline_markdown(strip_markdown_prefix(trimmed));

        if plain.chars().any(char::is_alphanumeric) {
            collected += plain.chars().count() + 1;

            lines.push(plain);

            if collected > max_chars {
                break;
            }
        }
    }

    if lines.is_empty() {
        return None;
    }

    let compact = truncate_preview_text(&lines.join(" "), max_chars);

    if compact.is_empty() {
        None
    } else {
        Some(compact)
    }
}

pub fn format_user_message_preview(
    text: &str,
    attachment_count: usize,
    references: &[FileReference],
    max_chars: usize,
) -> String {
    let collapsed = collapse_whitespace(text);

    if !collapsed.is_empty() {
        return truncate_preview_text(&collapsed, max_chars);
    }

    if !references.is_empty() {
        let names: Vec<String> = references
            .iter()
            .take(3)
            .map(|item| format!("@{}", item.relative_path))
            .collect();

        let joined = names.join(", ");

        let label = if references.len() > 3 {
            format!("{joined} +{}", references.len() - 3)
        } else {
            joined
        };

        return truncate_preview_text(&label, max_chars);
    }

    if attachment_count == 1 {
        return "Image attachment".to_string();
    }

    if attachment_count > 1 {
        return format!("{attachment_count} image attachments");
    }

    "User message".to_string()
}

pub fn build_conversation_outline_entries(items: &[(usize, &TranscriptItem)]) -> Vec<OutlineEntry> {
    let mut entries = Vec::new();
    let mut index = 0;

    while index < items.len() {
        let (seq, item) = items[index];

        let TranscriptItem::UserMessage(user) = item else {
            index += 1;

            continue;
        };

        let mut turn_end = index + 1;

        while turn_end < items.len() && !matches!(items[turn_end].1, TranscriptItem::UserMessage(_))
        {
            turn_end += 1;
        }

        let mut assistant_preview = None;

        for &(_, candidate) in items[index + 1..turn_end].iter().rev() {
            if let TranscriptItem::AssistantMessage(message) = candidate
                && let Some(preview) =
                    format_assistant_reply_preview(&message.text, OUTLINE_PREVIEW_MAX_CHARS)
            {
                assistant_preview = Some(preview);

                break;
            }
        }

        entries.push(OutlineEntry {
            item_id: user.id.clone(),
            seq,
            turn: user.turn,
            user_preview: format_user_message_preview(
                &user.text,
                user.attachments.len(),
                user.references.as_deref().unwrap_or(&[]),
                OUTLINE_PREVIEW_MAX_CHARS,
            ),
            assistant_preview,
            created_at_ms: user.created_at_ms,
        });

        index = turn_end;
    }

    entries
}
