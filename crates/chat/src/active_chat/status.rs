//! Lock-free session status snapshots published via `tokio::sync::watch` by `SessionSupervisor`.

use std::sync::Arc;

use nmd_base::id::{ExternalChatId, ProviderId, TranscriptItemId};
use nmd_chat_core::format_assistant_reply_preview;
use nmd_protocol::chat::{ChatPhase, QueuePauseReason, TranscriptItem, ViewSlots};
use nmd_protocol::provider::ProviderType;

use crate::active_chat::supervisor::SessionSupervisor;
use crate::agent_client::{ClientCapabilities, SharedAgentClient};

const PREVIEW_SCAN_LIMIT: usize = 10;
const PREVIEW_MAX_CHARS: usize = 140;

/// Lock-free status snapshot published by `SessionSupervisor` over `tokio::sync::watch`.
/// High-frequency status, lifecycle, slot, and observer reads borrow this without touching the actor.
#[derive(Clone)]
pub struct SessionStatusSnapshot {
    pub phase: ChatPhase,
    pub is_live: bool,
    pub closed: bool,
    pub provider_id: ProviderId,
    pub provider_kind: ProviderType,
    pub external_chat_id: ExternalChatId,
    pub capabilities: ClientCapabilities,
    pub slots: Arc<ViewSlots>,
    pub auto_title: Arc<str>,
    pub custom_title: Option<Arc<str>>,
    pub latest_assistant_preview: Option<Arc<str>>,
    pub is_queue_paused_by_error: bool,
    pub transcript_item_count: usize,
    pub last_item_id: Option<TranscriptItemId>,
    pub pending_handoff_text: Option<String>,
    pub client: Option<SharedAgentClient>,
    pub busy_for_external_sync: bool,
    pub turn_active: bool,
    pub reactive_settle_armed: bool,
    pub external_sync_monitoring: bool,
    pub estimated_memory_bytes: usize,
    pub coalesce_ms: u64,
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

fn sync_arc_str(dst: &mut Arc<str>, next: &str) -> bool {
    if dst.as_ref() == next {
        return false;
    }

    *dst = Arc::from(next);
    true
}

fn sync_opt_arc_str(dst: &mut Option<Arc<str>>, next: Option<&str>) -> bool {
    if dst.as_deref() == next {
        return false;
    }

    *dst = next.map(Arc::from);
    true
}

pub(super) fn compute_latest_assistant_preview(items: &[TranscriptItem]) -> Option<String> {
    items
        .iter()
        .rev()
        .take(PREVIEW_SCAN_LIMIT)
        .find_map(|item| match item {
            TranscriptItem::AssistantMessage(msg) => {
                format_assistant_reply_preview(&msg.text, PREVIEW_MAX_CHARS)
            }
            _ => None,
        })
}

impl SessionStatusSnapshot {
    pub(super) fn from_supervisor(sup: &SessionSupervisor) -> Self {
        let items = sup.publisher.items();
        let slots = sup.publisher.slots();
        let phase = slots.phase;

        Self {
            phase,
            is_live: sup.conn.client.is_some(),
            closed: sup.conn.closed,
            provider_id: sup.conn.provider_id.clone(),
            provider_kind: sup.conn.provider_kind,
            external_chat_id: sup.conn.external_chat_id.clone(),
            capabilities: sup.conn.capabilities.clone(),
            slots: Arc::new(slots.clone()),
            auto_title: Arc::from(sup.config.auto_title.as_str()),
            custom_title: sup.config.custom_title.as_deref().map(Arc::from),
            latest_assistant_preview: compute_latest_assistant_preview(items).map(Arc::from),
            is_queue_paused_by_error: sup.queue.paused_reason() == Some(QueuePauseReason::Error),
            transcript_item_count: sup.publisher.total_items(),
            last_item_id: items.last().map(|item| item.id().clone()),
            pending_handoff_text: sup.turn.pending_handoff_text.clone(),
            client: sup.conn.client.clone(),
            busy_for_external_sync: compute_busy_for_external_sync(sup, phase),
            turn_active: sup.is_turn_active(),
            reactive_settle_armed: sup.is_reactive_settle_armed(),
            external_sync_monitoring: sup.checkpoint.external_sync_monitoring,
            estimated_memory_bytes: sup.estimate_memory_bytes(),
            coalesce_ms: sup.coalesce_ms,
        }
    }

    /// Updates changed fields in place and returns `true` only when at least one tracked field
    /// changed. When `refresh_derived` is `false`, heavy fields (`slots`, preview, memory) are
    /// skipped so per-token streaming deltas stay allocation-free and trigger zero watch wakeups.
    pub(super) fn sync_from(&mut self, sup: &SessionSupervisor, refresh_derived: bool) -> bool {
        let items = sup.publisher.items();
        let slots = sup.publisher.slots();
        let phase = slots.phase;

        let mut changed = false;
        changed |= sync_value(&mut self.phase, phase);
        changed |= sync_value(&mut self.is_live, sup.conn.client.is_some());
        changed |= sync_value(&mut self.closed, sup.conn.closed);
        changed |= sync_cloned(&mut self.provider_id, &sup.conn.provider_id);
        changed |= sync_value(&mut self.provider_kind, sup.conn.provider_kind);
        changed |= sync_cloned(&mut self.external_chat_id, &sup.conn.external_chat_id);
        changed |= sync_cloned(&mut self.capabilities, &sup.conn.capabilities);
        changed |= sync_value(
            &mut self.is_queue_paused_by_error,
            sup.queue.paused_reason() == Some(QueuePauseReason::Error),
        );

        changed |= sync_value(&mut self.transcript_item_count, sup.publisher.total_items());
        changed |= sync_opt_cloned(&mut self.last_item_id, items.last().map(TranscriptItem::id));
        changed |= sync_cloned(
            &mut self.pending_handoff_text,
            &sup.turn.pending_handoff_text,
        );

        let client_changed = match (&self.client, &sup.conn.client) {
            (Some(prev), Some(next)) => !Arc::ptr_eq(prev, next),
            (None, None) => false,
            _ => true,
        };

        if client_changed {
            self.client = sup.conn.client.clone();
            changed = true;
        }

        changed |= sync_value(
            &mut self.busy_for_external_sync,
            compute_busy_for_external_sync(sup, phase),
        );
        changed |= sync_value(&mut self.turn_active, sup.is_turn_active());
        changed |= sync_value(
            &mut self.reactive_settle_armed,
            sup.is_reactive_settle_armed(),
        );

        changed |= sync_value(
            &mut self.external_sync_monitoring,
            sup.checkpoint.external_sync_monitoring,
        );
        changed |= sync_value(&mut self.coalesce_ms, sup.coalesce_ms);

        if refresh_derived {
            if *self.slots != *slots {
                self.slots = Arc::new(slots.clone());
                changed = true;
            }

            changed |= sync_arc_str(&mut self.auto_title, &sup.config.auto_title);
            changed |= sync_opt_arc_str(&mut self.custom_title, sup.config.custom_title.as_deref());

            let next_preview = compute_latest_assistant_preview(items);
            changed |=
                sync_opt_arc_str(&mut self.latest_assistant_preview, next_preview.as_deref());

            changed |= sync_value(
                &mut self.estimated_memory_bytes,
                sup.estimate_memory_bytes(),
            );
        }

        changed
    }
}

fn compute_busy_for_external_sync(sup: &SessionSupervisor, phase: ChatPhase) -> bool {
    sup.conn.client.is_some()
        && (phase.is_working()
            || sup.turn.turn_in_flight
            || sup.turn.waiting_for_background_work
            || sup.has_awaited_background_work()
            || sup.publisher.has_in_progress_tool_calls()
            || sup.has_blocking_pending_interactions()
            || sup.subagent.subagents.has_active())
}
