//! Direct domain event emission from `ActiveChat` transitions to `HostEventBus`.

use nmd_base::id::{ChatId, SubagentId, WorkspaceId};
use nmd_chat_core::format_assistant_reply_preview;
use nmd_protocol::chat::{QuestionPrompt, SubagentStatus, TranscriptItem, TurnOutcome};

use crate::host_events::{HostAttentionEvent, HostAttentionType, HostEvent, HostEventBus};
use crate::time::now_ms;

/// Semantic state transition emitted directly by `ActiveChat` when session state changes.
pub(crate) enum SessionDomainEvent {
    TurnSettled {
        outcome: TurnOutcome,
        assistant_text: String,
        error_message: Option<String>,
        emit_attention: bool,
        correlation_id: Option<String>,
    },
    InteractionRequested {
        ty: HostAttentionType,
        title_suffix: &'static str,
        body: String,
    },
    ArtifactReviewRequested {
        artifact_id: String,
        title: String,
    },
    ErrorEntered {
        message: Option<String>,
    },
    SubagentSettled {
        subagent_id: SubagentId,
        status: SubagentStatus,
    },
    SummaryChanged,
}

/// Scans `items` in reverse once at turn settlement, returning the final assistant message text
/// produced since the most recent user message.
pub(crate) fn extract_latest_turn_assistant_text(items: &[TranscriptItem]) -> String {
    for item in items.iter().rev() {
        match item {
            TranscriptItem::AssistantMessage(msg) => return msg.text.clone(),
            TranscriptItem::UserMessage(_) => return String::new(),
            _ => {}
        }
    }

    String::new()
}

/// Extracts the notification preview body for a question prompt.
pub(crate) fn question_attention_body(prompt: &QuestionPrompt) -> String {
    prompt
        .questions
        .first()
        .map(|field| field.prompt.clone())
        .filter(|text| !text.trim().is_empty())
        .or_else(|| prompt.message.clone())
        .unwrap_or_else(|| "Question asked".to_string())
}

fn display_title(title: &str) -> &str {
    let trimmed = title.trim();

    if trimmed.is_empty() {
        "NiuMaDev"
    } else {
        trimmed
    }
}

/// Maps a `SessionDomainEvent` onto `HostEvent` broadcasts when a `HostEventBus` is attached.
pub(crate) fn emit_domain_event(
    bus: Option<&HostEventBus>,
    chat_id: &ChatId,
    workspace_id: &WorkspaceId,
    title: &str,
    event: SessionDomainEvent,
) {
    let Some(bus) = bus else {
        return;
    };

    let chat_label = display_title(title);

    match event {
        SessionDomainEvent::TurnSettled {
            outcome,
            assistant_text,
            error_message,
            emit_attention,
            correlation_id,
        } => {
            if emit_attention {
                match outcome {
                    TurnOutcome::Completed => {
                        let body = format_assistant_reply_preview(&assistant_text, 240)
                            .unwrap_or_else(|| "Turn completed".to_string());

                        bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                            chat_id: chat_id.clone(),
                            workspace_id: workspace_id.clone(),
                            chat_title: chat_label.to_string(),
                            ty: HostAttentionType::TurnFinished,
                            title: chat_label.to_string(),
                            body,
                            at_ms: now_ms(),
                        })));
                    }
                    TurnOutcome::Error => {
                        let body = error_message
                            .filter(|msg| !msg.trim().is_empty())
                            .unwrap_or_else(|| "Turn failed".to_string());

                        bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                            chat_id: chat_id.clone(),
                            workspace_id: workspace_id.clone(),
                            chat_title: chat_label.to_string(),
                            ty: HostAttentionType::TurnFailed,
                            title: format!("{chat_label} · Failed"),
                            body,
                            at_ms: now_ms(),
                        })));
                    }
                    TurnOutcome::Cancelled => {}
                }
            }

            bus.emit(HostEvent::TurnSettled {
                chat_id: chat_id.clone(),
                workspace_id: workspace_id.clone(),
                outcome,
                assistant_text,
                correlation_id,
            });
        }
        SessionDomainEvent::InteractionRequested {
            ty,
            title_suffix,
            body,
        } => {
            bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                chat_id: chat_id.clone(),
                workspace_id: workspace_id.clone(),
                chat_title: chat_label.to_string(),
                ty,
                title: format!("{chat_label} · {title_suffix}"),
                body,
                at_ms: now_ms(),
            })));
        }
        SessionDomainEvent::ArtifactReviewRequested { artifact_id, title } => {
            tracing::debug!(
                chat_id = chat_id.as_str(),
                artifact_id = artifact_id.as_str(),
                "artifact review requested"
            );

            bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                chat_id: chat_id.clone(),
                workspace_id: workspace_id.clone(),
                chat_title: chat_label.to_string(),
                ty: HostAttentionType::ArtifactReviewNeeded,
                title: format!("{chat_label} · Review ready"),
                body: title,
                at_ms: now_ms(),
            })));
        }
        SessionDomainEvent::ErrorEntered { message } => {
            let body = message
                .filter(|msg| !msg.trim().is_empty())
                .unwrap_or_else(|| "Turn failed".to_string());

            bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                chat_id: chat_id.clone(),
                workspace_id: workspace_id.clone(),
                chat_title: chat_label.to_string(),
                ty: HostAttentionType::TurnFailed,
                title: format!("{chat_label} · Failed"),
                body,
                at_ms: now_ms(),
            })));
        }
        SessionDomainEvent::SubagentSettled {
            subagent_id,
            status,
        } => {
            tracing::debug!(
                chat_id = chat_id.as_str(),
                subagent_id = subagent_id.as_str(),
                ?status,
                "subagent settled"
            );
        }
        SessionDomainEvent::SummaryChanged => {
            bus.emit(HostEvent::ChatSummaryChanged {
                chat_id: chat_id.clone(),
            });
        }
    }
}
