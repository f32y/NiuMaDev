//! Lock-free status snapshots published via `tokio::sync::watch` and RAII `CoreGuard`
//! synchronization so every `ChatCore` mutation keeps hot readers lock-free and up to date.

use std::mem;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nmd_base::id::{ChatId, ExternalChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_protocol::chat::{ChatPhase, QueuePauseReason, TranscriptItem};
use nmd_protocol::provider::ProviderType;
use parking_lot::MutexGuard;
use tokio::sync::watch;

use super::ChatCore;
use super::domain_events::{SessionDomainEvent, emit_domain_event};
use crate::agent_client::SharedAgentClient;
use crate::host_events::HostEventBus;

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

fn sync_value<T: PartialEq>(dst: &mut T, next: T) -> bool {
    if *dst == next {
        return false;
    }
    *dst = next;
    true
}

fn sync_cloned<T: PartialEq + Clone>(dst: &mut T, next: &T) -> bool {
    if dst == next {
        return false;
    }
    *dst = next.clone();
    true
}

fn sync_opt_cloned<T: PartialEq + Clone>(dst: &mut Option<T>, next: Option<&T>) -> bool {
    if dst.as_ref() == next {
        return false;
    }
    *dst = next.cloned();
    true
}

impl SessionStatusSnapshot {
    pub(super) fn from_core(core: &ChatCore) -> Self {
        let items = core.publisher.items();
        let phase = core.publisher.slots().phase;

        Self {
            phase,
            is_live: core.client.is_some(),
            closed: core.closed,
            provider_id: core.provider_id.clone(),
            provider_kind: core.provider_kind,
            external_chat_id: core.external_chat_id.clone(),
            is_queue_paused_by_error: core.queue.paused_reason() == Some(QueuePauseReason::Error),
            transcript_item_count: core.publisher.total_items(),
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

        let mut changed = false;
        changed |= sync_value(&mut self.phase, phase);
        changed |= sync_value(&mut self.is_live, core.client.is_some());
        changed |= sync_value(&mut self.closed, core.closed);
        changed |= sync_cloned(&mut self.provider_id, &core.provider_id);
        changed |= sync_value(&mut self.provider_kind, core.provider_kind);
        changed |= sync_cloned(&mut self.external_chat_id, &core.external_chat_id);
        changed |= sync_value(
            &mut self.is_queue_paused_by_error,
            core.queue.paused_reason() == Some(QueuePauseReason::Error),
        );

        changed |= sync_value(
            &mut self.transcript_item_count,
            core.publisher.total_items(),
        );
        changed |= sync_opt_cloned(&mut self.last_item_id, items.last().map(TranscriptItem::id));
        changed |= sync_cloned(&mut self.pending_handoff_text, &core.pending_handoff_text);

        let client_changed = match (&self.client, &core.client) {
            (Some(prev), Some(next)) => !Arc::ptr_eq(prev, next),
            (None, None) => false,
            _ => true,
        };

        if client_changed {
            self.client = core.client.clone();
            changed = true;
        }

        changed |= sync_value(
            &mut self.busy_for_external_sync,
            compute_busy_for_external_sync(core, phase),
        );

        changed
    }
}

fn compute_busy_for_external_sync(core: &ChatCore, phase: ChatPhase) -> bool {
    core.client.is_some()
        && (phase.is_working()
            || core.turn_in_flight
            || core.waiting_for_background_work
            || core.has_awaited_background_work()
            || core.publisher.has_in_progress_tool_calls()
            || core.has_blocking_pending_interactions()
            || core.subagents.has_active())
}

/// RAII guard over `MutexGuard<'a, ChatCore>` that refreshes the lock-free `watch` snapshot
/// and dispatches queued `SessionDomainEvent`s off-lock whenever `ChatCore` is mutated.
pub(super) struct CoreGuard<'a> {
    guard: Option<MutexGuard<'a, ChatCore>>,
    status_tx: &'a watch::Sender<SessionStatusSnapshot>,
    chat_id: &'a ChatId,
    workspace_id: &'a WorkspaceId,
    host_events: Option<&'a HostEventBus>,
}

impl<'a> CoreGuard<'a> {
    pub(super) fn new(
        guard: MutexGuard<'a, ChatCore>,
        status_tx: &'a watch::Sender<SessionStatusSnapshot>,
        chat_id: &'a ChatId,
        workspace_id: &'a WorkspaceId,
        host_events: Option<&'a HostEventBus>,
    ) -> Self {
        Self {
            guard: Some(guard),
            status_tx,
            chat_id,
            workspace_id,
            host_events,
        }
    }
}

impl Deref for CoreGuard<'_> {
    type Target = ChatCore;

    fn deref(&self) -> &Self::Target {
        self.guard.as_ref().expect("CoreGuard lock held until drop")
    }
}

impl DerefMut for CoreGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.as_mut().expect("CoreGuard lock held until drop")
    }
}

impl Drop for CoreGuard<'_> {
    fn drop(&mut self) {
        let Some(mut guard) = self.guard.take() else {
            return;
        };

        self.status_tx
            .send_if_modified(|snap| snap.sync_from(&guard));

        let summary_dirty = mem::take(&mut guard.summary_dirty);

        let events = if guard.pending_domain_events.is_empty() {
            Vec::new()
        } else {
            mem::take(&mut guard.pending_domain_events)
        };

        let title = if !events.is_empty() && self.host_events.is_some() {
            guard.effective_title().to_string()
        } else {
            String::new()
        };

        drop(guard);

        if let Some(bus) = self.host_events {
            for event in events {
                emit_domain_event(Some(bus), self.chat_id, self.workspace_id, &title, event);
            }

            if summary_dirty {
                emit_domain_event(
                    Some(bus),
                    self.chat_id,
                    self.workspace_id,
                    &title,
                    SessionDomainEvent::SummaryChanged,
                );
            }
        }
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
