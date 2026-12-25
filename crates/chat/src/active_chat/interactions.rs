//! Pending permission, question, and URL interaction resolution and MCP auto-approval helpers.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use nmd_base::id::{SubagentId, TranscriptItemId};
use nmd_chat_core::{
    AsyncQuestionReplyEntry, async_question_item_id, build_async_question_prompt,
    format_async_question_reply_message, is_async_question_message_answered,
    normalize_question_receipt_entries,
};
use nmd_protocol::chat::{
    MCP_ALLOW_ALWAYS_OPTION_ID, MCP_ALLOW_SESSION_OPTION_ID, PermissionPrompt, QuestionAnswerItem,
    QuestionAnswerOutcome, QuestionAnswerReceiptEntry, QuestionAnswerRequestType, QuestionField,
    QuestionFieldType, QuestionPrompt, TranscriptItem, UrlPrompt,
};
use nmd_storage::CoalesceKey;
use nmd_storage::mcp::{PersistedMcpApprovals, normalize_mcp_server_key};
use serde_json::Value;
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{ActiveChat, AsyncQuestionSource, ChatCore, REACTIVE_AFTER_TASK_SETTLE_MS};
use crate::agent_client::{PermissionDecision, QuestionDecision, SteerOutcome, UrlDecision};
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

// Keep the prompt published while the submission is in flight. Dropping the future or
// returning an error must also release the reservation so the same draft can be retried.
struct QuestionSubmission<'a> {
    chat: &'a ActiveChat,
    request_id: &'a str,
}

impl Drop for QuestionSubmission<'_> {
    fn drop(&mut self) {
        let mut core = self.chat.core.lock();

        if let Some(entry) = core
            .interactions
            .questions
            .iter_mut()
            .find(|entry| entry.prompt.question_request_id == self.request_id)
            && let PendingQuestionChannel::Async { submitting, .. } = &mut entry.channel
        {
            *submitting = false;
        }
    }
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

    pub(super) fn cancel_blocking(&mut self) {
        for pending in self.permissions.drain(..) {
            let _ = pending.responder.send(PermissionDecision::Cancelled);
        }

        let mut remaining_questions = Vec::new();

        for pending in self.questions.drain(..) {
            if pending.prompt.blocks_turn() {
                pending.cancel_if_blocking();
            } else {
                remaining_questions.push(pending);
            }
        }

        self.questions = remaining_questions;

        for pending in self.urls.drain(..) {
            let _ = pending.responder.send(UrlDecision::Cancelled);
        }
    }

    pub(super) fn cancel_all(&mut self) {
        for pending in self.permissions.drain(..) {
            let _ = pending.responder.send(PermissionDecision::Cancelled);
        }

        for pending in self.questions.drain(..) {
            pending.cancel_if_blocking();
        }

        for pending in self.urls.drain(..) {
            let _ = pending.responder.send(UrlDecision::Cancelled);
        }
    }

    pub(super) fn rebind_subagent(
        &mut self,
        from: &SubagentId,
        to: &SubagentId,
        resolved_label: Option<&str>,
    ) -> bool {
        let mut changed = false;

        for entry in &mut self.permissions {
            changed |= rebind_prompt_subagent(
                &mut entry.prompt.subagent_id,
                &mut entry.prompt.subagent_label,
                from,
                to,
                resolved_label,
            );
        }

        for entry in &mut self.questions {
            changed |= rebind_prompt_subagent(
                &mut entry.prompt.subagent_id,
                &mut entry.prompt.subagent_label,
                from,
                to,
                resolved_label,
            );
        }

        for entry in &mut self.urls {
            changed |= rebind_prompt_subagent(
                &mut entry.prompt.subagent_id,
                &mut entry.prompt.subagent_label,
                from,
                to,
                resolved_label,
            );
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

impl ActiveChat {
    pub fn respond_permission(
        self: &Arc<Self>,
        permission_request_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ChatError> {
        let now = now_ms();

        let (reschedule, persisted_mcp_approvals): (
            Option<(u64, u64)>,
            Option<PersistedMcpApprovals>,
        ) = {
            let mut core = self.lock_core_mut();

            let Some(pos) = core
                .interactions
                .permissions
                .iter()
                .position(|entry| entry.prompt.permission_request_id == permission_request_id)
            else {
                return Err(ChatError::already_resolved(
                    "Permission request already resolved",
                ));
            };

            let pending = core.interactions.permissions.remove(pos);

            let (forwarded_decision, newly_allowed_server_key, persisted_snapshot) = match decision
            {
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
                            if let Some(ref store) = core.mcp_approvals {
                                let mut guard = store.lock();
                                guard.grant_always_allow(server, now);
                                Some(guard.to_persisted())
                            } else {
                                if let Some(ref key) = server_key {
                                    core.session_allowed_mcp_servers.insert(key.clone());
                                }
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        if let Some(ref key) = server_key {
                            core.session_allowed_mcp_servers.insert(key.clone());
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
                core.interactions
                    .drain_matching_mcp_permissions(|key| key == allowed_key);
            }

            core.sync_metrics_external_wait(now);
            core.sync_pending_slots();
            core.publisher.flush();

            (
                core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS),
                persisted_snapshot,
            )
        };

        if let Some(persisted) = persisted_mcp_approvals {
            self.db
                .write_coalesced(CoalesceKey::McpApprovals, move |db| {
                    if let Err(error) = db.set_mcp_approvals(&persisted, now) {
                        tracing::warn!(%error, "failed to persist mcp_approvals update");
                    }
                    Ok(())
                });
        }

        if let Some((epoch, delay_ms)) = reschedule {
            self.schedule_reactive_settle(epoch, delay_ms);
        }

        Ok(())
    }

    pub fn revoke_session_mcp_server(&self, server_name: &str) {
        let Some(key) = normalize_mcp_server_key(server_name) else {
            return;
        };
        self.core.lock().session_allowed_mcp_servers.remove(&key);
    }

    pub fn clear_session_mcp_servers(&self) {
        self.core.lock().session_allowed_mcp_servers.clear();
    }

    fn drain_and_flush_mcp_permissions(
        self: &Arc<Self>,
        drain: impl FnOnce(&mut ChatCore) -> bool,
    ) {
        let reschedule = {
            let mut core = self.lock_core_mut();

            if !drain(&mut core) {
                return;
            }

            core.sync_metrics_external_wait(now_ms());
            core.sync_pending_slots();
            core.publisher.flush();

            core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
        };

        if let Some((epoch, delay_ms)) = reschedule {
            self.schedule_reactive_settle(epoch, delay_ms);
        }
    }

    /// Updates whether Antigravity Auto mode automatically approves all MCP tool calls.
    /// When enabled while already in Antigravity Auto mode, any queued MCP permission prompts
    /// are immediately auto-approved.
    pub fn set_auto_allow_mcp_in_auto_mode(self: &Arc<Self>, enabled: bool) {
        self.drain_and_flush_mcp_permissions(|core| {
            core.auto_allow_mcp_in_auto_mode = enabled;
            core.should_auto_allow_all_mcp()
                && core.interactions.drain_matching_mcp_permissions(|_| true)
        });
    }

    /// Auto-approves any queued MCP permission prompts whose server has just been granted
    /// persistent approval (e.g., from another open chat).
    pub fn auto_approve_allowed_mcp_permissions(self: &Arc<Self>) {
        self.drain_and_flush_mcp_permissions(|core| {
            let Some(store) = core.mcp_approvals.as_ref().map(Arc::clone) else {
                return false;
            };
            let guard = store.lock();
            core.interactions
                .drain_matching_mcp_permissions(|key| guard.is_always_allowed(key))
        });
    }

    pub async fn respond_question(
        self: &Arc<Self>,
        question_request_id: &str,
        decision: QuestionDecision,
    ) -> Result<(), ChatError> {
        self.respond_question_with_resume(question_request_id, decision, async {
            Err(ChatError::not_ready("Chat client is hibernated"))
        })
        .await
    }

    pub(crate) async fn respond_question_with_resume(
        self: &Arc<Self>,
        question_request_id: &str,
        decision: QuestionDecision,
        resume: impl Future<Output = Result<(), ChatError>>,
    ) -> Result<(), ChatError> {
        enum QuestionDispatch {
            BlockingSettled(Option<(u64, u64)>),
            AsyncDismissed,
            AsyncSubmit {
                source_message_id: String,
                reply_message: String,
                turn_in_flight: bool,
                needs_resume: bool,
            },
        }

        let dispatch = {
            let mut core = self.lock_core_mut();

            if core.closed {
                return Err(ChatError::not_ready("Chat is closed"));
            }
            let Some(pos) = core
                .interactions
                .questions
                .iter()
                .position(|entry| entry.prompt.question_request_id == question_request_id)
            else {
                return Err(ChatError::already_resolved(
                    "Question request already resolved",
                ));
            };

            let pending = &mut core.interactions.questions[pos];

            match &mut pending.channel {
                PendingQuestionChannel::Blocking(_) => {
                    let pending = core.interactions.questions.remove(pos);

                    let receipt = build_question_receipt(
                        &pending.prompt,
                        &decision,
                        core.publisher.turn_counter(),
                    );

                    if let PendingQuestionChannel::Blocking(responder) = pending.channel {
                        let _ = responder.send(decision);
                    }

                    core.publisher
                        .push_item(TranscriptItem::QuestionAnswer(Box::new(receipt)));
                    core.sync_metrics_external_wait(now_ms());
                    core.sync_pending_slots();
                    core.publisher.flush();

                    QuestionDispatch::BlockingSettled(
                        core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS),
                    )
                }
                PendingQuestionChannel::Async {
                    source_message_id,
                    submitting,
                } => {
                    if *submitting {
                        return Err(ChatError::busy(
                            "Question response is already being submitted",
                        ));
                    }

                    match decision {
                        QuestionDecision::Cancelled | QuestionDecision::Declined => {
                            // Dismissing/deferring an async question hides the floating card
                            // without cancelling the active turn; the user can reopen it later
                            // from the transcript message card.
                            core.interactions.questions.remove(pos);

                            core.sync_pending_slots();
                            core.publisher.flush();
                            QuestionDispatch::AsyncDismissed
                        }
                        QuestionDecision::Accepted { answers } => {
                            let source_message_id = source_message_id.clone();

                            let entries = build_async_question_reply_entries(
                                &source_message_id,
                                &pending.prompt,
                                &answers,
                            )?;
                            let reply_message = format_async_question_reply_message(&entries);
                            *submitting = true;

                            QuestionDispatch::AsyncSubmit {
                                source_message_id,
                                reply_message,
                                turn_in_flight: core.turn_in_flight,
                                needs_resume: core.client.is_none(),
                            }
                        }
                    }
                }
            }
        };

        match dispatch {
            QuestionDispatch::BlockingSettled(reschedule) => {
                if let Some((epoch, delay_ms)) = reschedule {
                    self.schedule_reactive_settle(epoch, delay_ms);
                }
                Ok(())
            }
            QuestionDispatch::AsyncDismissed => Ok(()),
            QuestionDispatch::AsyncSubmit {
                source_message_id,
                reply_message,
                turn_in_flight,
                needs_resume,
            } => {
                let _submission = QuestionSubmission {
                    chat: self,
                    request_id: question_request_id,
                };

                if needs_resume {
                    resume.await?;
                    let core = self.core.lock();

                    if !core.interactions.questions.iter().any(|entry| {
                        entry.prompt.question_request_id == question_request_id
                            && matches!(
                                entry.channel,
                                PendingQuestionChannel::Async {
                                    submitting: true,
                                    ..
                                }
                            )
                    }) {
                        return Err(ChatError::already_resolved(
                            "Question request already resolved",
                        ));
                    }
                }

                let steered = turn_in_flight
                    && self
                        .try_native_steer(
                            &reply_message,
                            &[],
                            &[],
                            Some(AsyncQuestionSource {
                                message_id: source_message_id.clone(),
                                pending_request_id: Some(question_request_id),
                            }),
                        )
                        .await?
                        == SteerOutcome::Steered;

                if !steered {
                    self.submit_prompt_with_source(
                        reply_message,
                        Vec::new(),
                        Vec::new(),
                        Some(AsyncQuestionSource {
                            message_id: source_message_id,
                            pending_request_id: Some(question_request_id),
                        }),
                    )?;
                }

                Ok(())
            }
        }
    }

    /// Reopens a previously deferred/dismissed (or historical) async question batch from an
    /// assistant transcript message so the user can answer it later.
    pub fn reopen_async_question(&self, message_id: &str) -> Result<(), ChatError> {
        let mut core = self.lock_core_mut();

        if core.closed {
            return Err(ChatError::not_ready("Chat is closed"));
        }

        let attachment = core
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

        if core.is_async_question_message_answered(message_id, attachment.questions.len()) {
            return Err(ChatError::already_resolved(
                "Question already answered or queued",
            ));
        }

        let prompt = build_async_question_prompt(&attachment.message_id, attachment.questions);
        let request_id = prompt.question_request_id.clone();

        if let Some(pos) = core
            .interactions
            .questions
            .iter()
            .position(|entry| entry.prompt.question_request_id == request_id)
        {
            let existing = core.interactions.questions.remove(pos);
            core.interactions.questions.insert(0, existing);
        } else {
            core.interactions.questions.insert(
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

        core.sync_pending_slots();
        core.publisher.flush();

        Ok(())
    }

    pub fn respond_url(
        self: &Arc<Self>,
        elicitation_request_id: &str,
        decision: UrlDecision,
    ) -> Result<(), ChatError> {
        let reschedule =
            {
                let mut core = self.lock_core_mut();

                let Some(pos) = core.interactions.urls.iter().position(|entry| {
                    entry.prompt.elicitation_request_id == elicitation_request_id
                }) else {
                    return Err(ChatError::already_resolved("URL request already resolved"));
                };

                let pending = core.interactions.urls.remove(pos);

                let outcome = match decision {
                    UrlDecision::Accepted => QuestionAnswerOutcome::Accepted,
                    UrlDecision::Declined => QuestionAnswerOutcome::Declined,
                    UrlDecision::Cancelled => QuestionAnswerOutcome::Cancelled,
                };

                let receipt = QuestionAnswerItem {
                    id: TranscriptItemId::from(Uuid::new_v4().to_string()),
                    turn: core.publisher.turn_counter(),
                    request_type: QuestionAnswerRequestType::Url,
                    title: Some(pending.prompt.message.clone()),
                    entries: Vec::new(),
                    outcome,
                    url: Some(pending.prompt.url.clone()),
                    display_host: Some(pending.prompt.display_host.clone()),
                    elicitation_id: Some(pending.prompt.elicitation_id.clone()),
                    completed_at_ms: Some(now_ms()),
                    created_at_ms: now_ms(),
                };

                let _ = pending.responder.send(decision);
                core.publisher
                    .push_item(TranscriptItem::QuestionAnswer(Box::new(receipt)));
                core.sync_metrics_external_wait(now_ms());
                core.sync_pending_slots();
                core.publisher.flush();

                core.reactive_settle_plan(REACTIVE_AFTER_TASK_SETTLE_MS)
            };

        if let Some((epoch, delay_ms)) = reschedule {
            self.schedule_reactive_settle(epoch, delay_ms);
        }

        Ok(())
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

                    let answer_text = match (primary_answer.trim(), write_in_answer) {
                        ("", Some(write_in)) => format!("{write_in} (write-in)"),
                        (primary, Some(write_in)) => format!("{primary}, {write_in} (write-in)"),
                        (primary, None) => primary.to_string(),
                    };

                    QuestionAnswerReceiptEntry {
                        question: field.prompt.clone(),
                        answer: answer_text,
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

pub(super) fn build_async_question_reply_entries(
    source_message_id: &str,
    prompt: &QuestionPrompt,
    answers: &BTreeMap<String, Value>,
) -> Result<Vec<AsyncQuestionReplyEntry>, ChatError> {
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

        let answer_text = match (primary_answer.trim(), write_in_answer) {
            ("", Some(write_in)) => write_in,
            (primary, Some(write_in)) => format!("{primary}, {write_in}"),
            (primary, None) => primary.to_string(),
        };

        let trimmed = answer_text.trim();

        if trimmed.is_empty() && field.required {
            return Err(incomplete());
        }
        if !trimmed.is_empty() {
            any_answered = true;
        }

        // Emit an empty receipt entry for skipped optional fields so batch completion checks
        // still see every question index after transcript reload.
        entries.push(AsyncQuestionReplyEntry {
            question_item_id: async_question_item_id(source_message_id, idx),
            question: field.prompt.clone(),
            answer: trimmed.to_string(),
        });
    }

    if !any_answered {
        return Err(incomplete());
    }

    Ok(entries)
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
