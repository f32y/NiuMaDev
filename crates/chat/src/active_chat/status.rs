//! Lock-free status snapshots published via `tokio::sync::watch` and RAII `CoreGuard`
//! synchronization so every `ChatCore` mutation keeps hot readers lock-free and up to date.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nmd_base::id::{ExternalChatId, ProviderId, TranscriptItemId};
use nmd_protocol::chat::{ChatPhase, QueuePauseReason};
use nmd_protocol::provider::ProviderType;
use parking_lot::MutexGuard;
use tokio::sync::watch;

use super::ChatCore;
use crate::agent_client::SharedAgentClient;

/// Lock-free status snapshot published by `ActiveChat` over `tokio::sync::watch`.
/// High-frequency status, lifecycle, and observer reads borrow this without acquiring `core`.
#[derive(Clone)]
pub(super) struct SessionStatusSnapshot {
    pub(super) phase: ChatPhase,
    pub(super) is_live: bool,
    pub(super) closed: bool,
    pub(super) provider_id: ProviderId,
    pub(super) provider_kind: ProviderType,
    pub(super) external_chat_id: ExternalChatId,
    pub(super) is_queue_paused_by_error: bool,
    pub(super) transcript_item_count: usize,
    pub(super) last_item_id: Option<TranscriptItemId>,
    pub(super) pending_handoff_text: Option<String>,
    pub(super) client: Option<SharedAgentClient>,
    pub(super) busy_for_external_sync: bool,
}

impl SessionStatusSnapshot {
    pub(super) fn from_core(core: &ChatCore) -> Self {
        let items = core.publisher.items();
        let phase = core.publisher.slots().phase;
        let is_live = core.client.is_some();

        Self {
            phase,
            is_live,
            closed: core.closed,
            provider_id: core.provider_id.clone(),
            provider_kind: core.provider_kind,
            external_chat_id: core.external_chat_id.clone(),
            is_queue_paused_by_error: core.queue.paused_reason() == Some(QueuePauseReason::Error),
            transcript_item_count: items.len(),
            last_item_id: items.last().map(|item| item.id().clone()),
            pending_handoff_text: core.pending_handoff_text.clone(),
            client: core.client.clone(),
            busy_for_external_sync: compute_busy_for_external_sync(core, phase),
        }
    }

    /// Updates changed fields in place and returns `true` only when at least one tracked field
    /// changed, keeping hot streaming text deltas allocation-free.
    pub(super) fn sync_from(&mut self, core: &ChatCore) -> bool {
        let items = core.publisher.items();
        let phase = core.publisher.slots().phase;
        let is_live = core.client.is_some();
        let is_queue_paused_by_error = core.queue.paused_reason() == Some(QueuePauseReason::Error);
        let transcript_item_count = items.len();
        let next_last_item_id = items.last().map(|item| item.id());
        let busy_for_external_sync = compute_busy_for_external_sync(core, phase);

        let client_changed = match (&self.client, &core.client) {
            (Some(prev), Some(next)) => !Arc::ptr_eq(prev, next),
            (None, None) => false,
            _ => true,
        };

        let last_id_changed = self.last_item_id.as_ref() != next_last_item_id;
        let handoff_changed = self.pending_handoff_text != core.pending_handoff_text;

        if self.phase == phase
            && self.is_live == is_live
            && self.closed == core.closed
            && self.provider_id == core.provider_id
            && self.provider_kind == core.provider_kind
            && self.external_chat_id == core.external_chat_id
            && self.is_queue_paused_by_error == is_queue_paused_by_error
            && self.transcript_item_count == transcript_item_count
            && !last_id_changed
            && !handoff_changed
            && !client_changed
            && self.busy_for_external_sync == busy_for_external_sync
        {
            return false;
        }

        self.phase = phase;
        self.is_live = is_live;
        self.closed = core.closed;

        if self.provider_id != core.provider_id {
            self.provider_id = core.provider_id.clone();
        }

        self.provider_kind = core.provider_kind;

        if self.external_chat_id != core.external_chat_id {
            self.external_chat_id = core.external_chat_id.clone();
        }

        self.is_queue_paused_by_error = is_queue_paused_by_error;
        self.transcript_item_count = transcript_item_count;

        if last_id_changed {
            self.last_item_id = next_last_item_id.cloned();
        }
        if handoff_changed {
            self.pending_handoff_text = core.pending_handoff_text.clone();
        }
        if client_changed {
            self.client = core.client.clone();
        }

        self.busy_for_external_sync = busy_for_external_sync;

        true
    }
}

fn compute_busy_for_external_sync(core: &ChatCore, phase: ChatPhase) -> bool {
    core.client.is_some()
        && (phase.is_working()
            || core.turn_in_flight
            || core.waiting_for_background_work
            || core.has_awaited_background_work()
            || core.publisher.has_in_progress_tool_calls()
            || core.has_pending_interactions()
            || core.subagents.has_active())
}

/// RAII guard over `MutexGuard<'a, ChatCore>` that refreshes the lock-free `watch` snapshot
/// automatically whenever `ChatCore` is mutated.
pub(super) struct CoreGuard<'a> {
    guard: MutexGuard<'a, ChatCore>,
    status_tx: &'a watch::Sender<SessionStatusSnapshot>,
}

impl<'a> CoreGuard<'a> {
    pub(super) fn new(
        guard: MutexGuard<'a, ChatCore>,
        status_tx: &'a watch::Sender<SessionStatusSnapshot>,
    ) -> Self {
        Self { guard, status_tx }
    }
}

impl Deref for CoreGuard<'_> {
    type Target = ChatCore;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl DerefMut for CoreGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

impl Drop for CoreGuard<'_> {
    fn drop(&mut self) {
        self.status_tx
            .send_if_modified(|snap| snap.sync_from(&self.guard));
    }
}

/// Lock-free activity flags maintained by `SessionSupervisorActor` for external sync suppression.
#[derive(Default)]
pub(super) struct SupervisorActivityFlags {
    pub(super) turn_active: AtomicBool,
    pub(super) reactive_settle_armed: AtomicBool,
}

impl SupervisorActivityFlags {
    pub(super) fn is_active(&self) -> bool {
        self.turn_active.load(Ordering::Acquire)
            || self.reactive_settle_armed.load(Ordering::Acquire)
    }
}
