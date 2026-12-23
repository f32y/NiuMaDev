//! Prompt queue editing, reordering, pausing/resuming, and mid-turn steering.

use std::sync::Arc;

use nmd_base::id::ExternalChatId;
use nmd_protocol::chat::{
    BlobRef, ChatPhase, FileReference, QueuePauseReason, QueuedPromptItem, ViewSlotPatch,
};
use uuid::Uuid;

use super::ActiveChat;
use crate::agent_client::{SharedAgentClient, SteerOutcome};
use crate::error::ChatError;
use crate::time::now_ms;

impl ActiveChat {
    pub fn remove_queued_prompt(self: &Arc<Self>, id: &str) -> bool {
        let (removed, next) = {
            let mut core = self.core.lock();

            let removed = core.queue.remove(id);

            if !removed {
                return false;
            }

            let popped = if core.is_ready_for_turn() {
                core.queue.pop_next()
            } else {
                None
            };

            core.sync_queue_slots();
            core.publisher.flush();

            (true, popped)
        };

        if let Some(item) = next {
            let _ = self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            );
        }

        removed
    }

    pub fn pause_queue(&self) {
        let mut core = self.core.lock();

        if core.queue.is_empty() {
            return;
        }

        core.queue.pause(QueuePauseReason::Manual);
        core.sync_queue_slots();
        core.publisher.flush();
    }

    pub fn clear_queue(&self) {
        let mut core = self.core.lock();

        if core.queue.is_empty() && core.queue.paused_reason().is_none() {
            return;
        }

        core.queue.clear();
        core.sync_queue_slots();
        core.publisher.flush();
    }

    pub fn set_queued_prompt_editing(
        self: &Arc<Self>,
        id: &str,
        editing: bool,
    ) -> Result<bool, ChatError> {
        let (updated, next) = {
            let mut core = self.core.lock();

            let updated = core.queue.set_editing(id, editing);

            if !updated {
                return Ok(false);
            }

            let popped = if !editing && core.is_ready_for_turn() {
                core.queue.pop_next()
            } else {
                None
            };

            core.sync_queue_slots();
            core.publisher.flush();

            (true, popped)
        };

        if let Some(item) = next {
            self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            )?;
        }

        Ok(updated)
    }

    pub fn clear_queued_prompt_editing(self: &Arc<Self>) -> Result<bool, ChatError> {
        let editing_ids: Vec<String> = {
            let core = self.core.lock();

            core.publisher
                .slots()
                .queued_prompts
                .as_ref()
                .map(|list| {
                    list.iter()
                        .filter(|entry| entry.editing == Some(true))
                        .map(|entry| entry.id.clone())
                        .collect()
                })
                .unwrap_or_default()
        };

        let mut cleared_any = false;

        for id in editing_ids {
            if self.set_queued_prompt_editing(&id, false)? {
                cleared_any = true;
            }
        }

        Ok(cleared_any)
    }

    pub fn update_queued_prompt(
        self: &Arc<Self>,
        id: &str,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<bool, ChatError> {
        if text.trim().is_empty() && attachments.is_empty() && references.is_empty() {
            return Err(ChatError::invalid_request("Prompt cannot be empty"));
        }

        let (updated, next) = {
            let mut core = self.core.lock();

            let refs_opt = (!references.is_empty()).then_some(references);
            let updated = core.queue.update_item(id, text, attachments, refs_opt);

            if !updated {
                return Ok(false);
            }

            let popped = if core.is_ready_for_turn() {
                core.queue.pop_next()
            } else {
                None
            };

            core.sync_queue_slots();
            core.publisher.flush();

            (true, popped)
        };

        if let Some(item) = next {
            self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            )?;
        }

        Ok(updated)
    }

    pub fn move_queued_prompt(&self, id: &str, delta: isize) -> bool {
        let mut core = self.core.lock();

        let moved = core.queue.move_item(id, delta);

        if moved {
            core.sync_queue_slots();
            core.publisher.flush();
        }

        moved
    }

    /// Sends a queued prompt immediately. Uses native mid-turn steering (e.g. Codex `turn/steer`)
    /// when supported and no blocking interaction is active; otherwise cancels the active turn
    /// before launching the queued prompt.
    pub async fn steer_queued_prompt(self: &Arc<Self>, id: &str) -> Result<(), ChatError> {
        enum SteerPlan {
            StartNow(QueuedPromptItem),
            TryNativeSteer(QueuedPromptItem),
            CancelThenRun {
                client: SharedAgentClient,
                external_chat_id: ExternalChatId,
            },
        }

        let plan = {
            let mut core = self.core.lock();

            if core.closed {
                return Err(ChatError::not_ready("Chat is closed"));
            }

            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is hibernated"));
            };

            if core.queue.is_editing(id) {
                return Err(ChatError::busy(
                    "Finish editing this queued prompt before sending it",
                ));
            }

            match core.publisher.slots().phase {
                ChatPhase::Ready | ChatPhase::Idle | ChatPhase::Error => {
                    let Some(item) = core.queue.take(id) else {
                        return Ok(());
                    };

                    core.sync_queue_slots();
                    core.publisher.flush();

                    SteerPlan::StartNow(item)
                }
                ChatPhase::Prompting | ChatPhase::AwaitingPermission => {
                    if core.pending_steer.is_some() {
                        return Err(ChatError::busy("Another prompt is already steering"));
                    }

                    let Some(item) = core.queue.take(id) else {
                        return Ok(());
                    };

                    if core.waiting_for_background_work && !core.turn_in_flight {
                        core.cancel_blocking_pending_interactions();

                        core.waiting_for_background_work = false;

                        core.reactive_activity_epoch =
                            core.reactive_activity_epoch.saturating_add(1);

                        core.sync_queue_slots();
                        core.publisher.flush();

                        SteerPlan::StartNow(item)
                    } else if core.turn_in_flight
                        && core.publisher.slots().phase == ChatPhase::Prompting
                        && !core.has_blocking_pending_interactions()
                    {
                        core.sync_queue_slots();
                        core.publisher.flush();

                        SteerPlan::TryNativeSteer(item)
                    } else {
                        core.cancel_blocking_pending_interactions();

                        core.pending_steer = Some(item);

                        core.publisher
                            .replace_slot(ViewSlotPatch::Phase(ChatPhase::Cancelling));

                        core.sync_queue_slots();
                        core.publisher.flush();

                        SteerPlan::CancelThenRun {
                            client,
                            external_chat_id: core.external_chat_id.clone(),
                        }
                    }
                }
                ChatPhase::Cancelling | ChatPhase::Starting | ChatPhase::Replaying => {
                    return Err(ChatError::busy(
                        "Wait for the current transition to finish before steering",
                    ));
                }
                ChatPhase::AuthRequired | ChatPhase::Closed => {
                    return Err(ChatError::not_ready("Chat is not ready to send prompts"));
                }
            }
        };

        match plan {
            SteerPlan::StartNow(item) => self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            ),
            SteerPlan::TryNativeSteer(item) => {
                let refs = item.references.clone().unwrap_or_default();

                match self
                    .try_native_steer(item.text.clone(), item.attachments.clone(), refs.clone())
                    .await
                {
                    Ok(SteerOutcome::Steered) => {
                        {
                            let mut core = self.core.lock();

                            core.push_steered_user_message(
                                item.text,
                                item.attachments,
                                refs,
                                now_ms(),
                            );
                        }

                        self.schedule_background_checkpoint();

                        Ok(())
                    }
                    Ok(SteerOutcome::NoActiveTurn) => {
                        self.submit_prompt(item.text, item.attachments, refs)
                    }
                    Ok(SteerOutcome::Unsupported) => self.cancel_and_steer_item(item).await,
                    Err(err) => {
                        let mut core = self.core.lock();

                        core.queue.push_front(item);
                        core.sync_queue_slots();
                        core.publisher.flush();

                        Err(err)
                    }
                }
            }
            SteerPlan::CancelThenRun {
                client,
                external_chat_id,
            } => {
                self.dispatch_cancel_for_pending_steer(client, external_chat_id)
                    .await
            }
        }
    }

    async fn cancel_and_steer_item(
        self: &Arc<Self>,
        item: QueuedPromptItem,
    ) -> Result<(), ChatError> {
        let cancel_target = {
            let mut core = self.core.lock();

            if core.closed {
                return Err(ChatError::not_ready("Chat is closed"));
            }

            let Some(client) = core.client.clone() else {
                return Err(ChatError::not_ready("Chat client is hibernated"));
            };

            let phase = core.publisher.slots().phase;

            if matches!(phase, ChatPhase::Prompting | ChatPhase::AwaitingPermission)
                && core.pending_steer.is_none()
            {
                if core.waiting_for_background_work && !core.turn_in_flight {
                    core.waiting_for_background_work = false;
                    core.reactive_activity_epoch = core.reactive_activity_epoch.saturating_add(1);

                    core.cancel_blocking_pending_interactions();

                    drop(core);

                    self.cancel_reactive_settle();
                    self.cancel_background_work_poller();

                    return self.start_turn(
                        item.text,
                        item.attachments,
                        item.references.unwrap_or_default(),
                    );
                }

                core.pending_steer = Some(item);

                core.cancel_blocking_pending_interactions();

                core.publisher
                    .replace_slot(ViewSlotPatch::Phase(ChatPhase::Cancelling));

                core.publisher.flush();

                Some((client, core.external_chat_id.clone()))
            } else {
                drop(core);

                return self.submit_prompt(
                    item.text,
                    item.attachments,
                    item.references.unwrap_or_default(),
                );
            }
        };

        if let Some((client, external_chat_id)) = cancel_target {
            self.dispatch_cancel_for_pending_steer(client, external_chat_id)
                .await?;
        }

        Ok(())
    }

    async fn dispatch_cancel_for_pending_steer(
        self: &Arc<Self>,
        client: SharedAgentClient,
        external_chat_id: ExternalChatId,
    ) -> Result<(), ChatError> {
        if let Err(err) = client.cancel_turn(external_chat_id).await {
            let mut core = self.core.lock();

            if let Some(steered) = core.pending_steer.take() {
                core.queue.push_front(steered);

                if core.publisher.slots().phase == ChatPhase::Cancelling
                    && core.active_turn_started_at_ms.is_some()
                {
                    core.publisher
                        .replace_slot(ViewSlotPatch::Phase(ChatPhase::Prompting));
                }

                core.sync_queue_slots();
                core.publisher.flush();

                return Err(err);
            }
        }

        Ok(())
    }

    /// Steers an active turn with a freshly submitted prompt. Uses native mid-turn steering
    /// (`turn/steer` on Codex) when supported and no blocking interaction is active; otherwise
    /// cancels the active turn and immediately runs the prompt once settled.
    pub async fn steer_prompt(
        self: &Arc<Self>,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
    ) -> Result<(), ChatError> {
        if text.trim().is_empty() && attachments.is_empty() && references.is_empty() {
            return Err(ChatError::invalid_request("Prompt cannot be empty"));
        }

        let try_native = {
            let core = self.core.lock();

            if core.closed {
                return Err(ChatError::not_ready("Chat is closed"));
            }

            if core.client.is_none() {
                return Err(ChatError::not_ready("Chat client is hibernated"));
            }

            core.turn_in_flight
                && core.publisher.slots().phase == ChatPhase::Prompting
                && !core.has_blocking_pending_interactions()
                && core.pending_steer.is_none()
        };

        if try_native {
            match self
                .try_native_steer(text.clone(), attachments.clone(), references.clone())
                .await?
            {
                SteerOutcome::Steered => {
                    {
                        let mut core = self.core.lock();

                        core.push_steered_user_message(text, attachments, references, now_ms());
                    }

                    self.schedule_background_checkpoint();

                    return Ok(());
                }
                SteerOutcome::NoActiveTurn => {
                    return self.submit_prompt(text, attachments, references);
                }
                SteerOutcome::Unsupported => {}
            }
        }

        let item = QueuedPromptItem {
            id: Uuid::new_v4().to_string(),
            text,
            attachments,
            references: (!references.is_empty()).then_some(references),
            created_at_ms: now_ms(),
            editing: None,
        };

        self.cancel_and_steer_item(item).await
    }

    pub fn resume_queue(self: &Arc<Self>) -> Result<(), ChatError> {
        let next = {
            let mut core = self.core.lock();

            core.queue.resume();
            core.sync_queue_slots();

            let popped = if core.is_ready_for_turn() {
                core.queue.pop_next()
            } else {
                None
            };

            if popped.is_some() {
                core.sync_queue_slots();
            }

            core.publisher.flush();

            popped
        };

        if let Some(item) = next {
            self.start_turn(
                item.text,
                item.attachments,
                item.references.unwrap_or_default(),
            )?;
        }

        Ok(())
    }
}
