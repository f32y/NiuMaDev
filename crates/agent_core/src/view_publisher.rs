use std::collections::VecDeque;
use std::mem;

use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
use nmd_chat_core::{
    InitialTranscriptWindow, PagePrependRequest, PersistencePlan, PersistenceTracker,
    PrependOutcome, TranscriptStreamKey, TranscriptWindow, TruncateResult,
    build_conversation_outline_entries, push_prompt_history_dedup_with_replies,
};
use nmd_protocol::chat::{
    ChatDelta, ChatSnapshot, ConversationOutline, TranscriptItem, ViewOp, ViewSlotDelta, ViewSlots,
};
use tokio::sync::broadcast;

pub const DEFAULT_COALESCE_MS: u64 = 16;
pub const DEFAULT_MAX_PATCH_LOG: usize = 64;
pub const DEFAULT_MAX_PATCH_LOG_BYTES: usize = 256 * 1024;
pub const DEFAULT_PAGE_SIZE: usize = 80;
pub const PATCH_BROADCAST_CAPACITY: usize = 64;

pub type TranscriptPersistencePlan = PersistencePlan;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewPublisherConfig {
    pub coalesce_ms: u64,
    pub max_patch_log: usize,
    pub max_patch_log_bytes: usize,
    pub default_page_size: usize,
    pub broadcast_capacity: usize,
}

impl ViewPublisherConfig {
    /// Configuration for streams that never serve `deltas_since` replay or direct broadcast
    /// subscribers (such as subagent hot streams and archive replay reducers).
    pub const fn unbuffered() -> Self {
        Self {
            coalesce_ms: DEFAULT_COALESCE_MS,
            max_patch_log: 0,
            max_patch_log_bytes: 0,
            default_page_size: DEFAULT_PAGE_SIZE,
            broadcast_capacity: 0,
        }
    }
}

impl Default for ViewPublisherConfig {
    fn default() -> Self {
        Self {
            coalesce_ms: DEFAULT_COALESCE_MS,
            max_patch_log: DEFAULT_MAX_PATCH_LOG,
            max_patch_log_bytes: DEFAULT_MAX_PATCH_LOG_BYTES,
            default_page_size: DEFAULT_PAGE_SIZE,
            broadcast_capacity: PATCH_BROADCAST_CAPACITY,
        }
    }
}

struct LoggedDelta {
    patch: ChatDelta,
    estimated_bytes: usize,
}

/// Coalesces high-frequency transcript mutations and slot transitions into bounded `ChatDelta`es.
pub struct ViewPublisher {
    config: ViewPublisherConfig,
    window: TranscriptWindow,
    persistence: PersistenceTracker,
    pending_ops: Vec<ViewOp>,
    patch_log: VecDeque<LoggedDelta>,
    delta_log_bytes: usize,
    sender: Option<broadcast::Sender<ChatDelta>>,
}

impl ViewPublisher {
    pub fn new(
        stream: TranscriptStreamKey,
        initial_slots: ViewSlots,
        config: ViewPublisherConfig,
    ) -> Self {
        Self::from_initial(
            stream,
            initial_slots,
            InitialTranscriptWindow::Empty,
            config,
        )
    }

    pub fn from_initial(
        stream: TranscriptStreamKey,
        initial_slots: ViewSlots,
        initial: InitialTranscriptWindow,
        config: ViewPublisherConfig,
    ) -> Self {
        let persistence = PersistenceTracker::from_initial(&initial);
        let window = TranscriptWindow::from_initial(stream, initial_slots, initial, false);

        Self {
            config,
            window,
            persistence,
            pending_ops: Vec::new(),
            patch_log: VecDeque::new(),
            delta_log_bytes: 0,
            sender: None,
        }
    }

    pub fn new_for_chat(
        chat_id: ChatId,
        initial_slots: ViewSlots,
        config: ViewPublisherConfig,
    ) -> Self {
        Self::new(TranscriptStreamKey::Main(chat_id), initial_slots, config)
    }

    pub fn with_items(
        chat_id: ChatId,
        initial_items: Vec<TranscriptItem>,
        initial_slots: ViewSlots,
        config: ViewPublisherConfig,
    ) -> Self {
        Self::from_initial(
            TranscriptStreamKey::Main(chat_id),
            initial_slots,
            InitialTranscriptWindow::CompleteUnpersisted(initial_items),
            config,
        )
    }

    /// Marks the current loaded window as persisted in SQLite so subsequent mutations produce
    /// incremental plans.
    pub fn mark_all_persisted(&mut self) {
        self.persistence.mark_clean();
    }

    /// Requests a rewrite of the currently loaded window on the next checkpoint.
    ///
    /// On a partial window (`first_seq > 0`), the resulting plan stays incremental from
    /// `first_seq` so persisted history prior to `first_seq` is preserved.
    pub fn mark_rewrite_loaded_window(&mut self) {
        self.persistence.mark_rewrite_loaded_window();
    }

    /// Merges a failed [`PersistencePlan`] back into dirty tracking without escalating a partial
    /// window into a full replacement.
    pub fn restore_failed_persistence_plan(&mut self, plan: PersistencePlan) {
        self.persistence.restore_failed_plan(plan, &self.window);
    }

    pub fn has_pending_persistence(&self) -> bool {
        self.persistence.has_pending_changes()
    }

    /// Extracts the minimal persistence plan for all mutations since the previous checkpoint and
    /// clears dirty tracking.
    pub fn take_persistence_plan(&mut self) -> PersistencePlan {
        self.persistence.take_plan(&self.window)
    }

    pub fn window(&self) -> &TranscriptWindow {
        &self.window
    }

    pub fn stream(&self) -> &TranscriptStreamKey {
        self.window.stream()
    }

    pub fn chat_id(&self) -> &ChatId {
        self.window.chat_id()
    }

    pub fn revision(&self) -> u64 {
        self.window.revision()
    }

    pub fn epoch(&self) -> u64 {
        self.window.epoch()
    }

    pub fn first_seq(&self) -> usize {
        self.window.first_seq()
    }

    pub fn end_seq(&self) -> usize {
        self.window.end_seq()
    }

    pub fn total_items(&self) -> usize {
        self.window.total_items()
    }

    pub fn is_complete_prefix(&self) -> bool {
        self.window.is_complete_prefix()
    }

    pub fn has_older_items(&self) -> bool {
        self.window.has_older_items()
    }

    pub fn items(&self) -> &[TranscriptItem] {
        self.window.items()
    }

    pub fn into_items(self) -> Vec<TranscriptItem> {
        self.window.into_items()
    }

    pub fn slots(&self) -> &ViewSlots {
        self.window.slots()
    }

    pub fn abs_seq_to_local(&self, abs_seq: usize) -> Option<usize> {
        self.window.abs_seq_to_local(abs_seq)
    }

    pub fn local_to_abs_seq(&self, local: usize) -> usize {
        self.window.local_to_abs_seq(local)
    }

    pub fn get_abs(&self, abs_seq: usize) -> Option<&TranscriptItem> {
        self.window.get_abs(abs_seq)
    }

    pub fn rebind_subagent_stream(&mut self, from: &SubagentId, to: SubagentId) -> bool {
        self.window.rebind_subagent(from, to)
    }

    /// Prepends an already-persisted older page into the loaded window without dirtying
    /// persistence tracking.
    pub fn prepend_persisted_page(&mut self, req: PagePrependRequest) -> PrependOutcome {
        self.window.prepend_page(req)
    }

    pub fn delta_log_bytes(&self) -> usize {
        self.delta_log_bytes
    }

    pub fn receiver_count(&self) -> usize {
        self.sender
            .as_ref()
            .map_or(0, broadcast::Sender::receiver_count)
    }

    pub fn subscribe(&mut self) -> broadcast::Receiver<ChatDelta> {
        if self.config.broadcast_capacity == 0 {
            return broadcast::channel(1).1;
        }

        self.sender
            .get_or_insert_with(|| broadcast::channel(self.config.broadcast_capacity).0)
            .subscribe()
    }

    /// Drops the broadcast ring buffer once all subscribers have disconnected so historical
    /// patches do not remain retained inside idle slots.
    pub fn release_idle_broadcast(&mut self) -> bool {
        if self
            .sender
            .as_ref()
            .is_some_and(|sender| sender.receiver_count() == 0)
        {
            self.sender = None;
            return true;
        }

        false
    }

    pub fn snapshot(&self, page_size: Option<usize>) -> ChatSnapshot {
        let limit = page_size.unwrap_or(self.config.default_page_size).max(1);
        self.window.snapshot_page(Some(limit))
    }

    /// Serves an older page strictly from memory when available.
    ///
    /// Returns `None` when `before_seq <= first_seq && first_seq > 0` so callers fall back to
    /// SQLite.
    pub fn page_before(&self, before_seq: usize, page_size: usize) -> Option<ChatSnapshot> {
        self.window.page_before(before_seq, page_size)
    }

    /// Replaces the entire stream with a complete prefix (`first_seq = 0`) and bumps `epoch`.
    pub fn replace_complete_items(&mut self, items: Vec<TranscriptItem>) {
        let old_total = self.window.total_items();
        self.window.replace_complete_items(items.clone());
        self.persistence.mark_rewrite_loaded_window();

        if old_total > 0 || !items.is_empty() {
            self.enqueue_op(ViewOp::SpliceItems {
                from_index: 0,
                delete_count: old_total,
                items,
            });
        }
    }

    pub fn deltas_since(&self, from_revision: u64) -> Option<Vec<ChatDelta>> {
        let current_revision = self.window.revision();

        if from_revision == current_revision {
            return Some(Vec::new());
        }
        if from_revision > current_revision {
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
        let pairs: Vec<(usize, &TranscriptItem)> = self
            .window
            .items()
            .iter()
            .enumerate()
            .map(|(local_idx, item)| (self.window.local_to_abs_seq(local_idx), item))
            .collect();

        ConversationOutline {
            chat_id: self.window.chat_id().clone(),
            total_items: self.window.total_items(),
            entries: build_conversation_outline_entries(&pairs),
            has_more: false,
        }
    }

    /// Returns up to `limit` most recent non-empty user prompts in chronological order
    /// (oldest to newest), collapsing consecutive duplicates.
    pub fn recent_user_prompts(&self, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }

        let mut prompts = Vec::new();

        for item in self.window.items().iter().rev() {
            let TranscriptItem::UserMessage(msg) = item else {
                continue;
            };
            if push_prompt_history_dedup_with_replies(
                &mut prompts,
                &msg.text,
                msg.async_question_replies.as_deref(),
            ) && prompts.len() >= limit
            {
                break;
            }
        }

        prompts.reverse();

        prompts
    }

    pub fn push_item(&mut self, item: TranscriptItem) -> usize {
        let abs_seq = self.window.push_item(item.clone());
        self.persistence.mark_upsert(abs_seq);

        self.enqueue_op(ViewOp::SpliceItems {
            from_index: abs_seq,
            delete_count: 0,
            items: vec![item],
        });

        abs_seq
    }

    pub fn replace_item(&mut self, abs_seq: usize, item: TranscriptItem) {
        if self
            .window
            .replace_item_at_abs(abs_seq, item.clone())
            .is_none()
        {
            return;
        }

        self.persistence.mark_upsert(abs_seq);

        self.enqueue_op(ViewOp::SpliceItems {
            from_index: abs_seq,
            delete_count: 1,
            items: vec![item],
        });
    }

    pub fn truncate_from(&mut self, from_abs_seq: usize) -> TruncateResult {
        let old_total = self.window.total_items();
        let result = self.window.truncate_from_abs(from_abs_seq);

        if result == TruncateResult::NoChange {
            return result;
        }

        let delete_count = old_total.saturating_sub(from_abs_seq);
        self.persistence.mark_truncate(from_abs_seq);

        self.enqueue_op(ViewOp::SpliceItems {
            from_index: from_abs_seq,
            delete_count,
            items: Vec::new(),
        });

        result
    }

    pub fn append_text(&mut self, abs_seq: usize, item_id: &TranscriptItemId, delta: &str) {
        if !self.window.append_text_at_abs(abs_seq, item_id, delta) {
            return;
        }

        self.persistence.mark_upsert(abs_seq);

        self.enqueue_op(ViewOp::AppendText {
            item_id: item_id.clone(),
            delta: delta.to_string(),
        });
    }

    pub fn set_streaming(&mut self, abs_seq: usize, item_id: &TranscriptItemId, streaming: bool) {
        if self
            .window
            .set_streaming_at_abs(abs_seq, item_id, streaming)
        {
            self.enqueue_op(ViewOp::SetStreaming {
                item_id: item_id.clone(),
                streaming,
            });
        }
    }

    pub fn replace_slot(&mut self, slot: ViewSlotDelta) {
        if !self.window.apply_slot_delta(&slot) {
            return;
        }
        self.enqueue_op(ViewOp::ReplaceSlot { slot });
    }

    pub fn flush(&mut self) -> Option<ChatDelta> {
        if self.pending_ops.is_empty() {
            return None;
        }

        let ops = mem::take(&mut self.pending_ops);
        let from_revision = self.window.revision();
        let to_revision = self.window.bump_revision();

        let patch = ChatDelta {
            chat_id: self.window.chat_id().clone(),
            from_revision,
            to_revision,
            ops,
        };

        if self.config.max_patch_log > 0 && self.config.max_patch_log_bytes > 0 {
            let estimated_bytes = estimate_delta_bytes(&patch);
            self.record_delta(patch.clone(), estimated_bytes);
        }

        if let Some(sender) = &self.sender {
            if sender.receiver_count() > 0 {
                let _ = sender.send(patch.clone());
            } else {
                self.sender = None;
            }
        }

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

    fn record_delta(&mut self, patch: ChatDelta, estimated_bytes: usize) {
        self.delta_log_bytes = self.delta_log_bytes.saturating_add(estimated_bytes);
        self.patch_log.push_back(LoggedDelta {
            patch,
            estimated_bytes,
        });

        while self.patch_log.len() > self.config.max_patch_log
            || (self.delta_log_bytes > self.config.max_patch_log_bytes && self.patch_log.len() > 1)
        {
            let Some(evicted) = self.patch_log.pop_front() else {
                break;
            };
            self.delta_log_bytes = self.delta_log_bytes.saturating_sub(evicted.estimated_bytes);
        }
    }
}

fn estimate_delta_bytes(patch: &ChatDelta) -> usize {
    let mut total = 96;

    for op in &patch.ops {
        total += match op {
            ViewOp::AppendText { item_id, delta } => 64 + item_id.len() + delta.len(),
            ViewOp::SetStreaming { item_id, .. } => 48 + item_id.len(),
            ViewOp::SpliceItems { items, .. } => {
                64 + items
                    .iter()
                    .map(TranscriptItem::estimated_bytes)
                    .sum::<usize>()
            }
            ViewOp::ReplaceSlot { slot } => 64 + estimate_slot_bytes(slot),
        };
    }

    total
}

fn estimate_slot_bytes(slot: &ViewSlotDelta) -> usize {
    match slot {
        ViewSlotDelta::Title(value) => value.len(),
        ViewSlotDelta::TurnFocus(value) => value.as_deref().map_or(0, str::len),
        ViewSlotDelta::LastError(value) => value.as_deref().map_or(0, str::len),
        ViewSlotDelta::Plan(steps) => steps.iter().map(|s| 48 + s.content.len()).sum(),
        ViewSlotDelta::Commands(cmds) => cmds
            .iter()
            .map(|c| 48 + c.name.len() + c.description.len())
            .sum(),
        ViewSlotDelta::ConfigOptions(opts) => opts.len() * 192,
        ViewSlotDelta::PendingPermissions(reqs) => reqs.len() * 256,
        ViewSlotDelta::PendingQuestions(reqs) => reqs.len() * 320,
        ViewSlotDelta::PendingUrlElicitations(reqs) => reqs.len() * 256,
        ViewSlotDelta::QueuedPrompts(items) => items.iter().map(|q| 96 + q.text.len()).sum(),
        ViewSlotDelta::Subagents(items) => items.len() * 192,
        ViewSlotDelta::BackgroundTasks(items) => items.len() * 192,
        ViewSlotDelta::LatestPlanArtifact(Some(item)) => {
            192 + item.title.len() + item.summary.as_deref().map_or(0, str::len)
        }
        ViewSlotDelta::ContextComposition(Some(composition)) => {
            64 + composition
                .segments
                .iter()
                .map(|seg| 32 + seg.label.len() + seg.color.as_deref().map_or(0, str::len))
                .sum::<usize>()
        }
        ViewSlotDelta::SessionStats(_) => 64,
        ViewSlotDelta::TurnMetrics(_) => 128,
        _ => 32,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nmd_base::id::ToolCallId;
    use nmd_protocol::chat::{
        AssistantMessageItem, ToolCallItem, ToolCallStatus, ToolCallType, UserMessageItem,
    };

    use super::*;

    fn user_item(id: &str, turn: u32, text: &str) -> TranscriptItem {
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            text_bytes: None,
            text_omitted: false,
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: u64::from(turn) * 10,
        }))
    }

    fn assistant_item(id: &str, turn: u32, text: &str) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            text_bytes: None,
            text_omitted: false,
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
        let mut empty_pub = ViewPublisher::new_for_chat(
            chat_id.clone(),
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );

        assert_eq!(
            empty_pub.take_persistence_plan(),
            TranscriptPersistencePlan::NoChange
        );

        // Non-empty initial publisher requires FullReplace until mark_all_persisted() is called.
        let mut loaded = ViewPublisher::with_items(
            chat_id,
            vec![user_item("u1", 1, "one"), assistant_item("a1", 1, "hi")],
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );
        loaded.mark_all_persisted();
        assert_eq!(
            loaded.take_persistence_plan(),
            TranscriptPersistencePlan::NoChange
        );

        // set_streaming alone does not dirty persistence (SQLite stores without_streaming()).
        loaded.set_streaming(1, &TranscriptItemId::from("a1"), false);
        assert_eq!(
            loaded.take_persistence_plan(),
            TranscriptPersistencePlan::NoChange
        );

        // Push + append_text + replace_item produce sorted, deduplicated incremental upserts.
        let idx = loaded.push_item(assistant_item("a2", 2, "hel"));
        loaded.append_text(idx, &TranscriptItemId::from("a2"), "lo");
        loaded.replace_item(0, user_item("u1", 1, "one-edited"));

        match loaded.take_persistence_plan() {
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
            loaded.take_persistence_plan(),
            TranscriptPersistencePlan::NoChange
        );

        // Truncate + push before checkpoint emits both truncate_from_seq and new upserts.
        assert_eq!(
            loaded.truncate_from(1),
            TruncateResult::WithinWindow { removed_count: 2 }
        );
        loaded.push_item(user_item("u2-new", 2, "rewound"));

        match loaded.take_persistence_plan() {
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

        // mark_rewrite_loaded_window on a complete prefix forces FullReplace.
        loaded.mark_rewrite_loaded_window();
        assert!(matches!(
            loaded.take_persistence_plan(),
            TranscriptPersistencePlan::FullReplace(items) if items.len() == 2
        ));
    }

    #[test]
    fn partial_window_publisher_keeps_abs_coords_fallback_paging_and_never_full_replaces() {
        let chat_id = ChatId::from("chat-partial-vp");

        let mut publisher = ViewPublisher::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 10,
                total_items: 12,
                items: vec![user_item("u10", 5, "ten"), assistant_item("a11", 5, "elev")],
            },
            ViewPublisherConfig::default(),
        );

        assert_eq!(publisher.first_seq(), 10);
        assert_eq!(publisher.end_seq(), 12);
        assert_eq!(publisher.total_items(), 12);
        assert!(!publisher.is_complete_prefix());
        assert!(publisher.has_older_items());
        assert_eq!(publisher.take_persistence_plan(), PersistencePlan::NoChange);

        // Outline uses absolute sequence indices and total_items.
        let outline = publisher.outline();
        assert_eq!(outline.total_items, 12);
        assert_eq!(outline.entries.len(), 1);
        assert_eq!(outline.entries[0].seq, 10);

        // page_before serves within window and returns None at/below first_seq.
        let in_mem = publisher.page_before(12, 1).expect("in-memory page");
        assert_eq!(in_mem.cursor.start_index, 11);
        assert_eq!(in_mem.cursor.end_index, 12);
        assert_eq!(in_mem.cursor.total_items, 12);
        assert!(publisher.page_before(10, 5).is_none());
        assert!(publisher.page_before(4, 5).is_none());

        // Mutations emit absolute sequence ops and incremental plans.
        publisher.append_text(11, &TranscriptItemId::from("a11"), "en");
        let seq12 = publisher.push_item(user_item("u12", 6, "twelve"));
        assert_eq!(seq12, 12);
        assert_eq!(publisher.total_items(), 13);

        let patch = publisher.flush().expect("flushed patch");

        assert!(patch.ops.iter().any(|op| matches!(
            op,
            ViewOp::SpliceItems {
                from_index: 12,
                delete_count: 0,
                items,
            } if items.len() == 1
        )));

        let plan = publisher.take_persistence_plan();

        assert!(matches!(
            plan,
            PersistencePlan::Incremental {
                truncate_from_seq: None,
                ref upserts,
            } if upserts.len() == 2 && upserts[0].0 == 11 && upserts[1].0 == 12
        ));

        // Restoring a failed plan and even mark_rewrite_loaded_window never emit FullReplace.
        publisher.restore_failed_persistence_plan(plan);
        publisher.mark_rewrite_loaded_window();
        let retry = publisher.take_persistence_plan();

        assert!(matches!(
            retry,
            PersistencePlan::Incremental {
                truncate_from_seq: Some(10),
                ref upserts,
            } if upserts.len() == 3 && upserts[0].0 == 10 && upserts[2].0 == 12
        ));

        // replace_complete_items resets first_seq = 0 and bumps epoch.
        let prev_epoch = publisher.epoch();
        publisher.replace_complete_items(vec![user_item("u0", 1, "fresh")]);
        assert_eq!(publisher.first_seq(), 0);
        assert_eq!(publisher.total_items(), 1);
        assert!(publisher.epoch() > prev_epoch);
        assert!(matches!(
            publisher.take_persistence_plan(),
            PersistencePlan::FullReplace(items) if items.len() == 1
        ));
    }

    #[test]
    fn view_publisher_coalescing_and_byte_budget_bounds() {
        let mut publisher = ViewPublisher::new_for_chat(
            ChatId::from("chat-vp"),
            ViewSlots::default(),
            ViewPublisherConfig {
                coalesce_ms: 16,
                max_patch_log: 50,
                max_patch_log_bytes: 256,
                default_page_size: 40,
                ..ViewPublisherConfig::default()
            },
        );

        let item_id = TranscriptItemId::from("msg-1");

        publisher.push_item(TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: item_id.clone(),
                turn: 1,
                text: "a".to_string(),
                text_bytes: None,
                text_omitted: false,
                images: None,
                async_questions: None,
                streaming: true,
                created_at_ms: 1,
            },
        )));

        publisher.append_text(0, &item_id, "b");
        publisher.append_text(0, &item_id, "c");
        publisher.replace_slot(ViewSlotDelta::Title("Draft 1".to_string()));
        publisher.replace_slot(ViewSlotDelta::Title("Draft 2".to_string()));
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
                    slot: ViewSlotDelta::Title(title),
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
            publisher.delta_log_bytes() <= 256,
            "patch log bytes must stay within budget"
        );
        assert!(
            publisher.deltas_since(1).is_none(),
            "evicted revision must return None to trigger snapshot resync"
        );
    }

    #[test]
    fn unbuffered_publisher_skips_log_and_tool_call_shares_arc() {
        let mut unbuffered = ViewPublisher::new_for_chat(
            ChatId::from("chat-unbuf"),
            ViewSlots::default(),
            ViewPublisherConfig::unbuffered(),
        );
        unbuffered.push_item(user_item("u1", 1, "hello"));
        assert!(unbuffered.flush().is_some());
        assert_eq!(unbuffered.delta_log_bytes(), 0);
        assert!(unbuffered.deltas_since(0).is_none());

        let mut buffered = ViewPublisher::new_for_chat(
            ChatId::from("chat-shared"),
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );

        let shared_output: Arc<str> = Arc::from("shared tool output payload exceeding inline size");

        let tool = Arc::new(ToolCallItem {
            id: TranscriptItemId::from("tc-1"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-1"),
            name: "shell".to_string(),
            title: "Run check".to_string(),
            tool_type: ToolCallType::Execute,
            status: ToolCallStatus::Completed,
            locations: Vec::new(),
            diffs: None,
            images: None,
            html_render: None,
            input_text: None,
            input_bytes: None,
            input_omitted: false,
            output_text: Some(Arc::clone(&shared_output)),
            output_bytes: None,
            output_omitted: false,
            exit_code: Some(0),
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 10,
        });

        buffered.push_item(TranscriptItem::ToolCall(Arc::clone(&tool)));
        let patch = buffered.flush().expect("flushed tool patch");
        let snapshot = buffered.snapshot(None);

        let TranscriptItem::ToolCall(snap_tool) = &snapshot.items[0] else {
            panic!("expected tool call in snapshot");
        };

        assert!(Arc::ptr_eq(&tool, snap_tool));

        let ViewOp::SpliceItems { items, .. } = &patch.ops[0] else {
            panic!("expected splice op");
        };
        let TranscriptItem::ToolCall(patch_tool) = &items[0] else {
            panic!("expected tool call in patch");
        };

        assert!(Arc::ptr_eq(&tool, patch_tool));

        // Copy-on-write mutation must not alter previously captured snapshots.
        let mut updated = Arc::clone(&tool);
        Arc::make_mut(&mut updated).status = ToolCallStatus::Failed;
        buffered.replace_item(0, TranscriptItem::ToolCall(updated));
        assert_eq!(snap_tool.status, ToolCallStatus::Completed);
    }

    #[test]
    fn broadcast_sender_allocates_lazily_and_releases_when_idle() {
        let mut publisher = ViewPublisher::new_for_chat(
            ChatId::from("chat-bcast"),
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );
        assert!(publisher.sender.is_none());

        publisher.push_item(user_item("u1", 1, "first"));
        assert!(publisher.flush().is_some());
        assert!(publisher.sender.is_none());

        let mut rx = publisher.subscribe();
        assert!(publisher.sender.is_some());
        assert!(!publisher.release_idle_broadcast());

        publisher.push_item(user_item("u2", 2, "second"));
        assert!(publisher.flush().is_some());
        assert!(rx.try_recv().is_ok());

        drop(rx);
        assert!(publisher.release_idle_broadcast());
        assert!(publisher.sender.is_none());
        assert!(!publisher.release_idle_broadcast());

        // Subsequent subscribers recreate a fresh channel cleanly.
        let mut rx2 = publisher.subscribe();
        publisher.push_item(user_item("u3", 3, "third"));
        assert!(publisher.flush().is_some());
        assert!(rx2.try_recv().is_ok());

        // Flushing with zero receivers also releases the idle ring buffer.
        drop(rx2);
        publisher.push_item(user_item("u4", 4, "fourth"));
        assert!(publisher.flush().is_some());
        assert!(publisher.sender.is_none());
    }
}
