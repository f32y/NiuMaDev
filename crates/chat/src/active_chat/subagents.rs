//! Subagent transcript hydration, pagination, stopping, and background task stop dispatch
//! managed by `SessionSupervisor`.

use std::sync::Arc;

use gpui_tokio::spawn_blocking;
use nmd_base::FieldPatch;
use nmd_base::id::{BackgroundTaskId, ChatId, ExternalChatId, SubagentId};
use nmd_protocol::chat::{
    BackgroundTaskStatus, BlobRef, ChatSnapshot, SubagentStatus, SubagentStopOutcome,
    SubagentViewSnapshot,
};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::{Database, StorageError};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::active_chat::ChatHandle;
use crate::active_chat::background_tasks::upsert_background_task;
use crate::active_chat::domain_events::SessionDomainEvent;
use crate::active_chat::inline_images::{persist_inline_images, take_transcript_event_images};
use crate::active_chat::supervisor::{InternalEvent, SessionCmd, SessionSupervisor};
use crate::agent_client::{LoadedSubagentHistory, SharedAgentClient, SubagentDelta};
use crate::diff_builder::ensure_items_diffs_precomputed;
use crate::error::ChatError;
use crate::subagent_coordinator::{
    DirtySubagentPersist, FailedSubagentPersist, SubagentPageLookup, SubagentRehydration,
    SubagentStreamHandle, load_dormant_subagent_page, load_subagent_tail_window,
    persist_dirty_subagents,
};
use crate::time::now_ms;

pub(super) struct SubagentHistoryLoadContext {
    pub(super) client: Option<SharedAgentClient>,
    pub(super) external_chat_id: ExternalChatId,
    pub(super) blobs: Arc<BlobStore>,
}

pub(super) enum StopWorkItemKind {
    Subagent(SubagentId),
    BackgroundTask(BackgroundTaskId),
}

// Fire-and-forget drop guard ensuring cancelled subagent history loads release their in-flight slot.
struct InFlightSubagentLoadGuard<'a> {
    chat: &'a ChatHandle,
    subagent_id: SubagentId,
    armed: bool,
}

impl Drop for InFlightSubagentLoadGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.chat.send_cmd(SessionCmd::ReleaseSubagentHistoryLoad {
                subagent_id: self.subagent_id.clone(),
            });
        }
    }
}

impl ChatHandle {
    pub async fn load_subagent_history_if_needed(
        &self,
        subagent_id: SubagentId,
    ) -> Option<SubagentViewSnapshot> {
        let SubagentHistoryLoadContext {
            client,
            external_chat_id,
            blobs,
        } = self
            .request_cmd(|reply| SessionCmd::BeginSubagentHistoryLoad {
                subagent_id: subagent_id.clone(),
                reply,
            })
            .await
            .flatten()?;

        let mut guard = InFlightSubagentLoadGuard {
            chat: self,
            subagent_id: subagent_id.clone(),
            armed: true,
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

        let (history, persisted_event_images) = match result {
            Some(mut history) => {
                let raw_event_images: Vec<_> = history
                    .events
                    .iter_mut()
                    .map(take_transcript_event_images)
                    .collect();

                let persisted_event_images: Vec<Vec<BlobRef>> =
                    if raw_event_images.iter().any(|imgs| !imgs.is_empty()) {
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

                (Some(history), persisted_event_images)
            }
            None => (None, Vec::new()),
        };

        guard.armed = false;

        self.request_cmd(|reply| SessionCmd::CompleteSubagentHistoryLoad {
            subagent_id,
            history: history.map(Box::new),
            persisted_event_images,
            reply,
        })
        .await
        .flatten()
    }
}

async fn persist_dirty_subagents_in_db(
    db: &Database,
    chat_id: &ChatId,
    dirty: Vec<DirtySubagentPersist>,
) -> Result<Vec<FailedSubagentPersist>, StorageError> {
    let chat_id = chat_id.clone();

    db.write(move |db| Ok(persist_dirty_subagents(db, &chat_id, dirty)))
        .await
}

async fn flush_dirty_subagents_and_notify(
    db: &Database,
    chat_id: &ChatId,
    dirty: Vec<DirtySubagentPersist>,
    internal_tx: &mpsc::UnboundedSender<InternalEvent>,
) {
    match persist_dirty_subagents_in_db(db, chat_id, dirty).await {
        Ok(failed) if !failed.is_empty() => {
            let _ = internal_tx.send(InternalEvent::SubagentPersistFailed(failed));
        }
        Ok(_) => {}
        Err(error) => {
            warn!(
                chat_id = chat_id.as_str(),
                %error,
                "failed to persist dirty subagent records to SQLite"
            );
        }
    }
}

async fn load_subagent_tail_rehydration(
    db: &Database,
    chat_id: &ChatId,
    subagent_id: &SubagentId,
) -> SubagentRehydration {
    let chat_id_read = chat_id.clone();
    let sub_id_read = subagent_id.clone();

    match db
        .read(move |db| load_subagent_tail_window(db, &chat_id_read, &sub_id_read))
        .await
    {
        Ok(window) => SubagentRehydration::Loaded(window),
        Err(error) => {
            warn!(
                chat_id = chat_id.as_str(),
                subagent_id = subagent_id.as_str(),
                %error,
                "failed to rehydrate subagent transcript tail from SQLite"
            );

            SubagentRehydration::Failed
        }
    }
}

/// Flushes any pending evicted persist before loading the subagent transcript tail from SQLite.
///
/// Aborts rehydration with [`SubagentRehydration::Failed`] if the pending flush fails so stale
/// SQLite rows never overwrite unpersisted in-memory messages or clear the retry queue.
async fn flush_pending_and_rehydrate_subagent(
    db: &Database,
    chat_id: &ChatId,
    subagent_id: &SubagentId,
    pending_evicted: Option<DirtySubagentPersist>,
    internal_tx: &mpsc::UnboundedSender<InternalEvent>,
) -> SubagentRehydration {
    if let Some(pending) = pending_evicted {
        match persist_dirty_subagents_in_db(db, chat_id, vec![pending]).await {
            Ok(failed) if !failed.is_empty() => {
                let _ = internal_tx.send(InternalEvent::SubagentPersistFailed(failed));
                return SubagentRehydration::Failed;
            }
            Ok(_) => {}
            Err(error) => {
                warn!(
                    chat_id = chat_id.as_str(),
                    subagent_id = subagent_id.as_str(),
                    %error,
                    "failed to flush pending evicted subagent persist before rehydration"
                );

                return SubagentRehydration::Failed;
            }
        }
    }

    load_subagent_tail_rehydration(db, chat_id, subagent_id).await
}

impl SessionSupervisor {
    pub(super) fn spawn_flush_subagent_persists(&self, dirty: Vec<DirtySubagentPersist>) {
        if dirty.is_empty() {
            return;
        }

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            flush_dirty_subagents_and_notify(&db, &chat_id, dirty, &internal_tx).await;
        });
    }

    pub(super) async fn rehydrate_subagent_window_if_needed(
        &mut self,
        subagent_id: &SubagentId,
        only_for_initial_prompt: bool,
    ) -> SubagentRehydration {
        let needs_load = if only_for_initial_prompt {
            self.subagent
                .subagents
                .needs_initial_prompt_rehydration(subagent_id)
        } else {
            self.subagent.subagents.needs_rehydration(subagent_id)
        };

        if !needs_load {
            return SubagentRehydration::NotNeeded;
        }

        if let Some(pending) = self
            .subagent
            .subagents
            .take_pending_evicted_persist_for(subagent_id)
        {
            match persist_dirty_subagents_in_db(&self.db, &self.chat_id, vec![pending]).await {
                Ok(failed) if !failed.is_empty() => {
                    self.subagent
                        .subagents
                        .restore_dirty_after_persist_failure(failed);
                    return SubagentRehydration::Failed;
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(
                        chat_id = self.chat_id.as_str(),
                        subagent_id = subagent_id.as_str(),
                        %error,
                        "failed to flush pending evicted subagent persist before rehydration"
                    );

                    return SubagentRehydration::Failed;
                }
            }
        }

        load_subagent_tail_rehydration(&self.db, &self.chat_id, subagent_id).await
    }

    pub(super) async fn prepare_db_for_subagent_rebind(
        &mut self,
        from: &SubagentId,
        to: &SubagentId,
    ) {
        if from == to {
            return;
        }

        let dirty = self.subagent.subagents.take_dirty_for_persist();
        let chat_id = self.chat_id.clone();
        let from_id = from.clone();
        let to_id = to.clone();

        match self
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
        {
            Ok(failed) if !failed.is_empty() => {
                self.subagent
                    .subagents
                    .restore_dirty_after_persist_failure(failed);
            }
            Ok(_) => {}
            Err(error) => {
                warn!(
                    chat_id = self.chat_id.as_str(),
                    from_subagent_id = from.as_str(),
                    to_subagent_id = to.as_str(),
                    %error,
                    "failed to persist dirty subagent records before rebind"
                );
            }
        }
    }

    pub(super) fn handle_open_subagent(
        &mut self,
        subagent_id: SubagentId,
        page_size: Option<usize>,
        reply: oneshot::Sender<Option<(SubagentViewSnapshot, SubagentStreamHandle, bool)>>,
    ) {
        if !self.subagent.subagents.needs_rehydration(&subagent_id) {
            self.handle_open_subagent_rehydrated(
                subagent_id,
                page_size,
                SubagentRehydration::NotNeeded,
                reply,
            );

            return;
        }

        let pending_evicted = self
            .subagent
            .subagents
            .take_pending_evicted_persist_for(&subagent_id);
        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let rehydrated = flush_pending_and_rehydrate_subagent(
                &db,
                &chat_id,
                &subagent_id,
                pending_evicted,
                &internal_tx,
            )
            .await;

            let _ = internal_tx.send(InternalEvent::SubagentOpenRehydrated {
                subagent_id,
                page_size,
                rehydrated,
                reply,
            });
        });
    }

    pub(super) fn handle_open_subagent_rehydrated(
        &mut self,
        subagent_id: SubagentId,
        page_size: Option<usize>,
        rehydrated: SubagentRehydration,
        reply: oneshot::Sender<Option<(SubagentViewSnapshot, SubagentStreamHandle, bool)>>,
    ) {
        let force_refresh_unsettled = self
            .session_policy()
            .force_refresh_unsettled_subagents_on_open;

        let res = self.subagent.subagents.open_stream(
            &subagent_id,
            page_size,
            force_refresh_unsettled,
            rehydrated,
        );

        if res.is_some() {
            let evicted = self.subagent.subagents.take_pending_evicted_persists();
            self.commit_state_change(true);
            self.spawn_flush_subagent_persists(evicted);
        }

        let _ = reply.send(res);
    }

    pub(super) fn handle_begin_subagent_history_load(
        &mut self,
        subagent_id: SubagentId,
        reply: oneshot::Sender<Option<SubagentHistoryLoadContext>>,
    ) {
        if !self.subagent.in_flight_subagent_loads.insert(subagent_id) {
            let _ = reply.send(None);
            return;
        }

        let _ = reply.send(Some(SubagentHistoryLoadContext {
            client: self.conn.client.clone(),
            external_chat_id: self.conn.external_chat_id.clone(),
            blobs: Arc::clone(&self.blobs),
        }));
    }

    pub(super) fn handle_complete_subagent_history_load(
        &mut self,
        subagent_id: SubagentId,
        history: Option<LoadedSubagentHistory>,
        persisted_event_images: Vec<Vec<BlobRef>>,
        reply: oneshot::Sender<Option<SubagentViewSnapshot>>,
    ) {
        self.subagent.in_flight_subagent_loads.remove(&subagent_id);

        let Some(history) = history else {
            let _ = reply.send(None);
            return;
        };

        if self.conn.closed {
            let _ = reply.send(None);
            return;
        }

        if !self.subagent.subagents.needs_rehydration(&subagent_id) {
            self.handle_subagent_history_rehydrated(
                subagent_id,
                history,
                persisted_event_images,
                SubagentRehydration::NotNeeded,
                reply,
            );

            return;
        }

        let pending_evicted = self
            .subagent
            .subagents
            .take_pending_evicted_persist_for(&subagent_id);
        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let rehydrated = flush_pending_and_rehydrate_subagent(
                &db,
                &chat_id,
                &subagent_id,
                pending_evicted,
                &internal_tx,
            )
            .await;

            let _ = internal_tx.send(InternalEvent::SubagentHistoryRehydrated {
                subagent_id,
                history: Box::new(history),
                persisted_event_images,
                rehydrated,
                reply,
            });
        });
    }

    pub(super) fn handle_subagent_history_rehydrated(
        &mut self,
        subagent_id: SubagentId,
        history: LoadedSubagentHistory,
        persisted_event_images: Vec<Vec<BlobRef>>,
        rehydrated: SubagentRehydration,
        reply: oneshot::Sender<Option<SubagentViewSnapshot>>,
    ) {
        if self.conn.closed || matches!(rehydrated, SubagentRehydration::Failed) {
            let _ = reply.send(None);
            return;
        }

        let now = now_ms();
        let main_turn = self.publisher.turn_counter();
        let has_summary_patch = history.summary_patch.is_some();

        let prev_terminal = self
            .subagent
            .subagents
            .get_summary(&subagent_id)
            .is_some_and(|summary| summary.status.is_terminal());

        let snap = self.subagent.subagents.apply_loaded_history(
            &subagent_id,
            history,
            persisted_event_images,
            main_turn,
            now,
            &mut self.publisher,
            rehydrated,
        );

        self.publisher.flush();
        let dirty = self.subagent.subagents.take_dirty_for_persist();

        if has_summary_patch {
            self.summary_dirty = true;

            if let Some(summary) = snap.as_ref().map(|view| &view.summary)
                && !prev_terminal
                && summary.status.is_terminal()
            {
                self.push_domain_event(SessionDomainEvent::SubagentSettled {
                    subagent_id: summary.subagent_id.clone(),
                    status: summary.status,
                });
            }
        }

        self.commit_state_change(true);

        if dirty.is_empty() {
            let _ = reply.send(snap);
            return;
        }

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            flush_dirty_subagents_and_notify(&db, &chat_id, dirty, &internal_tx).await;
            let _ = reply.send(snap);
        });
    }

    pub(super) fn handle_load_subagent_page(
        &self,
        subagent_id: SubagentId,
        before_index: usize,
        page_size: usize,
        reply: oneshot::Sender<Option<ChatSnapshot>>,
    ) {
        let (summary, min_total_items) =
            match self
                .subagent
                .subagents
                .lookup_page_before(&subagent_id, before_index, page_size)
            {
                SubagentPageLookup::Hot(snapshot) => {
                    let _ = reply.send(Some(*snapshot));
                    return;
                }
                SubagentPageLookup::Dormant {
                    summary,
                    min_total_items,
                } => (*summary, min_total_items),
                SubagentPageLookup::Missing => {
                    let _ = reply.send(None);
                    return;
                }
            };

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();

        tokio::spawn(async move {
            let page = db
                .read(move |db| {
                    let mut page = load_dormant_subagent_page(
                        &chat_id,
                        &subagent_id,
                        &summary,
                        before_index,
                        page_size,
                        db,
                    );

                    if let Some(ref mut snapshot) = page {
                        ensure_items_diffs_precomputed(&mut snapshot.items);
                        snapshot.cursor.total_items =
                            snapshot.cursor.total_items.max(min_total_items);
                    }

                    Ok(page)
                })
                .await
                .ok()
                .flatten();

            let _ = reply.send(page);
        });
    }

    pub(super) fn handle_stop_subagent(
        &self,
        subagent_id: SubagentId,
        reply: oneshot::Sender<Result<SubagentStopOutcome, ChatError>>,
    ) {
        let active = self
            .subagent
            .subagents
            .get_summary(&subagent_id)
            .is_some_and(|summary| summary.status.is_active());

        let Some(client) = active.then(|| self.conn.client.clone()).flatten() else {
            let _ = reply.send(Ok(SubagentStopOutcome::NotRunning));
            return;
        };

        let external_chat_id = self.conn.external_chat_id.clone();
        let id_rpc = subagent_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let result = client.stop_subagent(external_chat_id, id_rpc).await;
            let _ = internal_tx.send(InternalEvent::StopWorkItemFinished {
                kind: StopWorkItemKind::Subagent(subagent_id),
                result,
                reply,
            });
        });
    }

    pub(super) fn handle_stop_background_task(
        &self,
        task_id: BackgroundTaskId,
        reply: oneshot::Sender<Result<SubagentStopOutcome, ChatError>>,
    ) {
        let active = self
            .subagent
            .background_tasks
            .get(&task_id)
            .and_then(|slot| slot.task.as_ref())
            .is_some_and(|task| task.status.is_active());

        let Some(client) = active.then(|| self.conn.client.clone()).flatten() else {
            let _ = reply.send(Ok(SubagentStopOutcome::NotRunning));
            return;
        };

        let external_chat_id = self.conn.external_chat_id.clone();
        let id_rpc = task_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let result = client.stop_background_task(external_chat_id, id_rpc).await;
            let _ = internal_tx.send(InternalEvent::StopWorkItemFinished {
                kind: StopWorkItemKind::BackgroundTask(task_id),
                result,
                reply,
            });
        });
    }

    pub(super) fn handle_stop_work_item_finished(
        &mut self,
        kind: StopWorkItemKind,
        result: Result<SubagentStopOutcome, ChatError>,
        reply: oneshot::Sender<Result<SubagentStopOutcome, ChatError>>,
    ) {
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let should_settle = match outcome {
            SubagentStopOutcome::Stopped => true,
            SubagentStopOutcome::NotRunning => match &kind {
                StopWorkItemKind::Subagent(subagent_id) => self
                    .subagent
                    .subagents
                    .get_summary(subagent_id)
                    .is_some_and(|summary| summary.status.is_active() && summary.can_stop),
                StopWorkItemKind::BackgroundTask(task_id) => self
                    .subagent
                    .background_tasks
                    .get(task_id)
                    .and_then(|slot| slot.task.as_ref())
                    .is_some_and(|task| task.status.is_active() && task.can_stop == Some(true)),
            },
            SubagentStopOutcome::Unsupported => false,
        };

        if !should_settle {
            let _ = reply.send(Ok(outcome));
            return;
        }

        let now = now_ms();

        match kind {
            StopWorkItemKind::Subagent(subagent_id) => {
                let prev_terminal = self
                    .subagent
                    .subagents
                    .get_summary(&subagent_id)
                    .is_some_and(|summary| summary.status.is_terminal());

                let main_turn = self.publisher.turn_counter();
                let mut delta = SubagentDelta::new(subagent_id);
                delta.status = Some(SubagentStatus::Stopped);
                delta.settled_at_ms = Some(now);
                delta.can_stop = Some(false);
                delta.current_operation = FieldPatch::Clear;

                let summary = self.subagent.subagents.upsert(
                    delta,
                    main_turn,
                    now,
                    &mut self.publisher,
                    SubagentRehydration::NotNeeded,
                );

                self.publisher.flush();
                self.summary_dirty = true;

                if !prev_terminal && summary.status.is_terminal() {
                    self.push_domain_event(SessionDomainEvent::SubagentSettled {
                        subagent_id: summary.subagent_id,
                        status: summary.status,
                    });
                }
            }
            StopWorkItemKind::BackgroundTask(task_id) => {
                if let Some(mut task) = self
                    .subagent
                    .background_tasks
                    .get(&task_id)
                    .and_then(|slot| slot.task.clone())
                {
                    task.status = BackgroundTaskStatus::Stopped;
                    task.settled_at_ms = Some(now);
                    task.can_stop = Some(false);
                    upsert_background_task(self, task, now);
                    self.publisher.flush();
                }
            }
        }

        let reschedule = self.note_background_work_updated();
        self.apply_reactive_settle_action(reschedule);
        self.commit_state_change(true);

        let (ckpt_tx, ckpt_rx) = oneshot::channel();
        self.request_explicit_checkpoint(false, true, ckpt_tx);

        tokio::spawn(async move {
            let _ = ckpt_rx.await;
            let _ = reply.send(Ok(outcome));
        });
    }
}
