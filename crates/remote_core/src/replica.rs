pub use nmd_chat_core::history::{
    PagePrependRequest, PrependOutcome, PrependRejectReason, TranscriptStreamKey,
};

use std::sync::Arc;

use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
use nmd_chat_core::grouper::normalize_diff_path_key;
use nmd_chat_core::history::{DeltaApplyResult, TranscriptWindow};
use nmd_protocol::chat::{
    ChatDelta, ChatSnapshot, ToolDiff, TranscriptItem, ViewCursor, ViewSlots,
};

use crate::protocol::{RemoteComposerMetaPayload, RemoteTranscriptItemDetail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaApplyOutcome {
    Applied,
    StaleIgnored,
    RevisionGap { expected: u64, got: u64 },
}

/// Client-side state replica maintaining a windowed transcript updated by incremental `ChatDelta`es.
#[derive(Clone, Debug)]
pub struct ChatViewReplica {
    window: TranscriptWindow,
}

impl ChatViewReplica {
    pub fn from_snapshot(snapshot: ChatSnapshot) -> Self {
        let stream = TranscriptStreamKey::Main(snapshot.chat_id.clone());

        Self {
            window: TranscriptWindow::from_snapshot(stream, snapshot, true),
        }
    }

    pub fn from_subagent_snapshot(subagent_id: SubagentId, snapshot: ChatSnapshot) -> Self {
        let stream = TranscriptStreamKey::Subagent {
            chat_id: snapshot.chat_id.clone(),
            subagent_id,
        };

        Self {
            window: TranscriptWindow::from_snapshot(stream, snapshot, true),
        }
    }

    pub fn snapshot(&self) -> ChatSnapshot {
        self.window.to_snapshot()
    }

    pub fn chat_id(&self) -> &ChatId {
        self.window.chat_id()
    }

    pub fn stream_key(&self) -> &TranscriptStreamKey {
        self.window.stream()
    }

    pub fn revision(&self) -> u64 {
        self.window.revision()
    }

    pub fn epoch(&self) -> u64 {
        self.window.epoch()
    }

    pub fn cursor(&self) -> ViewCursor {
        self.window.cursor()
    }

    pub fn items(&self) -> &[TranscriptItem] {
        self.window.items()
    }

    pub fn slots(&self) -> &ViewSlots {
        self.window.slots()
    }

    pub fn has_older_items(&self) -> bool {
        self.window.has_older_items()
    }

    pub fn rebind_subagent(&mut self, from: &SubagentId, to: SubagentId) -> bool {
        self.window.rebind_subagent(from, to)
    }

    /// Applies an incremental patch, returning `RevisionGap` when the client must resync.
    pub fn apply_delta(&mut self, patch: &ChatDelta) -> DeltaApplyOutcome {
        match self.window.apply_delta(patch) {
            DeltaApplyResult::Applied(_) => DeltaApplyOutcome::Applied,
            DeltaApplyResult::StaleIgnored | DeltaApplyResult::ChatMismatch => {
                DeltaApplyOutcome::StaleIgnored
            }
            DeltaApplyResult::RevisionGap { expected, got } => {
                DeltaApplyOutcome::RevisionGap { expected, got }
            }
        }
    }

    /// Prepends an older page after validating stream identity, epoch, cursor, and contiguity.
    pub fn prepend_older_page_checked(&mut self, req: PagePrependRequest) -> PrependOutcome {
        self.window.prepend_page(req)
    }

    /// Prepends an older page fetched via `chat.load_page` ahead of the current window.
    pub fn prepend_older_page(&mut self, page: ChatSnapshot) -> bool {
        let stream = match self.window.stream() {
            TranscriptStreamKey::Main(_) => TranscriptStreamKey::Main(page.chat_id.clone()),
            TranscriptStreamKey::Subagent { subagent_id, .. } => TranscriptStreamKey::Subagent {
                chat_id: page.chat_id.clone(),
                subagent_id: subagent_id.clone(),
            },
        };

        let req = PagePrependRequest::from_snapshot(
            stream,
            self.window.epoch(),
            self.window.first_seq(),
            page,
        );

        matches!(
            self.window.prepend_page(req),
            PrependOutcome::Prepended { inserted_count, .. } if inserted_count > 0
        )
    }

    /// Merges L2 transcript item details into matching items in the loaded window.
    ///
    /// Returns `true` when at least one item was updated.
    pub fn merge_item_details(&mut self, details: &[RemoteTranscriptItemDetail]) -> bool {
        if details.is_empty() {
            return false;
        }

        let mut changed = false;

        for detail in details {
            let Some(target) = self
                .window
                .items_mut()
                .iter_mut()
                .find(|item| *item.id() == detail.item_id)
            else {
                continue;
            };

            match target {
                TranscriptItem::ToolCall(arc) => {
                    let needs_input = detail.input_text.is_some();
                    let needs_output = detail.output_text.is_some();
                    let needs_diffs = detail.diffs.is_some();

                    if !needs_input && !needs_output && !needs_diffs {
                        continue;
                    }

                    let tool = Arc::make_mut(arc);

                    if let Some(input) = detail.input_text.as_ref() {
                        tool.input_text = Some(Arc::clone(input));
                        tool.input_omitted = false;
                        changed = true;
                    }

                    if let Some(output) = detail.output_text.as_ref() {
                        tool.output_text = Some(Arc::clone(output));
                        tool.output_omitted = false;
                        changed = true;
                    }

                    if let Some(diffs) = detail.diffs.as_ref() {
                        tool.diffs = Some(diffs.clone());
                        changed = true;
                    }
                }
                TranscriptItem::Thought(thought) => {
                    if let Some(text) = detail.thought_text.as_ref() {
                        thought.text = text.clone();
                        thought.text_omitted = false;
                        changed = true;
                    }
                }
                TranscriptItem::UserMessage(msg) => {
                    if let Some(text) = detail.text.as_ref() {
                        msg.text = text.clone();
                        msg.text_omitted = false;
                        changed = true;
                    }
                }
                TranscriptItem::AssistantMessage(msg) => {
                    if let Some(text) = detail.text.as_ref() {
                        msg.text = text.clone();
                        msg.text_omitted = false;
                        changed = true;
                    }
                }
                _ => {}
            }
        }

        changed
    }

    /// Merges a loaded L2 `ToolDiff` into the matching tool call item in the loaded window.
    pub fn merge_tool_diff(&mut self, item_id: &TranscriptItemId, diff: ToolDiff) -> bool {
        let Some(TranscriptItem::ToolCall(arc)) = self
            .window
            .items_mut()
            .iter_mut()
            .find(|item| item.id() == item_id)
        else {
            return false;
        };

        let target_key = normalize_diff_path_key(&diff.path);
        let tool = Arc::make_mut(arc);

        if let Some(diffs) = tool.diffs.as_mut() {
            if let Some(existing) = diffs
                .iter_mut()
                .find(|entry| normalize_diff_path_key(&entry.path) == target_key)
            {
                *existing = diff;
            } else {
                diffs.push(diff);
            }
        } else {
            tool.diffs = Some(vec![diff]);
        }

        true
    }

    /// Merges lazily fetched L2 composer metadata (`config_options` & `commands`) into slots.
    pub fn apply_composer_meta(&mut self, meta: &RemoteComposerMetaPayload) -> bool {
        let slots = self.window.slots_mut();
        slots.config_options = meta.config_options.clone();
        slots.commands = meta.commands.clone();

        if !meta.composer_meta_hash.is_empty() {
            slots.composer_meta_hash = Some(meta.composer_meta_hash.clone());
        }

        slots.composer_meta_omitted = false;

        true
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
    use nmd_protocol::chat::{AssistantMessageItem, ChatPhase, ViewOp, ViewSlotDelta};

    use super::*;

    fn assistant_item(id: &str, turn: u32, text: &str, streaming: bool) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            text_bytes: None,
            text_omitted: false,
            images: None,
            async_questions: None,
            streaming,
            created_at_ms: 100,
        }))
    }

    #[test]
    fn replica_applies_streaming_splices_slots_and_prepends_pages() {
        let initial = ChatSnapshot {
            chat_id: ChatId::from("c-1"),
            cursor: ViewCursor {
                revision: 5,
                start_index: 2,
                end_index: 3,
                total_items: 3,
            },
            items: vec![assistant_item("m-2", 2, "Hello", true)],
            slots: ViewSlots::default(),
        };
        let mut replica = ChatViewReplica::from_snapshot(initial);

        let stale = ChatDelta {
            chat_id: ChatId::from("c-1"),
            from_revision: 4,
            to_revision: 5,
            ops: Vec::new(),
        };
        assert_eq!(replica.apply_delta(&stale), DeltaApplyOutcome::StaleIgnored);

        let gap = ChatDelta {
            chat_id: ChatId::from("c-1"),
            from_revision: 6,
            to_revision: 7,
            ops: Vec::new(),
        };

        assert_eq!(
            replica.apply_delta(&gap),
            DeltaApplyOutcome::RevisionGap {
                expected: 5,
                got: 6
            }
        );

        let patch = ChatDelta {
            chat_id: ChatId::from("c-1"),
            from_revision: 5,
            to_revision: 6,
            ops: vec![
                ViewOp::AppendText {
                    item_id: TranscriptItemId::from("m-2"),
                    delta: ", world".to_string(),
                },
                ViewOp::SetStreaming {
                    item_id: TranscriptItemId::from("m-2"),
                    streaming: false,
                },
                ViewOp::ReplaceSlot {
                    slot: ViewSlotDelta::Phase(ChatPhase::Ready),
                },
                ViewOp::SpliceItems {
                    from_index: 3,
                    delete_count: 0,
                    items: vec![assistant_item("m-3", 3, "Next", false)],
                },
            ],
        };

        assert_eq!(replica.apply_delta(&patch), DeltaApplyOutcome::Applied);
        assert_eq!(replica.revision(), 6);
        assert_eq!(replica.items().len(), 2);
        assert_eq!(replica.cursor().total_items, 4);
        assert_eq!(replica.slots().phase, ChatPhase::Ready);

        let older = ChatSnapshot {
            chat_id: ChatId::from("c-1"),
            cursor: ViewCursor {
                revision: 6,
                start_index: 0,
                end_index: 2,
                total_items: 4,
            },
            items: vec![
                assistant_item("m-0", 0, "First", false),
                assistant_item("m-1", 1, "Second", false),
            ],
            slots: ViewSlots::default(),
        };
        assert!(replica.prepend_older_page(older));

        assert_eq!(replica.cursor().start_index, 0);
        assert_eq!(replica.cursor().end_index, 4);
        assert_eq!(replica.items().len(), 4);
        assert!(!replica.has_older_items());
    }

    #[test]
    fn subagent_replica_rejects_cross_subagent_and_stale_epoch_pages() {
        let chat_id = ChatId::from("c-sub");
        let sub_a = SubagentId::from("sub-a");
        let sub_b = SubagentId::from("sub-b");
        let sub_canon = SubagentId::from("sub-canon");

        let mut replica = ChatViewReplica::from_subagent_snapshot(
            sub_a.clone(),
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 2,
                    start_index: 4,
                    end_index: 6,
                    total_items: 6,
                },
                items: vec![
                    assistant_item("m-4", 2, "four", false),
                    assistant_item("m-5", 2, "five", false),
                ],
                slots: ViewSlots::default(),
            },
        );

        assert_eq!(
            replica.stream_key(),
            &TranscriptStreamKey::Subagent {
                chat_id: chat_id.clone(),
                subagent_id: sub_a.clone(),
            }
        );
        assert_eq!(replica.epoch(), 0);

        // Cross-subagent page must be rejected without mutating the window.
        let wrong_sub_req = PagePrependRequest {
            stream: TranscriptStreamKey::Subagent {
                chat_id: chat_id.clone(),
                subagent_id: sub_b,
            },
            request_epoch: 0,
            expected_before_seq: 4,
            start_seq: 2,
            has_more_before: true,
            total_items: 6,
            items: vec![
                assistant_item("m-2", 1, "two", false),
                assistant_item("m-3", 1, "three", false),
            ],
        };

        assert_eq!(
            replica.prepend_older_page_checked(wrong_sub_req),
            PrependOutcome::Rejected(PrependRejectReason::StreamMismatch)
        );
        assert_eq!(replica.cursor().start_index, 4);
        assert_eq!(replica.items().len(), 2);

        // Rebinding updates the subagent stream key and increments epoch.
        assert!(replica.rebind_subagent(&sub_a, sub_canon.clone()));
        assert_eq!(replica.epoch(), 1);
        assert_eq!(
            replica.stream_key(),
            &TranscriptStreamKey::Subagent {
                chat_id: chat_id.clone(),
                subagent_id: sub_canon.clone(),
            }
        );

        // Stale epoch from before rebind is rejected even with matching stream key.
        let stale_epoch_req = PagePrependRequest {
            stream: TranscriptStreamKey::Subagent {
                chat_id,
                subagent_id: sub_canon,
            },
            request_epoch: 0,
            expected_before_seq: 4,
            start_seq: 2,
            has_more_before: true,
            total_items: 6,
            items: vec![
                assistant_item("m-2", 1, "two", false),
                assistant_item("m-3", 1, "three", false),
            ],
        };

        assert_eq!(
            replica.prepend_older_page_checked(stale_epoch_req),
            PrependOutcome::Rejected(PrependRejectReason::StaleEpoch)
        );
        assert_eq!(replica.cursor().start_index, 4);
    }

    #[test]
    fn replica_rejects_unexpected_empty_page_and_trims_overlap() {
        let chat_id = ChatId::from("c-trim");

        let mut replica = ChatViewReplica::from_snapshot(ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 3,
                start_index: 4,
                end_index: 6,
                total_items: 6,
            },
            items: vec![
                assistant_item("m-4", 2, "four", false),
                assistant_item("m-5", 2, "five", false),
            ],
            slots: ViewSlots::default(),
        });

        // Empty page with start_index > 0 (has_more_before = true) must not collapse start_index to 0.
        let bad_empty = ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 3,
                start_index: 4,
                end_index: 4,
                total_items: 6,
            },
            items: Vec::new(),
            slots: ViewSlots::default(),
        };

        assert!(!replica.prepend_older_page(bad_empty));
        assert_eq!(replica.cursor().start_index, 4);
        assert!(replica.has_older_items());

        let bad_empty_checked = PagePrependRequest {
            stream: TranscriptStreamKey::Main(chat_id.clone()),
            request_epoch: replica.epoch(),
            expected_before_seq: 4,
            start_seq: 4,
            has_more_before: true,
            total_items: 6,
            items: Vec::new(),
        };

        assert_eq!(
            replica.prepend_older_page_checked(bad_empty_checked),
            PrependOutcome::Rejected(PrependRejectReason::Discontiguous)
        );
        assert_eq!(replica.cursor().start_index, 4);

        // Overlapping page trims duplicate tail items cleanly.
        let overlapping = ChatSnapshot {
            chat_id: chat_id.clone(),
            cursor: ViewCursor {
                revision: 3,
                start_index: 2,
                end_index: 5,
                total_items: 6,
            },
            items: vec![
                assistant_item("m-2", 1, "two", false),
                assistant_item("m-3", 1, "three", false),
                assistant_item("m-4-dup", 2, "dup", false),
            ],
            slots: ViewSlots::default(),
        };

        assert!(replica.prepend_older_page(overlapping));
        assert_eq!(replica.cursor().start_index, 2);
        assert_eq!(replica.cursor().end_index, 6);
        assert_eq!(replica.items().len(), 4);
        assert_eq!(replica.items()[0].id().as_str(), "m-2");
        assert_eq!(replica.items()[1].id().as_str(), "m-3");
        assert_eq!(replica.items()[2].id().as_str(), "m-4");
        assert_eq!(replica.items()[3].id().as_str(), "m-5");

        // Final empty page with start_index == 0 (has_more_before = false) reaches start cleanly.
        let reached_start = PagePrependRequest {
            stream: TranscriptStreamKey::Main(chat_id),
            request_epoch: replica.epoch(),
            expected_before_seq: 2,
            start_seq: 0,
            has_more_before: false,
            total_items: 6,
            items: Vec::new(),
        };

        assert_eq!(
            replica.prepend_older_page_checked(reached_start),
            PrependOutcome::ReachedStart
        );
        assert_eq!(replica.cursor().start_index, 0);
        assert!(!replica.has_older_items());
    }
}
