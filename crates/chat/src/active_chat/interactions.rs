//! Pending permission, question, and URL interaction resolution and MCP auto-approval helpers.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::mem;
use std::sync::Arc;

use nmd_agent_core::harness::format_plain_async_question_replies;
use nmd_base::id::{SubagentId, TranscriptItemId};
#[cfg(test)]
use nmd_chat_core::{AsyncQuestionReplyEntry, async_question_answers_to_reply_entries};
use nmd_chat_core::{
    build_async_question_prompt, is_async_question_message_answered,
    normalize_question_receipt_entries,
};
use nmd_protocol::chat::{
    AsyncQuestionAnswer, MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID, PermissionPrompt,
    QuestionAnswerItem, QuestionAnswerOutcome, QuestionAnswerReceiptEntry,
    QuestionAnswerRequestType, QuestionField, QuestionFieldType, QuestionPrompt, TranscriptItem,
    UrlPrompt,
};
use nmd_storage::CoalesceKey;
use nmd_storage::mcp::normalize_mcp_server_key;
use serde_json::Value;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::active_chat::ChatHandle;
use crate::active_chat::queue::SteerRpcContext;
use crate::active_chat::supervisor::{AsyncQuestionSourceOwned, SessionCmd, SessionSupervisor};
use crate::agent_client::{PermissionDecision, QuestionDecision, UrlDecision};
use crate::error::ChatError;
use crate::mcp_approvals::find_native_mcp_allow_option_id;
use crate::time::now_ms;

pub(super) struct PendingPermission {
    pub(super) prompt: PermissionPrompt,
    pub(super) mcp_native_allow_option_id: Option<String>,
    pub(super) responder: oneshot::Sender<PermissionDecision>,
}

pub(super) enum PendingQuestionChannel {
    Blocking(oneshot::Sender<QuestionDecision>),
    Async {
        source_message_id: String,
        submitting: bool,
    },
}

pub(super) struct PendingQuestion {
    pub(super) prompt: QuestionPrompt,
    pub(super) channel: PendingQuestionChannel,
}

impl PendingQuestion {
    pub(super) fn cancel_if_blocking(self) {
        if let PendingQuestionChannel::Blocking(responder) = self.channel {
            let _ = responder.send(QuestionDecision::Cancelled);
        }
    }
}

pub(super) struct PendingUrl {
    pub(super) prompt: UrlPrompt,
    pub(super) responder: oneshot::Sender<UrlDecision>,
}

pub(super) enum QuestionBeginOutcome {
    BlockingSettled,
    AsyncDismissed,
    AsyncSubmit {
        source_message_id: String,
        reply_message: String,
        replies: Vec<AsyncQuestionAnswer>,
        turn_in_flight: bool,
        needs_resume: bool,
    },
}

// Fire-and-forget drop guard keeping async question `submitting` state clean if `resume.await`
// returns an error or the caller's future is cancelled mid-await.
struct AsyncQuestionSubmitGuard<'a> {
    chat: &'a ChatHandle,
    request_id: String,
    armed: bool,
}

impl Drop for AsyncQuestionSubmitGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let request_id = mem::take(&mut self.request_id);
            self.chat
                .send_cmd(SessionCmd::AbortAsyncQuestionSubmit { request_id });
        }
    }
}

/// Holds pending permission, question, and URL interaction queues for a chat session.
#[derive(Default)]
pub(super) struct PendingInteractionStore {
    pub(super) permissions: Vec<PendingPermission>,
    pub(super) questions: Vec<PendingQuestion>,
    pub(super) urls: Vec<PendingUrl>,
}

fn rebind_prompt_subagent(
    subagent_id: &mut Option<SubagentId>,
    subagent_label: &mut Option<String>,
    from: &SubagentId,
    to: &SubagentId,
    resolved_label: Option<&str>,
) -> bool {
    if subagent_id.as_ref() != Some(from) {
        return false;
    }

    *subagent_id = Some(to.clone());

    if let Some(label) = resolved_label {
        *subagent_label = Some(label.to_string());
    }

    true
}

impl PendingInteractionStore {
    pub(super) fn has_blocking(&self) -> bool {
        !self.permissions.is_empty()
            || !self.urls.is_empty()
            || self
                .questions
                .iter()
                .any(|entry| entry.prompt.blocks_turn())
    }

    pub(super) fn slot_snapshots(
        &mut self,
    ) -> (
        Vec<PermissionPrompt>,
        Vec<QuestionPrompt>,
        Vec<UrlPrompt>,
        bool,
    ) {
        // Blocking/optional RPC questions always precede async message questions while preserving
        // arrival order within each group.
        self.questions.sort_by_key(|entry| entry.prompt.is_async());

        let perms = self
            .permissions
            .iter()
            .map(|entry| entry.prompt.clone())
            .collect();

        let questions = self
            .questions
            .iter()
            .map(|entry| entry.prompt.clone())
            .collect();

        let urls = self.urls.iter().map(|entry| entry.prompt.clone()).collect();
        let has_blocking = self.has_blocking();

        (perms, questions, urls, has_blocking)
    }

    fn cancel_permissions_and_urls(&mut self) {
        for pending in self.permissions.drain(..) {
            let _ = pending.responder.send(PermissionDecision::Cancelled);
        }

        for pending in self.urls.drain(..) {
            let _ = pending.responder.send(UrlDecision::Cancelled);
        }
    }

    pub(super) fn cancel_blocking(&mut self) {
        self.cancel_permissions_and_urls();

        let mut remaining_questions = Vec::new();

        for pending in self.questions.drain(..) {
            if pending.prompt.blocks_turn() {
                pending.cancel_if_blocking();
            } else {
                remaining_questions.push(pending);
            }
        }

        self.questions = remaining_questions;
    }

    pub(super) fn cancel_all(&mut self) {
        self.cancel_permissions_and_urls();

        for pending in self.questions.drain(..) {
            pending.cancel_if_blocking();
        }
    }

    pub(super) fn rebind_subagent(
        &mut self,
        from: &SubagentId,
        to: &SubagentId,
        resolved_label: Option<&str>,
    ) -> bool {
        let mut changed = false;

        for (id, label) in self
            .permissions
            .iter_mut()
            .map(|e| (&mut e.prompt.subagent_id, &mut e.prompt.subagent_label))
            .chain(
                self.questions
                    .iter_mut()
                    .map(|e| (&mut e.prompt.subagent_id, &mut e.prompt.subagent_label)),
            )
            .chain(
                self.urls
                    .iter_mut()
                    .map(|e| (&mut e.prompt.subagent_id, &mut e.prompt.subagent_label)),
            )
        {
            changed |= rebind_prompt_subagent(id, label, from, to, resolved_label);
        }

        changed
    }

    pub(super) fn prune_orphaned_async_questions(&mut self, items: &[TranscriptItem]) -> bool {
        let before = self.questions.len();

        self.questions.retain(|entry| {
            if !entry.prompt.is_async() {
                return true;
            }
            let Some(msg_id) = entry.prompt.source_message_id.as_deref() else {
                return true;
            };

            items.iter().any(|item| {
                matches!(
                    item,
                    TranscriptItem::AssistantMessage(msg)
                        if msg.async_questions.as_ref().is_some_and(|aq| aq.message_id == msg_id)
                )
            })
        });

        self.questions.len() != before
    }

    pub(super) fn prune_answered_async_questions(&mut self, answered: &HashSet<String>) -> bool {
        let before = self.questions.len();

        self.questions.retain(|entry| {
            if !entry.prompt.is_async() {
                return true;
            }
            let Some(msg_id) = entry.prompt.source_message_id.as_deref() else {
                return true;
            };

            !is_async_question_message_answered(answered, msg_id, entry.prompt.questions.len())
        });

        self.questions.len() != before
    }

    pub(super) fn drain_matching_mcp_permissions(
        &mut self,
        mut matches_server_key: impl FnMut(&str) -> bool,
    ) -> bool {
        let mut remaining = Vec::with_capacity(self.permissions.len());
        let mut approved_any = false;

        for pending in self.permissions.drain(..) {
            let matched_allow = if !pending.prompt.is_question
                && let Some(target) = pending.prompt.mcp_target.as_ref()
                && let Some(server_key) = normalize_mcp_server_key(&target.server_name)
                && matches_server_key(&server_key)
            {
                pending
                    .mcp_native_allow_option_id
                    .clone()
                    .or_else(|| find_native_mcp_allow_option_id(&pending.prompt.options))
            } else {
                None
            };

            if let Some(option_id) = matched_allow {
                let _ = pending
                    .responder
                    .send(PermissionDecision::Selected { option_id });
                approved_any = true;
            } else {
                remaining.push(pending);
            }
        }

        self.permissions = remaining;

        approved_any
    }
}

impl ChatHandle {
    pub async fn respond_question(
        &self,
        question_request_id: &str,
        decision: QuestionDecision,
    ) -> Result<(), ChatError> {
        self.respond_question_with_resume(question_request_id, decision, async {
            Err(ChatError::not_ready("Chat client is hibernated"))
        })
        .await
    }

    pub(crate) async fn respond_question_with_resume(
        &self,
        question_request_id: &str,
        decision: QuestionDecision,
        resume: impl Future<Output = Result<(), ChatError>>,
    ) -> Result<(), ChatError> {
        let outcome = self
            .request_result(|reply| SessionCmd::BeginQuestionResponse {
                question_request_id: question_request_id.to_owned(),
                decision,
                reply,
            })
            .await?;

        match outcome {
            QuestionBeginOutcome::BlockingSettled | QuestionBeginOutcome::AsyncDismissed => Ok(()),
            QuestionBeginOutcome::AsyncSubmit {
                source_message_id,
                reply_message,
                replies,
                turn_in_flight,
                needs_resume,
            } => {
                let mut guard = AsyncQuestionSubmitGuard {
                    chat: self,
                    request_id: question_request_id.to_owned(),
                    armed: true,
                };

                if needs_resume {
                    resume.await?;
                }

                let result = self
                    .request_result(|reply| SessionCmd::CompleteAsyncQuestionSubmit {
                        request_id: question_request_id.to_owned(),
                        source_message_id,
                        reply_message,
                        replies,
                        try_steer: turn_in_flight,
                        verify_still_submitting: needs_resume,
                        reply,
                    })
                    .await;

                guard.armed = false;

                result
            }
        }
    }
}

impl SessionSupervisor {
    pub(super) fn handle_respond_permission(
        &mut self,
        permission_request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ChatError> {
        let now = now_ms();

        let Some(pos) = self
            .interaction
            .interactions
            .permissions
            .iter()
            .position(|entry| entry.prompt.permission_request_id == permission_request_id)
        else {
            return Err(ChatError::already_resolved(
                "Permission request already resolved",
            ));
        };

        let pending = self.interaction.interactions.permissions.remove(pos);

        let (forwarded_decision, newly_allowed_server_key, persisted_snapshot) = match decision {
            PermissionDecision::Selected { ref option_id }
                if option_id == MCP_ALLOW_SESSION_OPTION_ID
                    || option_id == MCP_ALLOW_ALWAYS_OPTION_ID =>
            {
                let is_always = option_id == MCP_ALLOW_ALWAYS_OPTION_ID;
                let native_allow = pending
                    .mcp_native_allow_option_id
                    .clone()
                    .or_else(|| find_native_mcp_allow_option_id(&pending.prompt.options));

                let server_name = pending
                    .prompt
                    .mcp_target
                    .as_ref()
                    .map(|target| target.server_name.clone());
                let server_key = server_name.as_deref().and_then(normalize_mcp_server_key);

                let persisted = if is_always {
                    if let Some(ref server) = server_name {
                        if let Some(ref store) = self.interaction.mcp_approvals {
                            let mut guard = store.lock();
                            guard.grant_always_allow(server, now);
                            Some(guard.to_persisted())
                        } else {
                            if let Some(ref key) = server_key {
                                self.interaction
                                    .session_allowed_mcp_servers
                                    .insert(key.clone());
                            }

                            None
                        }
                    } else {
                        None
                    }
                } else {
                    if let Some(ref key) = server_key {
                        self.interaction
                            .session_allowed_mcp_servers
                            .insert(key.clone());
                    }

                    None
                };

                let forwarded = match native_allow {
                    Some(id) => PermissionDecision::Selected { option_id: id },
                    None => PermissionDecision::Cancelled,
                };

                (forwarded, server_key, persisted)
            }
            other => (other, None, None),
        };

        let _ = pending.responder.send(forwarded_decision);

        if let Some(ref allowed_key) = newly_allowed_server_key {
            self.interaction
                .interactions
                .drain_matching_mcp_permissions(|key| key == allowed_key);
        }

        let reschedule = self.finish_interaction_update(now);
        self.maybe_schedule_reactive_settle(reschedule);
        self.commit_state_change(true);

        if let Some(persisted) = persisted_snapshot {
            self.db
                .write_coalesced(CoalesceKey::McpApprovals, move |db| {
                    if let Err(error) = db.set_mcp_approvals(&persisted, now) {
                        tracing::warn!(%error, "failed to persist mcp_approvals update");
                    }
                    Ok(())
                });
        }

        Ok(())
    }

    pub(super) fn handle_set_auto_allow_mcp_in_auto_mode(&mut self, enabled: bool) {
        self.interaction.auto_allow_mcp_in_auto_mode = enabled;

        if self.should_auto_allow_all_mcp()
            && self
                .interaction
                .interactions
                .drain_matching_mcp_permissions(|_| true)
        {
            let reschedule = self.finish_interaction_update(now_ms());
            self.maybe_schedule_reactive_settle(reschedule);
            self.commit_state_change(true);
        }
    }

    pub(super) fn handle_auto_approve_allowed_mcp_permissions(&mut self) {
        let Some(store) = self.interaction.mcp_approvals.as_ref().map(Arc::clone) else {
            return;
        };

        let drained = {
            let guard = store.lock();
            self.interaction
                .interactions
                .drain_matching_mcp_permissions(|key| guard.is_always_allowed(key))
        };

        if drained {
            let reschedule = self.finish_interaction_update(now_ms());
            self.maybe_schedule_reactive_settle(reschedule);
            self.commit_state_change(true);
        }
    }

    pub(super) fn handle_begin_question_response(
        &mut self,
        question_request_id: &str,
        decision: QuestionDecision,
    ) -> Result<QuestionBeginOutcome, ChatError> {
        if self.conn.closed {
            return Err(ChatError::not_ready("Chat is closed"));
        }

        let Some(pos) = self
            .interaction
            .interactions
            .questions
            .iter()
            .position(|entry| entry.prompt.question_request_id == question_request_id)
        else {
            return Err(ChatError::already_resolved(
                "Question request already resolved",
            ));
        };

        let is_blocking = matches!(
            self.interaction.interactions.questions[pos].channel,
            PendingQuestionChannel::Blocking(_)
        );

        if is_blocking {
            let pending = self.interaction.interactions.questions.remove(pos);

            let receipt =
                build_question_receipt(&pending.prompt, &decision, self.publisher.turn_counter());

            if let PendingQuestionChannel::Blocking(responder) = pending.channel {
                let _ = responder.send(decision);
            }

            self.publisher
                .push_item(TranscriptItem::QuestionAnswer(Box::new(receipt)));

            let reschedule = self.finish_interaction_update(now_ms());
            self.maybe_schedule_reactive_settle(reschedule);
            self.commit_state_change(true);

            return Ok(QuestionBeginOutcome::BlockingSettled);
        }

        let pending = &mut self.interaction.interactions.questions[pos];

        let PendingQuestionChannel::Async {
            source_message_id,
            submitting,
        } = &mut pending.channel
        else {
            unreachable!();
        };

        if *submitting {
            return Err(ChatError::busy(
                "Question response is already being submitted",
            ));
        }

        match decision {
            QuestionDecision::Cancelled | QuestionDecision::Declined => {
                // Dismissing/deferring an async question hides the floating card without
                // cancelling the active turn; the user can reopen it from the transcript card.
                self.interaction.interactions.questions.remove(pos);
                self.sync_pending_slots();
                self.publisher.flush();
                self.commit_state_change(true);
                Ok(QuestionBeginOutcome::AsyncDismissed)
            }
            QuestionDecision::Accepted { answers } => {
                let source_message_id = source_message_id.clone();

                let replies =
                    build_async_question_answers(&source_message_id, &pending.prompt, &answers)?;
                let reply_message = format_plain_async_question_replies(&replies);

                *submitting = true;

                Ok(QuestionBeginOutcome::AsyncSubmit {
                    source_message_id,
                    reply_message,
                    replies,
                    turn_in_flight: self.turn.turn_in_flight,
                    needs_resume: self.conn.client.is_none(),
                })
            }
        }
    }

    pub(super) fn handle_abort_async_question_submit(&mut self, request_id: &str) {
        if let Some(entry) = self
            .interaction
            .interactions
            .questions
            .iter_mut()
            .find(|entry| entry.prompt.question_request_id == request_id)
            && let PendingQuestionChannel::Async { submitting, .. } = &mut entry.channel
        {
            *submitting = false;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_complete_async_question_submit(
        &mut self,
        request_id: String,
        source_message_id: String,
        reply_message: String,
        replies: Vec<AsyncQuestionAnswer>,
        try_steer: bool,
        verify_still_submitting: bool,
        reply: oneshot::Sender<Result<(), ChatError>>,
    ) {
        if verify_still_submitting
            && !self.interaction.interactions.questions.iter().any(|entry| {
                entry.prompt.question_request_id == request_id
                    && matches!(
                        entry.channel,
                        PendingQuestionChannel::Async {
                            submitting: true,
                            ..
                        }
                    )
            })
        {
            let _ = reply.send(Err(ChatError::already_resolved(
                "Question request already resolved",
            )));
            return;
        }

        if try_steer && self.can_try_native_steer() {
            let structured_replies = (!replies.is_empty()).then(|| replies.clone());

            self.start_native_steer(
                reply_message.clone(),
                Vec::new(),
                Vec::new(),
                structured_replies,
                SteerRpcContext::AsyncQuestion {
                    request_id,
                    source_message_id,
                    reply_message,
                    replies,
                    reply,
                },
            );

            return;
        }

        let res = self.handle_submit_prompt(
            reply_message,
            Vec::new(),
            Vec::new(),
            Some(AsyncQuestionSourceOwned {
                message_id: source_message_id,
                pending_request_id: Some(request_id.clone()),
                replies,
            }),
            None,
        );

        if res.is_err() {
            self.handle_abort_async_question_submit(&request_id);
        }

        let _ = reply.send(res);
    }

    pub(super) fn handle_reopen_async_question(
        &mut self,
        message_id: &str,
    ) -> Result<(), ChatError> {
        if self.conn.closed {
            return Err(ChatError::not_ready("Chat is closed"));
        }

        let attachment = self
            .publisher
            .items()
            .iter()
            .rev()
            .find_map(|item| match item {
                TranscriptItem::AssistantMessage(msg) => msg
                    .async_questions
                    .as_ref()
                    .filter(|aq| aq.message_id == message_id)
                    .cloned(),
                _ => None,
            })
            .ok_or_else(|| ChatError::not_found("Async question not found in transcript"))?;

        if self.is_async_question_message_answered(message_id, attachment.questions.len()) {
            return Err(ChatError::already_resolved(
                "Question already answered or queued",
            ));
        }

        let prompt = build_async_question_prompt(&attachment.message_id, attachment.questions);
        let request_id = prompt.question_request_id.clone();

        if let Some(pos) = self
            .interaction
            .interactions
            .questions
            .iter()
            .position(|entry| entry.prompt.question_request_id == request_id)
        {
            let existing = self.interaction.interactions.questions.remove(pos);
            self.interaction.interactions.questions.insert(0, existing);
        } else {
            self.interaction.interactions.questions.insert(
                0,
                PendingQuestion {
                    prompt,
                    channel: PendingQuestionChannel::Async {
                        source_message_id: attachment.message_id,
                        submitting: false,
                    },
                },
            );
        }

        self.sync_pending_slots();
        self.publisher.flush();
        self.commit_state_change(true);

        Ok(())
    }

    pub(super) fn handle_respond_url(
        &mut self,
        elicitation_request_id: &str,
        decision: UrlDecision,
    ) -> Result<(), ChatError> {
        let Some(pos) = self
            .interaction
            .interactions
            .urls
            .iter()
            .position(|entry| entry.prompt.elicitation_request_id == elicitation_request_id)
        else {
            return Err(ChatError::already_resolved("URL request already resolved"));
        };

        let pending = self.interaction.interactions.urls.remove(pos);

        let outcome = match decision {
            UrlDecision::Accepted => QuestionAnswerOutcome::Accepted,
            UrlDecision::Declined => QuestionAnswerOutcome::Declined,
            UrlDecision::Cancelled => QuestionAnswerOutcome::Cancelled,
        };

        let now = now_ms();

        let receipt = QuestionAnswerItem {
            id: TranscriptItemId::from(Uuid::new_v4().to_string()),
            turn: self.publisher.turn_counter(),
            request_type: QuestionAnswerRequestType::Url,
            title: Some(pending.prompt.message.clone()),
            entries: Vec::new(),
            outcome,
            url: Some(pending.prompt.url.clone()),
            display_host: Some(pending.prompt.display_host.clone()),
            elicitation_id: Some(pending.prompt.elicitation_id.clone()),
            completed_at_ms: Some(now),
            created_at_ms: now,
        };

        let _ = pending.responder.send(decision);
        self.publisher
            .push_item(TranscriptItem::QuestionAnswer(Box::new(receipt)));

        let reschedule = self.finish_interaction_update(now);
        self.maybe_schedule_reactive_settle(reschedule);
        self.commit_state_change(true);

        Ok(())
    }
}

fn format_combined_answer(
    primary_answer: &str,
    write_in_answer: Option<String>,
    tag_write_in: bool,
) -> String {
    match (primary_answer.trim(), write_in_answer, tag_write_in) {
        ("", Some(write_in), true) => format!("{write_in} (write-in)"),
        ("", Some(write_in), false) => write_in,
        (primary, Some(write_in), true) => format!("{primary}, {write_in} (write-in)"),
        (primary, Some(write_in), false) => format!("{primary}, {write_in}"),
        (primary, None, _) => primary.to_string(),
    }
}

pub(super) fn build_question_receipt(
    prompt: &QuestionPrompt,
    decision: &QuestionDecision,
    turn: u32,
) -> QuestionAnswerItem {
    let now = now_ms();

    let (outcome, entries) = match decision {
        QuestionDecision::Accepted { answers } => {
            let mapped: Vec<QuestionAnswerReceiptEntry> = prompt
                .questions
                .iter()
                .map(|field| {
                    let (primary_answer, write_in_answer, has_primary) =
                        extract_field_answer_parts(field, answers);
                    let has_write_in = write_in_answer.is_some();

                    QuestionAnswerReceiptEntry {
                        question: field.prompt.clone(),
                        answer: format_combined_answer(&primary_answer, write_in_answer, true),
                        skipped: (!(has_primary || has_write_in)).then_some(true),
                    }
                })
                .collect();

            (
                QuestionAnswerOutcome::Answered,
                normalize_question_receipt_entries(&mapped),
            )
        }
        QuestionDecision::Declined => (QuestionAnswerOutcome::Declined, Vec::new()),
        QuestionDecision::Cancelled => (QuestionAnswerOutcome::Cancelled, Vec::new()),
    };

    QuestionAnswerItem {
        id: TranscriptItemId::from(Uuid::new_v4().to_string()),
        turn,
        request_type: QuestionAnswerRequestType::Form,
        title: prompt.message.clone(),
        entries,
        outcome,
        url: None,
        display_host: None,
        elicitation_id: None,
        completed_at_ms: Some(now),
        created_at_ms: now,
    }
}

pub(super) fn build_async_question_answers(
    source_message_id: &str,
    prompt: &QuestionPrompt,
    answers: &BTreeMap<String, Value>,
) -> Result<Vec<AsyncQuestionAnswer>, ChatError> {
    let incomplete = || ChatError::invalid_request("Complete every question before submitting");
    let mut entries = Vec::with_capacity(prompt.questions.len());
    let mut any_answered = false;

    for (idx, field) in prompt.questions.iter().enumerate() {
        // Formatting mismatched JSON types as text would make an invalid reply look complete.
        if let Some(value) = answers.get(&field.id) {
            validate_async_field_value(field.input_type, value)?;
        }
        if let Some(other_value) = field.other_field_id.as_ref().and_then(|id| answers.get(id)) {
            validate_async_field_value(QuestionFieldType::Text, other_value)?;
        }

        let (primary_answer, write_in_answer, _has_primary) =
            extract_field_answer_parts(field, answers);
        let answer_text = format_combined_answer(&primary_answer, write_in_answer, false);
        let trimmed = answer_text.trim();

        if trimmed.is_empty() && field.required {
            return Err(incomplete());
        }
        if !trimmed.is_empty() {
            any_answered = true;
        }

        // Emit an empty receipt entry for skipped optional fields so batch completion checks
        // still see every question index after transcript reload.
        entries.push(AsyncQuestionAnswer {
            source_message_id: source_message_id.to_string(),
            question_index: idx,
            question: field.prompt.clone(),
            answer: trimmed.to_string(),
        });
    }

    if !any_answered {
        return Err(incomplete());
    }

    Ok(entries)
}

#[cfg(test)]
pub(super) fn build_async_question_reply_entries(
    source_message_id: &str,
    prompt: &QuestionPrompt,
    answers: &BTreeMap<String, Value>,
) -> Result<Vec<AsyncQuestionReplyEntry>, ChatError> {
    build_async_question_answers(source_message_id, prompt, answers)
        .map(|items| async_question_answers_to_reply_entries(&items))
}

fn validate_async_field_value(ty: QuestionFieldType, value: &Value) -> Result<(), ChatError> {
    if value.is_null() {
        return Ok(());
    }

    match ty {
        QuestionFieldType::Text | QuestionFieldType::SingleSelect => {
            if value.is_string() {
                Ok(())
            } else {
                Err(ChatError::invalid_request("Question answer must be text"))
            }
        }
        QuestionFieldType::MultiSelect => match value {
            Value::Array(items) if items.iter().all(Value::is_string) => Ok(()),
            _ => Err(ChatError::invalid_request(
                "Multi-select question answer must be an array of strings",
            )),
        },
        QuestionFieldType::Boolean => {
            if value.is_boolean() {
                Ok(())
            } else {
                Err(ChatError::invalid_request(
                    "Boolean question answer must be a boolean",
                ))
            }
        }
        QuestionFieldType::Integer => {
            if value
                .as_number()
                .is_some_and(|number| number.is_i64() || number.is_u64())
            {
                Ok(())
            } else {
                Err(ChatError::invalid_request(
                    "Integer question answer must be an integer",
                ))
            }
        }
        QuestionFieldType::Number => {
            if value.as_f64().is_some_and(f64::is_finite) {
                Ok(())
            } else {
                Err(ChatError::invalid_request(
                    "Number question answer must be a finite number",
                ))
            }
        }
    }
}

fn extract_field_answer_parts(
    field: &QuestionField,
    answers: &BTreeMap<String, Value>,
) -> (String, Option<String>, bool) {
    let has_primary = answers.contains_key(&field.id);

    let primary_answer = answers
        .get(&field.id)
        .filter(|value| !value.is_null())
        .map(|value| format_field_answer(field, value))
        .unwrap_or_default();

    let write_in_answer = field
        .other_field_id
        .as_deref()
        .and_then(|other_id| answers.get(other_id))
        .filter(|value| !value.is_null())
        .map(|value| format_field_answer(field, value))
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());

    (primary_answer, write_in_answer, has_primary)
}

pub(super) fn resolve_option_label<'a>(field: &'a QuestionField, raw: &'a str) -> &'a str {
    field
        .options
        .iter()
        .find(|option| option.id == raw)
        .map(|option| option.label.as_str())
        .unwrap_or(raw)
}

pub(super) fn format_field_answer(field: &QuestionField, value: &Value) -> String {
    match value {
        Value::String(text) => resolve_option_label(field, text).to_string(),
        Value::Bool(flag) => {
            resolve_option_label(field, if *flag { "true" } else { "false" }).to_string()
        }
        Value::Array(items) => items
            .iter()
            .map(|item| format_field_answer(field, item))
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}
