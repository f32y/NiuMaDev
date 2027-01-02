use nmd_base::id::TranscriptItemId;
use nmd_protocol::chat::{ChatDelta, TranscriptItem, ViewOp, ViewSlotDelta};

use crate::history::window::TranscriptWindow;

/// Identifies which [`nmd_protocol::chat::ViewSlots`] field changed in a [`WindowDelta`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SlotKind {
    Phase,
    Title,
    ConfigOptions,
    Commands,
    Plan,
    TurnFocus,
    PendingPermissions,
    PendingQuestions,
    PendingUrlElicitations,
    Usage,
    ContextComposition,
    SessionStats,
    TurnMetrics,
    LastError,
    SupportsImages,
    QueuedPrompts,
    QueuePausedReason,
    SteeringMode,
    ActiveTurnStartedAtMs,
    LastModelActivityAtMs,
    Subagents,
    BackgroundTasks,
    LatestPlanArtifact,
    CanBackgroundTools,
    RewindCapabilities,
}

impl SlotKind {
    pub fn from_delta(patch: &ViewSlotDelta) -> Self {
        match patch {
            ViewSlotDelta::Phase(_) => Self::Phase,
            ViewSlotDelta::Title(_) => Self::Title,
            ViewSlotDelta::ConfigOptions(_) => Self::ConfigOptions,
            ViewSlotDelta::Commands(_) => Self::Commands,
            ViewSlotDelta::Plan(_) => Self::Plan,
            ViewSlotDelta::TurnFocus(_) => Self::TurnFocus,
            ViewSlotDelta::PendingPermissions(_) => Self::PendingPermissions,
            ViewSlotDelta::PendingQuestions(_) => Self::PendingQuestions,
            ViewSlotDelta::PendingUrlElicitations(_) => Self::PendingUrlElicitations,
            ViewSlotDelta::Usage(_) => Self::Usage,
            ViewSlotDelta::ContextComposition(_) => Self::ContextComposition,
            ViewSlotDelta::SessionStats(_) => Self::SessionStats,
            ViewSlotDelta::TurnMetrics(_) => Self::TurnMetrics,
            ViewSlotDelta::LastError(_) => Self::LastError,
            ViewSlotDelta::SupportsImages(_) => Self::SupportsImages,
            ViewSlotDelta::QueuedPrompts(_) => Self::QueuedPrompts,
            ViewSlotDelta::QueuePausedReason(_) => Self::QueuePausedReason,
            ViewSlotDelta::SteeringMode(_) => Self::SteeringMode,
            ViewSlotDelta::ActiveTurnStartedAtMs(_) => Self::ActiveTurnStartedAtMs,
            ViewSlotDelta::LastModelActivityAtMs(_) => Self::LastModelActivityAtMs,
            ViewSlotDelta::Subagents(_) => Self::Subagents,
            ViewSlotDelta::BackgroundTasks(_) => Self::BackgroundTasks,
            ViewSlotDelta::LatestPlanArtifact(_) => Self::LatestPlanArtifact,
            ViewSlotDelta::CanBackgroundTools(_) => Self::CanBackgroundTools,
            ViewSlotDelta::RewindCapabilities(_) => Self::RewindCapabilities,
        }
    }
}

/// Structural or streaming edit applied to a [`TranscriptWindow`]'s item slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowItemEdit {
    AppendText(usize),
    SetStreaming {
        local_index: usize,
        streaming: bool,
    },
    Splice {
        local_start: usize,
        removed_count: usize,
        inserted_count: usize,
    },
    ShiftedBefore {
        delta: isize,
    },
    ResetAll {
        new_len: usize,
    },
}

/// Summary of mutations performed by [`TranscriptWindow::apply_delta`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowDelta {
    pub item_edits: Vec<WindowItemEdit>,
    pub changed_slots: Vec<SlotKind>,
    pub epoch_bumped: bool,
}

impl WindowDelta {
    pub fn is_empty(&self) -> bool {
        self.item_edits.is_empty() && self.changed_slots.is_empty() && !self.epoch_bumped
    }

    pub fn has_item_changes(&self) -> bool {
        !self.item_edits.is_empty()
    }

    pub fn has_slot_change(&self, kind: SlotKind) -> bool {
        self.changed_slots.contains(&kind)
    }
}

/// Result of applying a [`ChatDelta`] to a [`TranscriptWindow`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeltaApplyResult {
    Applied(WindowDelta),
    ChatMismatch,
    StaleIgnored,
    RevisionGap { expected: u64, got: u64 },
}

impl DeltaApplyResult {
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied(_))
    }
}

impl TranscriptWindow {
    /// Applies `patch` to this window, validating chat identity and revision ordering.
    pub fn apply_delta(&mut self, patch: &ChatDelta) -> DeltaApplyResult {
        if patch.chat_id != *self.stream.chat_id() {
            return DeltaApplyResult::ChatMismatch;
        }
        if patch.to_revision <= self.revision {
            return DeltaApplyResult::StaleIgnored;
        }
        if patch.from_revision != self.revision {
            return DeltaApplyResult::RevisionGap {
                expected: self.revision,
                got: patch.from_revision,
            };
        }

        let mut delta = WindowDelta::default();

        for op in &patch.ops {
            self.apply_op(op, &mut delta);
        }

        self.revision = patch.to_revision;

        DeltaApplyResult::Applied(delta)
    }

    fn apply_op(&mut self, op: &ViewOp, delta: &mut WindowDelta) {
        match op {
            ViewOp::AppendText {
                item_id,
                delta: text_delta,
            } => {
                if let Some(local_index) = self.apply_append_text_by_id(item_id, text_delta) {
                    delta
                        .item_edits
                        .push(WindowItemEdit::AppendText(local_index));
                }
            }
            ViewOp::SetStreaming { item_id, streaming } => {
                if let Some(local_index) = self.apply_set_streaming_by_id(item_id, *streaming) {
                    delta.item_edits.push(WindowItemEdit::SetStreaming {
                        local_index,
                        streaming: *streaming,
                    });
                }
            }
            ViewOp::SpliceItems {
                from_index,
                delete_count,
                items,
            } => {
                self.apply_splice(*from_index, *delete_count, items, delta);
            }
            ViewOp::ReplaceSlot { slot } => {
                if self.slots.apply_delta(slot, self.collapse_empty_slot_lists) {
                    let kind = SlotKind::from_delta(slot);
                    if !delta.changed_slots.contains(&kind) {
                        delta.changed_slots.push(kind);
                    }
                }
            }
        }
    }

    fn apply_append_text_by_id(
        &mut self,
        item_id: &TranscriptItemId,
        text_delta: &str,
    ) -> Option<usize> {
        if text_delta.is_empty() {
            return None;
        }

        for (local_index, item) in self.items.iter_mut().enumerate().rev() {
            if item.id() != item_id {
                continue;
            }

            return match item {
                TranscriptItem::AssistantMessage(message) => {
                    message.text.push_str(text_delta);
                    Some(local_index)
                }
                TranscriptItem::Thought(thought) => {
                    thought.text.push_str(text_delta);
                    Some(local_index)
                }
                _ => None,
            };
        }

        None
    }

    fn apply_set_streaming_by_id(
        &mut self,
        item_id: &TranscriptItemId,
        streaming: bool,
    ) -> Option<usize> {
        for (local_index, item) in self.items.iter_mut().enumerate().rev() {
            if item.id() != item_id {
                continue;
            }

            return match item {
                TranscriptItem::AssistantMessage(message) if message.streaming != streaming => {
                    message.streaming = streaming;
                    Some(local_index)
                }
                TranscriptItem::Thought(thought) if thought.streaming != streaming => {
                    thought.streaming = streaming;
                    Some(local_index)
                }
                _ => None,
            };
        }

        None
    }

    fn apply_splice(
        &mut self,
        from_index: usize,
        delete_count: usize,
        inserted: &[TranscriptItem],
        delta: &mut WindowDelta,
    ) {
        let old_total = self.total_items;
        let clamped_from = from_index.min(old_total);
        let clamped_delete = delete_count.min(old_total.saturating_sub(clamped_from));

        if clamped_delete == 0 && inserted.is_empty() {
            return;
        }

        let splice_end = clamped_from + clamped_delete;
        let window_start = self.first_seq;
        let window_end = self.end_seq();
        let new_total = (old_total - clamped_delete).saturating_add(inserted.len());

        // Case 3: Full replacement deletes every existing item in a non-empty stream.
        if old_total > 0 && clamped_from == 0 && clamped_delete == old_total {
            self.items = inserted.to_vec();
            self.first_seq = 0;
            self.total_items = self.items.len();
            self.bump_epoch();
            delta.epoch_bumped = true;
            delta.item_edits.push(WindowItemEdit::ResetAll {
                new_len: self.items.len(),
            });

            return;
        }

        // Case 1: Edit occurs strictly before the loaded window start.
        if clamped_from < window_start && splice_end <= window_start {
            self.first_seq = (window_start - clamped_delete).saturating_add(inserted.len());
            self.total_items = new_total;
            let shift_delta = inserted.len() as isize - clamped_delete as isize;
            delta
                .item_edits
                .push(WindowItemEdit::ShiftedBefore { delta: shift_delta });

            return;
        }

        // Case 2: Edit lies strictly past the loaded window end.
        if clamped_from > window_end {
            self.total_items = new_total;
            return;
        }

        // Case 4: Partial overlap across the loaded window start.
        if clamped_from < window_start {
            let deleted_before = window_start - clamped_from;
            let local_end = splice_end.min(window_end) - window_start;
            let inserted_before = inserted.len().min(deleted_before);
            let items_to_insert = &inserted[inserted_before..];

            self.items
                .splice(0..local_end, items_to_insert.iter().cloned());
            self.first_seq = clamped_from.saturating_add(inserted_before);
            self.total_items = new_total;
            self.bump_epoch();
            delta.epoch_bumped = true;

            delta.item_edits.push(WindowItemEdit::Splice {
                local_start: 0,
                removed_count: local_end,
                inserted_count: items_to_insert.len(),
            });

            return;
        }

        // Case 5: Interior or tail splice within the loaded window.
        let local_start = clamped_from - window_start;
        let local_end = splice_end.min(window_end) - window_start;
        let removed_count = local_end - local_start;

        self.items
            .splice(local_start..local_end, inserted.iter().cloned());
        self.total_items = new_total;

        delta.item_edits.push(WindowItemEdit::Splice {
            local_start,
            removed_count,
            inserted_count: inserted.len(),
        });
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, TranscriptItemId};
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatDelta, ChatPhase, ThoughtItem, TranscriptItem, ViewOp,
        ViewSlotDelta, ViewSlots,
    };

    use super::{DeltaApplyResult, SlotKind, WindowItemEdit};
    use crate::history::{InitialTranscriptWindow, TranscriptStreamKey, TranscriptWindow};

    fn assistant(id: &str, text: &str, streaming: bool) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn: 1,
            text: text.to_string(),
            text_bytes: None,
            text_omitted: false,
            images: None,
            async_questions: None,
            streaming,
            created_at_ms: 100,
        }))
    }

    fn thought(id: &str, text: &str, streaming: bool) -> TranscriptItem {
        TranscriptItem::Thought(Box::new(ThoughtItem {
            id: TranscriptItemId::from(id),
            turn: 1,
            text: text.to_string(),
            text_bytes: None,
            text_omitted: false,
            streaming,
            created_at_ms: 101,
        }))
    }

    fn make_delta(chat_id: &ChatId, from: u64, to: u64, ops: Vec<ViewOp>) -> ChatDelta {
        ChatDelta {
            chat_id: chat_id.clone(),
            from_revision: from,
            to_revision: to,
            ops,
        }
    }

    fn assert_window_invariants(window: &TranscriptWindow) {
        assert!(window.first_seq() + window.items().len() <= window.total_items());
        assert_eq!(window.is_complete_prefix(), window.first_seq() == 0);
        assert_eq!(window.has_older_items(), window.first_seq() > 0);
    }

    #[test]
    fn validates_chat_mismatch_stale_revision_and_revision_gap() {
        let chat_id = ChatId::from("chat-patch");

        let mut window = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedComplete(vec![assistant("a0", "hi", true)]),
            false,
        );
        window.bump_revision();
        window.bump_revision();
        assert_eq!(window.revision(), 2);

        let wrong_chat = make_delta(&ChatId::from("other"), 2, 3, Vec::new());
        assert_eq!(
            window.apply_delta(&wrong_chat),
            DeltaApplyResult::ChatMismatch
        );

        let stale = make_delta(&chat_id, 1, 2, Vec::new());
        assert_eq!(window.apply_delta(&stale), DeltaApplyResult::StaleIgnored);

        let gap = make_delta(&chat_id, 3, 4, Vec::new());

        assert_eq!(
            window.apply_delta(&gap),
            DeltaApplyResult::RevisionGap {
                expected: 2,
                got: 3,
            }
        );
    }

    #[test]
    fn applies_streaming_ops_and_slot_deltas() {
        let chat_id = ChatId::from("chat-stream");

        let mut window = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 5,
                total_items: 7,
                items: vec![thought("t5", "plan", true), assistant("a6", "hel", true)],
            },
            true,
        );

        let patch = make_delta(
            &chat_id,
            0,
            1,
            vec![
                ViewOp::AppendText {
                    item_id: TranscriptItemId::from("t5"),
                    delta: "ning".to_string(),
                },
                ViewOp::SetStreaming {
                    item_id: TranscriptItemId::from("t5"),
                    streaming: false,
                },
                ViewOp::AppendText {
                    item_id: TranscriptItemId::from("a6"),
                    delta: "lo".to_string(),
                },
                ViewOp::SetStreaming {
                    item_id: TranscriptItemId::from("a6"),
                    streaming: false,
                },
                ViewOp::ReplaceSlot {
                    slot: ViewSlotDelta::Phase(ChatPhase::Ready),
                },
                ViewOp::ReplaceSlot {
                    slot: ViewSlotDelta::Title("Summary".to_string()),
                },
                ViewOp::ReplaceSlot {
                    slot: ViewSlotDelta::QueuedPrompts(Vec::new()),
                },
            ],
        );

        let DeltaApplyResult::Applied(delta) = window.apply_delta(&patch) else {
            panic!("expected applied patch");
        };

        assert!(!delta.epoch_bumped);
        assert_eq!(window.revision(), 1);
        assert_eq!(
            delta.item_edits,
            vec![
                WindowItemEdit::AppendText(0),
                WindowItemEdit::SetStreaming {
                    local_index: 0,
                    streaming: false,
                },
                WindowItemEdit::AppendText(1),
                WindowItemEdit::SetStreaming {
                    local_index: 1,
                    streaming: false,
                },
            ]
        );
        assert_eq!(delta.changed_slots, vec![SlotKind::Phase, SlotKind::Title]);
        assert_eq!(window.slots().phase, ChatPhase::Ready);
        assert_eq!(window.slots().title, "Summary");
        assert_eq!(window.slots().queued_prompts, None);

        match &window.items()[1] {
            TranscriptItem::AssistantMessage(msg) => {
                assert_eq!(msg.text, "hello");
                assert!(!msg.streaming);
            }
            other => panic!("expected assistant message, got {other:?}"),
        }

        assert_window_invariants(&window);
    }

    #[test]
    fn splice_handles_all_five_boundary_cases() {
        let chat_id = ChatId::from("chat-splice");

        // Case 1: Strictly before window start shifts first_seq and total_items.
        let mut w1 = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 10,
                total_items: 13,
                items: vec![
                    assistant("m10", "10", false),
                    assistant("m11", "11", false),
                    assistant("m12", "12", false),
                ],
            },
            false,
        );

        let p1 = make_delta(
            &chat_id,
            0,
            1,
            vec![ViewOp::SpliceItems {
                from_index: 2,
                delete_count: 3,
                items: vec![assistant("n0", "new", false)],
            }],
        );

        let DeltaApplyResult::Applied(d1) = w1.apply_delta(&p1) else {
            panic!("expected applied");
        };

        assert!(!d1.epoch_bumped);
        assert_eq!(w1.epoch(), 0);
        assert_eq!(w1.first_seq(), 8);
        assert_eq!(w1.total_items(), 11);
        assert_eq!(w1.items().len(), 3);
        assert_eq!(
            d1.item_edits,
            vec![WindowItemEdit::ShiftedBefore { delta: -2 }]
        );
        assert_window_invariants(&w1);

        // Case 2: Strictly past window end updates total_items only.
        let mut w2 = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 5,
                total_items: 15,
                items: vec![assistant("m5", "5", false), assistant("m6", "6", false)],
            },
            false,
        );

        let p2 = make_delta(
            &chat_id,
            0,
            1,
            vec![ViewOp::SpliceItems {
                from_index: 10,
                delete_count: 2,
                items: vec![
                    assistant("x0", "0", false),
                    assistant("x1", "1", false),
                    assistant("x2", "2", false),
                ],
            }],
        );

        let DeltaApplyResult::Applied(d2) = w2.apply_delta(&p2) else {
            panic!("expected applied");
        };

        assert!(!d2.epoch_bumped);
        assert!(d2.item_edits.is_empty());
        assert_eq!(w2.first_seq(), 5);
        assert_eq!(w2.items().len(), 2);
        assert_eq!(w2.total_items(), 16);
        assert_window_invariants(&w2);

        // Case 3: Full replacement on a partial window resets first_seq = 0 and bumps epoch.
        let mut w3 = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 8,
                total_items: 10,
                items: vec![assistant("m8", "8", false), assistant("m9", "9", false)],
            },
            false,
        );

        let p3 = make_delta(
            &chat_id,
            0,
            1,
            vec![ViewOp::SpliceItems {
                from_index: 0,
                delete_count: 10,
                items: vec![assistant("fresh", "fresh", false)],
            }],
        );

        let DeltaApplyResult::Applied(d3) = w3.apply_delta(&p3) else {
            panic!("expected applied");
        };

        assert!(d3.epoch_bumped);
        assert_eq!(w3.epoch(), 1);
        assert_eq!(w3.first_seq(), 0);
        assert_eq!(w3.total_items(), 1);
        assert_eq!(w3.items().len(), 1);
        assert_eq!(w3.items()[0].id().as_str(), "fresh");
        assert_eq!(d3.item_edits, vec![WindowItemEdit::ResetAll { new_len: 1 }]);
        assert_window_invariants(&w3);

        // Case 4: Partial overlap at window start trims inserted items and bumps epoch.
        let mut w4 = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 10,
                total_items: 14,
                items: vec![
                    assistant("m10", "10", false),
                    assistant("m11", "11", false),
                    assistant("m12", "12", false),
                    assistant("m13", "13", false),
                ],
            },
            false,
        );

        let p4 = make_delta(
            &chat_id,
            0,
            1,
            vec![ViewOp::SpliceItems {
                from_index: 8,
                delete_count: 4,
                items: vec![
                    assistant("i0", "0", false),
                    assistant("i1", "1", false),
                    assistant("i2", "2", false),
                ],
            }],
        );

        let DeltaApplyResult::Applied(d4) = w4.apply_delta(&p4) else {
            panic!("expected applied");
        };

        assert!(d4.epoch_bumped);
        assert_eq!(w4.epoch(), 1);
        assert_eq!(w4.first_seq(), 10);
        assert_eq!(w4.total_items(), 13);
        assert_eq!(w4.items().len(), 3);
        assert_eq!(w4.items()[0].id().as_str(), "i2");
        assert_eq!(w4.items()[1].id().as_str(), "m12");
        assert_eq!(w4.items()[2].id().as_str(), "m13");
        assert_eq!(
            d4.item_edits,
            vec![WindowItemEdit::Splice {
                local_start: 0,
                removed_count: 2,
                inserted_count: 1,
            }]
        );

        assert_window_invariants(&w4);

        // Case 4b: Overlap truncation with empty insertion moves first_seq left and clears head.
        let mut w4b = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 10,
                total_items: 12,
                items: vec![assistant("m10", "10", false), assistant("m11", "11", false)],
            },
            false,
        );

        let p4b = make_delta(
            &chat_id,
            0,
            1,
            vec![ViewOp::SpliceItems {
                from_index: 7,
                delete_count: 5,
                items: Vec::new(),
            }],
        );

        let DeltaApplyResult::Applied(d4b) = w4b.apply_delta(&p4b) else {
            panic!("expected applied");
        };

        assert!(d4b.epoch_bumped);
        assert_eq!(w4b.first_seq(), 7);
        assert_eq!(w4b.total_items(), 7);
        assert!(w4b.items().is_empty());
        assert_window_invariants(&w4b);

        // Case 5: Interior/tail splice updates items in place without bumping epoch.
        let mut w5 = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(chat_id.clone()),
            ViewSlots::default(),
            InitialTranscriptWindow::Empty,
            false,
        );

        let p5a = make_delta(
            &chat_id,
            0,
            1,
            vec![ViewOp::SpliceItems {
                from_index: 0,
                delete_count: 0,
                items: vec![assistant("a0", "first", false)],
            }],
        );

        let DeltaApplyResult::Applied(d5a) = w5.apply_delta(&p5a) else {
            panic!("expected applied");
        };

        assert!(!d5a.epoch_bumped);
        assert_eq!(w5.epoch(), 0);
        assert_eq!(
            d5a.item_edits,
            vec![WindowItemEdit::Splice {
                local_start: 0,
                removed_count: 0,
                inserted_count: 1,
            }]
        );

        assert_window_invariants(&w5);

        let p5b = make_delta(
            &chat_id,
            1,
            2,
            vec![ViewOp::SpliceItems {
                from_index: 1,
                delete_count: 0,
                items: vec![assistant("a1", "second", false)],
            }],
        );

        let DeltaApplyResult::Applied(d5b) = w5.apply_delta(&p5b) else {
            panic!("expected applied");
        };

        assert!(!d5b.epoch_bumped);
        assert_eq!(w5.total_items(), 2);
        assert_eq!(w5.items().len(), 2);
        assert_eq!(
            d5b.item_edits,
            vec![WindowItemEdit::Splice {
                local_start: 1,
                removed_count: 0,
                inserted_count: 1,
            }]
        );

        assert_window_invariants(&w5);
    }
}
