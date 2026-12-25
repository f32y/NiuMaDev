use std::collections::{BTreeSet, VecDeque};
use std::mem;

use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_chat_core::{build_conversation_outline_entries, push_prompt_history_dedup};
use nmd_protocol::chat::{
    ChatPatch, ChatSnapshot, ConversationOutline, TranscriptItem, ViewCursor, ViewOp,
    ViewSlotPatch, ViewSlots,
};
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

/// Minimal SQLite persistence plan derived from dirty `ViewPublisher` mutations since the last
/// checkpoint.
#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptPersistencePlan {
    NoChange,
    FullReplace(Vec<TranscriptItem>),
    Incremental {
        truncate_from_seq: Option<usize>,
        upserts: Vec<(usize, TranscriptItem)>,
    },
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
    needs_full_replace: bool,
    dirty_truncate_from: Option<usize>,
    dirty_indices: BTreeSet<usize>,
}

impl ViewPublisher {
    pub fn new(
        chat_id: ChatId,
        initial_items: Vec<TranscriptItem>,
        initial_slots: ViewSlots,
        config: ViewPublisherConfig,
    ) -> Self {
        let (sender, _) = broadcast::channel(PATCH_BROADCAST_CAPACITY);
        let needs_full_replace = !initial_items.is_empty();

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
            needs_full_replace,
            dirty_truncate_from: None,
            dirty_indices: BTreeSet::new(),
        }
    }

    /// Marks the current `items` snapshot as already persisted in SQLite (`seq = 0..len`),
    /// enabling incremental delta checkpoints for subsequent mutations.
    pub fn mark_all_persisted(&mut self) {
        self.needs_full_replace = false;
        self.dirty_truncate_from = None;
        self.dirty_indices.clear();
    }

    /// Forces the next checkpoint to perform a full transcript rewrite (used after a failed delta).
    pub fn mark_full_replace_needed(&mut self) {
        self.needs_full_replace = true;
        self.dirty_truncate_from = None;
        self.dirty_indices.clear();
    }

    /// Extracts the minimal persistence plan for all mutations since the previous checkpoint and
    /// clears dirty tracking.
    pub fn take_persistence_plan(&mut self) -> TranscriptPersistencePlan {
        if self.needs_full_replace {
            self.needs_full_replace = false;
            self.dirty_truncate_from = None;
            self.dirty_indices.clear();
            return TranscriptPersistencePlan::FullReplace(self.items.clone());
        }

        let truncate_from_seq = self.dirty_truncate_from.take();
        let dirty_indices = mem::take(&mut self.dirty_indices);

        if truncate_from_seq.is_none() && dirty_indices.is_empty() {
            return TranscriptPersistencePlan::NoChange;
        }

        let mut upserts = Vec::with_capacity(dirty_indices.len());

        for index in dirty_indices {
            if let Some(item) = self.items.get(index) {
                upserts.push((index, item.clone()));
            }
        }

        if truncate_from_seq.is_none() && upserts.is_empty() {
            return TranscriptPersistencePlan::NoChange;
        }

        TranscriptPersistencePlan::Incremental {
            truncate_from_seq,
            upserts,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn chat_id(&self) -> &ChatId {
        &self.chat_id
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn items(&self) -> &[TranscriptItem] {
        &self.items
    }

    pub fn into_items(self) -> Vec<TranscriptItem> {
        self.items
    }

    pub fn slots(&self) -> &ViewSlots {
        &self.slots
    }

    #[cfg(any(test, feature = "test-support"))]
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
        self.needs_full_replace = true;
        self.dirty_truncate_from = None;
        self.dirty_indices.clear();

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

    /// Returns up to `limit` most recent non-empty user prompts in chronological order
    /// (oldest to newest), collapsing consecutive duplicates.
    pub fn recent_user_prompts(&self, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }

        let mut prompts = Vec::new();

        for item in self.items.iter().rev() {
            let TranscriptItem::UserMessage(msg) = item else {
                continue;
            };
            if push_prompt_history_dedup(&mut prompts, &msg.text) && prompts.len() >= limit {
                break;
            }
        }

        prompts.reverse();

        prompts
    }

    pub fn push_item(&mut self, item: TranscriptItem) -> usize {
        let index = self.items.len();
        self.items.push(item.clone());

        if !self.needs_full_replace {
            self.dirty_indices.insert(index);
        }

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

        if !self.needs_full_replace {
            self.dirty_indices.insert(index);
        }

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

        if !self.needs_full_replace {
            self.dirty_truncate_from = Some(
                self.dirty_truncate_from
                    .map_or(from_index, |prev| prev.min(from_index)),
            );
            self.dirty_indices.retain(|&idx| idx < from_index);
        }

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

        if !self.needs_full_replace {
            self.dirty_indices.insert(index);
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
        ViewSlotPatch::ContextComposition(value) => {
            update_field(&mut slots.context_composition, value.clone())
        }
        ViewSlotPatch::SessionStats(value) => update_field(&mut slots.session_stats, *value),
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
        ViewSlotPatch::ContextComposition(Some(composition)) => {
            64 + composition
                .segments
                .iter()
                .map(|seg| 32 + seg.label.len() + seg.color.as_deref().map_or(0, str::len))
                .sum::<usize>()
        }
        ViewSlotPatch::SessionStats(_) => 64,
        ViewSlotPatch::TurnMetrics(_) => 128,
        _ => 32,
    }
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{AssistantMessageItem, UserMessageItem};

    use super::*;

    fn user_item(id: &str, turn: u32, text: &str) -> TranscriptItem {
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            attachments: Vec::new(),
            references: None,
            created_at_ms: u64::from(turn) * 10,
        }))
    }

    fn assistant_item(id: &str, turn: u32, text: &str) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            images: None,
            async_questions: None,
            streaming: true,
            created_at_ms: u64::from(turn) * 10 + 1,
        }))
    }

    #[test]
    fn persistence_plan_tracks_incremental_mutations_truncates_and_full_replace() {
        let chat_id = ChatId::from("chat-vp");

        // Empty initial publisher starts clean.
        let mut empty_pub = ViewPublisher::new(
            chat_id.clone(),
            Vec::new(),
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );

        assert_eq!(
            empty_pub.take_persistence_plan(),
            TranscriptPersistencePlan::NoChange
        );

        // Non-empty initial publisher requires FullReplace until mark_all_persisted() is called.
        let mut hydrated = ViewPublisher::new(
            chat_id,
            vec![user_item("u1", 1, "one"), assistant_item("a1", 1, "hi")],
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );
        hydrated.mark_all_persisted();
        assert_eq!(
            hydrated.take_persistence_plan(),
            TranscriptPersistencePlan::NoChange
        );

        // set_streaming alone does not dirty persistence (SQLite stores without_streaming()).
        hydrated.set_streaming(1, &TranscriptItemId::from("a1"), false);
        assert_eq!(
            hydrated.take_persistence_plan(),
            TranscriptPersistencePlan::NoChange
        );

        // Push + append_text + replace_item produce sorted, deduplicated incremental upserts.
        let idx = hydrated.push_item(assistant_item("a2", 2, "hel"));
        hydrated.append_text(idx, &TranscriptItemId::from("a2"), "lo");
        hydrated.replace_item(0, user_item("u1", 1, "one-edited"));

        match hydrated.take_persistence_plan() {
            TranscriptPersistencePlan::Incremental {
                truncate_from_seq,
                upserts,
            } => {
                assert_eq!(truncate_from_seq, None);
                assert_eq!(upserts.len(), 2);
                assert_eq!(upserts[0].0, 0);
                assert_eq!(upserts[1].0, 2);

                match &upserts[1].1 {
                    TranscriptItem::AssistantMessage(msg) => assert_eq!(msg.text, "hello"),
                    other => panic!("expected assistant message, got {other:?}"),
                }
            }
            other => panic!("expected incremental plan, got {other:?}"),
        }

        // Subsequent take is clean.
        assert_eq!(
            hydrated.take_persistence_plan(),
            TranscriptPersistencePlan::NoChange
        );

        // Truncate + push before checkpoint emits both truncate_from_seq and new upserts.
        hydrated.truncate_from(1);
        hydrated.push_item(user_item("u2-new", 2, "rewound"));

        match hydrated.take_persistence_plan() {
            TranscriptPersistencePlan::Incremental {
                truncate_from_seq,
                upserts,
            } => {
                assert_eq!(truncate_from_seq, Some(1));
                assert_eq!(upserts.len(), 1);
                assert_eq!(upserts[0].0, 1);
                assert_eq!(upserts[0].1.id().as_str(), "u2-new");
            }
            other => panic!("expected truncate+upsert incremental plan, got {other:?}"),
        }

        // mark_full_replace_needed / replace_all_items forces FullReplace.
        hydrated.mark_full_replace_needed();
        assert!(matches!(
            hydrated.take_persistence_plan(),
            TranscriptPersistencePlan::FullReplace(items) if items.len() == 2
        ));
    }

    #[test]
    fn view_publisher_coalescing_and_byte_budget_bounds() {
        use nmd_protocol::chat::{AssistantMessageItem, ViewOp, ViewSlotPatch};

        let mut publisher = ViewPublisher::new(
            ChatId::from("chat-vp"),
            Vec::new(),
            ViewSlots::default(),
            ViewPublisherConfig {
                coalesce_ms: 16,
                max_patch_log: 50,
                max_patch_log_bytes: 256,
                default_page_size: 40,
            },
        );

        let item_id = TranscriptItemId::from("msg-1");

        publisher.push_item(TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: item_id.clone(),
                turn: 1,
                text: "a".to_string(),
                images: None,
                async_questions: None,
                streaming: true,
                created_at_ms: 1,
            },
        )));

        publisher.append_text(0, &item_id, "b");
        publisher.append_text(0, &item_id, "c");
        publisher.replace_slot(ViewSlotPatch::Title("Draft 1".to_string()));
        publisher.replace_slot(ViewSlotPatch::Title("Draft 2".to_string()));
        let patch1 = publisher.flush().expect("first coalesced patch");

        // Two AppendText deltas must coalesce into one "bc", and two Title slots into "Draft 2".
        let append_deltas: Vec<&str> = patch1
            .ops
            .iter()
            .filter_map(|op| match op {
                ViewOp::AppendText { delta, .. } => Some(delta.as_str()),
                _ => None,
            })
            .collect();

        let titles: Vec<&str> = patch1
            .ops
            .iter()
            .filter_map(|op| match op {
                ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Title(title),
                } => Some(title.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(append_deltas, vec!["bc"]);
        assert_eq!(titles, vec!["Draft 2"]);

        publisher.set_streaming(0, &item_id, false);
        let patch2 = publisher.flush().expect("set_streaming patch");

        assert!(matches!(
            patch2.ops.as_slice(),
            [ViewOp::SetStreaming {
                streaming: false,
                ..
            }]
        ));

        for i in 0..8 {
            publisher.append_text(0, &item_id, &format!("payload-{i}-{}", "x".repeat(60)));
            publisher.flush();
        }

        assert!(
            publisher.patch_log_bytes() <= 256,
            "patch log bytes must stay within budget"
        );
        assert!(
            publisher.patches_since(1).is_none(),
            "evicted revision must return None to trigger snapshot resync"
        );
    }
}
