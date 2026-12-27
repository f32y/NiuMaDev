use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
use nmd_protocol::chat::{ChatSnapshot, TranscriptItem, ViewCursor, ViewSlotPatch, ViewSlots};

/// Identifies either a chat's primary transcript stream or one of its subagent streams.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TranscriptStreamKey {
    Main(ChatId),
    Subagent {
        chat_id: ChatId,
        subagent_id: SubagentId,
    },
}

impl TranscriptStreamKey {
    pub fn chat_id(&self) -> &ChatId {
        match self {
            Self::Main(chat_id) | Self::Subagent { chat_id, .. } => chat_id,
        }
    }

    pub fn subagent_id(&self) -> Option<&SubagentId> {
        match self {
            Self::Main(_) => None,
            Self::Subagent { subagent_id, .. } => Some(subagent_id),
        }
    }

    pub fn is_subagent(&self) -> bool {
        matches!(self, Self::Subagent { .. })
    }

    /// Rebinds a subagent stream key from `from` to `to`, returning `true` if the ID changed.
    pub fn rebind_subagent(&mut self, from: &SubagentId, to: SubagentId) -> bool {
        let Self::Subagent { subagent_id, .. } = self else {
            return false;
        };

        if subagent_id != from || *subagent_id == to {
            return false;
        }

        *subagent_id = to;

        true
    }
}

/// Initial transcript window state used when hydrating a `TranscriptWindow` and its tracker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InitialTranscriptWindow {
    Empty,
    CompleteUnpersisted(Vec<TranscriptItem>),
    PersistedComplete(Vec<TranscriptItem>),
    PersistedTail {
        first_seq: usize,
        total_items: usize,
        items: Vec<TranscriptItem>,
    },
}

/// Result of truncating a `TranscriptWindow` starting at an absolute sequence index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TruncateResult {
    NoChange,
    WithinWindow { removed_count: usize },
    CrossesWindowStart,
}

/// Request payload for prepending an older history page ahead of the loaded window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PagePrependRequest {
    pub stream: TranscriptStreamKey,
    pub request_epoch: u64,
    pub expected_before_seq: usize,
    pub start_seq: usize,
    pub has_more_before: bool,
    pub total_items: usize,
    pub items: Vec<TranscriptItem>,
}

impl PagePrependRequest {
    pub fn from_snapshot(
        stream: TranscriptStreamKey,
        request_epoch: u64,
        expected_before_seq: usize,
        snapshot: ChatSnapshot,
    ) -> Self {
        Self {
            stream,
            request_epoch,
            expected_before_seq,
            start_seq: snapshot.cursor.start_index,
            has_more_before: snapshot.cursor.start_index > 0,
            total_items: snapshot.cursor.total_items,
            items: snapshot.items,
        }
    }
}

/// Reason a [`PagePrependRequest`] was rejected without mutating the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrependRejectReason {
    StreamMismatch,
    StaleEpoch,
    CursorMoved,
    AlreadyLoaded,
    Discontiguous,
}

/// Outcome of attempting to prepend an older page into a [`TranscriptWindow`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrependOutcome {
    Prepended {
        inserted_count: usize,
        new_first_seq: usize,
    },
    ReachedStart,
    Rejected(PrependRejectReason),
}

/// Windowed transcript state with enforced sequence, cursor, and epoch invariants.
///
/// Maintained invariants:
/// 1. `first_seq + items.len() <= total_items`
/// 2. `is_complete_prefix() == (first_seq == 0)`
/// 3. `has_older_items() == (first_seq > 0)`
/// 4. `epoch` strictly increments on every non-incremental reset, rebind, or cross-boundary
///    truncation.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptWindow {
    pub(super) stream: TranscriptStreamKey,
    pub(super) first_seq: usize,
    pub(super) total_items: usize,
    pub(super) revision: u64,
    pub(super) epoch: u64,
    pub(super) items: Vec<TranscriptItem>,
    pub(super) slots: ViewSlots,
    pub(super) collapse_empty_slot_lists: bool,
}

impl TranscriptWindow {
    pub fn new(
        stream: TranscriptStreamKey,
        slots: ViewSlots,
        collapse_empty_slot_lists: bool,
    ) -> Self {
        Self {
            stream,
            first_seq: 0,
            total_items: 0,
            revision: 0,
            epoch: 0,
            items: Vec::new(),
            slots,
            collapse_empty_slot_lists,
        }
    }

    pub fn from_initial(
        stream: TranscriptStreamKey,
        slots: ViewSlots,
        initial: InitialTranscriptWindow,
        collapse_empty_slot_lists: bool,
    ) -> Self {
        let (first_seq, total_items, items) = match initial {
            InitialTranscriptWindow::Empty => (0, 0, Vec::new()),
            InitialTranscriptWindow::CompleteUnpersisted(items)
            | InitialTranscriptWindow::PersistedComplete(items) => (0, items.len(), items),
            InitialTranscriptWindow::PersistedTail {
                first_seq,
                total_items,
                items,
            } => {
                let normalized_total = total_items.max(first_seq.saturating_add(items.len()));
                (first_seq, normalized_total, items)
            }
        };

        Self {
            stream,
            first_seq,
            total_items,
            revision: 0,
            epoch: 0,
            items,
            slots,
            collapse_empty_slot_lists,
        }
    }

    pub fn from_snapshot(
        stream: TranscriptStreamKey,
        snapshot: ChatSnapshot,
        collapse_empty_slot_lists: bool,
    ) -> Self {
        let first_seq = snapshot.cursor.start_index;
        let total_items = snapshot
            .cursor
            .total_items
            .max(first_seq.saturating_add(snapshot.items.len()));

        Self {
            stream,
            first_seq,
            total_items,
            revision: snapshot.cursor.revision,
            epoch: 0,
            items: snapshot.items,
            slots: snapshot.slots,
            collapse_empty_slot_lists,
        }
    }

    pub fn apply_snapshot(&mut self, snapshot: ChatSnapshot) {
        self.first_seq = snapshot.cursor.start_index;
        self.total_items = snapshot
            .cursor
            .total_items
            .max(self.first_seq.saturating_add(snapshot.items.len()));
        self.revision = snapshot.cursor.revision;
        self.items = snapshot.items;
        self.slots = snapshot.slots;
        self.bump_epoch();
    }

    pub fn rebind_subagent(&mut self, from: &SubagentId, to: SubagentId) -> bool {
        if !self.stream.rebind_subagent(from, to) {
            return false;
        }

        self.bump_epoch();
        true
    }

    pub fn stream(&self) -> &TranscriptStreamKey {
        &self.stream
    }

    pub fn stream_mut(&mut self) -> &mut TranscriptStreamKey {
        &mut self.stream
    }

    pub fn chat_id(&self) -> &ChatId {
        self.stream.chat_id()
    }

    pub fn first_seq(&self) -> usize {
        self.first_seq
    }

    pub fn end_seq(&self) -> usize {
        self.first_seq.saturating_add(self.items.len())
    }

    pub fn total_items(&self) -> usize {
        self.total_items
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn items(&self) -> &[TranscriptItem] {
        &self.items
    }

    pub fn items_mut(&mut self) -> &mut [TranscriptItem] {
        &mut self.items
    }

    pub fn into_items(self) -> Vec<TranscriptItem> {
        self.items
    }

    pub fn slots(&self) -> &ViewSlots {
        &self.slots
    }

    pub fn slots_mut(&mut self) -> &mut ViewSlots {
        &mut self.slots
    }

    pub fn collapse_empty_slot_lists(&self) -> bool {
        self.collapse_empty_slot_lists
    }

    pub fn is_complete_prefix(&self) -> bool {
        self.first_seq == 0
    }

    pub fn has_older_items(&self) -> bool {
        self.first_seq > 0
    }

    pub fn cursor(&self) -> ViewCursor {
        ViewCursor {
            revision: self.revision,
            start_index: self.first_seq,
            end_index: self.end_seq(),
            total_items: self.total_items,
        }
    }

    pub fn abs_seq_to_local(&self, abs_seq: usize) -> Option<usize> {
        let local = abs_seq.checked_sub(self.first_seq)?;
        (local < self.items.len()).then_some(local)
    }

    pub fn local_to_abs_seq(&self, local: usize) -> usize {
        self.first_seq.saturating_add(local)
    }

    pub fn get_abs(&self, abs_seq: usize) -> Option<&TranscriptItem> {
        let local = self.abs_seq_to_local(abs_seq)?;
        self.items.get(local)
    }

    pub fn get_abs_mut(&mut self, abs_seq: usize) -> Option<&mut TranscriptItem> {
        let local = self.abs_seq_to_local(abs_seq)?;
        self.items.get_mut(local)
    }

    pub fn snapshot_page(&self, page_size: Option<usize>) -> ChatSnapshot {
        let local_start = match page_size {
            Some(size) => self.items.len().saturating_sub(size.max(1)),
            None => 0,
        };

        let start_index = self.local_to_abs_seq(local_start);
        let items = self.items[local_start..].to_vec();
        let end_index = start_index.saturating_add(items.len());

        ChatSnapshot {
            chat_id: self.chat_id().clone(),
            cursor: ViewCursor {
                revision: self.revision,
                start_index,
                end_index,
                total_items: self.total_items,
            },
            items,
            slots: self.slots.clone(),
        }
    }

    /// Serves an older page from memory when available.
    ///
    /// Returns `None` when `before_seq` reaches or precedes a partial window boundary
    /// (`first_seq > 0`) so callers fall back to SQLite.
    pub fn page_before(&self, before_seq: usize, page_size: usize) -> Option<ChatSnapshot> {
        let end_abs = before_seq.min(self.end_seq());

        if end_abs <= self.first_seq && self.first_seq > 0 {
            return None;
        }

        let limit = page_size.max(1);
        let end_local = end_abs.saturating_sub(self.first_seq);
        let start_local = end_local.saturating_sub(limit);
        let start_index = self.local_to_abs_seq(start_local);
        let end_index = self.local_to_abs_seq(end_local);

        Some(ChatSnapshot {
            chat_id: self.chat_id().clone(),
            cursor: ViewCursor {
                revision: self.revision,
                start_index,
                end_index,
                total_items: self.total_items,
            },
            items: self.items[start_local..end_local].to_vec(),
            slots: self.slots.clone(),
        })
    }

    pub fn to_snapshot(&self) -> ChatSnapshot {
        ChatSnapshot {
            chat_id: self.chat_id().clone(),
            cursor: self.cursor(),
            items: self.items.clone(),
            slots: self.slots.clone(),
        }
    }

    /// Appends `item` to the end of the loaded window and returns its absolute sequence index.
    pub fn push_item(&mut self, item: TranscriptItem) -> usize {
        let abs_seq = self.end_seq();
        self.items.push(item);
        self.total_items = self.total_items.max(self.end_seq());
        abs_seq
    }

    /// Replaces the item at `local_index` and returns its absolute sequence index when in bounds.
    pub fn replace_local_item(
        &mut self,
        local_index: usize,
        item: TranscriptItem,
    ) -> Option<usize> {
        let slot = self.items.get_mut(local_index)?;
        *slot = item;
        Some(self.local_to_abs_seq(local_index))
    }

    /// Replaces the item at `abs_seq` and returns its local index when inside the loaded window.
    pub fn replace_item_at_abs(&mut self, abs_seq: usize, item: TranscriptItem) -> Option<usize> {
        let local_index = self.abs_seq_to_local(abs_seq)?;
        self.items[local_index] = item;
        Some(local_index)
    }

    /// Appends `delta` to the streaming item at `abs_seq` when its ID matches `item_id`.
    pub fn append_text_at_abs(
        &mut self,
        abs_seq: usize,
        item_id: &TranscriptItemId,
        delta: &str,
    ) -> bool {
        if delta.is_empty() {
            return false;
        }

        let Some(item) = self.get_abs_mut(abs_seq) else {
            return false;
        };

        match item {
            TranscriptItem::AssistantMessage(message) if &message.id == item_id => {
                message.text.push_str(delta);
                true
            }
            TranscriptItem::Thought(thought) if &thought.id == item_id => {
                thought.text.push_str(delta);
                true
            }
            _ => false,
        }
    }

    /// Updates the streaming flag on the item at `abs_seq` when its ID matches `item_id`.
    pub fn set_streaming_at_abs(
        &mut self,
        abs_seq: usize,
        item_id: &TranscriptItemId,
        streaming: bool,
    ) -> bool {
        let Some(item) = self.get_abs_mut(abs_seq) else {
            return false;
        };

        match item {
            TranscriptItem::AssistantMessage(message)
                if &message.id == item_id && message.streaming != streaming =>
            {
                message.streaming = streaming;
                true
            }
            TranscriptItem::Thought(thought)
                if &thought.id == item_id && thought.streaming != streaming =>
            {
                thought.streaming = streaming;
                true
            }
            _ => false,
        }
    }

    /// Truncates items starting at `abs_seq`, bumping `epoch` if the cut precedes `first_seq`.
    pub fn truncate_from_abs(&mut self, abs_seq: usize) -> TruncateResult {
        if abs_seq >= self.total_items {
            return TruncateResult::NoChange;
        }

        if abs_seq < self.first_seq {
            self.items.clear();
            self.first_seq = abs_seq;
            self.total_items = abs_seq;
            self.bump_epoch();
            return TruncateResult::CrossesWindowStart;
        }

        let local_index = abs_seq - self.first_seq;
        let removed_count = self.items.len().saturating_sub(local_index);

        if local_index < self.items.len() {
            self.items.truncate(local_index);
        }

        self.total_items = abs_seq;

        TruncateResult::WithinWindow { removed_count }
    }

    /// Replaces the entire stream with a complete prefix (`first_seq = 0`) and bumps `epoch`.
    pub fn replace_complete_items(&mut self, items: Vec<TranscriptItem>) {
        self.first_seq = 0;
        self.total_items = items.len();
        self.items = items;
        self.bump_epoch();
    }

    pub fn apply_slot_patch(&mut self, patch: &ViewSlotPatch) -> bool {
        self.slots
            .apply_patch(patch, self.collapse_empty_slot_lists)
    }

    pub fn bump_revision(&mut self) -> u64 {
        self.revision = self.revision.saturating_add(1);
        self.revision
    }

    /// Prepends an older page fetched for this stream, rejecting stale or discontiguous results.
    pub fn prepend_page(&mut self, req: PagePrependRequest) -> PrependOutcome {
        if req.stream != self.stream {
            return PrependOutcome::Rejected(PrependRejectReason::StreamMismatch);
        }
        if req.request_epoch != self.epoch {
            return PrependOutcome::Rejected(PrependRejectReason::StaleEpoch);
        }
        if req.expected_before_seq != self.first_seq {
            return PrependOutcome::Rejected(PrependRejectReason::CursorMoved);
        }

        if req.items.is_empty() {
            if req.has_more_before {
                return PrependOutcome::Rejected(PrependRejectReason::Discontiguous);
            }

            self.first_seq = 0;
            self.total_items = self.total_items.max(req.total_items).max(self.items.len());
            return PrependOutcome::ReachedStart;
        }

        if req.start_seq >= self.first_seq {
            return PrependOutcome::Rejected(PrependRejectReason::AlreadyLoaded);
        }
        if req.start_seq.saturating_add(req.items.len()) < self.first_seq {
            return PrependOutcome::Rejected(PrependRejectReason::Discontiguous);
        }

        let keep_count = self.first_seq - req.start_seq;
        let mut merged = Vec::with_capacity(keep_count + self.items.len());
        merged.extend(req.items.into_iter().take(keep_count));
        merged.append(&mut self.items);
        self.items = merged;

        self.first_seq = if req.has_more_before {
            req.start_seq
        } else {
            0
        };

        self.total_items = self
            .total_items
            .max(req.total_items)
            .max(self.first_seq.saturating_add(self.items.len()));

        PrependOutcome::Prepended {
            inserted_count: keep_count,
            new_first_seq: self.first_seq,
        }
    }

    pub(super) fn bump_epoch(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatSnapshot, ThoughtItem, TranscriptItem, UserMessageItem,
        ViewCursor, ViewSlots,
    };

    use super::{
        InitialTranscriptWindow, PagePrependRequest, PrependOutcome, PrependRejectReason,
        TranscriptStreamKey, TranscriptWindow, TruncateResult,
    };

    fn user_item(id: &str, turn: u32, text: &str) -> TranscriptItem {
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            attachments: Vec::new(),
            references: None,
            async_question_replies: None,
            created_at_ms: u64::from(turn) * 10,
        }))
    }

    fn assistant_item(id: &str, turn: u32, text: &str, streaming: bool) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            images: None,
            async_questions: None,
            streaming,
            created_at_ms: u64::from(turn) * 10 + 1,
        }))
    }

    fn thought_item(id: &str, turn: u32, text: &str, streaming: bool) -> TranscriptItem {
        TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            streaming,
            created_at_ms: u64::from(turn) * 10 + 2,
        }))
    }

    fn assert_invariants(window: &TranscriptWindow) {
        assert!(window.first_seq() + window.items().len() <= window.total_items());
        assert_eq!(window.is_complete_prefix(), window.first_seq() == 0);
        assert_eq!(window.has_older_items(), window.first_seq() > 0);
        assert_eq!(
            window.cursor(),
            ViewCursor {
                revision: window.revision(),
                start_index: window.first_seq(),
                end_index: window.end_seq(),
                total_items: window.total_items(),
            }
        );
    }

    #[test]
    fn stream_key_and_window_rebind_bump_epoch_only_on_change() {
        let chat_id = ChatId::from("chat-1");
        let sub_old = SubagentId::from("sub-old");
        let sub_new = SubagentId::from("sub-new");

        let mut main_win = TranscriptWindow::new(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            false,
        );
        assert_eq!(main_win.stream().subagent_id(), None);
        assert!(!main_win.rebind_subagent(&sub_old, sub_new.clone()));
        assert_eq!(main_win.epoch(), 0);

        let mut sub_win = TranscriptWindow::new(
            TranscriptStreamKey::Subagent {
                chat_id: chat_id.clone(),
                subagent_id: sub_old.clone(),
            },
            ViewSlots::default(),
            false,
        );

        assert_eq!(sub_win.chat_id(), &chat_id);
        assert_eq!(sub_win.stream().subagent_id(), Some(&sub_old));
        assert!(!sub_win.rebind_subagent(&sub_old, sub_old.clone()));
        assert_eq!(sub_win.epoch(), 0);
        assert!(!sub_win.rebind_subagent(&SubagentId::from("other"), sub_new.clone()));
        assert_eq!(sub_win.epoch(), 0);

        assert!(sub_win.rebind_subagent(&sub_old, sub_new.clone()));
        assert_eq!(sub_win.stream().subagent_id(), Some(&sub_new));
        assert_eq!(sub_win.epoch(), 1);
    }

    #[test]
    fn initial_tail_enforces_invariants_and_page_before_falls_back_at_boundary() {
        let chat_id = ChatId::from("chat-tail");

        let mut window = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 10,
                total_items: 11,
                items: vec![
                    user_item("m10", 5, "ten"),
                    assistant_item("m11", 5, "eleven", true),
                    thought_item("m12", 5, "twelve", true),
                ],
            },
            false,
        );

        // Normalizes total_items up to first_seq + items.len().
        assert_eq!(window.first_seq(), 10);
        assert_eq!(window.end_seq(), 13);
        assert_eq!(window.total_items(), 13);
        assert!(!window.is_complete_prefix());
        assert!(window.has_older_items());
        assert_eq!(window.abs_seq_to_local(9), None);
        assert_eq!(window.abs_seq_to_local(10), Some(0));
        assert_eq!(window.abs_seq_to_local(12), Some(2));
        assert_eq!(window.abs_seq_to_local(13), None);
        assert_eq!(window.local_to_abs_seq(2), 12);
        assert_invariants(&window);

        // In-memory page_before serves pages strictly above first_seq and returns None at/below.
        let p1 = window.page_before(13, 2).expect("in-memory page");
        assert_eq!(p1.cursor.start_index, 11);
        assert_eq!(p1.cursor.end_index, 13);
        assert_eq!(p1.items.len(), 2);

        let p2 = window
            .page_before(11, 2)
            .expect("remaining in-memory prefix");
        assert_eq!(p2.cursor.start_index, 10);
        assert_eq!(p2.cursor.end_index, 11);
        assert_eq!(p2.items.len(), 1);

        assert!(window.page_before(10, 2).is_none());
        assert!(window.page_before(5, 2).is_none());

        // Mutators operate in absolute sequence space.
        let pushed_seq = window.push_item(user_item("m13", 6, "thirteen"));
        assert_eq!(pushed_seq, 13);
        assert_eq!(window.total_items(), 14);
        assert!(window.append_text_at_abs(11, &TranscriptItemId::from("m11"), " plus"));
        assert!(window.set_streaming_at_abs(11, &TranscriptItemId::from("m11"), false));
        assert!(!window.set_streaming_at_abs(11, &TranscriptItemId::from("m11"), false));
        assert!(window.append_text_at_abs(12, &TranscriptItemId::from("m12"), " thought"));
        assert!(window.set_streaming_at_abs(12, &TranscriptItemId::from("m12"), false));
        assert!(!window.append_text_at_abs(9, &TranscriptItemId::from("m11"), "miss"));
        assert_invariants(&window);

        // Complete prefix serves empty Some page at before_seq = 0 instead of falling back.
        let complete = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedComplete(vec![user_item("m0", 1, "zero")]),
            false,
        );
        let at_start = complete.page_before(0, 10).expect("complete prefix start");
        assert!(at_start.items.is_empty());
        assert_eq!(at_start.cursor.start_index, 0);
        assert_eq!(at_start.cursor.end_index, 0);
        assert_invariants(&complete);
    }

    #[test]
    fn truncate_handles_within_window_and_cross_boundary_epoch_bump() {
        let mut window = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(ChatId::from("chat-trunc")),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 5,
                total_items: 8,
                items: vec![
                    user_item("m5", 2, "five"),
                    assistant_item("m6", 2, "six", false),
                    user_item("m7", 3, "seven"),
                ],
            },
            false,
        );

        assert_eq!(window.truncate_from_abs(8), TruncateResult::NoChange);
        assert_eq!(window.epoch(), 0);

        assert_eq!(
            window.truncate_from_abs(6),
            TruncateResult::WithinWindow { removed_count: 2 }
        );
        assert_eq!(window.first_seq(), 5);
        assert_eq!(window.total_items(), 6);
        assert_eq!(window.items().len(), 1);
        assert_eq!(window.epoch(), 0);
        assert_invariants(&window);

        assert_eq!(
            window.truncate_from_abs(3),
            TruncateResult::CrossesWindowStart
        );
        assert_eq!(window.first_seq(), 3);
        assert_eq!(window.total_items(), 3);
        assert!(window.items().is_empty());
        assert_eq!(window.epoch(), 1);
        assert!(window.page_before(3, 10).is_none());
        assert!(window.page_before(10, 10).is_none());
        assert_invariants(&window);

        window.replace_complete_items(vec![user_item("m0", 1, "fresh")]);
        assert_eq!(window.first_seq(), 0);
        assert_eq!(window.total_items(), 1);
        assert_eq!(window.epoch(), 2);
        assert_invariants(&window);
    }

    #[test]
    fn prepend_page_validates_stream_epoch_cursor_overlap_and_empty_pages() {
        let chat_id = ChatId::from("chat-page");
        let sub_a = TranscriptStreamKey::Subagent {
            chat_id: chat_id.clone(),
            subagent_id: SubagentId::from("sub-a"),
        };
        let sub_b = TranscriptStreamKey::Subagent {
            chat_id: chat_id.clone(),
            subagent_id: SubagentId::from("sub-b"),
        };

        let mut window = TranscriptWindow::from_initial(
            sub_a.clone(),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 4,
                total_items: 6,
                items: vec![
                    user_item("m4", 2, "four"),
                    assistant_item("m5", 2, "five", false),
                ],
            },
            false,
        );

        // Cross-subagent StreamMismatch.
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_b,
                request_epoch: 0,
                expected_before_seq: 4,
                start_seq: 2,
                has_more_before: true,
                total_items: 6,
                items: vec![user_item("m2", 1, "two"), user_item("m3", 1, "three")],
            }),
            PrependOutcome::Rejected(PrependRejectReason::StreamMismatch)
        );

        // StaleEpoch.
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_a.clone(),
                request_epoch: 1,
                expected_before_seq: 4,
                start_seq: 2,
                has_more_before: true,
                total_items: 6,
                items: vec![user_item("m2", 1, "two"), user_item("m3", 1, "three")],
            }),
            PrependOutcome::Rejected(PrependRejectReason::StaleEpoch)
        );

        // CursorMoved.
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_a.clone(),
                request_epoch: 0,
                expected_before_seq: 5,
                start_seq: 2,
                has_more_before: true,
                total_items: 6,
                items: vec![user_item("m2", 1, "two"), user_item("m3", 1, "three")],
            }),
            PrependOutcome::Rejected(PrependRejectReason::CursorMoved)
        );

        // Empty page with has_more_before = true must reject so pagination is not disabled.
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_a.clone(),
                request_epoch: 0,
                expected_before_seq: 4,
                start_seq: 4,
                has_more_before: true,
                total_items: 6,
                items: Vec::new(),
            }),
            PrependOutcome::Rejected(PrependRejectReason::Discontiguous)
        );
        assert_eq!(window.first_seq(), 4);

        // Discontiguous gap between req end (3) and first_seq (4).
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_a.clone(),
                request_epoch: 0,
                expected_before_seq: 4,
                start_seq: 1,
                has_more_before: true,
                total_items: 6,
                items: vec![user_item("m1", 1, "one"), user_item("m2", 1, "two")],
            }),
            PrependOutcome::Rejected(PrependRejectReason::Discontiguous)
        );

        // AlreadyLoaded when start_seq >= first_seq.
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_a.clone(),
                request_epoch: 0,
                expected_before_seq: 4,
                start_seq: 4,
                has_more_before: true,
                total_items: 6,
                items: vec![user_item("m4", 2, "four")],
            }),
            PrependOutcome::Rejected(PrependRejectReason::AlreadyLoaded)
        );

        // Overlapping page trims tail item m4 cleanly.
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_a.clone(),
                request_epoch: 0,
                expected_before_seq: 4,
                start_seq: 2,
                has_more_before: true,
                total_items: 6,
                items: vec![
                    user_item("m2", 1, "two"),
                    user_item("m3", 1, "three"),
                    user_item("m4-dup", 2, "dup"),
                ],
            }),
            PrependOutcome::Prepended {
                inserted_count: 2,
                new_first_seq: 2,
            }
        );
        assert_eq!(window.first_seq(), 2);
        assert_eq!(window.items().len(), 4);
        assert_eq!(window.items()[0].id().as_str(), "m2");
        assert_eq!(window.items()[2].id().as_str(), "m4");

        assert_invariants(&window);

        // Final empty page with has_more_before = false marks ReachedStart.
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_a.clone(),
                request_epoch: 0,
                expected_before_seq: 2,
                start_seq: 0,
                has_more_before: false,
                total_items: 6,
                items: Vec::new(),
            }),
            PrependOutcome::ReachedStart
        );
        assert_eq!(window.first_seq(), 0);
        assert!(window.is_complete_prefix());

        assert_invariants(&window);

        // apply_snapshot replaces window and bumps epoch so in-flight requests are rejected.
        window.apply_snapshot(ChatSnapshot {
            chat_id,
            cursor: ViewCursor {
                revision: 9,
                start_index: 3,
                end_index: 4,
                total_items: 4,
            },
            items: vec![user_item("m3", 2, "three")],
            slots: ViewSlots::default(),
        });

        assert_eq!(window.epoch(), 1);
        assert_eq!(window.revision(), 9);
        assert_eq!(
            window.prepend_page(PagePrependRequest {
                stream: sub_a,
                request_epoch: 0,
                expected_before_seq: 3,
                start_seq: 0,
                has_more_before: false,
                total_items: 4,
                items: vec![
                    user_item("m0", 1, "zero"),
                    user_item("m1", 1, "one"),
                    user_item("m2", 1, "two"),
                ],
            }),
            PrependOutcome::Rejected(PrependRejectReason::StaleEpoch)
        );

        assert_invariants(&window);
    }
}
