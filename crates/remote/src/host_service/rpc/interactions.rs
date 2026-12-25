//! Prompt submission, queue management, config/mode updates, and approval response RPC handlers.

use nmd_base::error::DomainErrorCode;
use nmd_chat::error::ChatError;
use nmd_protocol::chat::{
    ArtifactStatus, PermissionDecision, QuestionDecision, StoredComposerDraft, UrlDecision,
};
use nmd_remote_core::protocol::{
    ArtifactReviewAction, PromptSubmitIntent, RemoteCommand, RemoteError, UrlElicitationAction,
};
use serde::Serialize;
use serde_json::Value;

use super::{chat_err, ok_response, to_json_value};
use crate::host_service::RemoteHostService;

#[derive(Serialize)]
struct QueueRemovedResponse {
    removed: bool,
}

#[derive(Serialize)]
struct QueueUpdatedResponse {
    updated: bool,
}

#[derive(Serialize)]
struct QueueMovedResponse {
    moved: bool,
}

#[derive(Serialize)]
struct PromptDecisionResponse {
    status: &'static str,
}

impl RemoteHostService {
    pub(super) async fn dispatch_interaction_rpc(
        &self,
        command: RemoteCommand,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::PromptSubmit {
                chat_id,
                text,
                attachments,
                references,
                intent,
            } => {
                self.ensure_chat_live(&chat_id).await?;

                match intent {
                    PromptSubmitIntent::Steer => {
                        rt.steer_prompt(&chat_id, text, attachments, references)
                            .await
                            .map_err(chat_err)?;
                    }
                    PromptSubmitIntent::Auto | PromptSubmitIntent::Queue => {
                        rt.submit_prompt(&chat_id, text, attachments, references)
                            .map_err(chat_err)?;
                    }
                }

                ok_response()
            }
            RemoteCommand::TurnCancel { chat_id } => {
                rt.cancel_turn(&chat_id).await.map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::QueueSteer { chat_id, item_id } => {
                rt.steer_queued_prompt(&chat_id, &item_id)
                    .await
                    .map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::QueueRemove { chat_id, item_id } => {
                let removed = rt
                    .remove_queued_prompt(&chat_id, &item_id)
                    .map_err(chat_err)?;
                to_json_value(QueueRemovedResponse { removed })
            }
            RemoteCommand::QueueUpdate {
                chat_id,
                item_id,
                text,
            } => {
                let updated = rt
                    .update_queued_prompt(&chat_id, &item_id, text, Vec::new(), Vec::new())
                    .map_err(chat_err)?;
                to_json_value(QueueUpdatedResponse { updated })
            }
            RemoteCommand::QueueReorder {
                chat_id,
                item_id,
                target_index,
            } => {
                let current_idx = rt
                    .chat_slots(&chat_id)
                    .and_then(|slots| slots.queued_prompts)
                    .and_then(|list| list.iter().position(|entry| entry.id == item_id))
                    .unwrap_or(target_index as usize);
                let delta = target_index as isize - current_idx as isize;
                let moved = rt
                    .move_queued_prompt(&chat_id, &item_id, delta)
                    .map_err(chat_err)?;

                to_json_value(QueueMovedResponse { moved })
            }
            RemoteCommand::QueueSetEditing { chat_id, item_id } => {
                let updated = if let Some(id) = item_id {
                    rt.set_queued_prompt_editing(&chat_id, &id, true)
                        .map_err(chat_err)?
                } else {
                    let _ = rt.clear_queued_prompt_editing(&chat_id);
                    true
                };

                to_json_value(QueueUpdatedResponse { updated })
            }
            RemoteCommand::QueuePause { chat_id } => {
                rt.pause_queue(&chat_id).map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::QueueResume { chat_id } => {
                rt.resume_queue(&chat_id).map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::QueueClear { chat_id } => {
                rt.clear_queue(&chat_id).map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::ConfigSet {
                chat_id,
                config_id,
                value,
            } => {
                self.ensure_chat_live(&chat_id).await?;
                rt.set_config_option(&chat_id, config_id, value)
                    .await
                    .map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::ModeSet { chat_id, mode_id } => {
                self.ensure_chat_live(&chat_id).await?;
                rt.set_mode(&chat_id, mode_id).await.map_err(chat_err)?;
                ok_response()
            }
            RemoteCommand::DraftSet {
                chat_id,
                text,
                attachments,
                references,
            } => {
                let draft = StoredComposerDraft {
                    text,
                    attachments,
                    references,
                };
                rt.set_draft(&chat_id, &draft).await.map_err(chat_err)?;

                ok_response()
            }
            RemoteCommand::PermissionRespond {
                chat_id,
                request_id,
                option_id,
            } => {
                let decision = match option_id {
                    Some(id) => PermissionDecision::Selected { option_id: id },
                    None => PermissionDecision::Cancelled,
                };

                map_prompt_response(rt.respond_permission(&chat_id, &request_id, decision))
            }
            RemoteCommand::QuestionRespond {
                chat_id,
                request_id,
                answers,
            } => {
                let decision = match answers {
                    Some(map) => QuestionDecision::Accepted { answers: map },
                    None => QuestionDecision::Cancelled,
                };

                map_prompt_response(rt.respond_question(&chat_id, &request_id, decision).await)
            }
            RemoteCommand::UrlElicitationRespond {
                chat_id,
                request_id,
                action,
            } => {
                let decision = match action {
                    UrlElicitationAction::Accept => UrlDecision::Accepted,
                    UrlElicitationAction::Decline => UrlDecision::Declined,
                    UrlElicitationAction::Cancel => UrlDecision::Cancelled,
                };

                map_prompt_response(rt.respond_url(&chat_id, &request_id, decision))
            }
            RemoteCommand::ArtifactReview {
                chat_id,
                artifact_id,
                action,
            } => {
                self.ensure_chat_live(&chat_id).await?;

                let target_status = match action {
                    ArtifactReviewAction::Approve => ArtifactStatus::Approved,
                    ArtifactReviewAction::Dismiss => ArtifactStatus::Dismissed,
                };

                let _ = rt.set_artifact_status(&chat_id, &artifact_id, target_status);

                let title = rt
                    .chat_slots(&chat_id)
                    .and_then(|slots| slots.latest_plan_artifact)
                    .filter(|art| art.artifact_id == artifact_id)
                    .map(|art| art.title)
                    .unwrap_or(artifact_id);

                let prompt = match action {
                    ArtifactReviewAction::Approve => format!("Proceed with {title}"),
                    ArtifactReviewAction::Dismiss => format!("Dismiss plan {title}"),
                };

                rt.submit_prompt(&chat_id, prompt, Vec::new(), Vec::new())
                    .map_err(chat_err)?;

                ok_response()
            }
            _ => unreachable!("non-interaction command routed to dispatch_interaction_rpc"),
        }
    }
}

fn map_prompt_response(res: Result<(), ChatError>) -> Result<Value, RemoteError> {
    match res {
        Ok(()) => to_json_value(PromptDecisionResponse { status: "resolved" }),
        Err(err)
            if matches!(
                err.code(),
                DomainErrorCode::NotFound | DomainErrorCode::AlreadyResolved
            ) =>
        {
            to_json_value(PromptDecisionResponse {
                status: "already_resolved",
            })
        }
        Err(err) => Err(chat_err(err)),
    }
}
