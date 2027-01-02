//! Wire-level conversation outline types and transcript activity timestamp derivation.

use nmd_base::id::{ChatId, TranscriptItemId};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::chat::transcript::{TranscriptItem, TurnOutcome};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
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
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ConversationOutline {
    #[serde(rename = "sessionId")]
    pub chat_id: ChatId,
    pub total_items: usize,
    pub entries: Vec<OutlineEntry>,
    #[serde(default, skip_serializing_if = "nmd_base::utils::is_false")]
    pub has_more: bool,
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
