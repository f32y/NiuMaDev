//! Fork context handoff digest builder for branched conversations.
//!
//! When a user branches a conversation (full chat or truncated at a specific historical turn),
//! the forked session starts a fresh provider session on its first prompt. This module distills
//! the preserved transcript slice into a bounded `<niuma_fork_context>` summary so the agent
//! retains goal, recent turns, and touched file paths without polluting the displayed user bubble.

use std::collections::{HashMap, HashSet};

use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::workspace::ChatType;

pub const FORK_HANDOFF_OPEN_TAG: &str = "<niuma_fork_context>";
pub const FORK_HANDOFF_CLOSE_TAG: &str = "</niuma_fork_context>";
pub const DEFAULT_HANDOFF_CHAR_BUDGET: usize = 12_000;

const MIN_HANDOFF_CHAR_BUDGET: usize = 1_000;
const MAX_FIRST_USER_CHARS: usize = 1_500;
const MAX_MESSAGE_CHARS: usize = 2_400;
const MAX_REFERENCED_FILES: usize = 20;

/// Removes any leading `<niuma_fork_context>...</niuma_fork_context>` wrapper from user text
/// so chained forks do not nest redundant context digests.
pub fn strip_fork_handoff_prefix(text: &str) -> &str {
    let Some(rest) = text.strip_prefix(FORK_HANDOFF_OPEN_TAG) else {
        return text;
    };
    let Some(close_idx) = rest.find(FORK_HANDOFF_CLOSE_TAG) else {
        return text;
    };

    let after_close = close_idx + FORK_HANDOFF_CLOSE_TAG.len();
    rest[after_close..].trim_start()
}

/// Builds a bounded context digest from a forked transcript slice, returning `None` when
/// no user or assistant dialogue messages exist in the slice.
pub fn build_fork_handoff_digest(
    parent_title: &str,
    items: &[TranscriptItem],
    chat_kind: ChatType,
    char_budget: usize,
) -> Option<String> {
    let dialogue = extract_dialogue_entries(items);

    if dialogue.is_empty() {
        return None;
    }

    let budget = char_budget.max(MIN_HANDOFF_CHAR_BUDGET);
    let touched_paths = collect_touched_paths(items);

    let title_label = {
        let trimmed = parent_title.trim();

        if trimmed.is_empty() {
            "Previous conversation"
        } else {
            trimmed
        }
    };

    let intro = match chat_kind {
        ChatType::Side => format!(
            "This is a side question branched from \"{title_label}\". Use the prior conversation summary below as read-only context and answer the new question directly."
        ),
        ChatType::Main => format!(
            "This conversation branched from \"{title_label}\". Continue naturally from the prior conversation summary below."
        ),
    };

    let mut header_lines = vec![FORK_HANDOFF_OPEN_TAG.to_string(), intro];

    if !touched_paths.is_empty() {
        header_lines.push(format!("Relevant files: {}", touched_paths.join(", ")));
    }

    let header_block = header_lines.join("\n");
    let footer_block = FORK_HANDOFF_CLOSE_TAG;
    let mut remaining = budget
        .saturating_sub(header_block.chars().count())
        .saturating_sub(footer_block.chars().count())
        .saturating_sub(4);
    let first_user_index = dialogue.iter().position(|entry| entry.role == "User");
    let mut selected_tail_indices: Vec<usize> = Vec::new();
    let mut rendered_blocks: HashMap<usize, String> = HashMap::new();

    for idx in (0..dialogue.len()).rev() {
        let entry = &dialogue[idx];
        let clipped = clip_chars(&entry.text, MAX_MESSAGE_CHARS);
        let block = format!("[{} · Turn {}]\n{}", entry.role, entry.turn, clipped);
        let cost = block.chars().count() + 2;

        if !selected_tail_indices.is_empty() && cost > remaining {
            break;
        }

        selected_tail_indices.push(idx);
        rendered_blocks.insert(idx, block);
        remaining = remaining.saturating_sub(cost);
    }

    selected_tail_indices.reverse();
    let first_tail_index = selected_tail_indices.first().copied().unwrap_or(0);
    let mut output_sections = vec![header_block];

    if let Some(first_idx) = first_user_index
        && first_idx < first_tail_index
        && remaining > 180
    {
        let first_user = &dialogue[first_idx];
        let goal_budget = remaining
            .saturating_sub(64)
            .clamp(120, MAX_FIRST_USER_CHARS);

        output_sections.push(format!(
            "[Original goal · Turn {}]\n{}",
            first_user.turn,
            clip_chars(&first_user.text, goal_budget)
        ));

        if first_idx + 1 < first_tail_index {
            let omitted = first_tail_index - first_idx - 1;
            output_sections.push(format!("[... {omitted} earlier messages omitted ...]"));
        }
    } else if first_tail_index > 0 {
        output_sections.push(format!(
            "[... {first_tail_index} earlier messages omitted ...]"
        ));
    }

    for idx in selected_tail_indices {
        if let Some(block) = rendered_blocks.remove(&idx) {
            output_sections.push(block);
        }
    }

    output_sections.push(footer_block.to_string());

    Some(output_sections.join("\n\n"))
}

struct DialogueEntry {
    role: &'static str,
    turn: u32,
    text: String,
}

fn extract_dialogue_entries(items: &[TranscriptItem]) -> Vec<DialogueEntry> {
    let mut entries = Vec::new();

    for item in items {
        match item {
            TranscriptItem::UserMessage(user) => {
                let cleaned = strip_fork_handoff_prefix(&user.text).trim();

                if !cleaned.is_empty() {
                    entries.push(DialogueEntry {
                        role: "User",
                        turn: user.turn,
                        text: cleaned.to_string(),
                    });
                }
            }
            TranscriptItem::AssistantMessage(assistant) => {
                let trimmed = assistant.text.trim();

                if !trimmed.is_empty() {
                    entries.push(DialogueEntry {
                        role: "Assistant",
                        turn: assistant.turn,
                        text: trimmed.to_string(),
                    });
                }
            }
            TranscriptItem::Subagent(sub) => {
                if let Some(summary) = sub.summary.last_message.as_deref() {
                    let trimmed = summary.trim();

                    if !trimmed.is_empty() {
                        entries.push(DialogueEntry {
                            role: "Subagent",
                            turn: sub.summary.turn,
                            text: format!("[{}] {}", sub.summary.label, trimmed),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    entries
}

fn push_touched_path(seen: &mut HashSet<String>, ordered: &mut Vec<String>, path: &str) {
    let trimmed = path.trim();

    if !trimmed.is_empty()
        && ordered.len() < MAX_REFERENCED_FILES
        && seen.insert(trimmed.to_string())
    {
        ordered.push(trimmed.to_string());
    }
}

fn collect_touched_paths(items: &[TranscriptItem]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered: Vec<String> = Vec::new();

    for item in items.iter().rev() {
        if ordered.len() >= MAX_REFERENCED_FILES {
            break;
        }

        match item {
            TranscriptItem::ToolCall(tool) => {
                if let Some(diffs) = &tool.diffs {
                    for diff in diffs {
                        push_touched_path(&mut seen, &mut ordered, &diff.path);
                    }
                }

                for loc in &tool.locations {
                    push_touched_path(&mut seen, &mut ordered, &loc.path);
                }
            }
            TranscriptItem::UserMessage(user) => {
                if let Some(refs) = &user.references {
                    for reference in refs {
                        push_touched_path(&mut seen, &mut ordered, &reference.relative_path);
                    }
                }
            }
            _ => {}
        }
    }

    ordered.reverse();

    ordered
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let char_count = trimmed.chars().count();

    if char_count <= max_chars {
        return trimmed.to_string();
    }

    let keep = max_chars.saturating_sub(16);
    let prefix: String = trimmed.chars().take(keep).collect();
    format!("{}\n...[truncated]", prefix.trim_end())
}

#[cfg(test)]
mod tests {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{
        AssistantMessageItem, FileReference, FileReferenceType, UserMessageItem,
    };

    use super::*;

    fn user_item(
        id: &str,
        turn: u32,
        text: &str,
        refs: Option<Vec<FileReference>>,
    ) -> TranscriptItem {
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            attachments: Vec::new(),
            references: refs,
            async_question_replies: None,
            created_at_ms: u64::from(turn) * 1000,
        }))
    }

    fn assistant_item(id: &str, turn: u32, text: &str) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: u64::from(turn) * 1000 + 500,
        }))
    }

    #[test]
    fn builds_bounded_fork_handoff_with_cjk_and_strips_nested_prefix() {
        let nested_user = format!(
            "{FORK_HANDOFF_OPEN_TAG}\nold digest\n{FORK_HANDOFF_CLOSE_TAG}\n\n原始目标：优化架构"
        );

        let items = vec![
            user_item(
                "u1",
                1,
                &nested_user,
                Some(vec![FileReference {
                    relative_path: "crates/app/src/main.rs".to_string(),
                    absolute_path: "/repo/crates/app/src/main.rs".to_string(),
                    reference_type: FileReferenceType::File,
                }]),
            ),
            assistant_item("a1", 1, "第一轮回复内容"),
            user_item("u2", 2, "继续完善第二轮", None),
            assistant_item("a2", 2, "第二轮回复内容"),
        ];

        let digest = build_fork_handoff_digest(
            "重构讨论",
            &items,
            ChatType::Main,
            DEFAULT_HANDOFF_CHAR_BUDGET,
        )
        .expect("non-empty dialogue must produce handoff digest");

        assert!(digest.starts_with(FORK_HANDOFF_OPEN_TAG));
        assert!(digest.ends_with(FORK_HANDOFF_CLOSE_TAG));
        assert!(digest.contains("Relevant files: crates/app/src/main.rs"));
        assert!(digest.contains("原始目标：优化架构"));
        assert!(digest.contains("第二轮回复内容"));
        assert!(!digest.contains("old digest"));
    }

    #[test]
    fn handoff_returns_none_for_empty_dialogue() {
        assert!(
            build_fork_handoff_digest("Empty", &[], ChatType::Main, DEFAULT_HANDOFF_CHAR_BUDGET)
                .is_none()
        );
    }
}
