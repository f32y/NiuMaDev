//! Conversation outline extraction and markdown/user message preview formatting.

use nmd_base::format::{collapse_whitespace_truncated, truncate_chars_plain};
use nmd_protocol::chat::{AsyncQuestionAnswer, FileReference, OutlineEntry, TranscriptItem};

use crate::interactions::{AsyncQuestionReplyEntry, async_question_answers_to_reply_entries};
use crate::legacy_compat::parse_async_question_reply_message;

pub const OUTLINE_PREVIEW_MAX_CHARS: usize = 240;

const MAX_PREVIEW_SCAN_BYTES: usize = 16 * 1024;
const MAX_PREVIEW_SCAN_LINES: usize = 256;

pub fn truncate_preview_text(text: &str, max_chars: usize) -> String {
    truncate_chars_plain(text, max_chars)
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

fn strip_inline_markdown(line: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let mut out = String::with_capacity(line.len().min(max_chars.saturating_mul(4).min(256)));
    let mut last_was_space = true;
    let mut char_count = 0usize;
    let mut index = 0usize;
    let bytes = line.as_bytes();

    let mut push_collapsed = |ch: char| -> bool {
        if ch.is_whitespace() {
            if !last_was_space {
                if char_count >= max_chars {
                    return false;
                }
                out.push(' ');
                char_count += 1;
                last_was_space = true;
            }
        } else if !matches!(ch, '`' | '*' | '_' | '~') {
            if char_count >= max_chars {
                return false;
            }
            out.push(ch);
            char_count += 1;
            last_was_space = false;
        }

        true
    };

    while index < bytes.len() {
        if bytes[index] == b'!' && index + 1 < bytes.len() && bytes[index + 1] == b'[' {
            if let Some((label, next_index)) = parse_markdown_link(line, index + 1) {
                for ch in label.chars() {
                    if !push_collapsed(ch) {
                        while out.ends_with(' ') {
                            out.pop();
                        }
                        return out;
                    }
                }

                index = next_index;

                continue;
            }
        } else if bytes[index] == b'['
            && let Some((label, next_index)) = parse_markdown_link(line, index)
        {
            for ch in label.chars() {
                if !push_collapsed(ch) {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    return out;
                }
            }

            index = next_index;

            continue;
        }

        let Some(ch) = line[index..].chars().next() else {
            break;
        };
        if !push_collapsed(ch) {
            break;
        }

        index += ch.len_utf8();
    }

    while out.ends_with(' ') {
        out.pop();
    }

    out
}

fn parse_markdown_link(line: &str, open_bracket: usize) -> Option<(&str, usize)> {
    let after_open = open_bracket + 1;
    let rel_close_bracket = line.get(after_open..)?.find(']')?;
    let close_bracket = after_open + rel_close_bracket;

    if line.as_bytes().get(close_bracket + 1) != Some(&b'(') {
        return None;
    }

    let after_paren = close_bracket + 2;
    let rel_close_paren = line.get(after_paren..)?.find(')')?;
    let close_paren = after_paren + rel_close_paren;
    Some((&line[after_open..close_bracket], close_paren + 1))
}

pub fn format_assistant_reply_preview(markdown: &str, max_chars: usize) -> Option<String> {
    if markdown.is_empty() {
        return None;
    }

    let mut in_fence = false;
    let mut fence_char = '\0';
    let mut lines = Vec::new();
    let mut collected = 0usize;
    let mut scanned_bytes = 0usize;
    let mut scanned_lines = 0usize;

    for raw_line in markdown.lines() {
        scanned_lines += 1;
        scanned_bytes = scanned_bytes.saturating_add(raw_line.len() + 1);

        if scanned_lines > MAX_PREVIEW_SCAN_LINES || scanned_bytes > MAX_PREVIEW_SCAN_BYTES {
            break;
        }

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

        let remaining = max_chars.saturating_sub(collected).saturating_add(1);
        let plain = strip_inline_markdown(strip_markdown_prefix(trimmed), remaining);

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

fn format_async_question_answers_preview(
    replies: &[AsyncQuestionReplyEntry],
    max_chars: usize,
) -> Option<String> {
    let answers: Vec<&str> = replies
        .iter()
        .map(|entry| entry.answer.trim())
        .filter(|ans| !ans.is_empty())
        .collect();

    (!answers.is_empty()).then(|| collapse_whitespace_truncated(&answers.join(" · "), max_chars))
}

pub fn format_user_message_preview(
    text: &str,
    attachment_count: usize,
    references: &[FileReference],
    max_chars: usize,
) -> String {
    format_user_message_preview_with_replies(text, None, attachment_count, references, max_chars)
}

pub fn format_user_message_preview_with_replies(
    text: &str,
    async_question_replies: Option<&[AsyncQuestionAnswer]>,
    attachment_count: usize,
    references: &[FileReference],
    max_chars: usize,
) -> String {
    if let Some(replies) = async_question_replies.filter(|entries| !entries.is_empty()) {
        let converted = async_question_answers_to_reply_entries(replies);

        if let Some(preview) = format_async_question_answers_preview(&converted, max_chars) {
            return preview;
        }
    }

    if let Some(replies) = parse_async_question_reply_message(text)
        && let Some(preview) = format_async_question_answers_preview(&replies, max_chars)
    {
        return preview;
    }

    let collapsed = collapse_whitespace_truncated(text, max_chars);

    if !collapsed.is_empty() {
        return collapsed;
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

        let user_preview = format_user_message_preview_with_replies(
            &user.text,
            user.async_question_replies.as_deref(),
            user.attachments.len(),
            user.references.as_deref().unwrap_or(&[]),
            OUTLINE_PREVIEW_MAX_CHARS,
        );

        entries.push(OutlineEntry {
            item_id: user.id.clone(),
            seq,
            turn: user.turn,
            user_preview,
            assistant_preview,
            created_at_ms: user.created_at_ms,
        });

        index = turn_end;
    }

    entries
}

#[cfg(test)]
mod tests {
    use super::{MAX_PREVIEW_SCAN_BYTES, MAX_PREVIEW_SCAN_LINES, format_assistant_reply_preview};

    #[test]
    fn format_assistant_reply_preview_enforces_scan_limits() {
        let huge_blank_prefix = format!(
            "{}\nAfter huge blanks",
            "\n".repeat(MAX_PREVIEW_SCAN_LINES + 10)
        );
        assert_eq!(
            format_assistant_reply_preview(&huge_blank_prefix, 120),
            None
        );

        let huge_fence = format!(
            "```txt\n{}\n```\nAfter huge fence",
            "x".repeat(MAX_PREVIEW_SCAN_BYTES + 1024)
        );
        assert_eq!(format_assistant_reply_preview(&huge_fence, 120), None);
        let short_fence = "```rust\nfn main() {}\n```\nVisible summary line.";
        assert_eq!(
            format_assistant_reply_preview(short_fence, 120).as_deref(),
            Some("Visible summary line.")
        );
    }
}
