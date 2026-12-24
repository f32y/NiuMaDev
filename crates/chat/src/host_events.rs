//! Broadcast event bus for host-level state changes and mobile attention triggers.

use std::sync::Arc;

use nmd_base::id::{ChatId, TranscriptItemId, WorkspaceId};
use nmd_chat_core::format_assistant_reply_preview;
use nmd_protocol::chat::{
    ArtifactStatus, ChatPatch, ChatPhase, TranscriptItem, TurnOutcome, ViewOp, ViewSlotPatch,
};
use nmd_protocol::provider::ProviderStatusSnapshot;
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::remote::RemotePushType;
use tokio::runtime::Handle;
use tokio::sync::broadcast;

use crate::active_chat::ActiveChat;
use crate::time::now_ms;

const HOST_EVENT_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostAttentionType {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
}

impl From<HostAttentionType> for RemotePushType {
    fn from(value: HostAttentionType) -> Self {
        match value {
            HostAttentionType::TurnFinished => Self::TurnFinished,
            HostAttentionType::TurnFailed => Self::TurnFailed,
            HostAttentionType::ApprovalNeeded => Self::ApprovalNeeded,
            HostAttentionType::QuestionAsked => Self::QuestionAsked,
            HostAttentionType::ArtifactReviewNeeded => Self::ArtifactReviewNeeded,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostAttentionEvent {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub chat_title: String,
    pub ty: HostAttentionType,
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
    ChatSummaryChanged {
        chat_id: ChatId,
    },
    ChatDeleted {
        chat_id: ChatId,
    },
    TurnSettled {
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        outcome: TurnOutcome,
        assistant_text: String,
    },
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

    let (mut latest_assistant_item_id, mut latest_assistant_text) =
        extract_latest_assistant_opt(&initial_snapshot.items)
            .map(|(id, text)| (Some(id), text))
            .unwrap_or_else(|| (None, String::new()));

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
                            latest_assistant_item_id: &mut latest_assistant_item_id,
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
    latest_assistant_item_id: &'a mut Option<TranscriptItemId>,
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
    let mut settled_outcome: Option<TurnOutcome> = None;

    for op in &patch.ops {
        match op {
            ViewOp::AppendText { item_id, delta } => {
                if state.latest_assistant_item_id.as_ref() == Some(item_id) {
                    state.latest_assistant_text.push_str(delta);
                }
            }
            ViewOp::SpliceItems {
                delete_count,
                items,
                ..
            } => {
                for item in items {
                    match item {
                        TranscriptItem::UserMessage(_) => {
                            *state.latest_assistant_item_id = None;

                            state.latest_assistant_text.clear();
                        }
                        TranscriptItem::AssistantMessage(msg) => {
                            *state.latest_assistant_item_id = Some(msg.id.clone());
                            *state.latest_assistant_text = msg.text.clone();
                        }
                        TranscriptItem::TurnStatus(status) if *delete_count == 0 => {
                            settled_outcome = Some(status.status);
                        }
                        _ => {}
                    }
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

                            let ty = if perm.is_question {
                                HostAttentionType::QuestionAsked
                            } else {
                                HostAttentionType::ApprovalNeeded
                            };

                            bus.emit(HostEvent::Attention(Box::new(HostAttentionEvent {
                                chat_id: chat_id.clone(),
                                workspace_id: workspace_id.clone(),
                                chat_title: chat_label.to_string(),
                                ty,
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
                                ty: HostAttentionType::QuestionAsked,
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
                                ty: HostAttentionType::QuestionAsked,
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
                                ty: HostAttentionType::ArtifactReviewNeeded,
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

    let mut phase_inferred_outcome: Option<TurnOutcome> = None;

    if let Some(phase_after) = next_phase {
        let prev = *state.phase;

        *state.phase = phase_after;

        if prev != phase_after {
            let chat_label = display_title(state.title);

            if matches!(
                prev,
                ChatPhase::Prompting | ChatPhase::AwaitingPermission | ChatPhase::Cancelling
            ) {
                phase_inferred_outcome = match phase_after {
                    ChatPhase::Ready if prev == ChatPhase::Cancelling => {
                        Some(TurnOutcome::Cancelled)
                    }
                    ChatPhase::Ready => Some(TurnOutcome::Completed),
                    ChatPhase::Error | ChatPhase::AuthRequired => Some(TurnOutcome::Error),
                    _ => None,
                };
            }

            if matches!(prev, ChatPhase::Prompting | ChatPhase::AwaitingPermission)
                && phase_after == ChatPhase::Ready
            {
                let body = format_assistant_reply_preview(state.latest_assistant_text, 240)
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
                    ty: HostAttentionType::TurnFailed,
                    title: format!("{chat_label} · Failed"),
                    body,
                    at_ms: now_ms(),
                })));
            }
        }
    }

    if let Some(outcome) = settled_outcome.or(phase_inferred_outcome) {
        bus.emit(HostEvent::TurnSettled {
            chat_id: chat_id.clone(),
            workspace_id: workspace_id.clone(),
            outcome,
            assistant_text: state.latest_assistant_text.clone(),
        });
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

fn extract_latest_assistant_opt(items: &[TranscriptItem]) -> Option<(TranscriptItemId, String)> {
    for item in items.iter().rev() {
        match item {
            TranscriptItem::AssistantMessage(msg) => {
                return Some((msg.id.clone(), msg.text.clone()));
            }
            TranscriptItem::UserMessage(_) => return None,
            _ => {}
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use nmd_protocol::chat::{
        AssistantMessageItem, ChatPatch, ThoughtItem, TurnStatusItem, UserMessageItem,
    };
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
                let mut latest_assistant_item_id = None;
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
                            latest_assistant_item_id: &mut latest_assistant_item_id,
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
                && att.ty == HostAttentionType::TurnFinished
                && att.chat_id == chat_id
            {
                got_turn_finished = true;

                break;
            }
        }

        assert!(got_turn_finished);
    }

    #[test]
    fn process_patch_emits_turn_settled_accurately_and_ignores_thought_deltas() {
        let bus = HostEventBus::new();

        let mut rx = bus.subscribe();

        let chat_id = ChatId::from("chat-settle");
        let workspace_id = WorkspaceId::from("ws-bot");

        let mut phase = ChatPhase::Idle;
        let mut title = "Scout".to_string();
        let mut seen_permissions = Vec::new();
        let mut seen_questions = Vec::new();
        let mut seen_urls = Vec::new();
        let mut seen_review_artifact = None;
        let mut last_error = None;
        let mut latest_assistant_item_id = None;
        let mut latest_assistant_text = String::new();

        macro_rules! feed {
            ($ops:expr) => {
                process_patch(
                    &ChatPatch {
                        chat_id: chat_id.clone(),
                        from_revision: 0,
                        to_revision: 1,
                        ops: $ops,
                    },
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
                        latest_assistant_item_id: &mut latest_assistant_item_id,
                        latest_assistant_text: &mut latest_assistant_text,
                    },
                );
            };
        }

        let drain_settled =
            |rx: &mut broadcast::Receiver<HostEvent>| -> Vec<(TurnOutcome, String)> {
                let mut out = Vec::new();

                while let Ok(ev) = rx.try_recv() {
                    if let HostEvent::TurnSettled {
                        chat_id: cid,
                        workspace_id: wid,
                        outcome,
                        assistant_text,
                    } = ev
                    {
                        assert_eq!(cid, chat_id);
                        assert_eq!(wid, workspace_id);

                        out.push((outcome, assistant_text));
                    }
                }

                out
            };

        // Idle -> Ready (session open) must not emit TurnSettled.
        feed!(vec![ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Ready),
        }]);

        assert!(drain_settled(&mut rx).is_empty());

        // Turn 1: UserMessage + Prompting, AssistantMessage + AppendText, Thought + AppendText, TurnStatus(Completed) + Ready.
        let asst_id = TranscriptItemId::from("asst-1");
        let thought_id = TranscriptItemId::from("thought-1");

        feed!(vec![
            ViewOp::SpliceItems {
                from_index: 0,
                delete_count: 0,
                items: vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from("user-1"),
                    turn: 1,
                    text: "Hi".to_string(),
                    attachments: Vec::new(),
                    references: None,
                    created_at_ms: 1,
                }))],
            },
            ViewOp::ReplaceSlot {
                slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
            },
        ]);

        feed!(vec![
            ViewOp::SpliceItems {
                from_index: 1,
                delete_count: 0,
                items: vec![
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: asst_id.clone(),
                        turn: 1,
                        text: "Hello".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: true,
                        created_at_ms: 2,
                    })),
                    TranscriptItem::Thought(Box::new(ThoughtItem {
                        id: thought_id.clone(),
                        turn: 1,
                        text: "secret reasoning".to_string(),
                        streaming: true,
                        created_at_ms: 2,
                    })),
                ],
            },
            ViewOp::AppendText {
                item_id: asst_id,
                delta: " world".to_string(),
            },
            ViewOp::AppendText {
                item_id: thought_id,
                delta: " ignored".to_string(),
            },
        ]);

        feed!(vec![
            ViewOp::SpliceItems {
                from_index: 3,
                delete_count: 0,
                items: vec![TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                    id: TranscriptItemId::from("ts-1"),
                    turn: 1,
                    status: TurnOutcome::Completed,
                    started_at_ms: 1,
                    ended_at_ms: 3,
                    duration_ms: 2,
                    plan: None,
                    created_at_ms: 3,
                }))],
            },
            ViewOp::ReplaceSlot {
                slot: ViewSlotPatch::Phase(ChatPhase::Ready),
            },
        ]);

        assert_eq!(
            drain_settled(&mut rx),
            vec![(TurnOutcome::Completed, "Hello world".to_string())]
        );

        // Turn 2: New UserMessage clears previous assistant text; disconnect emits Error with empty text.
        feed!(vec![
            ViewOp::SpliceItems {
                from_index: 4,
                delete_count: 0,
                items: vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from("user-2"),
                    turn: 2,
                    text: "Run".to_string(),
                    attachments: Vec::new(),
                    references: None,
                    created_at_ms: 4,
                }))],
            },
            ViewOp::ReplaceSlot {
                slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
            },
        ]);

        feed!(vec![ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Error),
        }]);

        assert_eq!(
            drain_settled(&mut rx),
            vec![(TurnOutcome::Error, String::new())]
        );

        // Turn 3: Cancelled turn via TurnStatus(Cancelled).
        feed!(vec![ViewOp::ReplaceSlot {
            slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
        },]);

        feed!(vec![
            ViewOp::SpliceItems {
                from_index: 5,
                delete_count: 0,
                items: vec![TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
                    id: TranscriptItemId::from("ts-3"),
                    turn: 3,
                    status: TurnOutcome::Cancelled,
                    started_at_ms: 5,
                    ended_at_ms: 6,
                    duration_ms: 1,
                    plan: None,
                    created_at_ms: 6,
                }))],
            },
            ViewOp::ReplaceSlot {
                slot: ViewSlotPatch::Phase(ChatPhase::Ready),
            },
        ]);

        assert_eq!(
            drain_settled(&mut rx),
            vec![(TurnOutcome::Cancelled, String::new())]
        );
    }
}
