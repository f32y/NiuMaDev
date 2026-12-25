use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, SubagentId, ToolCallId, TranscriptItemId};
use nmd_chat_core::normalize_update_focus_tool;
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, ChatPatch, ChatSnapshot, NoticeItem, NoticeType, SubagentItem,
    SubagentOperation, SubagentSummary, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType,
    TranscriptItem, UserMessageItem, ViewSlots, extract_html_render_ref_from_tool_output,
    is_builtin_html_render_tool_name,
};
use uuid::Uuid;

use crate::agent_client::{ToolCallUpdateData, TranscriptEvent};
use crate::view_publisher::{ViewPublisher, ViewPublisherConfig};

pub const MAX_INLINE_IMAGES_PER_ITEM: usize = 16;

struct ActiveStreamSlot {
    index: usize,
    item_id: TranscriptItemId,
}

/// Side-effect signals emitted by `TranscriptReducer::apply_event` so callers (main chat or
/// `SubagentCoordinator`) can synchronize flushing, checkpoints, and summary previews.
#[derive(Clone, Debug, Default)]
pub struct ReducerOutcome {
    pub flush_immediately: bool,
    pub schedule_coalesced_flush: bool,
    pub checkpoint_needed: bool,
    pub latest_assistant_text: Option<String>,
    pub current_operation: FieldPatch<SubagentOperation>,
    pub tool_started: bool,
}

/// Shared transcript stream reducer backed by `ViewPublisher`.
///
/// Both main chats and subagent hot streams run the same reducer so text streaming, thoughts,
/// tool call updates, images, notices, nested subagent cards, and dangling tool settlement behave
/// identically at every nesting level.
pub struct TranscriptReducer {
    publisher: ViewPublisher,
    turn_counter: u32,
    active_assistant: Option<ActiveStreamSlot>,
    active_thought: Option<ActiveStreamSlot>,
    tool_indices: HashMap<ToolCallId, usize>,
    subagent_indices: HashMap<SubagentId, usize>,
}

impl TranscriptReducer {
    pub fn new(
        chat_id: ChatId,
        initial_items: Vec<TranscriptItem>,
        initial_slots: ViewSlots,
        config: ViewPublisherConfig,
    ) -> Self {
        let publisher = ViewPublisher::new(chat_id, initial_items, initial_slots, config);

        let mut reducer = Self {
            publisher,
            turn_counter: 0,
            active_assistant: None,
            active_thought: None,
            tool_indices: HashMap::new(),
            subagent_indices: HashMap::new(),
        };
        reducer.rebuild_indices();

        reducer
    }

    pub fn publisher_mut(&mut self) -> &mut ViewPublisher {
        &mut self.publisher
    }

    pub fn turn_counter(&self) -> u32 {
        self.turn_counter
    }

    pub fn next_turn(&mut self) -> u32 {
        self.turn_counter = self.turn_counter.saturating_add(1);
        self.turn_counter
    }

    pub fn snapshot(&self, page_size: Option<usize>) -> ChatSnapshot {
        self.publisher.snapshot(page_size)
    }

    pub fn page_before(&self, before_index: usize, page_size: Option<usize>) -> ChatSnapshot {
        self.publisher.page_before(before_index, page_size)
    }

    pub fn flush(&mut self) -> Option<ChatPatch> {
        self.publisher.flush()
    }

    pub fn items(&self) -> &[TranscriptItem] {
        self.publisher.items()
    }

    pub fn into_items(self) -> Vec<TranscriptItem> {
        self.publisher.into_items()
    }

    pub fn has_tool_call(&self, tool_call_id: &ToolCallId) -> bool {
        self.tool_indices.contains_key(tool_call_id)
    }

    pub fn push_item(&mut self, item: TranscriptItem) -> usize {
        self.turn_counter = self.turn_counter.max(item.turn());
        let index = self.publisher.push_item(item);
        self.index_item_at(index);
        index
    }

    pub fn replace_all_items(&mut self, items: Vec<TranscriptItem>) {
        self.active_assistant = None;
        self.active_thought = None;
        self.publisher.replace_all_items(items);

        self.rebuild_indices();
    }

    pub fn finish_streaming_blocks(&mut self) {
        if let Some(thought) = self.active_thought.take() {
            self.publisher
                .set_streaming(thought.index, &thought.item_id, false);
        }
        if let Some(assistant) = self.active_assistant.take() {
            self.publisher
                .set_streaming(assistant.index, &assistant.item_id, false);
        }
    }

    pub fn has_in_progress_tool_calls(&self) -> bool {
        self.tool_indices.values().any(|&index| {
            matches!(
                self.publisher.items().get(index),
                Some(TranscriptItem::ToolCall(tc))
                    if matches!(tc.status, ToolCallStatus::Pending | ToolCallStatus::InProgress)
            )
        })
    }

    /// Marks any still-running tool calls as `target_status` when a stream is interrupted or closed.
    pub fn settle_dangling_tools(&mut self, target_status: ToolCallStatus) -> bool {
        let mut changed = false;

        let pending: Vec<(usize, ToolCallItem)> = self
            .publisher
            .items()
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match item {
                TranscriptItem::ToolCall(tool)
                    if matches!(
                        tool.status,
                        ToolCallStatus::Pending | ToolCallStatus::InProgress
                    ) =>
                {
                    Some((index, tool.as_ref().clone()))
                }
                _ => None,
            })
            .collect();

        for (index, mut tool) in pending {
            tool.status = target_status;
            self.publisher
                .replace_item(index, TranscriptItem::ToolCall(Box::new(tool)));
            changed = true;
        }

        changed
    }

    /// Returns the most recent non-empty assistant message text in this transcript, if any.
    pub fn latest_assistant_text(&self) -> Option<String> {
        self.publisher.items().iter().rev().find_map(|item| {
            if let TranscriptItem::AssistantMessage(msg) = item {
                let trimmed = msg.text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            } else {
                None
            }
        })
    }

    pub fn truncate_from_turn(&mut self, target_turn: u32) -> usize {
        self.finish_streaming_blocks();

        let Some(first_index) = self
            .publisher
            .items()
            .iter()
            .position(|item| item.turn() >= target_turn)
        else {
            return 0;
        };

        let removed = self.publisher.truncate_from(first_index);
        self.rebuild_indices();

        removed
    }

    pub fn rebuild_indices(&mut self) {
        self.tool_indices.clear();
        self.subagent_indices.clear();
        self.turn_counter = 0;
        for index in 0..self.publisher.items().len() {
            self.index_item_at(index);
        }
    }

    fn index_item_at(&mut self, index: usize) {
        let Some(item) = self.publisher.items().get(index) else {
            return;
        };

        self.turn_counter = self.turn_counter.max(item.turn());

        match item {
            TranscriptItem::ToolCall(tool) => {
                self.tool_indices.insert(tool.tool_call_id.clone(), index);
            }
            TranscriptItem::Subagent(sub) => {
                self.subagent_indices
                    .insert(sub.summary.subagent_id.clone(), index);
            }
            _ => {}
        }
    }

    /// Inserts or updates a hosted subagent card inside this transcript.
    pub fn upsert_subagent_card(&mut self, summary: &SubagentSummary, now: u64) {
        let subagent_id = summary.subagent_id.clone();

        if let Some(&index) = self.subagent_indices.get(&subagent_id)
            && let Some(TranscriptItem::Subagent(existing)) = self.publisher.items().get(index)
        {
            let updated = SubagentItem {
                id: existing.id.clone(),
                summary: summary.clone(),
                created_at_ms: existing.created_at_ms,
            };
            self.publisher
                .replace_item(index, TranscriptItem::Subagent(Box::new(updated)));

            return;
        }

        let item = SubagentItem {
            id: TranscriptItemId::from(format!("subagent-{}", subagent_id.as_str())),
            summary: summary.clone(),
            created_at_ms: summary.started_at_ms.max(1).min(now.max(1)),
        };

        let index = self
            .publisher
            .push_item(TranscriptItem::Subagent(Box::new(item)));
        self.subagent_indices.insert(subagent_id, index);
    }

    /// Rebinds a provisional subagent card in place to its canonical `to` ID without duplicating it.
    pub fn rebind_subagent_card(
        &mut self,
        from: &SubagentId,
        to: &SubagentId,
        summary: &SubagentSummary,
        now: u64,
    ) {
        if from == to {
            self.upsert_subagent_card(summary, now);
            return;
        }

        if let Some(existing_target_idx) = self.subagent_indices.get(to).copied() {
            // Target card already exists; update it and drop the old index tracking.
            self.subagent_indices.remove(from);

            if let Some(TranscriptItem::Subagent(existing)) =
                self.publisher.items().get(existing_target_idx)
            {
                let updated = SubagentItem {
                    id: existing.id.clone(),
                    summary: summary.clone(),
                    created_at_ms: existing.created_at_ms,
                };

                self.publisher.replace_item(
                    existing_target_idx,
                    TranscriptItem::Subagent(Box::new(updated)),
                );
            }

            return;
        }

        if let Some(old_idx) = self.subagent_indices.remove(from)
            && let Some(TranscriptItem::Subagent(existing)) = self.publisher.items().get(old_idx)
        {
            let updated = SubagentItem {
                id: existing.id.clone(),
                summary: summary.clone(),
                created_at_ms: existing.created_at_ms,
            };
            self.publisher
                .replace_item(old_idx, TranscriptItem::Subagent(Box::new(updated)));
            self.subagent_indices.insert(to.clone(), old_idx);

            return;
        }

        self.upsert_subagent_card(summary, now);
    }

    /// Applies one normalized `TranscriptEvent` to this reducer and returns side-effect hints.
    pub fn apply_event(
        &mut self,
        event: TranscriptEvent,
        stored_images: Vec<BlobRef>,
        now: u64,
    ) -> ReducerOutcome {
        let mut outcome = ReducerOutcome::default();

        match event {
            TranscriptEvent::UserMessage {
                text,
                created_at_ms,
                ..
            } => {
                self.finish_streaming_blocks();
                let turn = self.next_turn();

                let item = UserMessageItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn,
                    text,
                    attachments: stored_images,
                    references: None,
                    created_at_ms: created_at_ms.unwrap_or(now),
                };
                self.publisher
                    .push_item(TranscriptItem::UserMessage(Box::new(item)));
                outcome.flush_immediately = true;
                outcome.checkpoint_needed = true;
            }
            TranscriptEvent::AssistantTextDelta(delta) => {
                if delta.is_empty() {
                    return outcome;
                }
                if let Some(thought) = self.active_thought.take() {
                    self.publisher
                        .set_streaming(thought.index, &thought.item_id, false);
                }

                if let Some(slot) = &self.active_assistant {
                    let index = slot.index;
                    let item_id = slot.item_id.clone();
                    self.publisher.append_text(index, &item_id, &delta);

                    if let Some(TranscriptItem::AssistantMessage(msg)) =
                        self.publisher.items().get(index)
                    {
                        outcome.latest_assistant_text = Some(msg.text.clone());
                    }
                } else {
                    let item_id = TranscriptItemId::from(Uuid::new_v4().to_string());

                    let item = AssistantMessageItem {
                        id: item_id.clone(),
                        turn: self.turn_counter.max(1),
                        text: delta.clone(),
                        images: None,
                        async_questions: None,
                        streaming: true,
                        created_at_ms: now,
                    };

                    let index = self
                        .publisher
                        .push_item(TranscriptItem::AssistantMessage(Box::new(item)));
                    self.active_assistant = Some(ActiveStreamSlot { index, item_id });
                    outcome.latest_assistant_text = Some(delta);
                }

                outcome.schedule_coalesced_flush = true;
            }
            TranscriptEvent::AssistantImage(_) => {
                let Some(blob) = stored_images.into_iter().next() else {
                    return outcome;
                };
                if let Some(thought) = self.active_thought.take() {
                    self.publisher
                        .set_streaming(thought.index, &thought.item_id, false);
                }

                if let Some(slot_index) = self.active_assistant.as_ref().map(|slot| slot.index)
                    && let Some(TranscriptItem::AssistantMessage(existing)) =
                        self.publisher.items().get(slot_index).cloned()
                {
                    let mut updated = existing;
                    append_unique_blob_refs(&mut updated.images, vec![blob]);
                    self.publisher
                        .replace_item(slot_index, TranscriptItem::AssistantMessage(updated));
                } else {
                    let item_id = TranscriptItemId::from(Uuid::new_v4().to_string());

                    let item = AssistantMessageItem {
                        id: item_id.clone(),
                        turn: self.turn_counter.max(1),
                        text: String::new(),
                        images: Some(vec![blob]),
                        async_questions: None,
                        streaming: true,
                        created_at_ms: now,
                    };

                    let index = self
                        .publisher
                        .push_item(TranscriptItem::AssistantMessage(Box::new(item)));
                    self.active_assistant = Some(ActiveStreamSlot { index, item_id });
                }

                outcome.flush_immediately = true;
                outcome.checkpoint_needed = true;
            }
            TranscriptEvent::ThoughtTextDelta(delta) => {
                if delta.is_empty() {
                    return outcome;
                }
                if let Some(assistant) = self.active_assistant.take() {
                    self.publisher
                        .set_streaming(assistant.index, &assistant.item_id, false);
                }

                if let Some(slot) = &self.active_thought {
                    let index = slot.index;
                    let item_id = slot.item_id.clone();
                    self.publisher.append_text(index, &item_id, &delta);
                } else {
                    let item_id = TranscriptItemId::from(Uuid::new_v4().to_string());

                    let item = ThoughtItem {
                        id: item_id.clone(),
                        turn: self.turn_counter.max(1),
                        text: delta,
                        streaming: true,
                        created_at_ms: now,
                    };

                    let index = self
                        .publisher
                        .push_item(TranscriptItem::Thought(Box::new(item)));
                    self.active_thought = Some(ActiveStreamSlot { index, item_id });
                }

                outcome.schedule_coalesced_flush = true;
            }
            TranscriptEvent::ToolCallStarted {
                tool_call_id,
                name,
                title,
                tool_kind,
                status,
                locations,
                input_text,
            } => {
                self.finish_streaming_blocks();

                let (resolved_name, resolved_title) = if let Some(&existing_index) =
                    self.tool_indices.get(&tool_call_id)
                    && let Some(TranscriptItem::ToolCall(existing)) =
                        self.publisher.items().get(existing_index).cloned()
                {
                    let mut updated = existing;

                    if !title.is_empty()
                        && !should_preserve_existing_tool_title(&updated.title, &title)
                    {
                        updated.title = title;
                    }

                    updated.status = status;

                    if !locations.is_empty() {
                        updated.locations = locations;
                    }

                    if let Some(input) = input_text
                        && !input.trim().is_empty()
                    {
                        updated.input_text = Some(input);
                    }

                    normalize_update_focus_tool(&mut updated);
                    let out_name = updated.name.clone();
                    let out_title = updated.title.clone();
                    self.publisher
                        .replace_item(existing_index, TranscriptItem::ToolCall(updated));

                    (out_name, out_title)
                } else {
                    let mut item = ToolCallItem {
                        id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                        turn: self.turn_counter.max(1),
                        tool_call_id: tool_call_id.clone(),
                        name,
                        title,
                        tool_type: tool_kind,
                        status,
                        locations,
                        diffs: None,
                        images: None,
                        html_render: None,
                        input_text: input_text.filter(|text| !text.trim().is_empty()),
                        output_text: None,
                        exit_code: None,
                        created_at_ms: now,
                    };
                    normalize_update_focus_tool(&mut item);

                    let out_name = item.name.clone();
                    let out_title = item.title.clone();
                    let index = self
                        .publisher
                        .push_item(TranscriptItem::ToolCall(Box::new(item)));
                    self.tool_indices.insert(tool_call_id, index);
                    outcome.tool_started = true;

                    (out_name, out_title)
                };

                let summary_hint = (!resolved_title.trim().is_empty()
                    && resolved_title != resolved_name)
                    .then(|| resolved_title.clone());

                let op_name = if !resolved_name.trim().is_empty() {
                    resolved_name
                } else {
                    resolved_title
                };

                if matches!(status, ToolCallStatus::Pending | ToolCallStatus::InProgress) {
                    outcome.current_operation = FieldPatch::Set(SubagentOperation {
                        tool_name: op_name,
                        summary: summary_hint,
                    });
                }

                outcome.schedule_coalesced_flush = true;
            }
            TranscriptEvent::ToolCallUpdated(update) => {
                let is_terminal = matches!(
                    update.status,
                    Some(
                        ToolCallStatus::Completed
                            | ToolCallStatus::Failed
                            | ToolCallStatus::Cancelled
                    )
                );

                let has_images = !stored_images.is_empty();
                let (tool_name, tool_title, is_new) =
                    self.apply_tool_call_update(update, stored_images, now);

                if is_new {
                    outcome.tool_started = true;
                }

                if is_terminal {
                    outcome.current_operation = FieldPatch::Clear;
                    outcome.flush_immediately = true;
                    outcome.checkpoint_needed = true;
                } else {
                    let summary_hint = (!tool_title.trim().is_empty() && tool_title != tool_name)
                        .then_some(tool_title);
                    outcome.current_operation = FieldPatch::Set(SubagentOperation {
                        tool_name,
                        summary: summary_hint,
                    });

                    if has_images {
                        outcome.flush_immediately = true;
                        outcome.checkpoint_needed = true;
                    } else {
                        outcome.schedule_coalesced_flush = true;
                    }
                }
            }
            TranscriptEvent::Notice { level, message } => {
                self.finish_streaming_blocks();

                let item = NoticeItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn: self.turn_counter.max(1),
                    level,
                    notice_type: NoticeType::General,
                    message,
                    created_at_ms: now,
                };
                self.publisher
                    .push_item(TranscriptItem::Notice(Box::new(item)));
                outcome.flush_immediately = true;
                outcome.checkpoint_needed = true;
            }
        }

        outcome
    }

    fn apply_tool_call_update(
        &mut self,
        update: ToolCallUpdateData,
        stored_images: Vec<BlobRef>,
        now: u64,
    ) -> (String, String, bool) {
        if let Some(&index) = self.tool_indices.get(&update.tool_call_id)
            && let Some(TranscriptItem::ToolCall(existing)) =
                self.publisher.items().get(index).cloned()
        {
            let mut updated = existing;

            if let Some(name) = update.name
                && !name.is_empty()
            {
                updated.name = name;
            }

            if let Some(title) = update.title
                && !title.is_empty()
                && !should_preserve_existing_tool_title(&updated.title, &title)
            {
                updated.title = title;
            }

            if let Some(ty) = update.tool_type {
                updated.tool_type = ty;
            }
            if let Some(status) = update.status {
                updated.status = status;
            }
            if !update.locations.is_empty() {
                updated.locations = update.locations;
            }
            if !update.diffs.is_empty() {
                updated.diffs = Some(update.diffs);
            }
            if !stored_images.is_empty() {
                append_unique_blob_refs(&mut updated.images, stored_images);
            }

            if let Some(input) = update.input_text
                && !input.trim().is_empty()
            {
                updated.input_text = Some(input);
            }

            if let Some(output) = update.output_text {
                if is_builtin_html_render_tool_name(&updated.name)
                    && let Some(html_ref) = extract_html_render_ref_from_tool_output(&output)
                {
                    updated.html_render = Some(html_ref);
                }

                updated.output_text = Some(output);
            }

            if let Some(code) = update.exit_code {
                updated.exit_code = Some(code);
            }

            normalize_update_focus_tool(&mut updated);
            let out_name = updated.name.clone();
            let out_title = updated.title.clone();
            self.publisher
                .replace_item(index, TranscriptItem::ToolCall(updated));

            return (out_name, out_title, false);
        }

        let html_render = update.name.as_deref().and_then(|name| {
            if is_builtin_html_render_tool_name(name) {
                update
                    .output_text
                    .as_deref()
                    .and_then(extract_html_render_ref_from_tool_output)
            } else {
                None
            }
        });

        let name = update.name.unwrap_or_else(|| "tool".to_string());
        let title = update.title.unwrap_or_else(|| "Tool call".to_string());

        let mut item = ToolCallItem {
            id: TranscriptItemId::from(Uuid::new_v4().to_string()),
            turn: self.turn_counter.max(1),
            tool_call_id: update.tool_call_id.clone(),
            name,
            title,
            tool_type: update.tool_type.unwrap_or(ToolCallType::Other),
            status: update.status.unwrap_or(ToolCallStatus::InProgress),
            locations: update.locations,
            diffs: (!update.diffs.is_empty()).then_some(update.diffs),
            images: (!stored_images.is_empty()).then_some(stored_images),
            html_render,
            input_text: update.input_text.filter(|text| !text.trim().is_empty()),
            output_text: update.output_text,
            exit_code: update.exit_code,
            created_at_ms: now,
        };
        normalize_update_focus_tool(&mut item);

        let out_name = item.name.clone();
        let out_title = item.title.clone();
        let index = self
            .publisher
            .push_item(TranscriptItem::ToolCall(Box::new(item)));
        self.tool_indices.insert(update.tool_call_id, index);

        (out_name, out_title, true)
    }
}

impl Deref for TranscriptReducer {
    type Target = ViewPublisher;

    fn deref(&self) -> &Self::Target {
        &self.publisher
    }
}

impl DerefMut for TranscriptReducer {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.publisher
    }
}

pub fn append_unique_blob_refs(target: &mut Option<Vec<BlobRef>>, incoming: Vec<BlobRef>) {
    if incoming.is_empty() {
        return;
    }

    let list = target.get_or_insert_with(Vec::new);

    for blob in incoming {
        if list.len() >= MAX_INLINE_IMAGES_PER_ITEM {
            break;
        }
        if !list.iter().any(|existing| existing.blob_id == blob.blob_id) {
            list.push(blob);
        }
    }
}

fn is_generic_tool_title(title: &str) -> bool {
    let trimmed = title.trim();

    if trimmed.is_empty() {
        return true;
    }

    let lower = trimmed.to_ascii_lowercase();

    lower == "tool call"
        || lower == "call_mcp_tool"
        || lower == "mcp_call"
        || lower == "run_command"
        || lower == "run command"
        || lower == "update_focus"
        || (lower.starts_with("mcp tool") && !trimmed.contains(": "))
}

fn should_preserve_existing_tool_title(existing: &str, incoming: &str) -> bool {
    !existing.trim().is_empty()
        && !is_generic_tool_title(existing)
        && is_generic_tool_title(incoming)
}

#[cfg(test)]
mod tests {
    use nmd_base::id::ChatId;

    use super::*;
    use crate::view_publisher::ViewPublisherConfig;

    #[test]
    fn generic_mcp_update_title_does_not_clobber_enriched_started_title_or_input() {
        let mut reducer = TranscriptReducer::new(
            ChatId::from("chat-mcp-title"),
            Vec::new(),
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );

        reducer.apply_event(
            TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from("tc-mcp-1"),
                name: "call_mcp_tool".to_string(),
                title: "fastsh/run: git status -s".to_string(),
                tool_kind: ToolCallType::Execute,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
                input_text: Some("git status -s".to_string()),
            },
            Vec::new(),
            100,
        );

        reducer.apply_event(
            TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from("tc-mcp-1"),
                name: Some("call_mcp_tool".to_string()),
                title: Some("MCP Tool run".to_string()),
                tool_type: Some(ToolCallType::Execute),
                status: Some(ToolCallStatus::Completed),
                locations: Vec::new(),
                diffs: Vec::new(),
                images: Vec::new(),
                input_text: None,
                output_text: Some("M foo.rs".to_string()),
                exit_code: Some(0),
            }),
            Vec::new(),
            200,
        );

        assert!(matches!(
            reducer.items().first(),
            Some(TranscriptItem::ToolCall(tool))
                if tool.title == "fastsh/run: git status -s"
                    && tool.input_text.as_deref() == Some("git status -s")
                    && tool.output_text.as_deref() == Some("M foo.rs")
        ));
    }

    #[test]
    fn update_focus_tool_normalizes_json_input_and_preserves_title_on_generic_update() {
        let mut reducer = TranscriptReducer::new(
            ChatId::from("chat-update-focus"),
            Vec::new(),
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );

        reducer.apply_event(
            TranscriptEvent::ToolCallStarted {
                tool_call_id: ToolCallId::from("tc-focus-1"),
                name: "update_focus".to_string(),
                title: "update_focus".to_string(),
                tool_kind: ToolCallType::Other,
                status: ToolCallStatus::InProgress,
                locations: Vec::new(),
                input_text: Some(r#"{"focus":"Running\n  unit tests"}"#.to_string()),
            },
            Vec::new(),
            100,
        );

        reducer.apply_event(
            TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: ToolCallId::from("tc-focus-1"),
                name: Some("update_focus".to_string()),
                title: Some("update_focus".to_string()),
                tool_type: Some(ToolCallType::Other),
                status: Some(ToolCallStatus::Completed),
                locations: Vec::new(),
                diffs: Vec::new(),
                images: Vec::new(),
                input_text: None,
                output_text: None,
                exit_code: None,
            }),
            Vec::new(),
            200,
        );

        assert!(matches!(
            reducer.items().first(),
            Some(TranscriptItem::ToolCall(tool))
                if tool.title == "Running unit tests" && tool.input_text.is_none()
        ));
    }
}
