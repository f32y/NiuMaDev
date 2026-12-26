//! Subagent transcript hydration, pagination, stopping, and background task stop dispatch.

use std::sync::Arc;

use gpui_tokio::spawn_blocking;
use nmd_base::FieldPatch;
use nmd_base::id::{BackgroundTaskId, ExternalChatId, SubagentId};
use nmd_protocol::chat::{
    BackgroundTaskStatus, BlobRef, ChatSnapshot, SubagentStatus, SubagentStopOutcome,
    SubagentStreamEvent, SubagentViewSnapshot,
};
use tokio::sync::broadcast;
use tracing::warn;

use super::background_tasks::upsert_background_task;
use super::domain_events::SessionDomainEvent;
use super::inline_images::{persist_inline_images, take_transcript_event_images};
use super::{ActiveChat, ChatCore, ReactiveSettleAction};
use crate::agent_client::{SharedAgentClient, SubagentDelta};
use crate::diff_builder::ensure_items_diffs_precomputed;
use crate::error::ChatError;
use crate::subagent_coordinator::{
    DirtySubagentPersist, SubagentPageLookup, SubagentRehydration, SubagentStreamHandle,
    load_dormant_subagent_page, load_subagent_tail_window, persist_dirty_subagents,
};
use crate::time::now_ms;

impl ActiveChat {
    pub(super) async fn flush_subagent_persists(&self, dirty: Vec<DirtySubagentPersist>) {
        if dirty.is_empty() {
            return;
        }

        let chat_id = self.chat_id.clone();

        let failed = self
            .db
            .write(move |db| Ok(persist_dirty_subagents(db, &chat_id, dirty)))
            .await
            .unwrap_or_default();

        if !failed.is_empty() {
            self.core
                .lock()
                .subagents
                .restore_dirty_after_persist_failure(failed);
        }
    }

    pub(super) async fn rehydrate_subagent_window_if_needed(
        &self,
        subagent_id: &SubagentId,
        only_for_initial_prompt: bool,
    ) -> SubagentRehydration {
        let (needs_load, pending_evicted) = {
            let mut core = self.core.lock();

            let needs_load = if only_for_initial_prompt {
                core.subagents.needs_initial_prompt_rehydration(subagent_id)
            } else {
                core.subagents.needs_rehydration(subagent_id)
            };

            let pending = needs_load
                .then(|| core.subagents.take_pending_evicted_persist_for(subagent_id))
                .flatten();

            (needs_load, pending)
        };

        if !needs_load {
            return SubagentRehydration::NotNeeded;
        }

        if let Some(pending) = pending_evicted {
            self.flush_subagent_persists(vec![pending]).await;
        }

        let chat_id = self.chat_id.clone();
        let sub_id = subagent_id.clone();

        match self
            .db
            .read(move |db| load_subagent_tail_window(db, &chat_id, &sub_id))
            .await
        {
            Ok(window) => SubagentRehydration::Loaded(window),
            Err(error) => {
                warn!(
                    chat_id = self.chat_id.as_str(),
                    subagent_id = subagent_id.as_str(),
                    %error,
                    "failed to rehydrate subagent transcript tail from SQLite"
                );

                SubagentRehydration::Failed
            }
        }
    }

    pub(super) async fn prepare_db_for_subagent_rebind(&self, from: &SubagentId, to: &SubagentId) {
        if from == to {
            return;
        }

        let dirty = self.core.lock().subagents.take_dirty_for_persist();
        let chat_id = self.chat_id.clone();
        let from_id = from.clone();
        let to_id = to.clone();

        let failed = self
            .db
            .write(move |db| {
                let failed = if dirty.is_empty() {
                    Vec::new()
                } else {
                    persist_dirty_subagents(db, &chat_id, dirty)
                };

                let _ = db.rebind_subagent_id(&chat_id, &from_id, &to_id);

                Ok(failed)
            })
            .await
            .unwrap_or_default();

        if !failed.is_empty() {
            self.core
                .lock()
                .subagents
                .restore_dirty_after_persist_failure(failed);
        }
    }

    pub async fn open_subagent(
        &self,
        subagent_id: &SubagentId,
        page_size: Option<usize>,
    ) -> Option<(SubagentViewSnapshot, SubagentStreamHandle, bool)> {
        let rehydrated = self
            .rehydrate_subagent_window_if_needed(subagent_id, false)
            .await;

        let (result, evicted) = {
            let mut core = self.lock_core_mut();
            let force_refresh_unsettled = core
                .session_policy()
                .force_refresh_unsettled_subagents_on_open;

            let res = core.subagents.open_stream(
                subagent_id,
                page_size,
                force_refresh_unsettled,
                rehydrated,
            );

            let evicted = core.subagents.take_pending_evicted_persists();
            (res, evicted)
        };

        self.flush_subagent_persists(evicted).await;

        result
    }

    pub async fn load_subagent_history_if_needed(
        self: &Arc<Self>,
        subagent_id: SubagentId,
    ) -> Option<SubagentViewSnapshot> {
        struct InFlightSubagentLoadGuard<'a> {
            chat: &'a ActiveChat,
            subagent_id: SubagentId,
        }

        impl Drop for InFlightSubagentLoadGuard<'_> {
            fn drop(&mut self) {
                self.chat
                    .core
                    .lock()
                    .in_flight_subagent_loads
                    .remove(&self.subagent_id);
            }
        }

        let (client, external_chat_id) = {
            let mut core = self.lock_core_mut();
            if !core.in_flight_subagent_loads.insert(subagent_id.clone()) {
                return None;
            }
            (core.client.clone(), core.external_chat_id.clone())
        };

        let in_flight_guard = InFlightSubagentLoadGuard {
            chat: self,
            subagent_id: subagent_id.clone(),
        };

        let result = if let Some(client) = client {
            client
                .load_subagent_history(external_chat_id, subagent_id.clone())
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        drop(in_flight_guard);
        let mut history = result?;

        let raw_event_images: Vec<_> = history
            .events
            .iter_mut()
            .map(take_transcript_event_images)
            .collect();

        let persisted_event_images: Vec<Vec<BlobRef>> =
            if raw_event_images.iter().any(|imgs| !imgs.is_empty()) {
                let blobs = Arc::clone(&self.blobs);
                let cwd = self.cwd.clone();

                spawn_blocking(move || {
                    raw_event_images
                        .into_iter()
                        .map(|raw| {
                            if raw.is_empty() {
                                Vec::new()
                            } else {
                                persist_inline_images(&blobs, &raw, Some(cwd.as_str()))
                            }
                        })
                        .collect()
                })
                .await
                .unwrap_or_else(|_| vec![Vec::new(); history.events.len()])
            } else {
                vec![Vec::new(); history.events.len()]
            };

        let rehydrated = self
            .rehydrate_subagent_window_if_needed(&subagent_id, false)
            .await;

        let (snap, dirty) = {
            let mut core = self.lock_core_mut();

            if core.closed {
                return None;
            }

            let now = now_ms();
            let main_turn = core.publisher.turn_counter();
            let has_summary_patch = history.summary_patch.is_some();
            let prev_terminal = core
                .subagents
                .get_summary(&subagent_id)
                .is_some_and(|summary| summary.status.is_terminal());

            let ChatCore {
                publisher,
                subagents,
                ..
            } = &mut *core;

            let snap = subagents.apply_loaded_history(
                &subagent_id,
                history,
                persisted_event_images,
                main_turn,
                now,
                publisher,
                rehydrated,
            );

            publisher.flush();
            let dirty = subagents.take_dirty_for_persist();

            if has_summary_patch {
                core.summary_dirty = true;

                if let Some(summary) = snap.as_ref().map(|view| &view.summary)
                    && !prev_terminal
                    && summary.status.is_terminal()
                {
                    core.push_domain_event(SessionDomainEvent::SubagentSettled {
                        subagent_id: summary.subagent_id.clone(),
                        status: summary.status,
                    });
                }
            }

            (snap, dirty)
        };

        self.flush_subagent_persists(dirty).await;

        snap
    }

    pub async fn load_subagent_page(
        &self,
        subagent_id: &SubagentId,
        before_index: usize,
        page_size: usize,
    ) -> Option<ChatSnapshot> {
        let (summary, min_total_items) = {
            let core = self.core.lock();

            match core
                .subagents
                .lookup_page_before(subagent_id, before_index, page_size)
            {
                SubagentPageLookup::Hot(snapshot) => return Some(*snapshot),
                SubagentPageLookup::Dormant {
                    summary,
                    min_total_items,
                } => (*summary, min_total_items),
                SubagentPageLookup::Missing => return None,
            }
        };

        let chat_id = self.chat_id.clone();
        let sub_id = subagent_id.clone();

        let mut page = self
            .db
            .read(move |db| {
                let mut page = load_dormant_subagent_page(
                    &chat_id,
                    &sub_id,
                    &summary,
                    before_index,
                    page_size,
                    db,
                );

                if let Some(ref mut snapshot) = page {
                    ensure_items_diffs_precomputed(&mut snapshot.items);
                }

                Ok(page)
            })
            .await
            .ok()
            .flatten()?;

        page.cursor.total_items = page.cursor.total_items.max(min_total_items);

        Some(page)
    }

    async fn stop_active_work_item<F, Fut>(
        self: &Arc<Self>,
        is_active: impl FnOnce(&ChatCore) -> bool,
        stop_rpc: F,
        mark_stopped: impl FnOnce(&mut ChatCore, u64),
    ) -> Result<SubagentStopOutcome, ChatError>
    where
        F: FnOnce(SharedAgentClient, ExternalChatId) -> Fut,
        Fut: Future<Output = Result<SubagentStopOutcome, ChatError>>,
    {
        let (client, external_chat_id, active) = {
            let core = self.core.lock();
            (
                core.client.clone(),
                core.external_chat_id.clone(),
                is_active(&core),
            )
        };

        if !active {
            return Ok(SubagentStopOutcome::NotRunning);
        }
        let Some(client) = client else {
            return Ok(SubagentStopOutcome::NotRunning);
        };

        let outcome = stop_rpc(client, external_chat_id).await?;

        if outcome == SubagentStopOutcome::Stopped {
            let reschedule = {
                let mut core = self.lock_core_mut();
                mark_stopped(&mut core, now_ms());
                core.note_background_work_updated()
            };

            self.checkpoint_to_storage().await;

            if let ReactiveSettleAction::Schedule { epoch, delay_ms } = reschedule {
                self.schedule_reactive_settle(epoch, delay_ms);
            }
        }

        Ok(outcome)
    }

    pub async fn stop_subagent(
        self: &Arc<Self>,
        subagent_id: SubagentId,
    ) -> Result<SubagentStopOutcome, ChatError> {
        let id_check = subagent_id.clone();
        let id_rpc = subagent_id.clone();

        self.stop_active_work_item(
            |core| {
                core.subagents
                    .get_summary(&id_check)
                    .is_some_and(|summary| summary.status.is_active())
            },
            move |client, ext_id| async move { client.stop_subagent(ext_id, id_rpc).await },
            |core, now| {
                let main_turn = core.publisher.turn_counter();
                let mut delta = SubagentDelta::new(subagent_id);
                delta.status = Some(SubagentStatus::Stopped);
                delta.settled_at_ms = Some(now);
                delta.can_stop = Some(false);
                delta.current_operation = FieldPatch::Clear;

                let summary = {
                    let ChatCore {
                        publisher,
                        subagents,
                        ..
                    } = core;

                    let summary = subagents.upsert(
                        delta,
                        main_turn,
                        now,
                        publisher,
                        SubagentRehydration::NotNeeded,
                    );

                    publisher.flush();

                    summary
                };

                core.summary_dirty = true;
                core.push_domain_event(SessionDomainEvent::SubagentSettled {
                    subagent_id: summary.subagent_id,
                    status: summary.status,
                });
            },
        )
        .await
    }

    pub async fn stop_background_task(
        self: &Arc<Self>,
        task_id: BackgroundTaskId,
    ) -> Result<SubagentStopOutcome, ChatError> {
        let id_check = task_id.clone();
        let id_rpc = task_id.clone();

        self.stop_active_work_item(
            |core| {
                core.background_tasks
                    .get(&id_check)
                    .and_then(|slot| slot.task.as_ref())
                    .is_some_and(|task| task.status.is_active())
            },
            move |client, ext_id| async move { client.stop_background_task(ext_id, id_rpc).await },
            |core, now| {
                if let Some(mut task) = core
                    .background_tasks
                    .get(&task_id)
                    .and_then(|slot| slot.task.clone())
                {
                    task.status = BackgroundTaskStatus::Stopped;
                    task.settled_at_ms = Some(now);
                    task.can_stop = Some(false);
                    upsert_background_task(core, task, now);
                    core.publisher.flush();
                }
            },
        )
        .await
    }

    pub fn subscribe_subagent_events(&self) -> broadcast::Receiver<SubagentStreamEvent> {
        self.core.lock().subagents.subscribe_events()
    }
}
