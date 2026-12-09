use std::collections::VecDeque;
use std::mem;

use nmd_protocol::chat::{
    ChatPatch, ChatSnapshot, ConversationOutline, TranscriptItem, ViewCursor, ViewOp,
    ViewSlotPatch, ViewSlots, build_conversation_outline_entries,
};
use nmd_protocol::id::{ChatId, TranscriptItemId};
use tokio::sync::broadcast;

pub const DEFAULT_COALESCE_MS: u64 = 16;
pub const DEFAULT_MAX_PATCH_LOG: usize = 200;
pub const DEFAULT_MAX_PATCH_LOG_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_PAGE_SIZE: usize = 80;
pub const PATCH_BROADCAST_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewPublisherConfig {
    pub coalesce_ms: u64,
    pub max_patch_log: usize,
    pub max_patch_log_bytes: usize,
    pub default_page_size: usize,
}

impl Default for ViewPublisherConfig {
    fn default() -> Self {
        Self {
            coalesce_ms: DEFAULT_COALESCE_MS,
            max_patch_log: DEFAULT_MAX_PATCH_LOG,
            max_patch_log_bytes: DEFAULT_MAX_PATCH_LOG_BYTES,
            default_page_size: DEFAULT_PAGE_SIZE,
        }
    }
}

struct LoggedPatch {
    patch: ChatPatch,
    estimated_bytes: usize,
}

/// Coalesces high-frequency transcript mutations and slot transitions into bounded `ChatPatch`es.
pub struct ViewPublisher {
    chat_id: ChatId,
    config: ViewPublisherConfig,
    items: Vec<TranscriptItem>,
    slots: ViewSlots,
    revision: u64,
    pending_ops: Vec<ViewOp>,
    patch_log: VecDeque<LoggedPatch>,
    patch_log_bytes: usize,
    sender: broadcast::Sender<ChatPatch>,
}

impl ViewPublisher {
    pub fn new(
        chat_id: ChatId,
        initial_items: Vec<TranscriptItem>,
        initial_slots: ViewSlots,
        config: ViewPublisherConfig,
    ) -> Self {
        let (sender, _) = broadcast::channel(PATCH_BROADCAST_CAPACITY);

        Self {
            chat_id,
            config,
            items: initial_items,
            slots: initial_slots,
            revision: 0,
            pending_ops: Vec::new(),
            patch_log: VecDeque::new(),
            patch_log_bytes: 0,
            sender,
        }
    }

    pub fn chat_id(&self) -> &ChatId {
        &self.chat_id
    }

    pub fn config(&self) -> ViewPublisherConfig {
        self.config
    }

    pub fn set_coalesce_ms(&mut self, coalesce_ms: u64) {
        self.config.coalesce_ms = coalesce_ms;
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn items(&self) -> &[TranscriptItem] {
        &self.items
    }

    pub fn slots(&self) -> &ViewSlots {
        &self.slots
    }

    pub fn has_pending(&self) -> bool {
        !self.pending_ops.is_empty()
    }

    pub fn patch_log_len(&self) -> usize {
        self.patch_log.len()
    }

    pub fn patch_log_bytes(&self) -> usize {
        self.patch_log_bytes
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ChatPatch> {
        self.sender.subscribe()
    }

    pub fn snapshot(&self, page_size: Option<usize>) -> ChatSnapshot {
        let limit = page_size.unwrap_or(self.config.default_page_size).max(1);
        let total = self.items.len();
        let start = total.saturating_sub(limit);

        ChatSnapshot {
            chat_id: self.chat_id.clone(),
            cursor: ViewCursor {
                revision: self.revision,
                start_index: start,
                end_index: total,
                total_items: total,
            },
            items: self.items[start..total].to_vec(),
            slots: self.slots.clone(),
        }
    }

    pub fn page_before(&self, before_index: usize, page_size: Option<usize>) -> ChatSnapshot {
        let limit = page_size.unwrap_or(self.config.default_page_size).max(1);
        let total = self.items.len();
        let end = before_index.min(total);
        let start = end.saturating_sub(limit);

        ChatSnapshot {
            chat_id: self.chat_id.clone(),
            cursor: ViewCursor {
                revision: self.revision,
                start_index: start,
                end_index: end,
                total_items: total,
            },
            items: self.items[start..end].to_vec(),
            slots: self.slots.clone(),
        }
    }

    pub fn replace_all_items(&mut self, items: Vec<TranscriptItem>) {
        let old_len = self.items.len();

        self.items = items.clone();

        self.enqueue_op(ViewOp::SpliceItems {
            from_index: 0,
            delete_count: old_len,
            items,
        });
    }

    pub fn patches_since(&self, from_revision: u64) -> Option<Vec<ChatPatch>> {
        if from_revision == self.revision {
            return Some(Vec::new());
        }

        if from_revision > self.revision {
            return None;
        }

        let earliest = self.patch_log.front()?.patch.from_revision;

        if from_revision < earliest {
            return None;
        }

        let patches = self
            .patch_log
            .iter()
            .filter(|entry| entry.patch.to_revision > from_revision)
            .map(|entry| entry.patch.clone())
            .collect();

        Some(patches)
    }

    pub fn outline(&self) -> ConversationOutline {
        let pairs: Vec<(usize, &TranscriptItem)> = self.items.iter().enumerate().collect();

        ConversationOutline {
            chat_id: self.chat_id.clone(),
            total_items: self.items.len(),
            entries: build_conversation_outline_entries(&pairs),
        }
    }

    pub fn push_item(&mut self, item: TranscriptItem) -> usize {
        let index = self.items.len();

        self.items.push(item.clone());

        self.enqueue_op(ViewOp::SpliceItems {
            from_index: index,
            delete_count: 0,
            items: vec![item],
        });

        index
    }

    pub fn replace_item(&mut self, index: usize, item: TranscriptItem) {
        if index >= self.items.len() {
            return;
        }

        self.items[index] = item.clone();

        self.enqueue_op(ViewOp::SpliceItems {
            from_index: index,
            delete_count: 1,
            items: vec![item],
        });
    }

    pub fn truncate_from(&mut self, from_index: usize) -> usize {
        if from_index >= self.items.len() {
            return 0;
        }

        let delete_count = self.items.len() - from_index;

        self.items.truncate(from_index);

        self.enqueue_op(ViewOp::SpliceItems {
            from_index,
            delete_count,
            items: Vec::new(),
        });

        delete_count
    }

    pub fn append_text(&mut self, index: usize, item_id: &TranscriptItemId, delta: &str) {
        if delta.is_empty() || index >= self.items.len() {
            return;
        }

        match &mut self.items[index] {
            TranscriptItem::AssistantMessage(message) if &message.id == item_id => {
                message.text.push_str(delta);
            }
            TranscriptItem::Thought(thought) if &thought.id == item_id => {
                thought.text.push_str(delta);
            }
            _ => return,
        }

        self.enqueue_op(ViewOp::AppendText {
            item_id: item_id.clone(),
            delta: delta.to_string(),
        });
    }

    pub fn set_streaming(&mut self, index: usize, item_id: &TranscriptItemId, streaming: bool) {
        if index >= self.items.len() {
            return;
        }

        let changed = match &mut self.items[index] {
            TranscriptItem::AssistantMessage(message) if &message.id == item_id => {
                let prev = message.streaming;

                message.streaming = streaming;

                prev != streaming
            }
            TranscriptItem::Thought(thought) if &thought.id == item_id => {
                let prev = thought.streaming;

                thought.streaming = streaming;

                prev != streaming
            }
            _ => false,
        };

        if changed {
            self.enqueue_op(ViewOp::SetStreaming {
                item_id: item_id.clone(),
                streaming,
            });
        }
    }

    pub fn replace_slot(&mut self, slot: ViewSlotPatch) {
        if !apply_slot_patch(&mut self.slots, &slot) {
            return;
        }

        self.enqueue_op(ViewOp::ReplaceSlot { slot });
    }

    pub fn flush(&mut self) -> Option<ChatPatch> {
        if self.pending_ops.is_empty() {
            return None;
        }

        let ops = mem::take(&mut self.pending_ops);
        let from_revision = self.revision;
        let to_revision = from_revision + 1;

        self.revision = to_revision;

        let patch = ChatPatch {
            chat_id: self.chat_id.clone(),
            from_revision,
            to_revision,
            ops,
        };

        let estimated_bytes = estimate_patch_bytes(&patch);

        self.record_patch(patch.clone(), estimated_bytes);

        let _ = self.sender.send(patch.clone());

        Some(patch)
    }

    fn enqueue_op(&mut self, op: ViewOp) {
        match op {
            ViewOp::AppendText { item_id, delta } => {
                if let Some(ViewOp::AppendText {
                    item_id: last_id,
                    delta: last_delta,
                }) = self.pending_ops.last_mut()
                    && *last_id == item_id
                {
                    last_delta.push_str(&delta);

                    return;
                }

                self.pending_ops.push(ViewOp::AppendText { item_id, delta });
            }
            ViewOp::SpliceItems {
                from_index,
                delete_count,
                items,
            } => {
                if delete_count == 1
                    && items.len() == 1
                    && let Some(ViewOp::SpliceItems {
                        from_index: prev_idx,
                        delete_count: prev_del,
                        items: prev_items,
                    }) = self.pending_ops.last_mut()
                    && *prev_idx == from_index
                    && *prev_del == 1
                    && prev_items.len() == 1
                {
                    *prev_items = items;

                    return;
                }

                self.pending_ops.push(ViewOp::SpliceItems {
                    from_index,
                    delete_count,
                    items,
                });
            }
            ViewOp::ReplaceSlot { slot } => {
                let target_tag = mem::discriminant(&slot);

                for existing in &mut self.pending_ops {
                    if let ViewOp::ReplaceSlot {
                        slot: existing_slot,
                    } = existing
                        && mem::discriminant(existing_slot) == target_tag
                    {
                        *existing_slot = slot;

                        return;
                    }
                }

                self.pending_ops.push(ViewOp::ReplaceSlot { slot });
            }
            ViewOp::SetStreaming { item_id, streaming } => {
                self.pending_ops
                    .push(ViewOp::SetStreaming { item_id, streaming });
            }
        }
    }

    fn record_patch(&mut self, patch: ChatPatch, estimated_bytes: usize) {
        self.patch_log_bytes = self.patch_log_bytes.saturating_add(estimated_bytes);

        self.patch_log.push_back(LoggedPatch {
            patch,
            estimated_bytes,
        });

        while self.patch_log.len() > self.config.max_patch_log
            || (self.patch_log_bytes > self.config.max_patch_log_bytes && self.patch_log.len() > 1)
        {
            let Some(evicted) = self.patch_log.pop_front() else {
                break;
            };

            self.patch_log_bytes = self.patch_log_bytes.saturating_sub(evicted.estimated_bytes);
        }
    }
}

fn apply_slot_patch(slots: &mut ViewSlots, patch: &ViewSlotPatch) -> bool {
    match patch {
        ViewSlotPatch::Phase(value) => update_field(&mut slots.phase, *value),
        ViewSlotPatch::Title(value) => update_field(&mut slots.title, value.clone()),
        ViewSlotPatch::ConfigOptions(value) => {
            update_field(&mut slots.config_options, value.clone())
        }
        ViewSlotPatch::Commands(value) => update_field(&mut slots.commands, value.clone()),
        ViewSlotPatch::Plan(value) => update_field(&mut slots.plan, value.clone()),
        ViewSlotPatch::PendingPermissions(value) => {
            update_field(&mut slots.pending_permissions, value.clone())
        }
        ViewSlotPatch::PendingQuestions(value) => {
            update_field(&mut slots.pending_questions, Some(value.clone()))
        }
        ViewSlotPatch::PendingUrlElicitations(value) => {
            update_field(&mut slots.pending_url_elicitations, Some(value.clone()))
        }
        ViewSlotPatch::Usage(value) => update_field(&mut slots.usage, *value),
        ViewSlotPatch::TurnMetrics(value) => update_field(&mut slots.turn_metrics, value.clone()),
        ViewSlotPatch::LastError(value) => update_field(&mut slots.last_error, value.clone()),
        ViewSlotPatch::SupportsImages(value) => {
            update_field(&mut slots.supports_images, Some(*value))
        }
        ViewSlotPatch::QueuedPrompts(value) => {
            update_field(&mut slots.queued_prompts, Some(value.clone()))
        }
        ViewSlotPatch::QueuePausedReason(value) => {
            update_field(&mut slots.queue_paused_reason, *value)
        }
        ViewSlotPatch::SteeringMode(value) => update_field(&mut slots.steering_mode, Some(*value)),
        ViewSlotPatch::ActiveTurnStartedAtMs(value) => {
            update_field(&mut slots.active_turn_started_at_ms, *value)
        }
        ViewSlotPatch::LastModelActivityAtMs(value) => {
            update_field(&mut slots.last_model_activity_at_ms, *value)
        }
        ViewSlotPatch::Subagents(value) => update_field(&mut slots.subagents, Some(value.clone())),
        ViewSlotPatch::BackgroundTasks(value) => {
            update_field(&mut slots.background_tasks, Some(value.clone()))
        }
        ViewSlotPatch::LatestPlanArtifact(value) => {
            update_field(&mut slots.latest_plan_artifact, value.clone())
        }
        ViewSlotPatch::CanBackgroundTools(value) => {
            update_field(&mut slots.can_background_tools, Some(*value))
        }
        ViewSlotPatch::RewindCapabilities(value) => {
            update_field(&mut slots.rewind_capabilities, Some(*value))
        }
    }
}

fn update_field<T: PartialEq>(target: &mut T, next: T) -> bool {
    if *target == next {
        return false;
    }

    *target = next;

    true
}

fn estimate_patch_bytes(patch: &ChatPatch) -> usize {
    let mut total = 96;

    for op in &patch.ops {
        total += match op {
            ViewOp::AppendText { item_id, delta } => 64 + item_id.len() + delta.len(),
            ViewOp::SetStreaming { item_id, .. } => 48 + item_id.len(),
            ViewOp::SpliceItems { items, .. } => {
                64 + items.iter().map(estimate_item_bytes).sum::<usize>()
            }
            ViewOp::ReplaceSlot { slot } => 64 + estimate_slot_bytes(slot),
        };
    }

    total
}

fn estimate_item_bytes(item: &TranscriptItem) -> usize {
    match item {
        TranscriptItem::UserMessage(msg) => 128 + msg.text.len() + msg.attachments.len() * 96,
        TranscriptItem::AssistantMessage(msg) => 96 + msg.text.len(),
        TranscriptItem::Thought(thought) => 96 + thought.text.len(),
        TranscriptItem::ToolCall(tool) => {
            let diff_bytes: usize = tool
                .diffs
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|d| {
                    64 + d.path.len()
                        + d.old_text.as_deref().map_or(0, str::len)
                        + d.new_text.len()
                        + d.precomputed.as_ref().map_or(0, |p| p.estimated_bytes())
                })
                .sum();

            192 + tool.name.len()
                + tool.title.len()
                + tool.output_text.as_deref().map_or(0, str::len)
                + diff_bytes
        }
        TranscriptItem::QuestionAnswer(qa) => 192 + qa.entries.len() * 128,
        TranscriptItem::Notice(notice) => 96 + notice.message.len(),
        TranscriptItem::TurnStatus(_) => 96,
        TranscriptItem::Subagent(sub) => {
            192 + sub.summary.label.len()
                + sub.summary.last_message.as_deref().map_or(0, str::len)
                + sub.summary.error.as_deref().map_or(0, str::len)
        }
        TranscriptItem::BackgroundTask(task) => {
            192 + task.label.len() + task.output_preview.as_deref().map_or(0, str::len)
        }
        TranscriptItem::Artifact(artifact) => {
            192 + artifact.title.len()
                + artifact.summary.as_deref().map_or(0, str::len)
                + artifact.path.as_deref().map_or(0, str::len)
        }
    }
}

fn estimate_slot_bytes(slot: &ViewSlotPatch) -> usize {
    match slot {
        ViewSlotPatch::Title(value) => value.len(),
        ViewSlotPatch::LastError(value) => value.as_deref().map_or(0, str::len),
        ViewSlotPatch::Plan(steps) => steps.iter().map(|s| 48 + s.content.len()).sum(),
        ViewSlotPatch::Commands(cmds) => cmds
            .iter()
            .map(|c| 48 + c.name.len() + c.description.len())
            .sum(),
        ViewSlotPatch::ConfigOptions(opts) => opts.len() * 192,
        ViewSlotPatch::PendingPermissions(reqs) => reqs.len() * 256,
        ViewSlotPatch::PendingQuestions(reqs) => reqs.len() * 320,
        ViewSlotPatch::PendingUrlElicitations(reqs) => reqs.len() * 256,
        ViewSlotPatch::QueuedPrompts(items) => items.iter().map(|q| 96 + q.text.len()).sum(),
        ViewSlotPatch::Subagents(items) => items.len() * 192,
        ViewSlotPatch::BackgroundTasks(items) => items.len() * 192,
        ViewSlotPatch::LatestPlanArtifact(Some(item)) => {
            192 + item.title.len() + item.summary.as_deref().map_or(0, str::len)
        }
        ViewSlotPatch::TurnMetrics(_) => 128,
        _ => 32,
    }
}
