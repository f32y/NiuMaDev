use std::collections::BTreeSet;
use std::mem;

use nmd_protocol::chat::TranscriptItem;

use crate::history::window::{InitialTranscriptWindow, TranscriptWindow};

/// Minimal persistence action derived from dirty [`TranscriptWindow`] mutations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersistencePlan {
    NoChange,
    FullReplace(Vec<TranscriptItem>),
    Incremental {
        truncate_from_seq: Option<usize>,
        upserts: Vec<(usize, TranscriptItem)>,
    },
}

impl PersistencePlan {
    pub fn is_no_change(&self) -> bool {
        matches!(self, Self::NoChange)
    }
}

/// Tracks dirty transcript mutations in absolute sequence coordinates.
///
/// Guarantees that [`PersistencePlan::FullReplace`] is emitted only when
/// `window.is_complete_prefix()` (`first_seq == 0`). On partial windows, even a full-window
/// rewrite degrades to [`PersistencePlan::Incremental`] anchored at `first_seq` so persisted
/// history prior to `first_seq` is never deleted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersistenceTracker {
    rewrite_loaded_window: bool,
    truncate_from_abs_seq: Option<usize>,
    dirty_abs_seqs: BTreeSet<usize>,
}

impl PersistenceTracker {
    pub fn new_dirty_full() -> Self {
        Self {
            rewrite_loaded_window: true,
            truncate_from_abs_seq: None,
            dirty_abs_seqs: BTreeSet::new(),
        }
    }

    pub fn from_initial(initial: &InitialTranscriptWindow) -> Self {
        match initial {
            InitialTranscriptWindow::CompleteUnpersisted(items) if !items.is_empty() => {
                Self::new_dirty_full()
            }
            InitialTranscriptWindow::Empty
            | InitialTranscriptWindow::CompleteUnpersisted(_)
            | InitialTranscriptWindow::PersistedComplete(_)
            | InitialTranscriptWindow::PersistedTail { .. } => Self::default(),
        }
    }

    pub fn mark_clean(&mut self) {
        self.rewrite_loaded_window = false;
        self.truncate_from_abs_seq = None;
        self.dirty_abs_seqs.clear();
    }

    pub fn mark_upsert(&mut self, abs_seq: usize) {
        if !self.rewrite_loaded_window {
            self.dirty_abs_seqs.insert(abs_seq);
        }
    }

    pub fn mark_truncate(&mut self, abs_seq: usize) {
        self.truncate_from_abs_seq = Some(
            self.truncate_from_abs_seq
                .map_or(abs_seq, |prev| prev.min(abs_seq)),
        );
        self.dirty_abs_seqs.retain(|&seq| seq < abs_seq);
    }

    pub fn mark_rewrite_loaded_window(&mut self) {
        self.rewrite_loaded_window = true;
        self.dirty_abs_seqs.clear();
    }

    pub fn has_pending_changes(&self) -> bool {
        self.rewrite_loaded_window
            || self.truncate_from_abs_seq.is_some()
            || !self.dirty_abs_seqs.is_empty()
    }

    /// Extracts the minimal [`PersistencePlan`] for `window` and resets dirty tracking.
    pub fn take_plan(&mut self, window: &TranscriptWindow) -> PersistencePlan {
        if self.rewrite_loaded_window {
            self.rewrite_loaded_window = false;
            let prev_truncate = self.truncate_from_abs_seq.take();
            self.dirty_abs_seqs.clear();

            if window.is_complete_prefix() {
                return PersistencePlan::FullReplace(window.items().to_vec());
            }

            let truncate_from =
                prev_truncate.map_or(window.first_seq(), |prev| prev.min(window.first_seq()));

            let upserts = window
                .items()
                .iter()
                .enumerate()
                .map(|(local_idx, item)| (window.local_to_abs_seq(local_idx), item.clone()))
                .collect();

            return PersistencePlan::Incremental {
                truncate_from_seq: Some(truncate_from),
                upserts,
            };
        }

        let truncate_from_seq = self.truncate_from_abs_seq.take();
        let dirty_abs_seqs = mem::take(&mut self.dirty_abs_seqs);

        if truncate_from_seq.is_none() && dirty_abs_seqs.is_empty() {
            return PersistencePlan::NoChange;
        }

        let mut upserts = Vec::with_capacity(dirty_abs_seqs.len());

        for abs_seq in dirty_abs_seqs {
            if let Some(item) = window.get_abs(abs_seq) {
                upserts.push((abs_seq, item.clone()));
            }
        }

        if truncate_from_seq.is_none() && upserts.is_empty() {
            return PersistencePlan::NoChange;
        }

        PersistencePlan::Incremental {
            truncate_from_seq,
            upserts,
        }
    }

    /// Merges a failed [`PersistencePlan`] back into dirty tracking without escalating a partial
    /// window into a full replacement.
    pub fn restore_failed_plan(&mut self, plan: PersistencePlan, window: &TranscriptWindow) {
        match plan {
            PersistencePlan::NoChange => {}
            PersistencePlan::FullReplace(_) => {
                self.mark_rewrite_loaded_window();
            }
            PersistencePlan::Incremental {
                truncate_from_seq,
                upserts,
            } => {
                if let Some(from_seq) = truncate_from_seq {
                    self.truncate_from_abs_seq = Some(
                        self.truncate_from_abs_seq
                            .map_or(from_seq, |prev| prev.min(from_seq)),
                    );
                }

                if !self.rewrite_loaded_window {
                    for (abs_seq, _) in upserts {
                        if window.abs_seq_to_local(abs_seq).is_some() {
                            self.dirty_abs_seqs.insert(abs_seq);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, TranscriptItemId};
    use nmd_protocol::chat::{AssistantMessageItem, TranscriptItem, UserMessageItem, ViewSlots};

    use super::{PersistencePlan, PersistenceTracker};
    use crate::history::{InitialTranscriptWindow, TranscriptStreamKey, TranscriptWindow};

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
            streaming: false,
            created_at_ms: u64::from(turn) * 10 + 1,
        }))
    }

    #[test]
    fn partial_window_never_emits_full_replace_even_on_rewrite_or_failure() {
        let mut window = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(ChatId::from("chat-partial")),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 10,
                total_items: 12,
                items: vec![
                    user_item("m10", 5, "ten"),
                    assistant_item("m11", 5, "eleven"),
                ],
            },
            false,
        );

        let mut tracker = PersistenceTracker::default();
        assert!(!tracker.has_pending_changes());
        assert!(tracker.take_plan(&window).is_no_change());

        // Even rewrite_loaded_window on a partial window emits Incremental anchored at first_seq.
        tracker.mark_rewrite_loaded_window();
        assert!(tracker.has_pending_changes());
        let plan = tracker.take_plan(&window);
        assert!(!tracker.has_pending_changes());

        assert_eq!(
            plan,
            PersistencePlan::Incremental {
                truncate_from_seq: Some(10),
                upserts: vec![
                    (10, user_item("m10", 5, "ten")),
                    (11, assistant_item("m11", 5, "eleven")),
                ],
            }
        );

        // Restoring a failed incremental plan plus concurrent mutations preserves both cleanly.
        let pushed_seq = window.push_item(user_item("m12", 6, "twelve"));
        tracker.mark_upsert(pushed_seq);
        tracker.restore_failed_plan(plan, &window);

        let retry = tracker.take_plan(&window);

        assert_eq!(
            retry,
            PersistencePlan::Incremental {
                truncate_from_seq: Some(10),
                upserts: vec![
                    (10, user_item("m10", 5, "ten")),
                    (11, assistant_item("m11", 5, "eleven")),
                    (12, user_item("m12", 6, "twelve")),
                ],
            }
        );

        // Even if a FullReplace plan were restored onto a partial window, it degrades safely.
        tracker.restore_failed_plan(PersistencePlan::FullReplace(Vec::new()), &window);

        assert!(matches!(
            tracker.take_plan(&window),
            PersistencePlan::Incremental {
                truncate_from_seq: Some(10),
                ..
            }
        ));
    }

    #[test]
    fn complete_window_tracks_full_replace_incremental_truncate_and_restore() {
        let initial = InitialTranscriptWindow::CompleteUnpersisted(vec![
            user_item("u1", 1, "one"),
            assistant_item("a1", 1, "two"),
        ]);
        let mut tracker = PersistenceTracker::from_initial(&initial);

        let mut window = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(ChatId::from("chat-full")),
            ViewSlots::default(),
            initial,
            false,
        );

        assert!(tracker.has_pending_changes());
        let first = tracker.take_plan(&window);
        assert!(matches!(first, PersistencePlan::FullReplace(ref items) if items.len() == 2));
        assert!(!tracker.has_pending_changes());

        // Restoring failed FullReplace keeps full replace on complete prefix.
        let seq2 = window.push_item(user_item("u2", 2, "three"));
        tracker.mark_upsert(seq2);
        tracker.restore_failed_plan(first, &window);
        assert!(matches!(
            tracker.take_plan(&window),
            PersistencePlan::FullReplace(ref items) if items.len() == 3
        ));

        // Incremental upsert + truncate.
        window.replace_local_item(0, user_item("u1", 1, "one-edited"));
        tracker.mark_upsert(0);
        window.truncate_from_abs(2);
        tracker.mark_truncate(2);
        let seq_new = window.push_item(user_item("u2b", 2, "rewound"));
        tracker.mark_upsert(seq_new);

        let delta = tracker.take_plan(&window);

        assert_eq!(
            delta,
            PersistencePlan::Incremental {
                truncate_from_seq: Some(2),
                upserts: vec![
                    (0, user_item("u1", 1, "one-edited")),
                    (2, user_item("u2b", 2, "rewound")),
                ],
            }
        );

        // If a concurrent earlier truncate drops seq 2 before delta failure restore, restore
        // keeps the earlier truncate and skips deleted seq 2.
        window.truncate_from_abs(1);
        tracker.mark_truncate(1);
        tracker.restore_failed_plan(delta, &window);

        assert_eq!(
            tracker.take_plan(&window),
            PersistencePlan::Incremental {
                truncate_from_seq: Some(1),
                upserts: vec![(0, user_item("u1", 1, "one-edited"))],
            }
        );
    }

    #[test]
    fn cross_boundary_truncate_before_rewrite_preserves_earlier_truncate_watermark() {
        let mut window = TranscriptWindow::from_initial(
            TranscriptStreamKey::Main(ChatId::from("chat-cross")),
            ViewSlots::default(),
            InitialTranscriptWindow::PersistedTail {
                first_seq: 10,
                total_items: 12,
                items: vec![
                    user_item("m10", 5, "ten"),
                    assistant_item("m11", 5, "eleven"),
                ],
            },
            false,
        );

        let mut tracker = PersistenceTracker::default();
        tracker.mark_rewrite_loaded_window();
        window.truncate_from_abs(4);
        tracker.mark_truncate(4);

        assert_eq!(
            tracker.take_plan(&window),
            PersistencePlan::Incremental {
                truncate_from_seq: Some(4),
                upserts: Vec::new(),
            }
        );
    }
}
