use std::collections::{BTreeMap, HashMap};
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nmd_base::format::truncate_chars_plain;
use nmd_base::id::{ChatId, SubagentId, TranscriptItemId};
use nmd_chat_core::{InitialTranscriptWindow, PersistencePlan, TranscriptStreamKey};
use nmd_protocol::chat::{
    BlobRef, ChatPhase, ChatSnapshot, SubagentStatus, SubagentStreamEvent, SubagentSummary,
    SubagentViewSnapshot, ToolCallStatus, TranscriptItem, UserMessageItem, ViewCursor,
    ViewSlotPatch, ViewSlots,
};
use nmd_storage::records::StoredSubagentRecord;
use nmd_storage::{DbRead, DbWrite, StorageError, TranscriptStorageTarget};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::active_chat::initial_window_from_page;
use crate::agent_client::{LoadedSubagentHistory, SubagentDelta, TranscriptEvent};
use crate::time::now_ms;
use crate::transcript_reducer::TranscriptReducer;
use crate::view_publisher::{DEFAULT_COALESCE_MS, DEFAULT_PAGE_SIZE, ViewPublisherConfig};

pub const MAX_TRACKED_SUBAGENTS: usize = 128;
pub const MAX_HOT_SUBAGENT_STREAMS: usize = 8;
pub const MAX_SUBAGENT_PREVIEW_CHARS: usize = 4_000;
pub(crate) const MAX_HYDRATED_SUBAGENT_ITEMS: usize = 5_000;
const SUBAGENT_STREAM_BROADCAST_CAPACITY: usize = 256;

const SUBAGENT_PUBLISHER_CONFIG: ViewPublisherConfig = ViewPublisherConfig {
    coalesce_ms: DEFAULT_COALESCE_MS,
    max_patch_log: 100,
    max_patch_log_bytes: 512 * 1024,
    default_page_size: DEFAULT_PAGE_SIZE,
};

/// Result of attempting to rehydrate a cold subagent transcript tail from SQLite.
pub(crate) enum SubagentRehydration {
    NotNeeded,
    Loaded(InitialTranscriptWindow),
    Failed,
}

/// RAII handle guarding a live UI subscription to a subagent stream.
///
/// Dropping this handle automatically decrements the subagent's active subscriber counter so
/// idle terminal streams become eligible for LRU eviction without manual detach calls.
pub struct SubagentStreamHandle {
    subagent_id: SubagentId,
    subscribers: Option<Arc<AtomicUsize>>,
    receiver: Option<broadcast::Receiver<SubagentStreamEvent>>,
}

impl SubagentStreamHandle {
    /// Creates a read-only handle (used when inspecting subagents of a dormant/closed chat from SQLite).
    pub fn read_only(subagent_id: SubagentId) -> Self {
        Self {
            subagent_id,
            subscribers: None,
            receiver: None,
        }
    }

    pub fn subagent_id(&self) -> &SubagentId {
        &self.subagent_id
    }

    pub fn take_receiver(&mut self) -> Option<broadcast::Receiver<SubagentStreamEvent>> {
        self.receiver.take()
    }

    /// Updates the tracked ID in place after a provisional-to-canonical rebind.
    pub fn update_subagent_id(&mut self, next_id: SubagentId) {
        self.subagent_id = next_id;
    }
}

impl Drop for SubagentStreamHandle {
    fn drop(&mut self) {
        if let Some(counter) = &self.subscribers {
            let _ = counter.try_update(Ordering::AcqRel, Ordering::Acquire, |prev| {
                Some(prev.saturating_sub(1))
            });
        }
    }
}

/// Result of looking up an older subagent transcript page in memory.
///
/// When `Dormant` is returned, callers release `ChatCore`'s lock before querying SQLite.
pub enum SubagentPageLookup {
    Hot(Box<ChatSnapshot>),
    Dormant {
        summary: Box<SubagentSummary>,
        min_total_items: usize,
    },
    Missing,
}

/// Loads persisted child transcript window used to rehydrate a cold subagent stream.
///
/// Errors are propagated so callers never hydrate an empty fallback window over persisted history.
pub(crate) fn load_subagent_tail_window(
    db: DbRead<'_>,
    chat_id: &ChatId,
    subagent_id: &SubagentId,
) -> Result<InitialTranscriptWindow, StorageError> {
    let page = db.load_transcript_page(
        TranscriptStorageTarget::Subagent {
            chat_id,
            subagent_id,
        },
        None,
        MAX_HYDRATED_SUBAGENT_ITEMS,
    )?;

    Ok(initial_window_from_page(page))
}

/// Snapshot of dirty subagent state extracted under `ChatCore`'s lock so SQLite writes can run
/// without holding `ChatCore`'s mutex (preserving the `core -> db` lock ordering invariant).
pub struct DirtySubagentPersist {
    pub subagent_id: SubagentId,
    pub summary: SubagentSummary,
    pub persist_meta: bool,
    pub plan: PersistencePlan,
    pub(crate) stream_generation: u64,
}

/// Dirty subagent write that failed during SQLite persistence and needs retry tracking.
pub struct FailedSubagentPersist {
    pub snapshot: DirtySubagentPersist,
    pub meta_failed: bool,
    pub items_failed: bool,
}

/// Persists extracted dirty subagent records to SQLite and returns any failed writes so callers
/// can restore dirty tracking or retry queues after releasing `db`.
pub fn persist_dirty_subagents(
    db: &mut DbWrite<'_>,
    chat_id: &ChatId,
    dirty: Vec<DirtySubagentPersist>,
) -> Vec<FailedSubagentPersist> {
    let now = now_ms();
    let mut failed = Vec::new();

    for snapshot in dirty {
        let needs_meta = snapshot.persist_meta || !snapshot.plan.is_no_change();

        let meta_failed = if needs_meta {
            db.upsert_chat_subagent(chat_id, &snapshot.summary, Some(now))
                .is_err()
        } else {
            false
        };

        let items_failed = if snapshot.plan.is_no_change() {
            false
        } else {
            db.apply_persistence_plan(
                TranscriptStorageTarget::Subagent {
                    chat_id,
                    subagent_id: &snapshot.subagent_id,
                },
                &snapshot.plan,
            )
            .is_err()
        };

        if meta_failed || items_failed {
            failed.push(FailedSubagentPersist {
                snapshot,
                meta_failed,
                items_failed,
            });
        }
    }

    failed
}

struct SubagentHotStream {
    reducer: TranscriptReducer,
    subscribers: Arc<AtomicUsize>,
    merged_subscribers: Vec<Arc<AtomicUsize>>,
    last_access_seq: u64,
}

impl SubagentHotStream {
    fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::Acquire)
            + self
                .merged_subscribers
                .iter()
                .map(|counter| counter.load(Ordering::Acquire))
                .sum::<usize>()
    }

    fn absorb_subscribers_from(&mut self, old_stream: &SubagentHotStream) {
        self.prune_drained_merged_subscribers();

        if old_stream.subscribers.load(Ordering::Acquire) > 0 {
            self.merged_subscribers
                .push(Arc::clone(&old_stream.subscribers));
        }

        for counter in &old_stream.merged_subscribers {
            if counter.load(Ordering::Acquire) > 0 {
                self.merged_subscribers.push(Arc::clone(counter));
            }
        }
    }

    fn prune_drained_merged_subscribers(&mut self) {
        self.merged_subscribers
            .retain(|counter| counter.load(Ordering::Acquire) > 0);
    }
}

struct SubagentEntry {
    summary: SubagentSummary,
    stream: Option<SubagentHotStream>,
    stream_generation: u64,
    initial_prompt_seeded: bool,
    history_loaded: bool,
    refresh_on_reopen: bool,
    may_have_persisted_items: bool,
    dirty_meta: bool,
}

impl SubagentEntry {
    fn has_dirty_items(&self) -> bool {
        self.stream
            .as_ref()
            .is_some_and(|stream| stream.reducer.has_pending_persistence())
    }
}

/// Manages all subagents belonging to a single chat, including metadata merging, monotonic
/// status transitions, recursive nesting, bounded hot streams, rebinding, and dirty persistence
/// tracking without performing SQLite I/O under `ChatCore`'s lock.
pub struct SubagentCoordinator {
    chat_id: ChatId,
    entries: HashMap<SubagentId, SubagentEntry>,
    events_tx: broadcast::Sender<SubagentStreamEvent>,
    access_seq: u64,
    pending_evicted_persists: HashMap<SubagentId, DirtySubagentPersist>,
}

impl SubagentCoordinator {
    pub fn new(chat_id: ChatId) -> Self {
        let (events_tx, _) = broadcast::channel(SUBAGENT_STREAM_BROADCAST_CAPACITY);

        Self {
            chat_id,
            entries: HashMap::new(),
            events_tx,
            access_seq: 0,
            pending_evicted_persists: HashMap::new(),
        }
    }

    pub(crate) fn events_sender(&self) -> broadcast::Sender<SubagentStreamEvent> {
        self.events_tx.clone()
    }

    /// Returns true if waking `subagent_id`'s hot stream should first rehydrate persisted items
    /// from SQLite before mutating in-memory subagent state.
    pub fn needs_rehydration(&self, subagent_id: &SubagentId) -> bool {
        self.entries
            .get(subagent_id)
            .is_some_and(|entry| entry.stream.is_none() && entry.may_have_persisted_items)
    }

    /// Returns true if seeding an initial prompt on `subagent_id` requires rehydrating a cold
    /// stream from SQLite first.
    pub fn needs_initial_prompt_rehydration(&self, subagent_id: &SubagentId) -> bool {
        self.entries.get(subagent_id).is_some_and(|entry| {
            !entry.initial_prompt_seeded && entry.stream.is_none() && entry.may_have_persisted_items
        })
    }

    /// Extracts a queued evicted persist for `subagent_id` if the stream is currently cold so
    /// callers can flush it before rehydrating from SQLite.
    pub fn take_pending_evicted_persist_for(
        &mut self,
        subagent_id: &SubagentId,
    ) -> Option<DirtySubagentPersist> {
        if self
            .entries
            .get(subagent_id)
            .is_some_and(|entry| entry.stream.is_some())
        {
            self.pending_evicted_persists.remove(subagent_id);
            return None;
        }

        self.pending_evicted_persists.remove(subagent_id)
    }

    /// Drains dirty snapshots queued by LRU/capacity eviction so callers can flush them to SQLite
    /// after releasing `ChatCore`'s lock.
    pub fn take_pending_evicted_persists(&mut self) -> Vec<DirtySubagentPersist> {
        let drained = mem::take(&mut self.pending_evicted_persists);

        let mut snapshots: Vec<DirtySubagentPersist> = drained
            .into_values()
            .filter(|snapshot| {
                !self
                    .entries
                    .get(&snapshot.subagent_id)
                    .is_some_and(|entry| entry.stream.is_some())
            })
            .collect();

        sort_persists_parent_first(&mut snapshots);

        snapshots
    }

    /// Seeds subagents loaded from SQLite on session open/resume.
    ///
    /// Any persisted `Pending` or `Running` status from a previous process lifetime is downgraded
    /// to `Unknown` with `can_stop = false` so stale spinners do not survive restarts.
    pub fn seed_from_storage(&mut self, records: Vec<StoredSubagentRecord>) {
        for record in records {
            let mut summary = record.summary;

            if summary.status.is_active() {
                summary.status = SubagentStatus::Unknown;
                summary.can_stop = false;
                summary.current_operation = None;
            }

            let id = summary.subagent_id.clone();

            self.entries.insert(
                id,
                SubagentEntry {
                    summary,
                    stream: None,
                    stream_generation: 0,
                    initial_prompt_seeded: true,
                    history_loaded: false,
                    refresh_on_reopen: false,
                    may_have_persisted_items: true,
                    dirty_meta: false,
                },
            );
        }
    }

    pub fn ordered_summaries(&self) -> Vec<SubagentSummary> {
        let mut list: Vec<SubagentSummary> = self
            .entries
            .values()
            .map(|entry| entry.summary.clone())
            .collect();

        list.sort_by(|a, b| {
            a.started_at_ms
                .cmp(&b.started_at_ms)
                .then_with(|| a.subagent_id.as_str().cmp(b.subagent_id.as_str()))
        });

        list
    }

    pub fn get_summary(&self, subagent_id: &SubagentId) -> Option<SubagentSummary> {
        self.entries
            .get(subagent_id)
            .map(|entry| entry.summary.clone())
    }

    pub fn resolve_label(&self, subagent_id: &SubagentId) -> Option<String> {
        self.entries
            .get(subagent_id)
            .map(|entry| entry.summary.label.clone())
            .filter(|label| !label.trim().is_empty())
    }

    pub fn has_active(&self) -> bool {
        self.entries
            .values()
            .any(|entry| entry.summary.status.is_active())
    }

    /// Merges an incremental `SubagentDelta` into coordinator state, updates its host card
    /// (main transcript or parent subagent stream), and synchronizes `ViewSlots.subagents`.
    pub(crate) fn upsert(
        &mut self,
        delta: SubagentDelta,
        main_turn: u32,
        now: u64,
        main_reducer: &mut TranscriptReducer,
        rehydration: SubagentRehydration,
    ) -> SubagentSummary {
        let id = delta.subagent_id.clone();
        let initial_prompt = delta.initial_prompt.clone();

        let created = !self.entries.contains_key(&id);

        if created && self.entries.len() >= MAX_TRACKED_SUBAGENTS {
            self.evict_oldest_terminal_entry();
        }

        let summary = if let Some(entry) = self.entries.get_mut(&id) {
            merge_delta_into_summary(&mut entry.summary, &delta, main_turn, now);
            entry.dirty_meta = true;

            if entry.summary.status.is_terminal()
                && let Some(stream) = entry.stream.as_mut()
            {
                stream.reducer.finish_streaming_blocks();

                if entry.summary.last_message.is_none()
                    && let Some(text) = stream.reducer.latest_assistant_text()
                {
                    entry.summary.last_message =
                        Some(truncate_chars_plain(&text, MAX_SUBAGENT_PREVIEW_CHARS));
                }

                sync_stream_slots(stream, &entry.summary);

                if let Some(patch) = stream.reducer.flush() {
                    let _ = self.events_tx.send(SubagentStreamEvent::Patch {
                        subagent_id: id.clone(),
                        patch,
                    });
                }
            }

            entry.summary.clone()
        } else {
            let status = delta.status.unwrap_or(SubagentStatus::Running);
            let started_at_ms = delta.started_at_ms.filter(|&ts| ts > 0).unwrap_or(now);

            let settled_at_ms = if status.is_terminal() {
                delta.settled_at_ms.or(Some(now))
            } else {
                delta.settled_at_ms
            };

            let summary = SubagentSummary {
                subagent_id: id.clone(),
                parent_subagent_id: delta.parent_subagent_id.clone(),
                turn: delta.turn.unwrap_or(main_turn).max(1),
                label: delta
                    .label
                    .filter(|val| !val.trim().is_empty())
                    .unwrap_or_else(|| "Subagent".to_string()),
                agent_type: delta.agent_type.filter(|val| !val.trim().is_empty()),
                model: delta.model.filter(|val| !val.trim().is_empty()),
                effort: delta.effort.filter(|val| !val.trim().is_empty()),
                status,
                started_at_ms,
                settled_at_ms,
                tokens: delta.tokens,
                tool_count: delta.tool_count,
                current_operation: if status.is_terminal() {
                    None
                } else {
                    delta.current_operation.into_set()
                },
                last_message: delta
                    .last_message
                    .map(|text| truncate_chars_plain(&text, MAX_SUBAGENT_PREVIEW_CHARS)),
                error: delta.error.filter(|val| !val.trim().is_empty()),
                is_background: delta.is_background.unwrap_or(false),
                can_stop: if status.is_terminal() {
                    false
                } else {
                    delta.can_stop.unwrap_or(false)
                },
                has_transcript: delta.has_transcript.unwrap_or(true),
            };

            self.entries.insert(
                id.clone(),
                SubagentEntry {
                    summary: summary.clone(),
                    stream: None,
                    stream_generation: 0,
                    initial_prompt_seeded: false,
                    history_loaded: false,
                    refresh_on_reopen: false,
                    may_have_persisted_items: false,
                    dirty_meta: true,
                },
            );

            summary
        };

        if let Some(prompt) = initial_prompt
            && !prompt.trim().is_empty()
        {
            self.seed_initial_prompt_if_empty(&id, prompt, now, rehydration);
        }

        self.project_host_card(&summary, now, main_reducer);
        self.sync_main_slot(main_reducer);

        let _ = self
            .events_tx
            .send(SubagentStreamEvent::SummaryUpdated(Box::new(
                summary.clone(),
            )));

        summary
    }

    /// Applies one live `TranscriptEvent` inside a subagent stream, synchronizing its summary
    /// preview (`last_message`, `current_operation`, `tool_count`) and broadcasting `ChatPatch`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_transcript_event(
        &mut self,
        subagent_id: &SubagentId,
        parent_subagent_id: Option<SubagentId>,
        event: TranscriptEvent,
        stored_images: Vec<BlobRef>,
        main_turn: u32,
        now: u64,
        main_reducer: &mut TranscriptReducer,
        rehydration: SubagentRehydration,
    ) {
        if !self.entries.contains_key(subagent_id) {
            let mut delta = SubagentDelta::new(subagent_id.clone());
            delta.parent_subagent_id = parent_subagent_id;
            delta.turn = Some(main_turn);
            delta.status = Some(SubagentStatus::Running);
            delta.started_at_ms = Some(now);
            delta.has_transcript = Some(true);

            self.upsert(
                delta,
                main_turn,
                now,
                main_reducer,
                SubagentRehydration::NotNeeded,
            );
        }

        if !self.ensure_hot_stream(subagent_id, rehydration) {
            return;
        }

        let mut summary_changed = false;
        let mut updated_summary: Option<SubagentSummary> = None;
        let mut emitted_patch = None;

        if let Some(entry) = self.entries.get_mut(subagent_id) {
            if let Some(stream) = entry.stream.as_mut() {
                let outcome = stream.reducer.apply_event(event, stored_images, now);

                if outcome.tool_started {
                    entry.summary.tool_count =
                        Some(entry.summary.tool_count.unwrap_or(0).saturating_add(1));
                    entry.dirty_meta = true;
                    summary_changed = true;
                }

                if outcome.current_operation.is_changed() {
                    let next_op = if entry.summary.status.is_terminal() {
                        None
                    } else {
                        outcome.current_operation.into_set()
                    };

                    if entry.summary.current_operation != next_op {
                        entry.summary.current_operation = next_op;
                        summary_changed = true;
                    }
                }

                if let Some(text) = outcome.latest_assistant_text {
                    let preview = truncate_chars_plain(&text, MAX_SUBAGENT_PREVIEW_CHARS);

                    if !preview.trim().is_empty()
                        && entry.summary.last_message.as_deref() != Some(preview.as_str())
                    {
                        entry.summary.last_message = Some(preview);
                        entry.dirty_meta = true;
                        summary_changed = true;
                    }
                }

                emitted_patch = stream.reducer.flush();
            }

            if summary_changed {
                updated_summary = Some(entry.summary.clone());
            }
        }

        if let Some(patch) = emitted_patch {
            let _ = self.events_tx.send(SubagentStreamEvent::Patch {
                subagent_id: subagent_id.clone(),
                patch,
            });
        }

        if let Some(summary) = updated_summary {
            self.project_host_card(&summary, now, main_reducer);
            self.sync_main_slot(main_reducer);
            let _ = self
                .events_tx
                .send(SubagentStreamEvent::SummaryUpdated(Box::new(summary)));
        }

        self.evict_cold_streams_if_needed();
    }

    /// Rebinds a provisional subagent ID to its canonical ID across memory, host cards,
    /// child `parent_subagent_id` links, and live UI subscribers.
    ///
    /// Callers should flush dirty state and call `DbWrite::rebind_subagent_id` outside
    /// `ChatCore`'s lock before invoking this in-memory rebind.
    ///
    /// Returns the resolved label of the canonical subagent so `ActiveChat` can re-attribute any
    /// pending permission/question/URL prompts.
    pub fn rebind(
        &mut self,
        from: &SubagentId,
        to: &SubagentId,
        now: u64,
        main_reducer: &mut TranscriptReducer,
    ) -> Option<String> {
        if from == to {
            return self.resolve_label(to);
        }

        let old_pending = self.pending_evicted_persists.remove(from);

        let Some(mut old_entry) = self.entries.remove(from) else {
            if let Some(mut pending) = old_pending
                && !self
                    .entries
                    .get(to)
                    .is_some_and(|entry| entry.stream.is_some())
            {
                pending.subagent_id = to.clone();
                pending.summary.subagent_id = to.clone();
                queue_evicted_persist(&mut self.pending_evicted_persists, pending);
            }

            return self.resolve_label(to);
        };

        // Reparent any grandchildren pointing at `from`.
        let reparented_ids: Vec<SubagentId> = self
            .entries
            .iter_mut()
            .filter_map(|(child_id, child)| {
                if child.summary.parent_subagent_id.as_ref() == Some(from) {
                    child.summary.parent_subagent_id = Some(to.clone());
                    child.dirty_meta = true;
                    Some(child_id.clone())
                } else {
                    None
                }
            })
            .collect();

        old_entry.summary.subagent_id = to.clone();
        old_entry.dirty_meta = true;

        let merged_summary = if let Some(target) = self.entries.get_mut(to) {
            // Merge non-empty metadata from the provisional entry when missing on target.
            if target.summary.started_at_ms == 0
                || (old_entry.summary.started_at_ms > 0
                    && old_entry.summary.started_at_ms < target.summary.started_at_ms)
            {
                target.summary.started_at_ms = old_entry.summary.started_at_ms;
            }

            if target.summary.agent_type.is_none() {
                target.summary.agent_type = old_entry.summary.agent_type;
            }
            if target.summary.model.is_none() {
                target.summary.model = old_entry.summary.model;
            }
            if target.summary.effort.is_none() {
                target.summary.effort = old_entry.summary.effort;
            }
            if target.summary.last_message.is_none() {
                target.summary.last_message = old_entry.summary.last_message;
            }
            if target.summary.parent_subagent_id.is_none() {
                target.summary.parent_subagent_id = old_entry.summary.parent_subagent_id;
            }
            if target.summary.label == "Subagent" && old_entry.summary.label != "Subagent" {
                target.summary.label = old_entry.summary.label;
            }

            if let Some(mut old_stream) = old_entry.stream {
                old_stream.reducer.rebind_subagent_stream(from, to.clone());

                if let Some(target_stream) = target.stream.as_mut() {
                    if old_stream.reducer.is_complete_prefix()
                        && target_stream.reducer.is_complete_prefix()
                    {
                        target_stream.absorb_subscribers_from(&old_stream);
                        let mut combined = old_stream.reducer.items().to_vec();

                        for item in target_stream.reducer.items() {
                            if !combined.iter().any(|existing| existing.id() == item.id()) {
                                combined.push(item.clone());
                            }
                        }

                        target_stream.reducer.replace_complete_items(combined);
                    } else if target_stream.reducer.has_older_items() {
                        target_stream.absorb_subscribers_from(&old_stream);

                        let items_to_append: Vec<TranscriptItem> = old_stream
                            .reducer
                            .items()
                            .iter()
                            .filter(|item| {
                                !target_stream
                                    .reducer
                                    .items()
                                    .iter()
                                    .any(|existing| existing.id() == item.id())
                            })
                            .cloned()
                            .collect();

                        for item in items_to_append {
                            target_stream.reducer.push_item(item);
                        }
                    } else {
                        old_stream.absorb_subscribers_from(target_stream);

                        let items_to_append: Vec<TranscriptItem> = target_stream
                            .reducer
                            .items()
                            .iter()
                            .filter(|item| {
                                !old_stream
                                    .reducer
                                    .items()
                                    .iter()
                                    .any(|existing| existing.id() == item.id())
                            })
                            .cloned()
                            .collect();

                        for item in items_to_append {
                            old_stream.reducer.push_item(item);
                        }

                        *target_stream = old_stream;
                        target.stream_generation = target.stream_generation.saturating_add(1);
                    }
                } else {
                    if !target.may_have_persisted_items && !old_stream.reducer.items().is_empty() {
                        old_stream.reducer.mark_rewrite_loaded_window();
                    }

                    target.stream = Some(old_stream);
                    target.stream_generation = target.stream_generation.saturating_add(1);
                    self.pending_evicted_persists.remove(to);
                }
            }

            target.may_have_persisted_items |= old_entry.may_have_persisted_items;
            target.dirty_meta = true;

            target.summary.clone()
        } else {
            if let Some(stream) = old_entry.stream.as_mut() {
                stream.reducer.rebind_subagent_stream(from, to.clone());
            }

            let summary = old_entry.summary.clone();
            self.entries.insert(to.clone(), old_entry);

            summary
        };

        if let Some(mut pending) = old_pending
            && self
                .entries
                .get(to)
                .is_some_and(|entry| entry.stream.is_none())
        {
            pending.subagent_id = to.clone();
            pending.summary.subagent_id = to.clone();
            queue_evicted_persist(&mut self.pending_evicted_persists, pending);
        }

        // Update host card in place from `from` -> `to`.
        let parent_id = merged_summary.parent_subagent_id.clone();

        if let Some(pid) = parent_id
            && let Some(parent_entry) = self.entries.get_mut(&pid)
            && let Some(parent_stream) = parent_entry.stream.as_mut()
        {
            parent_stream
                .reducer
                .rebind_subagent_card(from, to, &merged_summary, now);

            if let Some(patch) = parent_stream.reducer.flush() {
                let _ = self.events_tx.send(SubagentStreamEvent::Patch {
                    subagent_id: pid,
                    patch,
                });
            }
        } else {
            main_reducer.rebind_subagent_card(from, to, &merged_summary, now);
        }

        // Re-project reparented grandchildren into the canonical parent if hot.
        for child_id in reparented_ids {
            if let Some(child_summary) = self.get_summary(&child_id) {
                self.project_host_card(&child_summary, now, main_reducer);
            }
        }

        self.sync_main_slot(main_reducer);
        let _ = self.events_tx.send(SubagentStreamEvent::Rebound {
            from_subagent_id: from.clone(),
            to_subagent_id: to.clone(),
        });

        let _ = self
            .events_tx
            .send(SubagentStreamEvent::SummaryUpdated(Box::new(
                merged_summary.clone(),
            )));

        Some(merged_summary.label)
    }

    /// Opens an RAII stream subscription for `subagent_id`, returning its current snapshot,
    /// handle, and whether the caller should trigger an on-demand `load_subagent_history`.
    pub(crate) fn open_stream(
        &mut self,
        subagent_id: &SubagentId,
        page_size: Option<usize>,
        force_refresh_unsettled: bool,
        rehydration: SubagentRehydration,
    ) -> Option<(SubagentViewSnapshot, SubagentStreamHandle, bool)> {
        if !self.entries.contains_key(subagent_id) {
            return None;
        }
        if !self.ensure_hot_stream(subagent_id, rehydration) {
            return None;
        }

        let entry = self.entries.get_mut(subagent_id)?;
        let stream = entry.stream.as_mut()?;
        stream.prune_drained_merged_subscribers();
        stream.subscribers.fetch_add(1, Ordering::AcqRel);

        let subscribers = Arc::clone(&stream.subscribers);
        sync_stream_slots(stream, &entry.summary);
        let view = stream.reducer.snapshot(page_size);
        let is_empty = stream.reducer.total_items() == 0;
        let needs_history_load = entry.summary.has_transcript
            && ((!entry.history_loaded && is_empty)
                || (entry.refresh_on_reopen && !entry.summary.status.is_terminal())
                || (force_refresh_unsettled && !entry.summary.status.is_terminal()));

        let snapshot = SubagentViewSnapshot {
            subagent_id: subagent_id.clone(),
            summary: entry.summary.clone(),
            view,
        };

        let handle = SubagentStreamHandle {
            subagent_id: subagent_id.clone(),
            subscribers: Some(subscribers),
            receiver: Some(self.events_tx.subscribe()),
        };

        self.evict_cold_streams_if_needed();

        Some((snapshot, handle, needs_history_load))
    }

    /// Replaces or populates a subagent stream from on-demand history returned by a driver.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_loaded_history(
        &mut self,
        subagent_id: &SubagentId,
        history: LoadedSubagentHistory,
        persisted_event_images: Vec<Vec<BlobRef>>,
        main_turn: u32,
        now: u64,
        main_reducer: &mut TranscriptReducer,
        rehydration: SubagentRehydration,
    ) -> Option<SubagentViewSnapshot> {
        if let Some(mut patch) = history.summary_patch {
            patch.subagent_id = subagent_id.clone();

            self.upsert(
                patch,
                main_turn,
                now,
                main_reducer,
                SubagentRehydration::NotNeeded,
            );
        }

        if !self.entries.contains_key(subagent_id) {
            return None;
        }
        if !self.ensure_hot_stream(subagent_id, rehydration) {
            return None;
        }

        let mut summary_changed = false;
        let mut snapshot = None;
        let mut emitted_patch = None;
        let mut updated_summary = None;

        if let Some(entry) = self.entries.get_mut(subagent_id) {
            entry.history_loaded = true;
            entry.refresh_on_reopen = history.refresh_on_reopen;

            if !history.events.is_empty()
                && let Some(stream) = entry.stream.as_mut()
            {
                let mut rebuilt = TranscriptReducer::new(
                    TranscriptStreamKey::Subagent {
                        chat_id: self.chat_id.clone(),
                        subagent_id: subagent_id.clone(),
                    },
                    subagent_view_slots(&entry.summary),
                    SUBAGENT_PUBLISHER_CONFIG,
                );

                let mut tools_seen = 0u32;

                for (event, imgs) in history.events.into_iter().zip(persisted_event_images) {
                    let outcome = rebuilt.apply_event(event, imgs, now);
                    if outcome.tool_started {
                        tools_seen = tools_seen.saturating_add(1);
                    }
                }

                rebuilt.finish_streaming_blocks();

                if entry.summary.status.is_terminal() {
                    rebuilt.settle_dangling_tools(ToolCallStatus::Failed);
                }

                let new_items = rebuilt.items().to_vec();

                if tools_seen > 0 && entry.summary.tool_count.unwrap_or(0) < tools_seen {
                    entry.summary.tool_count = Some(tools_seen);
                    entry.dirty_meta = true;
                    summary_changed = true;
                }

                if entry.summary.last_message.is_none()
                    && let Some(text) = rebuilt.latest_assistant_text()
                {
                    entry.summary.last_message =
                        Some(truncate_chars_plain(&text, MAX_SUBAGENT_PREVIEW_CHARS));
                    entry.dirty_meta = true;
                    summary_changed = true;
                }

                if stream.reducer.is_complete_prefix() {
                    stream.reducer.replace_complete_items(new_items);
                } else {
                    let current_end = stream.reducer.end_seq();

                    if new_items.len() > current_end {
                        for item in new_items.into_iter().skip(current_end) {
                            stream.reducer.push_item(item);
                        }
                    }
                }

                sync_stream_slots(stream, &entry.summary);
                emitted_patch = stream.reducer.flush();
                entry.initial_prompt_seeded = true;

                snapshot = Some(SubagentViewSnapshot {
                    subagent_id: subagent_id.clone(),
                    summary: entry.summary.clone(),
                    view: stream.reducer.snapshot(None),
                });
            }

            if summary_changed {
                updated_summary = Some(entry.summary.clone());
            }
        }

        if let Some(patch) = emitted_patch {
            let _ = self.events_tx.send(SubagentStreamEvent::Patch {
                subagent_id: subagent_id.clone(),
                patch,
            });
        }

        if let Some(summary) = updated_summary {
            self.project_host_card(&summary, now, main_reducer);
            self.sync_main_slot(main_reducer);
            let _ = self
                .events_tx
                .send(SubagentStreamEvent::SummaryUpdated(Box::new(summary)));
        }

        self.evict_cold_streams_if_needed();

        snapshot
    }

    /// Looks up an older page of transcript items for `subagent_id` in memory, returning
    /// `SubagentPageLookup::Dormant` when the stream is cold or `before_index` crosses a partial
    /// window boundary (`first_seq > 0`) so callers query SQLite outside `ChatCore`'s lock.
    pub fn lookup_page_before(
        &self,
        subagent_id: &SubagentId,
        before_index: usize,
        page_size: usize,
    ) -> SubagentPageLookup {
        let Some(entry) = self.entries.get(subagent_id) else {
            return SubagentPageLookup::Missing;
        };

        if let Some(stream) = &entry.stream {
            if let Some(page) = stream.reducer.page_before(before_index, page_size) {
                return SubagentPageLookup::Hot(Box::new(page));
            }

            return SubagentPageLookup::Dormant {
                summary: Box::new(entry.summary.clone()),
                min_total_items: stream.reducer.total_items(),
            };
        }

        SubagentPageLookup::Dormant {
            summary: Box::new(entry.summary.clone()),
            min_total_items: 0,
        }
    }

    /// Marks active subagents as `target_status` (for cancel, disconnect, or shutdown), settles
    /// dangling child tools, backfills `last_message`, and updates host cards.
    pub fn settle_active(
        &mut self,
        target_status: SubagentStatus,
        only_non_background: bool,
        now: u64,
        main_reducer: &mut TranscriptReducer,
    ) {
        let mut settled_summaries = Vec::new();
        let mut patches_to_broadcast = Vec::new();

        for (id, entry) in &mut self.entries {
            if !entry.summary.status.is_active() {
                continue;
            }
            if only_non_background && entry.summary.is_background {
                continue;
            }

            entry.summary.status = target_status;
            entry.summary.settled_at_ms = Some(now);
            entry.summary.current_operation = None;
            entry.summary.can_stop = false;
            entry.dirty_meta = true;

            if let Some(stream) = entry.stream.as_mut() {
                stream.reducer.finish_streaming_blocks();

                let tool_status = if target_status == SubagentStatus::Stopped {
                    ToolCallStatus::Cancelled
                } else {
                    ToolCallStatus::Failed
                };

                let _ = stream.reducer.settle_dangling_tools(tool_status);

                if entry.summary.last_message.is_none()
                    && let Some(text) = stream.reducer.latest_assistant_text()
                {
                    entry.summary.last_message =
                        Some(truncate_chars_plain(&text, MAX_SUBAGENT_PREVIEW_CHARS));
                }

                sync_stream_slots(stream, &entry.summary);

                if let Some(patch) = stream.reducer.flush() {
                    patches_to_broadcast.push((id.clone(), patch));
                }
            }

            settled_summaries.push(entry.summary.clone());
        }

        for (subagent_id, patch) in patches_to_broadcast {
            let _ = self
                .events_tx
                .send(SubagentStreamEvent::Patch { subagent_id, patch });
        }

        if !settled_summaries.is_empty() {
            for summary in &settled_summaries {
                self.project_host_card(summary, now, main_reducer);
                let _ = self
                    .events_tx
                    .send(SubagentStreamEvent::SummaryUpdated(Box::new(
                        summary.clone(),
                    )));
            }

            self.sync_main_slot(main_reducer);
        }
    }

    /// Drops subagents belonging to turns `>= target_turn` during rewind.
    pub fn truncate_from_turn(&mut self, target_turn: u32, main_reducer: &mut TranscriptReducer) {
        self.entries
            .retain(|_, entry| entry.summary.turn < target_turn);
        self.pending_evicted_persists
            .retain(|_, snapshot| snapshot.summary.turn < target_turn);
        self.sync_main_slot(main_reducer);
    }

    /// Extracts all dirty subagent summaries and child persistence plans while clearing dirty
    /// state so SQLite writes can run without holding `ChatCore`'s lock.
    pub fn take_dirty_for_persist(&mut self) -> Vec<DirtySubagentPersist> {
        let mut pending_evicted = mem::take(&mut self.pending_evicted_persists);

        let dirty_ids: Vec<SubagentId> = self
            .entries
            .iter()
            .filter(|(id, entry)| {
                entry.dirty_meta
                    || entry.has_dirty_items()
                    || (entry.stream.is_none() && pending_evicted.contains_key(*id))
            })
            .map(|(id, _)| id.clone())
            .collect();

        let mut snapshots = Vec::with_capacity(dirty_ids.len() + pending_evicted.len());

        for id in dirty_ids {
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };

            let pending = pending_evicted.remove(&id);

            let (persist_meta, plan, stream_generation) =
                if let Some(stream) = entry.stream.as_mut() {
                    let plan = stream.reducer.take_persistence_plan();
                    let persist_meta = mem::take(&mut entry.dirty_meta);

                    if !plan.is_no_change() {
                        entry.may_have_persisted_items = true;
                    }

                    (persist_meta, plan, entry.stream_generation)
                } else if let Some(evicted) = pending {
                    let persist_meta = mem::take(&mut entry.dirty_meta) || evicted.persist_meta;

                    if !evicted.plan.is_no_change() {
                        entry.may_have_persisted_items = true;
                    }

                    (persist_meta, evicted.plan, evicted.stream_generation)
                } else {
                    let persist_meta = mem::take(&mut entry.dirty_meta);
                    (
                        persist_meta,
                        PersistencePlan::NoChange,
                        entry.stream_generation,
                    )
                };

            if persist_meta || !plan.is_no_change() {
                snapshots.push(DirtySubagentPersist {
                    subagent_id: id,
                    summary: entry.summary.clone(),
                    persist_meta,
                    plan,
                    stream_generation,
                });
            }
        }

        for (_, evicted) in pending_evicted {
            if !self
                .entries
                .get(&evicted.subagent_id)
                .is_some_and(|entry| entry.stream.is_some())
            {
                snapshots.push(evicted);
            }
        }

        sort_persists_parent_first(&mut snapshots);

        snapshots
    }

    /// Restores dirty tracking or queues evicted retries after failed SQLite persistence.
    ///
    /// Failed writes from an older evicted stream are skipped if the subagent was subsequently
    /// reopened hot so stale retries cannot overwrite fresh stream state.
    pub fn restore_dirty_after_persist_failure(&mut self, failed: Vec<FailedSubagentPersist>) {
        for item in failed {
            let FailedSubagentPersist {
                mut snapshot,
                meta_failed,
                items_failed,
            } = item;

            snapshot.persist_meta = meta_failed;

            if !items_failed {
                snapshot.plan = PersistencePlan::NoChange;
            }

            if let Some(entry) = self.entries.get_mut(&snapshot.subagent_id) {
                if meta_failed {
                    entry.dirty_meta = true;
                }

                if items_failed && !snapshot.plan.is_no_change() {
                    if let Some(stream) = entry.stream.as_mut() {
                        if entry.stream_generation == snapshot.stream_generation {
                            stream
                                .reducer
                                .restore_failed_persistence_plan(snapshot.plan);
                        }
                    } else {
                        queue_evicted_persist(&mut self.pending_evicted_persists, snapshot);
                    }
                }
            } else if meta_failed || (items_failed && !snapshot.plan.is_no_change()) {
                queue_evicted_persist(&mut self.pending_evicted_persists, snapshot);
            }
        }
    }

    /// Persists all modified subagent summaries and child transcripts to SQLite (test helper).
    #[cfg(test)]
    pub fn persist_dirty(&mut self, db: &mut DbWrite<'_>) {
        let dirty = self.take_dirty_for_persist();

        if dirty.is_empty() {
            return;
        }

        let failed = persist_dirty_subagents(db, &self.chat_id, dirty);

        if !failed.is_empty() {
            self.restore_dirty_after_persist_failure(failed);
        }
    }

    fn seed_initial_prompt_if_empty(
        &mut self,
        subagent_id: &SubagentId,
        prompt: String,
        now: u64,
        rehydration: SubagentRehydration,
    ) {
        let should_seed = self
            .entries
            .get(subagent_id)
            .is_some_and(|entry| !entry.initial_prompt_seeded);

        if !should_seed {
            return;
        }
        if !self.ensure_hot_stream(subagent_id, rehydration) {
            return;
        }

        if let Some(entry) = self.entries.get_mut(subagent_id) {
            entry.initial_prompt_seeded = true;

            if let Some(stream) = entry.stream.as_mut()
                && stream.reducer.total_items() == 0
            {
                let item = UserMessageItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn: 1,
                    text: prompt,
                    attachments: Vec::new(),
                    references: None,
                    async_question_replies: None,
                    created_at_ms: entry.summary.started_at_ms.min(now),
                };

                stream
                    .reducer
                    .push_item(TranscriptItem::UserMessage(Box::new(item)));

                if let Some(patch) = stream.reducer.flush() {
                    let _ = self.events_tx.send(SubagentStreamEvent::Patch {
                        subagent_id: subagent_id.clone(),
                        patch,
                    });
                }
            }
        }
    }

    fn ensure_hot_stream(
        &mut self,
        subagent_id: &SubagentId,
        rehydration: SubagentRehydration,
    ) -> bool {
        self.access_seq = self.access_seq.saturating_add(1);
        let seq = self.access_seq;

        if let Some(entry) = self.entries.get_mut(subagent_id)
            && let Some(stream) = entry.stream.as_mut()
        {
            stream.last_access_seq = seq;
            return true;
        }

        let Some((summary, may_have_persisted)) = self
            .entries
            .get(subagent_id)
            .map(|entry| (entry.summary.clone(), entry.may_have_persisted_items))
        else {
            return false;
        };

        let initial_window = match rehydration {
            SubagentRehydration::Loaded(window) => window,
            SubagentRehydration::NotNeeded if !may_have_persisted => InitialTranscriptWindow::Empty,
            SubagentRehydration::NotNeeded | SubagentRehydration::Failed => return false,
        };

        let reducer = TranscriptReducer::from_initial(
            TranscriptStreamKey::Subagent {
                chat_id: self.chat_id.clone(),
                subagent_id: subagent_id.clone(),
            },
            subagent_view_slots(&summary),
            initial_window,
            SUBAGENT_PUBLISHER_CONFIG,
        );

        self.pending_evicted_persists.remove(subagent_id);

        if let Some(entry) = self.entries.get_mut(subagent_id) {
            if reducer.total_items() > 0 {
                entry.initial_prompt_seeded = true;
            }

            entry.stream_generation = entry.stream_generation.saturating_add(1);

            entry.stream = Some(SubagentHotStream {
                reducer,
                subscribers: Arc::new(AtomicUsize::new(0)),
                merged_subscribers: Vec::new(),
                last_access_seq: seq,
            });

            return true;
        }

        false
    }

    fn evict_cold_streams_if_needed(&mut self) {
        let hot_count = self
            .entries
            .values()
            .filter(|entry| entry.stream.is_some())
            .count();

        if hot_count <= MAX_HOT_SUBAGENT_STREAMS {
            return;
        }

        let to_evict = hot_count - MAX_HOT_SUBAGENT_STREAMS;

        let mut candidates: Vec<(u64, SubagentId)> = self
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                let stream = entry.stream.as_ref()?;

                if entry.summary.status.is_terminal() && stream.subscriber_count() == 0 {
                    Some((stream.last_access_seq, id.clone()))
                } else {
                    None
                }
            })
            .collect();
        candidates.sort_by_key(|(seq, _)| *seq);

        let victims: Vec<SubagentId> = candidates
            .into_iter()
            .take(to_evict)
            .map(|(_, id)| id)
            .collect();

        for id in victims {
            if let Some(entry) = self.entries.get_mut(&id) {
                let had_items = entry
                    .stream
                    .as_ref()
                    .is_some_and(|stream| stream.reducer.total_items() > 0);

                let plan = entry
                    .stream
                    .as_mut()
                    .map_or(PersistencePlan::NoChange, |stream| {
                        stream.reducer.take_persistence_plan()
                    });

                if entry.dirty_meta || !plan.is_no_change() {
                    let persist_meta = mem::take(&mut entry.dirty_meta);

                    if !plan.is_no_change() {
                        entry.may_have_persisted_items = true;
                    }

                    queue_evicted_persist(
                        &mut self.pending_evicted_persists,
                        DirtySubagentPersist {
                            subagent_id: id,
                            summary: entry.summary.clone(),
                            persist_meta,
                            plan,
                            stream_generation: entry.stream_generation,
                        },
                    );
                }

                if had_items {
                    entry.may_have_persisted_items = true;
                }

                entry.stream = None;
            }
        }
    }

    fn evict_oldest_terminal_entry(&mut self) {
        let victim = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.summary.status.is_terminal()
                    && entry
                        .stream
                        .as_ref()
                        .is_none_or(|stream| stream.subscriber_count() == 0)
            })
            .min_by_key(|(_, entry)| entry.summary.started_at_ms)
            .map(|(id, _)| id.clone());

        if let Some(id) = victim
            && let Some(mut entry) = self.entries.remove(&id)
        {
            let plan = entry
                .stream
                .as_mut()
                .map_or(PersistencePlan::NoChange, |stream| {
                    stream.reducer.take_persistence_plan()
                });

            if entry.dirty_meta || !plan.is_no_change() {
                queue_evicted_persist(
                    &mut self.pending_evicted_persists,
                    DirtySubagentPersist {
                        subagent_id: id,
                        summary: entry.summary,
                        persist_meta: entry.dirty_meta,
                        plan,
                        stream_generation: entry.stream_generation,
                    },
                );
            }
        }
    }

    fn project_host_card(
        &mut self,
        summary: &SubagentSummary,
        now: u64,
        main_reducer: &mut TranscriptReducer,
    ) {
        if let Some(parent_id) = summary.parent_subagent_id.clone()
            && let Some(parent_entry) = self.entries.get_mut(&parent_id)
            && let Some(parent_stream) = parent_entry.stream.as_mut()
        {
            parent_stream.reducer.upsert_subagent_card(summary, now);

            if let Some(patch) = parent_stream.reducer.flush() {
                let _ = self.events_tx.send(SubagentStreamEvent::Patch {
                    subagent_id: parent_id,
                    patch,
                });
            }

            return;
        }

        main_reducer.upsert_subagent_card(summary, now);
    }

    fn sync_main_slot(&self, main_reducer: &mut TranscriptReducer) {
        let list = self.ordered_summaries();
        main_reducer
            .publisher_mut()
            .replace_slot(ViewSlotPatch::Subagents(list));
    }
}

fn sort_persists_parent_first(snapshots: &mut [DirtySubagentPersist]) {
    snapshots.sort_by(|a, b| {
        a.summary
            .started_at_ms
            .cmp(&b.summary.started_at_ms)
            .then_with(|| a.subagent_id.as_str().cmp(b.subagent_id.as_str()))
    });
}

fn queue_evicted_persist(
    queue: &mut HashMap<SubagentId, DirtySubagentPersist>,
    incoming: DirtySubagentPersist,
) {
    if !incoming.persist_meta && incoming.plan.is_no_change() {
        return;
    }

    let id = incoming.subagent_id.clone();

    if let Some(existing) = queue.remove(&id) {
        let (older, newer) = if incoming.stream_generation >= existing.stream_generation {
            (existing, incoming)
        } else {
            (incoming, existing)
        };

        let merged_plan = merge_persistence_plans(older.plan, newer.plan);

        queue.insert(
            id,
            DirtySubagentPersist {
                subagent_id: newer.subagent_id,
                summary: newer.summary,
                persist_meta: older.persist_meta || newer.persist_meta,
                plan: merged_plan,
                stream_generation: newer.stream_generation,
            },
        );
    } else {
        queue.insert(id, incoming);
    }
}

fn merge_persistence_plans(older: PersistencePlan, newer: PersistencePlan) -> PersistencePlan {
    match (older, newer) {
        (_, PersistencePlan::FullReplace(items)) => PersistencePlan::FullReplace(items),
        (prev, PersistencePlan::NoChange) => prev,
        (PersistencePlan::NoChange, next) => next,
        (
            PersistencePlan::FullReplace(mut items),
            PersistencePlan::Incremental {
                truncate_from_seq,
                upserts,
            },
        ) => {
            if let Some(cut) = truncate_from_seq {
                items.truncate(cut);
            }

            for (seq, item) in upserts {
                if seq < items.len() {
                    items[seq] = item;
                } else if seq == items.len() {
                    items.push(item);
                }
            }

            PersistencePlan::FullReplace(items)
        }
        (
            PersistencePlan::Incremental {
                truncate_from_seq: older_trunc,
                upserts: older_upserts,
            },
            PersistencePlan::Incremental {
                truncate_from_seq: newer_trunc,
                upserts: newer_upserts,
            },
        ) => {
            let truncate_from_seq = match (older_trunc, newer_trunc) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };

            let mut merged: BTreeMap<usize, TranscriptItem> = BTreeMap::new();

            for (seq, item) in older_upserts {
                if newer_trunc.is_none_or(|cut| seq < cut) {
                    merged.insert(seq, item);
                }
            }

            for (seq, item) in newer_upserts {
                merged.insert(seq, item);
            }

            PersistencePlan::Incremental {
                truncate_from_seq,
                upserts: merged.into_iter().collect(),
            }
        }
    }
}

/// Opens a read-only snapshot for a subagent belonging to a dormant/hibernated/closed chat.
pub fn load_dormant_subagent_snapshot(
    chat_id: &ChatId,
    subagent_id: &SubagentId,
    page_size: usize,
    db: DbRead<'_>,
) -> Option<SubagentViewSnapshot> {
    let records = db.list_chat_subagents(chat_id).ok()?;
    let mut summary = records
        .into_iter()
        .find(|rec| &rec.summary.subagent_id == subagent_id)?
        .summary;

    if summary.status.is_active() {
        summary.status = SubagentStatus::Unknown;
        summary.can_stop = false;
        summary.current_operation = None;
    }

    let page = db
        .load_transcript_page(
            TranscriptStorageTarget::Subagent {
                chat_id,
                subagent_id,
            },
            None,
            page_size.max(1),
        )
        .ok()?;
    let start_index = page.cursor_start_index();
    let end_index = start_index.saturating_add(page.items.len());

    let view = ChatSnapshot {
        chat_id: chat_id.clone(),
        cursor: ViewCursor {
            revision: 0,
            start_index,
            end_index,
            total_items: page.total_items,
        },
        items: page.items,
        slots: subagent_view_slots(&summary),
    };

    Some(SubagentViewSnapshot {
        subagent_id: subagent_id.clone(),
        summary,
        view,
    })
}

/// Loads an older page of a dormant subagent transcript directly from SQLite.
pub fn load_dormant_subagent_page(
    chat_id: &ChatId,
    subagent_id: &SubagentId,
    summary: &SubagentSummary,
    before_index: usize,
    page_size: usize,
    db: DbRead<'_>,
) -> Option<ChatSnapshot> {
    let before_seq = i64::try_from(before_index).unwrap_or(i64::MAX);

    let page = db
        .load_transcript_page(
            TranscriptStorageTarget::Subagent {
                chat_id,
                subagent_id,
            },
            Some(before_seq),
            page_size.max(1),
        )
        .ok()?;
    let start_index = page.cursor_start_index();
    let end_index = start_index.saturating_add(page.items.len());

    Some(ChatSnapshot {
        chat_id: chat_id.clone(),
        cursor: ViewCursor {
            revision: 0,
            start_index,
            end_index,
            total_items: page.total_items,
        },
        items: page.items,
        slots: subagent_view_slots(summary),
    })
}

fn can_transition_status(prev: SubagentStatus, next: SubagentStatus, reopen: bool) -> bool {
    if prev == next {
        return true;
    }
    if prev.is_terminal() && !next.is_terminal() {
        return reopen;
    }

    true
}

fn merge_delta_into_summary(
    summary: &mut SubagentSummary,
    delta: &SubagentDelta,
    main_turn: u32,
    now: u64,
) {
    if summary.parent_subagent_id.is_none() && delta.parent_subagent_id.is_some() {
        summary.parent_subagent_id = delta.parent_subagent_id.clone();
    }
    if summary.turn == 0 {
        summary.turn = delta.turn.unwrap_or(main_turn).max(1);
    }

    if let Some(label) = delta.label.as_deref()
        && !label.trim().is_empty()
        && (summary.label == "Subagent" || label != "Subagent")
    {
        summary.label = label.to_string();
    }

    if let Some(agent_type) = delta.agent_type.as_deref()
        && !agent_type.trim().is_empty()
    {
        summary.agent_type = Some(agent_type.to_string());
    }

    if let Some(model) = delta.model.as_deref()
        && !model.trim().is_empty()
    {
        summary.model = Some(model.to_string());
    }

    if let Some(effort) = delta.effort.as_deref()
        && !effort.trim().is_empty()
    {
        summary.effort = Some(effort.to_string());
    }

    if let Some(next_status) = delta.status
        && can_transition_status(summary.status, next_status, delta.reopen)
    {
        summary.status = next_status;

        if next_status.is_terminal() {
            if summary.settled_at_ms.is_none() || delta.settled_at_ms.is_some() {
                summary.settled_at_ms = delta.settled_at_ms.or(Some(now));
            }
            summary.current_operation = None;
            summary.can_stop = false;
        } else if delta.reopen {
            summary.settled_at_ms = None;
            summary.error = None;
        }
    }

    if summary.started_at_ms == 0
        && let Some(ts) = delta.started_at_ms
        && ts > 0
    {
        summary.started_at_ms = ts;
    }

    if let Some(settled) = delta.settled_at_ms
        && summary.status.is_terminal()
    {
        summary.settled_at_ms = Some(settled);
    }

    if let Some(tokens) = delta.tokens {
        summary.tokens = Some(summary.tokens.map_or(tokens, |prev| prev.max(tokens)));
    }

    if let Some(tool_count) = delta.tool_count {
        summary.tool_count = Some(
            summary
                .tool_count
                .map_or(tool_count, |prev| prev.max(tool_count)),
        );
    }

    if !summary.status.is_terminal() {
        delta
            .current_operation
            .clone()
            .apply_to(&mut summary.current_operation);
    }

    if let Some(last_msg) = delta.last_message.as_deref()
        && !last_msg.trim().is_empty()
    {
        summary.last_message = Some(truncate_chars_plain(last_msg, MAX_SUBAGENT_PREVIEW_CHARS));
    }

    if let Some(err) = delta.error.as_deref()
        && !err.trim().is_empty()
    {
        summary.error = Some(err.to_string());
    }

    if let Some(is_bg) = delta.is_background {
        summary.is_background = is_bg;
    }

    if let Some(can_stop) = delta.can_stop
        && !summary.status.is_terminal()
    {
        summary.can_stop = can_stop;
    }

    if let Some(has_transcript) = delta.has_transcript {
        summary.has_transcript = has_transcript;
    }
}

fn subagent_view_slots(summary: &SubagentSummary) -> ViewSlots {
    ViewSlots {
        phase: subagent_status_to_phase(summary.status),
        title: summary.label.clone(),
        active_turn_started_at_ms: summary.status.is_active().then_some(summary.started_at_ms),
        last_error: summary.error.clone(),
        ..ViewSlots::default()
    }
}

fn sync_stream_slots(stream: &mut SubagentHotStream, summary: &SubagentSummary) {
    let publisher = stream.reducer.publisher_mut();
    publisher.replace_slot(ViewSlotPatch::Phase(subagent_status_to_phase(
        summary.status,
    )));
    publisher.replace_slot(ViewSlotPatch::Title(summary.label.clone()));
    publisher.replace_slot(ViewSlotPatch::ActiveTurnStartedAtMs(
        summary.status.is_active().then_some(summary.started_at_ms),
    ));
    publisher.replace_slot(ViewSlotPatch::LastError(summary.error.clone()));
}

fn subagent_status_to_phase(status: SubagentStatus) -> ChatPhase {
    match status {
        SubagentStatus::Pending => ChatPhase::Starting,
        SubagentStatus::Running => ChatPhase::Prompting,
        SubagentStatus::Failed => ChatPhase::Error,
        SubagentStatus::Idle
        | SubagentStatus::Completed
        | SubagentStatus::Stopped
        | SubagentStatus::Unknown => ChatPhase::Ready,
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ExternalChatId, WorkspaceId};
    use nmd_protocol::chat::{AssistantMessageItem, ChatBackendMeta, SubagentStreamEvent};
    use nmd_protocol::provider::ProviderType;
    use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
    use nmd_storage::records::{ChatRecord, WorkspaceConfig};
    use tempfile::TempDir;

    use super::*;
    use crate::transcript_reducer::TranscriptReducer;
    use crate::view_publisher::ViewPublisherConfig;

    fn sub_assistant_item(id: &str, turn: u32, text: &str) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: u64::from(turn) * 10,
        }))
    }

    fn with_test_db(chat_id: &ChatId, f: impl FnOnce(&mut DbWrite<'_>)) {
        let dir = TempDir::new().expect("tempdir");

        let _ = nmd_storage::Database::open_in_memory_and_hydrate(|db| {
            let ws_id = WorkspaceId::from("ws-sub-test");

            db.upsert_workspace(
                &WorkspaceConfig {
                    id: ws_id.clone(),
                    name: "SubTest".to_string(),
                    root_path: dir.path().to_string_lossy().to_string(),
                    additional_dirs: Vec::new(),
                    default_provider_id: None,
                    trust_policy: Default::default(),
                    workspace_type: WorkspaceType::Standard,
                    bot_id: None,
                    temporary: false,
                    pinned: false,
                    created_at_ms: 1,
                    updated_at_ms: 1,
                },
                None,
            )
            .expect("workspace");

            db.upsert_chat(&ChatRecord {
                chat_id: chat_id.clone(),
                workspace_id: ws_id,
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from("ext-sub-test"),
                cwd: dir.path().to_string_lossy().to_string(),
                title: "Subagent Test".to_string(),
                custom_title: None,
                lifecycle: ChatLifecycle::Open,
                hibernated: false,
                pinned: false,
                chat_type: ChatType::Main,
                parent_chat_id: None,
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order: 0,
                last_mode_id: None,
                last_model_id: None,
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: ChatBackendMeta::default(),
                created_at_ms: 1,
                updated_at_ms: 1,
                last_activity_at_ms: None,
                archived_at_ms: None,
            })
            .expect("chat");

            f(db);

            Ok(())
        })
        .expect("in-memory db");
    }

    #[test]
    fn coordinator_merges_monotonically_projects_nested_cards_rebinds_and_loads_dormant() {
        let chat_id = ChatId::from("chat-coord-1");

        with_test_db(&chat_id, |db| {
            let mut main = TranscriptReducer::new_for_chat(
                chat_id.clone(),
                ViewSlots::default(),
                ViewPublisherConfig::default(),
            );

            let mut coord = SubagentCoordinator::new(chat_id.clone());

            // 1. Provisional upsert + initial prompt + child transcript streaming.
            let prov_id = SubagentId::from("provisional:tu-1");
            let mut delta = SubagentDelta::new(prov_id.clone());
            delta.label = Some("Audit Auth".to_string());
            delta.agent_type = Some("Explore".to_string());
            delta.status = Some(SubagentStatus::Running);
            delta.started_at_ms = Some(10_000);
            delta.initial_prompt = Some("Check tokens".to_string());
            delta.can_stop = Some(false);
            delta.has_transcript = Some(true);
            coord.upsert(delta, 1, 10_000, &mut main, SubagentRehydration::NotNeeded);
            assert_eq!(main.items().len(), 1);
            assert_eq!(coord.ordered_summaries()[0].started_at_ms, 10_000);

            // Open handle before rebind so we verify live Rebound event and RAII Drop.
            let (snapshot, mut handle, _) = coord
                .open_stream(&prov_id, Some(50), false, SubagentRehydration::NotNeeded)
                .expect("open provisional");
            let mut rx = handle.take_receiver().expect("rx");
            assert_eq!(snapshot.view.items.len(), 1);

            coord.apply_transcript_event(
                &prov_id,
                None,
                TranscriptEvent::AssistantTextDelta("Checking middleware...".to_string()),
                Vec::new(),
                1,
                10_500,
                &mut main,
                SubagentRehydration::NotNeeded,
            );

            // 2. Rebind provisional -> canonical ID (persists + DB rebind + broadcasts Rebound).
            let canonical_id = SubagentId::from("agent-real-1");
            coord.persist_dirty(db);
            let _ = db.rebind_subagent_id(&chat_id, &prov_id, &canonical_id);

            assert!(
                coord
                    .rebind(&prov_id, &canonical_id, 10_800, &mut main)
                    .is_some()
            );

            let mut saw_rebound = false;

            while let Ok(ev) = rx.try_recv() {
                if let SubagentStreamEvent::Rebound {
                    from_subagent_id,
                    to_subagent_id,
                } = ev
                {
                    assert_eq!(from_subagent_id, prov_id);
                    assert_eq!(to_subagent_id, canonical_id);
                    saw_rebound = true;
                }
            }

            assert!(saw_rebound, "open subscriber must receive Rebound event");

            // 3. Nested grandchild card projects into parent's hot stream, NOT main transcript.
            let grandchild_id = SubagentId::from("grandchild-1");
            let mut gc = SubagentDelta::new(grandchild_id.clone());
            gc.parent_subagent_id = Some(canonical_id.clone());
            gc.label = Some("Leaf Reader".to_string());
            gc.status = Some(SubagentStatus::Running);
            gc.started_at_ms = Some(11_000);
            coord.upsert(gc, 1, 11_000, &mut main, SubagentRehydration::NotNeeded);

            assert_eq!(
                main.items().len(),
                1,
                "grandchild must not be inserted into main transcript"
            );
            assert_eq!(coord.ordered_summaries().len(), 2);

            // 4. Settle parent; late Running delta without reopen must not regress status.
            let mut done = SubagentDelta::new(canonical_id.clone());
            done.status = Some(SubagentStatus::Completed);
            done.settled_at_ms = Some(15_000);
            done.last_message = Some("All clear.".to_string());
            coord.upsert(done, 1, 15_000, &mut main, SubagentRehydration::NotNeeded);

            let mut stale_running = SubagentDelta::new(canonical_id.clone());
            stale_running.status = Some(SubagentStatus::Running);
            stale_running.started_at_ms = Some(99_999);

            coord.upsert(
                stale_running,
                1,
                16_000,
                &mut main,
                SubagentRehydration::NotNeeded,
            );

            let parent_summary = coord.get_summary(&canonical_id).expect("parent summary");
            assert_eq!(parent_summary.status, SubagentStatus::Completed);
            assert_eq!(parent_summary.started_at_ms, 10_000);
            assert_eq!(parent_summary.settled_at_ms, Some(15_000));
            assert!(!parent_summary.can_stop);

            // 5. Drop handle and persist; dormant SQLite loader reads the subagent cleanly.
            drop(handle);
            coord.persist_dirty(db);
            let dormant = load_dormant_subagent_snapshot(&chat_id, &canonical_id, 50, db.read())
                .expect("dormant snapshot");
            assert_eq!(dormant.summary.label, "Audit Auth");
            assert_eq!(dormant.summary.status, SubagentStatus::Completed);
            assert!(
                dormant.view.items.len() >= 3,
                "expected prompt + assistant + grandchild card in dormant DB"
            );
        });
    }

    #[test]
    fn rebind_preserves_subscriber_drop_tracking_for_lru_eviction() {
        let chat_id = ChatId::from("chat-rebind-subs");

        let mut main = TranscriptReducer::new_for_chat(
            chat_id.clone(),
            ViewSlots::default(),
            ViewPublisherConfig::default(),
        );

        let mut coord = SubagentCoordinator::new(chat_id);
        let prov_id = SubagentId::from("prov-rebind");
        let target_id = SubagentId::from("canon-rebind");
        let mut prov_delta = SubagentDelta::new(prov_id.clone());
        prov_delta.label = Some("Provisional".to_string());
        prov_delta.status = Some(SubagentStatus::Running);
        prov_delta.started_at_ms = Some(1_000);

        coord.upsert(
            prov_delta,
            1,
            1_000,
            &mut main,
            SubagentRehydration::NotNeeded,
        );

        let mut target_delta = SubagentDelta::new(target_id.clone());
        target_delta.label = Some("Canonical".to_string());
        target_delta.status = Some(SubagentStatus::Running);
        target_delta.started_at_ms = Some(1_100);

        coord.upsert(
            target_delta,
            1,
            1_100,
            &mut main,
            SubagentRehydration::NotNeeded,
        );

        // Open handles on BOTH streams before rebinding prov -> target.
        let (_snap_a, handle_prov, _) = coord
            .open_stream(&prov_id, Some(20), false, SubagentRehydration::NotNeeded)
            .expect("open provisional stream");
        let (_snap_b, handle_target, _) = coord
            .open_stream(&target_id, Some(20), false, SubagentRehydration::NotNeeded)
            .expect("open target stream");
        coord.rebind(&prov_id, &target_id, 1_200, &mut main);

        assert_eq!(
            coord.entries[&target_id]
                .stream
                .as_ref()
                .expect("merged stream")
                .subscriber_count(),
            2
        );

        // Drop provisional handle first: count must drop to 1.
        drop(handle_prov);

        assert_eq!(
            coord.entries[&target_id]
                .stream
                .as_ref()
                .expect("merged stream")
                .subscriber_count(),
            1
        );

        // Drop canonical handle: count must drop cleanly to 0 so LRU eviction is unblocked.
        drop(handle_target);

        assert_eq!(
            coord.entries[&target_id]
                .stream
                .as_ref()
                .expect("merged stream")
                .subscriber_count(),
            0
        );
    }

    #[test]
    fn lru_eviction_queues_dirty_snapshots_for_deferred_persistence_and_marks_rehydration() {
        let chat_id = ChatId::from("chat-evict-queue");

        with_test_db(&chat_id, |db| {
            let mut main = TranscriptReducer::new_for_chat(
                chat_id.clone(),
                ViewSlots::default(),
                ViewPublisherConfig::default(),
            );

            let mut coord = SubagentCoordinator::new(chat_id.clone());

            // Create MAX_HOT_SUBAGENT_STREAMS + 1 completed subagents with transcripts so the oldest
            // hot stream gets evicted without touching SQLite inside the coordinator.
            for idx in 0..=MAX_HOT_SUBAGENT_STREAMS {
                let id = SubagentId::from(format!("sub-{idx}"));
                let mut delta = SubagentDelta::new(id.clone());
                delta.label = Some(format!("Worker {idx}"));
                delta.status = Some(SubagentStatus::Running);
                delta.started_at_ms = Some(1_000 + idx as u64);

                coord.upsert(
                    delta,
                    1,
                    1_000 + idx as u64,
                    &mut main,
                    SubagentRehydration::NotNeeded,
                );

                coord.apply_transcript_event(
                    &id,
                    None,
                    TranscriptEvent::AssistantTextDelta(format!("output-{idx}")),
                    Vec::new(),
                    1,
                    2_000 + idx as u64,
                    &mut main,
                    SubagentRehydration::NotNeeded,
                );

                let mut done = SubagentDelta::new(id);
                done.status = Some(SubagentStatus::Completed);
                done.settled_at_ms = Some(3_000 + idx as u64);

                coord.upsert(
                    done,
                    1,
                    3_000 + idx as u64,
                    &mut main,
                    SubagentRehydration::NotNeeded,
                );
            }

            let evicted = coord.take_pending_evicted_persists();
            assert_eq!(evicted.len(), 1);
            assert_eq!(evicted[0].subagent_id, SubagentId::from("sub-0"));
            assert!(!evicted[0].plan.is_no_change());
            assert!(coord.needs_rehydration(&SubagentId::from("sub-0")));

            // Flush deferred snapshots outside the coordinator, then rehydrate cold stream cleanly.
            let failed = persist_dirty_subagents(db, &chat_id, evicted);
            assert!(failed.is_empty());
            let reloaded =
                load_subagent_tail_window(db.read(), &chat_id, &SubagentId::from("sub-0"))
                    .expect("reload subagent tail window");
            assert!(matches!(
                reloaded,
                InitialTranscriptWindow::PersistedComplete(ref items) if !items.is_empty()
            ));

            let (snap, _handle, _) = coord
                .open_stream(
                    &SubagentId::from("sub-0"),
                    Some(20),
                    false,
                    SubagentRehydration::Loaded(reloaded),
                )
                .expect("reopen evicted stream");
            assert!(!snap.view.items.is_empty());
        });
    }

    #[test]
    fn partial_window_subagent_checkpoint_rebind_and_failure_preserve_older_sqlite_rows() {
        let chat_id = ChatId::from("chat-sub-partial");
        let sub_id = SubagentId::from("sub-partial-1");

        with_test_db(&chat_id, |db| {
            let summary = SubagentSummary {
                subagent_id: sub_id.clone(),
                parent_subagent_id: None,
                turn: 1,
                label: "Deep Explorer".to_string(),
                agent_type: None,
                model: None,
                effort: None,
                status: SubagentStatus::Completed,
                started_at_ms: 1_000,
                settled_at_ms: Some(2_000),
                tokens: None,
                tool_count: None,
                current_operation: None,
                last_message: None,
                error: None,
                is_background: false,
                can_stop: false,
                has_transcript: true,
            };

            let all_items: Vec<TranscriptItem> = (0..10)
                .map(|i| sub_assistant_item(&format!("s-{i}"), 1, &format!("msg-{i}")))
                .collect();

            db.upsert_chat_subagent(&chat_id, &summary, Some(2_000))
                .expect("seed subagent");
            db.replace_subagent_transcript(&chat_id, &sub_id, &all_items)
                .expect("seed 10 subagent rows");

            let mut main = TranscriptReducer::new_for_chat(
                chat_id.clone(),
                ViewSlots::default(),
                ViewPublisherConfig::default(),
            );

            let mut coord = SubagentCoordinator::new(chat_id.clone());
            let records = db.read().list_chat_subagents(&chat_id).expect("list subs");
            coord.seed_from_storage(records);

            // Failed SQLite rehydration must NOT open an empty overwriting stream.
            assert!(
                coord
                    .open_stream(&sub_id, Some(5), false, SubagentRehydration::Failed)
                    .is_none()
            );

            // Hydrate a partial tail (first_seq = 6, items = 6..10).
            let partial = InitialTranscriptWindow::PersistedTail {
                first_seq: 6,
                total_items: 10,
                items: all_items[6..10].to_vec(),
            };

            let (snap, _handle, _) = coord
                .open_stream(
                    &sub_id,
                    Some(4),
                    false,
                    SubagentRehydration::Loaded(partial),
                )
                .expect("open partial stream");
            assert_eq!(snap.view.cursor.start_index, 6);
            assert_eq!(snap.view.cursor.total_items, 10);

            // lookup_page_before serves 8..10 in memory and falls back to Dormant at first_seq = 6.
            assert!(matches!(
                coord.lookup_page_before(&sub_id, 10, 2),
                SubagentPageLookup::Hot(page) if page.cursor.start_index == 8 && page.items.len() == 2
            ));
            assert!(matches!(
                coord.lookup_page_before(&sub_id, 6, 4),
                SubagentPageLookup::Dormant {
                    min_total_items: 10,
                    ..
                }
            ));

            // Appending live output emits Incremental plan only (never FullReplace), even after a
            // simulated persist failure.
            coord.apply_transcript_event(
                &sub_id,
                None,
                TranscriptEvent::AssistantTextDelta("live-10".to_string()),
                Vec::new(),
                1,
                3_000,
                &mut main,
                SubagentRehydration::NotNeeded,
            );

            let first_dirty = coord.take_dirty_for_persist();
            assert_eq!(first_dirty.len(), 1);
            assert!(matches!(
                first_dirty[0].plan,
                PersistencePlan::Incremental {
                    truncate_from_seq: None,
                    ref upserts,
                } if upserts.len() == 1 && upserts[0].0 == 10
            ));

            // Simulate transient SQLite failure and restore dirty tracking.
            coord.restore_dirty_after_persist_failure(vec![FailedSubagentPersist {
                snapshot: first_dirty.into_iter().next().expect("snapshot"),
                meta_failed: false,
                items_failed: true,
            }]);

            let retry_dirty = coord.take_dirty_for_persist();
            assert_eq!(retry_dirty.len(), 1);
            assert!(matches!(
                retry_dirty[0].plan,
                PersistencePlan::Incremental {
                    truncate_from_seq: None,
                    ref upserts,
                } if upserts.len() == 1 && upserts[0].0 == 10
            ));

            let failed = persist_dirty_subagents(db, &chat_id, retry_dirty);
            assert!(failed.is_empty());

            // Older rows 0..6 in SQLite must remain intact alongside row 10.
            let stored = db
                .read()
                .load_transcript_page(
                    TranscriptStorageTarget::Subagent {
                        chat_id: &chat_id,
                        subagent_id: &sub_id,
                    },
                    None,
                    20,
                )
                .expect("read all subagent rows");

            assert_eq!(stored.total_items, 11);
            assert_eq!(stored.items[0].id().as_str(), "s-0");
            assert_eq!(stored.items[5].id().as_str(), "s-5");
            assert!(matches!(
                &stored.items[10],
                TranscriptItem::AssistantMessage(msg) if msg.text == "live-10"
            ));

            // Rebinding a provisional hot stream into this partial target must keep first_seq > 0.
            let prov_id = SubagentId::from("prov-into-partial");
            let mut prov_delta = SubagentDelta::new(prov_id.clone());
            prov_delta.label = Some("Provisional".to_string());
            prov_delta.status = Some(SubagentStatus::Running);
            prov_delta.started_at_ms = Some(900);

            coord.upsert(
                prov_delta,
                1,
                900,
                &mut main,
                SubagentRehydration::NotNeeded,
            );

            coord.apply_transcript_event(
                &prov_id,
                None,
                TranscriptEvent::AssistantTextDelta("from-provisional".to_string()),
                Vec::new(),
                1,
                950,
                &mut main,
                SubagentRehydration::NotNeeded,
            );

            coord.rebind(&prov_id, &sub_id, 3_500, &mut main);
            let target_stream = coord.entries[&sub_id].stream.as_ref().expect("hot target");
            assert_eq!(target_stream.reducer.first_seq(), 6);

            let post_rebind_dirty = coord.take_dirty_for_persist();
            assert_eq!(post_rebind_dirty.len(), 1);
            assert!(matches!(
                post_rebind_dirty[0].plan,
                PersistencePlan::Incremental {
                    truncate_from_seq: None,
                    ref upserts,
                } if upserts.len() == 1 && upserts[0].0 == 11
            ));

            let failed = persist_dirty_subagents(db, &chat_id, post_rebind_dirty);
            assert!(failed.is_empty());

            let after_rebind = db
                .read()
                .load_transcript_page(
                    TranscriptStorageTarget::Subagent {
                        chat_id: &chat_id,
                        subagent_id: &sub_id,
                    },
                    None,
                    20,
                )
                .expect("read after rebind");
            assert_eq!(after_rebind.total_items, 12);
            assert_eq!(after_rebind.items[0].id().as_str(), "s-0");

            // Applying shorter loaded history onto a partial window must keep first_seq > 0 and
            // must not emit FullReplace or drop older SQLite rows.
            let _ = coord.apply_loaded_history(
                &sub_id,
                LoadedSubagentHistory {
                    events: vec![TranscriptEvent::AssistantTextDelta(
                        "partial-refresh".to_string(),
                    )],
                    summary_patch: None,
                    refresh_on_reopen: false,
                },
                vec![Vec::new()],
                1,
                3_600,
                &mut main,
                SubagentRehydration::NotNeeded,
            );

            let stream_after_history = coord.entries[&sub_id].stream.as_ref().expect("hot target");
            assert_eq!(stream_after_history.reducer.first_seq(), 6);
            assert_eq!(stream_after_history.reducer.total_items(), 12);
            assert!(coord.take_dirty_for_persist().is_empty());
        });
    }

    #[test]
    fn evicted_subagent_persist_failure_retries_until_reopened_hot() {
        let chat_id = ChatId::from("chat-evict-retry");

        with_test_db(&chat_id, |db| {
            let mut main = TranscriptReducer::new_for_chat(
                chat_id.clone(),
                ViewSlots::default(),
                ViewPublisherConfig::default(),
            );

            let mut coord = SubagentCoordinator::new(chat_id.clone());

            for idx in 0..=MAX_HOT_SUBAGENT_STREAMS {
                let id = SubagentId::from(format!("sub-retry-{idx}"));
                let mut delta = SubagentDelta::new(id.clone());
                delta.label = Some(format!("Worker {idx}"));
                delta.status = Some(SubagentStatus::Running);
                delta.started_at_ms = Some(1_000 + idx as u64);

                coord.upsert(
                    delta,
                    1,
                    1_000 + idx as u64,
                    &mut main,
                    SubagentRehydration::NotNeeded,
                );

                coord.apply_transcript_event(
                    &id,
                    None,
                    TranscriptEvent::AssistantTextDelta(format!("body-{idx}")),
                    Vec::new(),
                    1,
                    2_000 + idx as u64,
                    &mut main,
                    SubagentRehydration::NotNeeded,
                );

                let mut done = SubagentDelta::new(id);
                done.status = Some(SubagentStatus::Completed);
                done.settled_at_ms = Some(3_000 + idx as u64);

                coord.upsert(
                    done,
                    1,
                    3_000 + idx as u64,
                    &mut main,
                    SubagentRehydration::NotNeeded,
                );
            }

            let evicted_id = SubagentId::from("sub-retry-0");
            let evicted = coord.take_pending_evicted_persists();
            assert_eq!(evicted.len(), 1);
            assert_eq!(evicted[0].subagent_id, evicted_id);

            // Simulate persist failure on evicted subagent: retry queue retains the failed plan.
            let failed_snapshot = evicted.into_iter().next().expect("evicted snapshot");

            coord.restore_dirty_after_persist_failure(vec![FailedSubagentPersist {
                snapshot: failed_snapshot,
                meta_failed: true,
                items_failed: true,
            }]);

            let retried = coord.take_pending_evicted_persists();
            assert_eq!(retried.len(), 1);
            assert_eq!(retried[0].subagent_id, evicted_id);
            assert!(!retried[0].plan.is_no_change());

            // Simulate another failure, then reopen hot: stale retry must be skipped once hot.
            let stale_snapshot = retried.into_iter().next().expect("retried snapshot");

            let stale_copy = DirtySubagentPersist {
                subagent_id: stale_snapshot.subagent_id.clone(),
                summary: stale_snapshot.summary.clone(),
                persist_meta: stale_snapshot.persist_meta,
                plan: stale_snapshot.plan.clone(),
                stream_generation: stale_snapshot.stream_generation,
            };

            coord.restore_dirty_after_persist_failure(vec![FailedSubagentPersist {
                snapshot: stale_snapshot,
                meta_failed: false,
                items_failed: true,
            }]);

            let (_snap, _handle, _) = coord
                .open_stream(
                    &evicted_id,
                    Some(20),
                    false,
                    SubagentRehydration::Loaded(InitialTranscriptWindow::PersistedComplete(vec![
                        sub_assistant_item("fresh-0", 1, "reloaded"),
                    ])),
                )
                .expect("reopen hot");

            // Opening hot cleared queued stale retry for `evicted_id` and bumped stream_generation.
            let pending_after_open = coord.take_pending_evicted_persists();

            assert!(
                pending_after_open
                    .iter()
                    .all(|entry| entry.subagent_id != evicted_id)
            );

            // A late failure callback from the old stream generation must not pollute the hot stream.
            coord.restore_dirty_after_persist_failure(vec![FailedSubagentPersist {
                snapshot: stale_copy,
                meta_failed: false,
                items_failed: true,
            }]);

            assert!(!coord.entries[&evicted_id].has_dirty_items());
            assert!(coord.take_pending_evicted_persists().is_empty());

            // Keep db parameter used so test exercises real SQLite setup too.
            let _ = db.read().list_chat_subagents(&chat_id).expect("list");
        });
    }
}
