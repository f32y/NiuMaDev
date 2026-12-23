use nmd_protocol::chat::{
    ChatPatch, ChatSnapshot, TranscriptItem, ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchApplyOutcome {
    Applied,
    StaleIgnored,
    RevisionGap { expected: u64, got: u64 },
}

/// Client-side state replica maintaining a windowed `ChatSnapshot` updated by `ChatPatch`es.
#[derive(Clone, Debug)]
pub struct ChatViewReplica {
    snapshot: ChatSnapshot,
}

impl ChatViewReplica {
    pub fn from_snapshot(snapshot: ChatSnapshot) -> Self {
        Self { snapshot }
    }

    pub fn snapshot(&self) -> &ChatSnapshot {
        &self.snapshot
    }

    pub fn revision(&self) -> u64 {
        self.snapshot.cursor.revision
    }

    pub fn cursor(&self) -> ViewCursor {
        self.snapshot.cursor
    }

    pub fn items(&self) -> &[TranscriptItem] {
        &self.snapshot.items
    }

    pub fn slots(&self) -> &ViewSlots {
        &self.snapshot.slots
    }

    pub fn has_older_items(&self) -> bool {
        self.snapshot.cursor.start_index > 0
    }

    /// Applies an incremental patch, returning `RevisionGap` when the client must resync.
    pub fn apply_patch(&mut self, patch: &ChatPatch) -> PatchApplyOutcome {
        let current = self.snapshot.cursor.revision;

        if patch.to_revision <= current {
            return PatchApplyOutcome::StaleIgnored;
        }

        if patch.from_revision != current {
            return PatchApplyOutcome::RevisionGap {
                expected: current,
                got: patch.from_revision,
            };
        }

        for op in &patch.ops {
            self.apply_op(op);
        }

        self.snapshot.cursor.revision = patch.to_revision;

        PatchApplyOutcome::Applied
    }

    /// Prepends an older page fetched via `chat.load_page` ahead of the current window.
    pub fn prepend_older_page(&mut self, page: ChatSnapshot) {
        if page.items.is_empty() {
            self.snapshot.cursor.start_index = self
                .snapshot
                .cursor
                .start_index
                .min(page.cursor.start_index);

            return;
        }

        let current_start = self.snapshot.cursor.start_index;

        if page.cursor.start_index >= current_start {
            return;
        }

        let keep_count = current_start
            .saturating_sub(page.cursor.start_index)
            .min(page.items.len());

        let mut merged = Vec::with_capacity(keep_count + self.snapshot.items.len());

        merged.extend_from_slice(&page.items[..keep_count]);
        merged.append(&mut self.snapshot.items);

        self.snapshot.items = merged;
        self.snapshot.cursor.start_index = page.cursor.start_index;

        self.snapshot.cursor.end_index =
            self.snapshot.cursor.start_index + self.snapshot.items.len();

        self.snapshot.cursor.total_items = self
            .snapshot
            .cursor
            .total_items
            .max(page.cursor.total_items);
    }

    fn apply_op(&mut self, op: &ViewOp) {
        match op {
            ViewOp::AppendText { item_id, delta } => {
                for item in self.snapshot.items.iter_mut().rev() {
                    if item.id() != item_id {
                        continue;
                    }

                    match item {
                        TranscriptItem::AssistantMessage(msg) => msg.text.push_str(delta),
                        TranscriptItem::Thought(thought) => thought.text.push_str(delta),
                        _ => {}
                    }

                    break;
                }
            }
            ViewOp::SetStreaming { item_id, streaming } => {
                for item in self.snapshot.items.iter_mut().rev() {
                    if item.id() != item_id {
                        continue;
                    }

                    match item {
                        TranscriptItem::AssistantMessage(msg) => msg.streaming = *streaming,
                        TranscriptItem::Thought(thought) => thought.streaming = *streaming,
                        _ => {}
                    }

                    break;
                }
            }
            ViewOp::SpliceItems {
                from_index,
                delete_count,
                items,
            } => {
                self.apply_splice(*from_index, *delete_count, items);
            }
            ViewOp::ReplaceSlot { slot } => {
                apply_slot_patch(&mut self.snapshot.slots, slot);
            }
        }
    }

    fn apply_splice(
        &mut self,
        from_index: usize,
        delete_count: usize,
        inserted: &[TranscriptItem],
    ) {
        let old_total = self.snapshot.cursor.total_items;
        let clamped_from = from_index.min(old_total);
        let clamped_delete = delete_count.min(old_total.saturating_sub(clamped_from));
        let splice_end = clamped_from + clamped_delete;
        let window_start = self.snapshot.cursor.start_index;
        let window_end = window_start + self.snapshot.items.len();
        let delta = inserted.len() as isize - clamped_delete as isize;
        let new_total = (old_total as isize + delta).max(0) as usize;

        if splice_end <= window_start {
            // Edit occurred strictly before the loaded window: shift window indices only.
            self.snapshot.cursor.start_index = (window_start as isize + delta).max(0) as usize;

            self.snapshot.cursor.end_index =
                self.snapshot.cursor.start_index + self.snapshot.items.len();

            self.snapshot.cursor.total_items = new_total;

            return;
        }

        if clamped_from > window_end {
            // Edit lies past the loaded window; update total item count only.
            self.snapshot.cursor.total_items = new_total;

            return;
        }

        let local_start = clamped_from.saturating_sub(window_start);
        let local_end = splice_end.min(window_end).saturating_sub(window_start);

        let items_to_insert = if clamped_from < window_start {
            let skip = window_start - clamped_from;

            if skip < inserted.len() {
                &inserted[skip..]
            } else {
                &[]
            }
        } else {
            inserted
        };

        self.snapshot
            .items
            .splice(local_start..local_end, items_to_insert.iter().cloned());

        if clamped_from < window_start {
            let deleted_before = window_start - clamped_from;
            let inserted_before = inserted.len().min(deleted_before);

            self.snapshot.cursor.start_index = window_start - deleted_before + inserted_before;
        }

        self.snapshot.cursor.end_index =
            self.snapshot.cursor.start_index + self.snapshot.items.len();

        self.snapshot.cursor.total_items = new_total;
    }
}

fn apply_slot_patch(slots: &mut ViewSlots, patch: &ViewSlotPatch) {
    match patch {
        ViewSlotPatch::Phase(phase) => slots.phase = *phase,
        ViewSlotPatch::Title(title) => slots.title = title.clone(),
        ViewSlotPatch::ConfigOptions(options) => slots.config_options = options.clone(),
        ViewSlotPatch::Commands(commands) => slots.commands = commands.clone(),
        ViewSlotPatch::Plan(plan) => slots.plan = plan.clone(),
        ViewSlotPatch::PendingPermissions(perms) => slots.pending_permissions = perms.clone(),
        ViewSlotPatch::PendingQuestions(questions) => {
            slots.pending_questions = (!questions.is_empty()).then(|| questions.clone());
        }
        ViewSlotPatch::PendingUrlElicitations(urls) => {
            slots.pending_url_elicitations = (!urls.is_empty()).then(|| urls.clone());
        }
        ViewSlotPatch::Usage(usage) => slots.usage = *usage,
        ViewSlotPatch::ContextComposition(composition) => {
            slots.context_composition = composition.clone();
        }
        ViewSlotPatch::SessionStats(stats) => slots.session_stats = *stats,
        ViewSlotPatch::TurnMetrics(metrics) => slots.turn_metrics = metrics.clone(),
        ViewSlotPatch::LastError(err) => slots.last_error = err.clone(),
        ViewSlotPatch::SupportsImages(supported) => slots.supports_images = Some(*supported),
        ViewSlotPatch::QueuedPrompts(items) => {
            slots.queued_prompts = (!items.is_empty()).then(|| items.clone());
        }
        ViewSlotPatch::QueuePausedReason(reason) => slots.queue_paused_reason = *reason,
        ViewSlotPatch::SteeringMode(mode) => slots.steering_mode = Some(*mode),
        ViewSlotPatch::ActiveTurnStartedAtMs(ts) => slots.active_turn_started_at_ms = *ts,
        ViewSlotPatch::LastModelActivityAtMs(ts) => slots.last_model_activity_at_ms = *ts,
        ViewSlotPatch::Subagents(subagents) => {
            slots.subagents = (!subagents.is_empty()).then(|| subagents.clone());
        }
        ViewSlotPatch::BackgroundTasks(tasks) => {
            slots.background_tasks = (!tasks.is_empty()).then(|| tasks.clone());
        }
        ViewSlotPatch::LatestPlanArtifact(artifact) => {
            slots.latest_plan_artifact = artifact.clone();
        }
        ViewSlotPatch::CanBackgroundTools(can) => slots.can_background_tools = Some(*can),
        ViewSlotPatch::RewindCapabilities(caps) => slots.rewind_capabilities = Some(*caps),
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, TranscriptItemId};
    use nmd_protocol::chat::{AssistantMessageItem, ChatPhase};

    use super::*;

    fn assistant_item(id: &str, turn: u32, text: &str, streaming: bool) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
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

        let stale = ChatPatch {
            chat_id: ChatId::from("c-1"),
            from_revision: 4,
            to_revision: 5,
            ops: Vec::new(),
        };

        assert_eq!(replica.apply_patch(&stale), PatchApplyOutcome::StaleIgnored);

        let gap = ChatPatch {
            chat_id: ChatId::from("c-1"),
            from_revision: 6,
            to_revision: 7,
            ops: Vec::new(),
        };

        assert_eq!(
            replica.apply_patch(&gap),
            PatchApplyOutcome::RevisionGap {
                expected: 5,
                got: 6
            }
        );

        let patch = ChatPatch {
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
                    slot: ViewSlotPatch::Phase(ChatPhase::Ready),
                },
                ViewOp::SpliceItems {
                    from_index: 3,
                    delete_count: 0,
                    items: vec![assistant_item("m-3", 3, "Next", false)],
                },
            ],
        };

        assert_eq!(replica.apply_patch(&patch), PatchApplyOutcome::Applied);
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

        replica.prepend_older_page(older);

        assert_eq!(replica.cursor().start_index, 0);
        assert_eq!(replica.cursor().end_index, 4);
        assert_eq!(replica.items().len(), 4);
        assert!(!replica.has_older_items());
    }
}
