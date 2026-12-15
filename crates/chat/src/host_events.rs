//! Broadcast event bus for host-level state changes and mobile attention triggers.

use std::sync::Arc;

use nmd_base::id::{ChatId, WorkspaceId};
use nmd_chat_core::format_assistant_reply_preview;
use nmd_protocol::chat::{
    ArtifactStatus, ChatPatch, ChatPhase, TranscriptItem, ViewOp, ViewSlotPatch,
};
use nmd_protocol::provider::ProviderStatusSnapshot;
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::remote::RemotePushKind;
use tokio::runtime::Handle;
use tokio::sync::broadcast;

use crate::active_chat::ActiveChat;
use crate::time::now_ms;

const HOST_EVENT_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostAttentionKind {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
}

impl From<HostAttentionKind> for RemotePushKind {
    fn from(value: HostAttentionKind) -> Self {
        match value {
            HostAttentionKind::TurnFinished => Self::TurnFinished,
            HostAttentionKind::TurnFailed => Self::TurnFailed,
            HostAttentionKind::ApprovalNeeded => Self::ApprovalNeeded,
            HostAttentionKind::QuestionAsked => Self::QuestionAsked,
            HostAttentionKind::ArtifactReviewNeeded => Self::ArtifactReviewNeeded,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostAttentionEvent {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub chat_title: String,
    pub kind: HostAttentionKind,
    pub title: String,
    pub body: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug)]
pub enum HostEvent {
    WorkspacesChanged,
    ProvidersChanged,
    ProviderStatus(Box<ProviderStatusSnapshot>),
    ProviderQuotas(Vec<ProviderQuotaSnapshot>),
    ChatSummaryChanged { chat_id: ChatId },
    ChatDeleted { chat_id: ChatId },
    Attention(Box<HostAttentionEvent>),
}

/// Thread-safe broadcast channel publishing host-level updates to desktop and remote observers.
#[derive(Clone, Debug)]
pub struct HostEventBus {
    tx: broadcast::Sender<HostEvent>,
}

impl Default for HostEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl HostEventBus {
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(HOST_EVENT_CAPACITY);

        Self { tx }
    }

    pub fn emit(&self, event: HostEvent) {
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HostEvent> {
        self.tx.subscribe()
    }
}

/// Spawns a background observer for an `ActiveChat` that translates live `ChatPatch` transitions
/// into `HostEvent::ChatSummaryChanged` and `HostEvent::Attention` events.
///
/// Accepts an explicit Tokio `Handle` captured by `ChatRuntime::start` so synchronous UI calls
/// (such as `ChatRuntime::attach_chat` from the GPUI main thread) still attach the observer.
pub(crate) fn spawn_chat_event_observer(
    active: Arc<ActiveChat>,
    bus: HostEventBus,
    runtime_handle: Option<Handle>,
) {
    let Some(handle) = runtime_handle.or_else(|| Handle::try_current().ok()) else {
        return;
    };

    let (initial_snapshot, mut rx) = active.attach(Some(20));

    let chat_id = active.chat_id();
    let workspace_id = active.workspace_id();

    let mut phase = initial_snapshot.slots.phase;
    let mut title = initial_snapshot.slots.title.clone();

    let mut seen_permissions: Vec<String> = initial_snapshot
        .slots
        .pending_permissions
        .iter()
        .map(|p| p.permission_request_id.clone())
        .collect();

    let mut seen_questions: Vec<String> = initial_snapshot
        .slots
        .pending_questions
        .iter()
        .flatten()
        .map(|q| q.question_request_id.clone())
        .collect();

    let mut seen_urls: Vec<String> = initial_snapshot
        .slots
        .pending_url_elicitations
        .iter()
        .flatten()
        .map(|u| u.elicitation_request_id.clone())
        .collect();

    let mut seen_review_artifact: Option<String> = initial_snapshot
        .slots
        .latest_plan_artifact
        .as_ref()
        .filter(|art| art.request_feedback && art.status == ArtifactStatus::AwaitingReview)
        .map(|art| art.artifact_id.clone());

    let mut last_error = initial_snapshot.slots.last_error.clone();

    let mut latest_assistant_text =
        extract_latest_assistant_text_opt(&initial_snapshot.items).unwrap_or_default();

    handle.spawn(async move {
        loop {
            match rx.recv().await {
                Ok(patch) => {
                    process_patch(
                        &patch,
                        &chat_id,
                        &workspace_id,
                        &bus,
                        &mut ObserverState {
                            phase: &mut phase,
                            title: &mut title,
                            seen_permissions: &mut seen_permissions,
                            seen_questions: &mut seen_questions,
                            seen_urls: &mut seen_urls,
                            seen_review_artifact: &mut seen_review_artifact,
                            last_error: &mut last_error,
                            latest_assistant_text: &mut latest_assistant_text,
                        },
                    );
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    bus.emit(HostEvent::ChatSummaryChanged {
                        chat_id: chat_id.clone(),
                    });
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

struct ObserverState<'a> {
    phase: &'a mut ChatPhase,
    title: &'a mut String,
    seen_permissions: &'a mut Vec<String>,
    seen_questions: &'a mut Vec<String>,
    seen_urls: &'a mut Vec<String>,
    seen_review_artifact: &'a mut Option<String>,
    last_error: &'a mut Option<String>,
    latest_assistant_text: &'a mut String,
}

fn process_patch(
    patch: &ChatPatch,
    chat_id: &ChatId,
    workspace_id: &WorkspaceId,
    bus: &HostEventBus,
    state: &mut ObserverState<'_>,
) {
    let mut summary_dirty = false;
    let mut next_phase: Option<ChatPhase> = None;

    for op in &patch.ops {
        match op {
            ViewOp::AppendText { delta, .. } => {
                state.latest_assistant_text.push_str(delta);
            }
            ViewOp::SpliceItems { items, .. } => {
                if let Some(text) = extract_latest_assistant_text_opt(items) {
                    *state.latest_assistant_text = text;
                }
            }
            ViewOp::SetStreaming { .. } => {}
            ViewOp::ReplaceSlot { slot } => match slot {
                ViewSlotPatch::Phase(phase) => {
                    next_phase = Some(*phase);
                    summary_dirty = true;
                }
                ViewSlotPatch::Title(next_title) => {
                    *state.title = next_title.clone();
                    summary_dirty = true;
                }
                ViewSlotPatch::LastError(err) => {
                    *state.last_error = err.clone();
                    summary_dirty = true;
                }
                ViewSlotPatch::PendingPermissions(perms) => {
                    summary_dirty = true;

                    for perm in perms {
                        if !state
                            .seen_permissions
                            .iter()
                            .any(|id| id == &perm.permission_request_id)
                        {
                            let chat_label = display_title(state.title);

                            let kind = if perm.is_question {
                                HostAttentionKind::QuestionAsked
                            } else {
                                HostAttentionKind::ApprovalNeeded
                            };

                            bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                                chat_id: chat_id.clone(),
                                workspace_id: workspace_id.clone(),
                                chat_title: chat_label.to_string(),
                                kind,
                                title: format!("{chat_label} · Approval needed"),
                                body: perm.title.clone(),
                                at_ms: now_ms(),
                            })));
                        }
                    }

                    state.seen_permissions.clear();

                    state
                        .seen_permissions
                        .extend(perms.iter().map(|p| p.permission_request_id.clone()));
                }
                ViewSlotPatch::PendingQuestions(questions) => {
                    summary_dirty = true;

                    for question in questions {
                        if !state
                            .seen_questions
                            .iter()
                            .any(|id| id == &question.question_request_id)
                        {
                            let chat_label = display_title(state.title);

                            let body = question
                                .questions
                                .first()
                                .map(|f| f.prompt.clone())
                                .filter(|q| !q.trim().is_empty())
                                .or_else(|| question.message.clone())
                                .unwrap_or_else(|| "Question asked".to_string());

                            bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                                chat_id: chat_id.clone(),
                                workspace_id: workspace_id.clone(),
                                chat_title: chat_label.to_string(),
                                kind: HostAttentionKind::QuestionAsked,
                                title: format!("{chat_label} · Question"),
                                body,
                                at_ms: now_ms(),
                            })));
                        }
                    }

                    state.seen_questions.clear();

                    state
                        .seen_questions
                        .extend(questions.iter().map(|q| q.question_request_id.clone()));
                }
                ViewSlotPatch::PendingUrlElicitations(urls) => {
                    summary_dirty = true;

                    for prompt in urls {
                        if !state
                            .seen_urls
                            .iter()
                            .any(|id| id == &prompt.elicitation_request_id)
                        {
                            let chat_label = display_title(state.title);

                            bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                                chat_id: chat_id.clone(),
                                workspace_id: workspace_id.clone(),
                                chat_title: chat_label.to_string(),
                                kind: HostAttentionKind::QuestionAsked,
                                title: format!("{chat_label} · Action required"),
                                body: prompt.message.clone(),
                                at_ms: now_ms(),
                            })));
                        }
                    }

                    state.seen_urls.clear();

                    state
                        .seen_urls
                        .extend(urls.iter().map(|u| u.elicitation_request_id.clone()));
                }
                ViewSlotPatch::LatestPlanArtifact(artifact) => {
                    summary_dirty = true;

                    let awaiting = artifact.as_ref().filter(|art| {
                        art.request_feedback && art.status == ArtifactStatus::AwaitingReview
                    });

                    if let Some(art) = awaiting {
                        if state.seen_review_artifact.as_deref() != Some(art.artifact_id.as_str()) {
                            let chat_label = display_title(state.title);

                            bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                                chat_id: chat_id.clone(),
                                workspace_id: workspace_id.clone(),
                                chat_title: chat_label.to_string(),
                                kind: HostAttentionKind::ArtifactReviewNeeded,
                                title: format!("{chat_label} · Review ready"),
                                body: art.title.clone(),
                                at_ms: now_ms(),
                            })));

                            *state.seen_review_artifact = Some(art.artifact_id.clone());
                        }
                    } else {
                        *state.seen_review_artifact = None;
                    }
                }
                ViewSlotPatch::Plan(_)
                | ViewSlotPatch::Subagents(_)
                | ViewSlotPatch::BackgroundTasks(_) => {
                    summary_dirty = true;
                }
                _ => {}
            },
        }
    }

    if let Some(phase_after) = next_phase {
        let prev = *state.phase;

        *state.phase = phase_after;

        if prev != phase_after {
            let chat_label = display_title(state.title);

            if matches!(prev, ChatPhase::Prompting | ChatPhase::AwaitingPermission)
                && phase_after == ChatPhase::Ready
            {
                let body = format_assistant_reply_preview(state.latest_assistant_text, 240)
                    .unwrap_or_else(|| "Turn completed".to_string());

                bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                    chat_id: chat_id.clone(),
                    workspace_id: workspace_id.clone(),
                    chat_title: chat_label.to_string(),
                    kind: HostAttentionKind::TurnFinished,
                    title: chat_label.to_string(),
                    body,
                    at_ms: now_ms(),
                })));
            } else if phase_after == ChatPhase::Error {
                let body = state
                    .last_error
                    .clone()
                    .filter(|msg| !msg.trim().is_empty())
                    .unwrap_or_else(|| "Turn failed".to_string());

                bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                    chat_id: chat_id.clone(),
                    workspace_id: workspace_id.clone(),
                    chat_title: chat_label.to_string(),
                    kind: HostAttentionKind::TurnFailed,
                    title: format!("{chat_label} · Failed"),
                    body,
                    at_ms: now_ms(),
                })));
            }
        }
    }

    if summary_dirty {
        bus.emit(HostEvent::ChatSummaryChanged {
            chat_id: chat_id.clone(),
        });
    }
}

fn display_title(title: &str) -> &str {
    let trimmed = title.trim();

    if trimmed.is_empty() {
        "NiuMaDev"
    } else {
        trimmed
    }
}

fn extract_latest_assistant_text_opt(items: &[TranscriptItem]) -> Option<String> {
    for item in items.iter().rev() {
        if let TranscriptItem::AssistantMessage(msg) = item {
            return Some(msg.text.clone());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use nmd_protocol::chat::ChatPatch;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn observer_emits_turn_finished_when_spawned_from_non_tokio_thread() {
        let handle = Handle::current();
        let bus = HostEventBus::new();

        let mut rx = bus.subscribe();

        let chat_id = ChatId::from("chat-bg-thread");
        let workspace_id = WorkspaceId::from("ws-1");

        let (patch_tx, mut patch_rx) = broadcast::channel::<ChatPatch>(8);

        let bus_clone = bus.clone();
        let chat_id_clone = chat_id.clone();
        let workspace_id_clone = workspace_id.clone();

        // Simulate GPUI main thread where `Handle::try_current()` is `Err`.
        thread::spawn(move || {
            assert!(Handle::try_current().is_err());

            handle.spawn(async move {
                let mut phase = ChatPhase::Idle;
                let mut title = "Demo".to_string();
                let mut seen_permissions = Vec::new();
                let mut seen_questions = Vec::new();
                let mut seen_urls = Vec::new();
                let mut seen_review_artifact = None;
                let mut last_error = None;
                let mut latest_assistant_text = String::new();

                while let Ok(patch) = patch_rx.recv().await {
                    process_patch(
                        &patch,
                        &chat_id_clone,
                        &workspace_id_clone,
                        &bus_clone,
                        &mut ObserverState {
                            phase: &mut phase,
                            title: &mut title,
                            seen_permissions: &mut seen_permissions,
                            seen_questions: &mut seen_questions,
                            seen_urls: &mut seen_urls,
                            seen_review_artifact: &mut seen_review_artifact,
                            last_error: &mut last_error,
                            latest_assistant_text: &mut latest_assistant_text,
                        },
                    );
                }
            });
        })
        .join()
        .expect("join thread");

        yield_now().await;

        let _ = patch_tx.send(ChatPatch {
            chat_id: chat_id.clone(),
            from_revision: 0,
            to_revision: 1,
            ops: vec![ViewOp::ReplaceSlot {
                slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
            }],
        });

        let _ = patch_tx.send(ChatPatch {
            chat_id: chat_id.clone(),
            from_revision: 1,
            to_revision: 2,
            ops: vec![ViewOp::ReplaceSlot {
                slot: ViewSlotPatch::Phase(ChatPhase::Ready),
            }],
        });

        let mut got_turn_finished = false;

        for _ in 0..4 {
            let Ok(Ok(ev)) = timeout(Duration::from_secs(2), rx.recv()).await else {
                break;
            };

            if let HostEvent::Attention(att) = ev
                && att.kind == HostAttentionKind::TurnFinished
                && att.chat_id == chat_id
            {
                got_turn_finished = true;

                break;
            }
        }

        assert!(got_turn_finished);
    }
}
