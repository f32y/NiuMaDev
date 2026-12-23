//! Prompt queue editing, reordering, pausing/resuming, and mid-turn steering.

use std::sync::Arc;

use nmd_base::id::ExternalChatId;
use nmd_protocol::chat::{
    BlobRef, ChatPhase, FileReference, QueuePauseReason, QueuedPromptItem, ViewSlotPatch,
};
use uuid::Uuid;

use super::{ActiveChat, AsyncQuestionSource, ChatCore};
use crate::agent_client::{SharedAgentClient, SteerOutcome};
use crate::error::ChatError;
use crate::prompt_queue::PromptQueue;
use crate::time::now_ms;

fn validate_prompt_non_empty(
    text: &str,
    attachments: &[BlobRef],
    references: &[FileReference],
) -> Result<(), ChatError> {
    if text.trim().is_empty() && attachments.is_empty() && references.is_empty() {
        return Err(ChatError::invalid_request("Prompt cannot be empty"));
    }

    Ok(())
}

fn require_live_client(core: &ChatCore) -> Result<SharedAgentClient, ChatError> {
    if core.closed {
        return Err(ChatError::not_ready("Chat is closed"));
    }

    core.client
        .clone()
        .ok_or_else(|| ChatError::not_ready("Chat client is hibernated"))
}

fn begin_cancel_for_steer(
    core: &mut ChatCore,
    item: QueuedPromptItem,
    sync_queue: bool,
) -> ExternalChatId {
    core.cancel_blocking_pending_interactions();

    core.pending_steer = Some(item);

    core.publisher
        .replace_slot(ViewSlotPatch::Phase(ChatPhase::Cancelling));

    if sync_queue {
        core.sync_queue_slots();
    }

    core.publisher.flush();

    core.external_chat_id.clone()
}

impl ActiveChat {
    pub(super) fn start_queued_item(
        self: &Arc<Self>,
        item: QueuedPromptItem,
    ) -> Result<(), ChatError> {
        let async_question_message_id = item.async_question_message_id;

        let result = self.start_turn(
            item.text,
            item.attachments,
            item.references.unwrap_or_default(),
            None,
        );

        if result.is_err()
            && let Some(id) = async_question_message_id.as_deref()
        {
            self.core.lock().release_async_question_reservation(id);
        }

        result
    }

    fn fallback_submit_queued_item(
        self: &Arc<Self>,
        item: QueuedPromptItem,
    ) -> Result<(), ChatError> {
        let async_question_message_id = item.async_question_message_id.clone();

        let result = self.submit_prompt_with_source(
            item.text,
            item.attachments,
            item.references.unwrap_or_default(),
            item.async_question_message_id
                .map(|message_id| AsyncQuestionSource {
                    message_id,
                    pending_request_id: None,
                }),
        );

        if result.is_err()
            && let Some(id) = async_question_message_id.as_deref()
        {
            self.core.lock().release_async_question_reservation(id);
        }

        result
    }

    fn mutate_queue_and_drain(
        &self,
        allow_drain: bool,
        mutate: impl FnOnce(&mut PromptQueue) -> bool,
    ) -> (bool, Option<QueuedPromptItem>) {
        let mut core = self.core.lock();

        if !mutate(&mut core.queue) {
            return (false, None);
        }

        // Only an explicit removal or replacement releases the reservation. Draining the
        // next item below must keep it reserved until the reply appears in the transcript.
        let ChatCore {
            publisher,
            queue,
            pending_steer,
            answered_async_questions,
            ..
        } = &mut *core;

        if let Some(previous) = &publisher.slots().queued_prompts {
            for id in previous
                .iter()
                .filter_map(|item| item.async_question_message_id.as_deref())
            {
                let still_queued = queue.contains_reply(id)
                    || pending_steer
                        .as_ref()
                        .and_then(|item| item.async_question_message_id.as_deref())
                        == Some(id);

                if !still_queued {
                    answered_async_questions.remove(id);
                }
            }
        }

        let popped = if allow_drain && core.is_ready_for_turn() {
            core.queue.pop_next()
        } else {
            None
        };

        core.sync_queue_slots();
        core.publisher.flush();

        (true, popped)
    }

    pub fn remove_queued_prompt(self: &Arc<Self>, id: &str) -> bool {
        let (removed, next) = self.mutate_queue_and_drain(true, |q| q.remove(id));

        if let Some(item) = next {
            let _ = self.start_queued_item(item);
        }

        removed
    }

    pub fn pause_queue(&self) {
        self.mutate_queue_and_drain(false, |q| {
            if q.is_empty() {
                return false;
            }

            q.pause(QueuePauseReason::Manual);

            true
        });
    }

    pub fn clear_queue(&self) {
        self.mutate_queue_and_drain(false, |q| {
            if q.is_empty() && q.paused_reason().is_none() {
                return false;
            }

            q.clear();

            true
        });
    }

    pub fn set_queued_prompt_editing(
        self: &Arc<Self>,
        id: &str,
        editing: bool,
    ) -> Result<bool, ChatError> {
        let (updated, next) = self.mutate_queue_and_drain(!editing, |q| q.set_editing(id, editing));

        if let Some(item) = next {
            self.start_queued_item(item)?;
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
        validate_prompt_non_empty(&text, &attachments, &references)?;

        let refs_opt = (!references.is_empty()).then_some(references);

        let (updated, next) =
            self.mutate_queue_and_drain(true, |q| q.update_item(id, text, attachments, refs_opt));

        if let Some(item) = next {
            self.start_queued_item(item)?;
        }

        Ok(updated)
    }

    pub fn move_queued_prompt(&self, id: &str, delta: isize) -> bool {
        self.mutate_queue_and_drain(false, |q| q.move_item(id, delta))
            .0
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

            let client = require_live_client(&core)?;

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
                        let external_chat_id = begin_cancel_for_steer(&mut core, item, true);

                        SteerPlan::CancelThenRun {
                            client,
                            external_chat_id,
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
            SteerPlan::StartNow(item) => self.start_queued_item(item),
            SteerPlan::TryNativeSteer(item) => {
                match self
                    .try_native_steer(
                        &item.text,
                        &item.attachments,
                        item.references.as_deref().unwrap_or_default(),
                        None,
                    )
                    .await
                {
                    Ok(SteerOutcome::Steered) => Ok(()),
                    Ok(SteerOutcome::NoActiveTurn) => self.fallback_submit_queued_item(item),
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

            let client = match require_live_client(&core) {
                Ok(client) => client,
                Err(err) => {
                    core.release_queued_item_reservation(&item);

                    return Err(err);
                }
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

                    return self.start_queued_item(item);
                }

                let external_chat_id = begin_cancel_for_steer(&mut core, item, false);

                Some((client, external_chat_id))
            } else {
                drop(core);

                return self.fallback_submit_queued_item(item);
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
        validate_prompt_non_empty(&text, &attachments, &references)?;

        let try_native = {
            let core = self.core.lock();
            let _ = require_live_client(&core)?;

            core.turn_in_flight
                && core.publisher.slots().phase == ChatPhase::Prompting
                && !core.has_blocking_pending_interactions()
                && core.pending_steer.is_none()
        };

        if try_native {
            match self
                .try_native_steer(&text, &attachments, &references, None)
                .await?
            {
                SteerOutcome::Steered => return Ok(()),
                SteerOutcome::NoActiveTurn => {
                    return self.submit_prompt(text, attachments, references);
                }
                SteerOutcome::Unsupported => {}
            }
        }

        let item = QueuedPromptItem {
            id: Uuid::new_v4().to_string(),
            text,
            async_question_message_id: None,
            attachments,
            references: (!references.is_empty()).then_some(references),
            created_at_ms: now_ms(),
            editing: None,
        };

        self.cancel_and_steer_item(item).await
    }

    pub fn resume_queue(self: &Arc<Self>) -> Result<(), ChatError> {
        let (_, next) = self.mutate_queue_and_drain(true, |q| {
            q.resume();

            true
        });

        if let Some(item) = next {
            self.start_queued_item(item)?;
        }

        Ok(())
    }
}
