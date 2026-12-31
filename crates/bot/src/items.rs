//! Bot work item request models, state-transition validation, `NeedsYou` attention builders,
//! and owner-answer wake-up formatting.

use nmd_base::FieldUpdate;
use nmd_base::format::truncate_chars_ascii_ellipsis;
use nmd_base::id::{BotId, BotItemId, ChatId};
use nmd_chat::host_events::{HostAttentionEvent, HostAttentionType};
use nmd_protocol::bot::{
    BotActorType, BotItemEventRecord, BotItemLink, BotItemQuestion, BotItemRecord, BotItemStatus,
    BotRecord,
};
use serde::{Deserialize, Serialize};

use crate::error::{BotError, BotResult};

const MAX_QUESTION_OPTIONS: usize = 8;
const MAX_ATTENTION_TITLE_CHARS: usize = 48;
const MAX_ATTENTION_BODY_CHARS: usize = 200;

/// Identifier targeting a Bot work item either by UUID or per-bot sequential `#number`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BotItemRef {
    Id(BotItemId),
    Number { bot_id: BotId, number: u64 },
}

/// Request payload for creating a new Bot work item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateBotItemRequest {
    pub bot_id: BotId,
    pub origin_chat_id: Option<ChatId>,
    pub title: String,
    pub description: String,
    pub done_means: String,
    pub status: BotItemStatus,
    pub wait_note: Option<String>,
    pub question: Option<BotItemQuestion>,
    pub links: Vec<BotItemLink>,
    pub actor_type: BotActorType,
}

/// Request payload for updating an existing Bot work item with optional optimistic locking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateBotItemRequest {
    pub item_ref: BotItemRef,
    pub expected_version: Option<u64>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub done_means: Option<String>,
    pub status: Option<BotItemStatus>,
    pub wait_note: FieldUpdate<String>,
    pub question: FieldUpdate<BotItemQuestion>,
    pub append_links: Vec<BotItemLink>,
    pub comment: Option<String>,
    pub actor_type: BotActorType,
}

/// Full Bot work item snapshot together with its chronological audit timeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotItemDetail {
    pub item: BotItemRecord,
    pub events: Vec<BotItemEventRecord>,
}

/// Result returned when the owner answers a `NeedsYou` Bot work item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnswerBotItemResult {
    pub item: BotItemRecord,
    pub wake_chat_id: Option<ChatId>,
    pub woke_live_chat: bool,
    pub wake_prompt: String,
}

/// Sanitizes question text and deduplicates non-empty option choices.
pub fn sanitize_item_question(mut question: BotItemQuestion) -> BotResult<BotItemQuestion> {
    question.ask = question.ask.trim().to_string();

    if question.ask.is_empty() {
        return Err(BotError::InvalidInput(
            "Question `ask` cannot be empty".to_string(),
        ));
    }

    let mut clean_options = Vec::new();

    for raw in question.options {
        let trimmed = raw.trim();

        if !trimmed.is_empty()
            && !clean_options
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            clean_options.push(trimmed.to_string());
            if clean_options.len() >= MAX_QUESTION_OPTIONS {
                break;
            }
        }
    }

    question.options = clean_options;

    Ok(question)
}

/// Validates fields for creating a new Bot item and sanitizes any attached question.
pub fn validate_item_create(
    title: &str,
    status: BotItemStatus,
    question: Option<BotItemQuestion>,
) -> BotResult<Option<BotItemQuestion>> {
    if title.trim().is_empty() {
        return Err(BotError::InvalidInput(
            "Bot item title cannot be empty".to_string(),
        ));
    }

    if !status.is_open() {
        return Err(BotError::InvalidInput(
            "New items must start in planned, working, waiting, or needs_you".to_string(),
        ));
    }

    let sanitized = question.map(sanitize_item_question).transpose()?;

    if status == BotItemStatus::NeedsYou && sanitized.is_none() {
        return Err(BotError::InvalidInput(
            "Items in `needs_you` status require a non-empty `ask` question".to_string(),
        ));
    }

    Ok(sanitized)
}

/// Validates an item update against the current record and sanitizes any replacement question.
pub fn validate_item_update(
    current: &BotItemRecord,
    next_status: Option<BotItemStatus>,
    question_patch: FieldUpdate<BotItemQuestion>,
) -> BotResult<FieldUpdate<BotItemQuestion>> {
    let sanitized_patch = match question_patch {
        FieldUpdate::Unchanged => FieldUpdate::Unchanged,
        FieldUpdate::Clear => FieldUpdate::Clear,
        FieldUpdate::Set(question) => FieldUpdate::Set(sanitize_item_question(question)?),
    };

    let effective_status = next_status.unwrap_or(current.status);

    let has_effective_question = match &sanitized_patch {
        FieldUpdate::Unchanged => current
            .question
            .as_ref()
            .is_some_and(|q| !q.ask.trim().is_empty()),
        FieldUpdate::Clear => false,
        FieldUpdate::Set(_) => true,
    };

    if effective_status == BotItemStatus::NeedsYou && !has_effective_question {
        return Err(BotError::InvalidInput(
            "Items in `needs_you` status require a non-empty `ask` question".to_string(),
        ));
    }

    Ok(sanitized_patch)
}

/// Returns true when an item creation or update should emit a `NeedsYou` attention event.
/// Avoids duplicate push alerts when an already-`NeedsYou` item receives unrelated edits.
pub fn should_emit_needs_you_attention(
    prev_status: Option<BotItemStatus>,
    prev_ask: Option<&str>,
    updated: &BotItemRecord,
) -> bool {
    if updated.status != BotItemStatus::NeedsYou {
        return false;
    }
    if prev_status != Some(BotItemStatus::NeedsYou) {
        return true;
    }

    let next_ask = updated
        .question
        .as_ref()
        .map(|q| q.ask.trim())
        .filter(|text| !text.is_empty());

    let old_ask = prev_ask.map(str::trim).filter(|text| !text.is_empty());
    next_ask.is_some() && next_ask != old_ask
}

/// Builds a `HostAttentionEvent` using `HostAttentionType::QuestionAsked` so desktop alerts and
/// existing iOS/Web push clients deliver `NeedsYou` prompts without protocol changes.
pub fn build_needs_you_attention_event(
    bot: &BotRecord,
    item: &BotItemRecord,
    at_ms: u64,
) -> HostAttentionEvent {
    let chat_id = item
        .origin_chat_id
        .clone()
        .or_else(|| bot.home_chat_id.clone())
        .unwrap_or_else(|| ChatId::from(format!("bot-{}", bot.id.as_str())));

    let short_title = truncate_chars_ascii_ellipsis(item.title.trim(), MAX_ATTENTION_TITLE_CHARS);

    let raw_body = item
        .question
        .as_ref()
        .map(|q| q.ask.trim())
        .filter(|text| !text.is_empty())
        .unwrap_or(item.title.trim());
    let body = truncate_chars_ascii_ellipsis(raw_body, MAX_ATTENTION_BODY_CHARS);

    HostAttentionEvent {
        chat_id,
        workspace_id: bot.workspace_id.clone(),
        chat_title: bot.name.clone(),
        ty: HostAttentionType::QuestionAsked,
        title: format!(
            "[{}] Needs you · #{} {}",
            bot.name, item.number, short_title
        ),
        body,
        at_ms,
    }
}

/// Formats the wake-up user message sent into the Bot's chat when the owner answers an item card.
pub fn format_item_answer_prompt(item: &BotItemRecord, answer_text: &str) -> String {
    let ask = item
        .question
        .as_ref()
        .map(|q| q.ask.trim())
        .filter(|text| !text.is_empty());

    match ask {
        Some(question) => format!(
            "[Answer to Bot Item #{}: {}]\nQuestion: {}\nAnswer: {}",
            item.number,
            item.title.trim(),
            question,
            answer_text.trim()
        ),
        None => format!(
            "[Answer to Bot Item #{}: {}]\nAnswer: {}",
            item.number,
            item.title.trim(),
            answer_text.trim()
        ),
    }
}

/// Formats a compact context note queued on `BotTurnContext` when the target chat is dormant.
pub fn format_item_answer_context_note(item: &BotItemRecord, answer_text: &str) -> String {
    format!(
        "[Owner answered Bot Item #{} ({})]\nAnswer: {}\nStatus is now `working`.",
        item.number,
        item.title.trim(),
        answer_text.trim()
    )
}
