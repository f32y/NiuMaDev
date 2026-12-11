//! Live chat, subagent, and background task session handles backed by `RemoteHostClient`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nmd_protocol::chat::{
    BackgroundTaskOutputSnapshot, BlobRef, ChatPhase, ChatSnapshot, ConversationOutline,
    FileReference, SubagentSummary, SubagentViewSnapshot, ToolDiff, ViewSlots,
    fold_optional_freeform_fields, normalize_question_receipt_entries,
};
use nmd_protocol::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_protocol::remote::{RemoteAttachResult, RemoteChatSummary, RemoteCommand, RemoteEvent};
use nmd_remote::{ClientHostEvent, HostConnectionState, RemoteHostClient};
use nmd_remote_core::{
    ChatViewReplica, DiffLine, DiffLineKind, GroupedRow, PatchApplyOutcome, WorkStep,
    compute_diff_lines, format_unified_patch, group_transcript,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{broadcast, watch};
use tokio::time::sleep;

use crate::error::MobileError;
use crate::records::{
    ArtifactAction, BackgroundTaskObserver, ChatObserver, ChatSummaryRecord, PromptIntent,
    RewindScopeKind, SubagentObserver, UrlAction,
};

const INITIAL_PAGE_SIZE: u32 = 25;
const OLDER_PAGE_SIZE: u32 = 40;
const COALESCE_INTERVAL: Duration = Duration::from_millis(16);
const MAX_OUTLINE_JUMP_PAGES: usize = 50;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatRenderPayload<'a> {
    chat_id: &'a str,
    revision: u64,
    start_index: usize,
    end_index: usize,
    total_items: usize,
    has_older: bool,
    is_hibernated_preview: bool,
    is_loading: bool,
    error_message: Option<&'a str>,
    slots: &'a ViewSlots,
    rows: Vec<MobileGroupedRow>,
}

#[derive(Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum MobileGroupedRow {
    User {
        item: Value,
    },
    Assistant {
        item: Value,
    },
    WorkGroup {
        id: String,
        turn: u32,
        is_streaming: bool,
        completed_count: usize,
        failed_count: usize,
        active_preview: Option<String>,
        steps: Vec<Value>,
    },
    SingleThought {
        item: Value,
    },
    SingleToolCall {
        item: Value,
    },
    TurnDiffRollup {
        id: String,
        turn: u32,
        total_added: u32,
        total_deleted: u32,
        partial: bool,
        files: Vec<MobileFileDiffSummary>,
    },
    QuestionAnswer {
        item: Value,
    },
    Notice {
        item: Value,
    },
    TurnStatus {
        item: Value,
    },
    SubagentGroup {
        id: String,
        turn: u32,
        items: Vec<Value>,
    },
    BackgroundTaskGroup {
        id: String,
        turn: u32,
        items: Vec<Value>,
    },
    Artifact {
        item: Value,
    },
    TurnDivider {
        id: String,
        turn: u32,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MobileFileDiffSummary {
    path: String,
    change_kind: String,
    added: u32,
    deleted: u32,
    truncated: bool,
    diff: ToolDiff,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DiffResultPayload {
    lines: Vec<MobileDiffLine>,
    unified_patch: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MobileDiffLine {
    kind: &'static str,
    old_line: Option<u32>,
    new_line: Option<u32>,
    text: String,
}

struct ChatState {
    replica: Option<ChatViewReplica>,
    is_hibernated_preview: bool,
    is_loading: bool,
    error_message: Option<String>,
}

/// Live handle to one remote Agent chat with automatic reconnect catch-up and 16ms coalescing.
#[derive(uniffi::Object)]
pub struct ChatSessionHandle {
    tokio: TokioHandle,
    host_id: String,
    chat_id: ChatId,
    client: RemoteHostClient,
    state: Arc<Mutex<ChatState>>,
    observer: Arc<dyn ChatObserver>,
    dirty: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
}

impl ChatSessionHandle {
    pub(crate) fn open(
        tokio: TokioHandle,
        host_id: String,
        chat_id: ChatId,
        is_hibernated: bool,
        client: RemoteHostClient,
        mut events_rx: broadcast::Receiver<ClientHostEvent>,
        observer: Box<dyn ChatObserver>,
    ) -> Arc<Self> {
        let observer: Arc<dyn ChatObserver> = Arc::from(observer);

        let state = Arc::new(Mutex::new(ChatState {
            replica: None,
            is_hibernated_preview: is_hibernated,
            is_loading: true,
            error_message: None,
        }));

        let dirty = Arc::new(AtomicBool::new(false));

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let handle = Arc::new(Self {
            tokio: tokio.clone(),
            host_id,
            chat_id,
            client,
            state,
            observer,
            dirty,
            shutdown_tx,
        });

        // Initial load task.
        let init_handle = Arc::clone(&handle);

        tokio.spawn(async move {
            init_handle.initial_attach(is_hibernated).await;
        });

        // 16ms coalesced observer notification loop.
        let wake_dirty = Arc::clone(&handle.dirty);
        let wake_observer = Arc::clone(&handle.observer);

        let mut wake_shutdown = handle.shutdown_tx.subscribe();

        tokio.spawn(async move {
            loop {
                tokio::select! {
                    changed = wake_shutdown.changed() => {
                        if changed.is_err() || *wake_shutdown.borrow() {
                            break;
                        }
                    }

                    _ = sleep(COALESCE_INTERVAL) => {
                        if wake_dirty.swap(false, Ordering::AcqRel) {
                            wake_observer.changed();
                        }
                    }
                }
            }
        });

        // Live event stream subscriber for `ChatPatch`, `ChatSnapshot`, and reconnect resync.
        let ev_handle = Arc::clone(&handle);

        tokio.spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    event = events_rx.recv() => {
                        match event {
                            Ok(ClientHostEvent::RemoteEvent { host_id, event })
                                if host_id.as_str() == ev_handle.host_id =>
                            {
                                match *event {
                                    RemoteEvent::ChatPatch { patch }
                                        if patch.chat_id == ev_handle.chat_id =>
                                    {
                                        let needs_resync = {
                                            let mut st = ev_handle.state.lock();

                                            if let Some(replica) = st.replica.as_mut() {
                                                matches!(
                                                    replica.apply_patch(&patch),
                                                    PatchApplyOutcome::RevisionGap { .. }
                                                )
                                            } else {
                                                false
                                            }
                                        };

                                        if needs_resync {
                                            ev_handle.attach_live(None).await;
                                        } else {
                                            ev_handle.mark_dirty(true);
                                        }
                                    }
                                    RemoteEvent::ChatSnapshot { snapshot }
                                        if snapshot.chat_id == ev_handle.chat_id =>
                                    {
                                        {
                                            let mut st = ev_handle.state.lock();

                                            st.replica = Some(ChatViewReplica::from_snapshot(*snapshot));
                                            st.is_loading = false;
                                            st.error_message = None;
                                        }

                                        ev_handle.notify_immediate();
                                    }
                                    _ => {}
                                }
                            }
                            Ok(ClientHostEvent::StateChanged { host_id, state })
                                if host_id.as_str() == ev_handle.host_id
                                    && matches!(state, HostConnectionState::Online { .. }) =>
                            {
                                let rev = ev_handle
                                    .state
                                    .lock()
                                    .replica
                                    .as_ref()
                                    .map(ChatViewReplica::revision);

                                ev_handle.attach_live(rev).await;
                            }
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        handle
    }

    async fn initial_attach(&self, is_hibernated: bool) {
        if is_hibernated {
            match self
                .client
                .request(RemoteCommand::ChatGetCachedView {
                    chat_id: self.chat_id.clone(),
                    page_size: Some(INITIAL_PAGE_SIZE),
                })
                .await
            {
                Ok(val) => {
                    if let Ok(snapshot) = serde_json::from_value::<ChatSnapshot>(val) {
                        let mut st = self.state.lock();

                        st.replica = Some(ChatViewReplica::from_snapshot(snapshot));
                        st.is_hibernated_preview = true;
                        st.is_loading = false;
                        st.error_message = None;
                    }
                }
                Err(err) => {
                    let mut st = self.state.lock();

                    st.is_loading = false;
                    st.error_message = Some(err.to_string());
                }
            }

            self.notify_immediate();

            return;
        }

        self.attach_live(None).await;
    }

    async fn attach_live(&self, since_revision: Option<u64>) {
        let res = self
            .client
            .request(RemoteCommand::ChatAttach {
                chat_id: self.chat_id.clone(),
                since_revision,
                page_size: Some(INITIAL_PAGE_SIZE),
            })
            .await;

        match res {
            Ok(val) => match serde_json::from_value::<RemoteAttachResult>(val) {
                Ok(RemoteAttachResult::Snapshot { snapshot }) => {
                    let mut st = self.state.lock();

                    st.replica = Some(ChatViewReplica::from_snapshot(*snapshot));
                    st.is_hibernated_preview = false;
                    st.is_loading = false;
                    st.error_message = None;
                }
                Ok(RemoteAttachResult::Catchup { patches, .. }) => {
                    let mut gap = false;

                    {
                        let mut st = self.state.lock();

                        if let Some(replica) = st.replica.as_mut() {
                            for patch in &patches {
                                if matches!(
                                    replica.apply_patch(patch),
                                    PatchApplyOutcome::RevisionGap { .. }
                                ) {
                                    gap = true;

                                    break;
                                }
                            }
                        } else {
                            gap = true;
                        }

                        st.is_hibernated_preview = false;
                        st.is_loading = false;
                        st.error_message = None;
                    }

                    if gap {
                        Box::pin(self.attach_live(None)).await;

                        return;
                    }
                }
                Err(err) => {
                    let mut st = self.state.lock();

                    st.is_loading = false;
                    st.error_message = Some(err.to_string());
                }
            },
            Err(err) => {
                let mut st = self.state.lock();

                st.is_loading = false;
                st.error_message = Some(err.to_string());
            }
        }

        self.notify_immediate();
    }

    fn mark_dirty(&self, coalesced: bool) {
        if coalesced {
            self.dirty.store(true, Ordering::Release);
        } else {
            self.notify_immediate();
        }
    }

    fn notify_immediate(&self) {
        self.dirty.store(false, Ordering::Release);
        self.observer.changed();
    }
}

#[uniffi::export]
impl ChatSessionHandle {
    /// Returns the full render-ready JSON payload (slots + grouped rows + paging cursor).
    pub fn render_state_json(&self) -> String {
        let st = self.state.lock();
        let default_slots = ViewSlots::default();

        let (revision, start_index, end_index, total_items, has_older, slots, rows) =
            if let Some(replica) = &st.replica {
                let cursor = replica.cursor();

                let active_turn = if matches!(
                    replica.slots().phase,
                    ChatPhase::Prompting | ChatPhase::AwaitingPermission | ChatPhase::Cancelling
                ) {
                    replica.items().last().map(|item| item.turn())
                } else {
                    None
                };

                let grouped = group_transcript(replica.items(), active_turn)
                    .into_iter()
                    .map(to_mobile_row)
                    .collect();

                (
                    cursor.revision,
                    cursor.start_index,
                    cursor.end_index,
                    cursor.total_items,
                    replica.has_older_items(),
                    replica.slots(),
                    grouped,
                )
            } else {
                (0, 0, 0, 0, false, &default_slots, Vec::new())
            };

        let mut normalized_slots;

        let slots_ref = if slots.pending_questions.is_some() {
            normalized_slots = slots.clone();

            if let Some(questions) = normalized_slots.pending_questions.as_mut() {
                for prompt in questions {
                    let existing = std::mem::take(&mut prompt.questions);

                    prompt.questions = fold_optional_freeform_fields(existing);
                }
            }

            &normalized_slots
        } else {
            slots
        };

        let payload = ChatRenderPayload {
            chat_id: self.chat_id.as_str(),
            revision,
            start_index,
            end_index,
            total_items,
            has_older,
            is_hibernated_preview: st.is_hibernated_preview,
            is_loading: st.is_loading,
            error_message: st.error_message.as_deref(),
            slots: slots_ref,
            rows,
        };

        serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn reload(&self) -> Result<(), MobileError> {
        self.tokio.block_on(self.attach_live(None));

        Ok(())
    }

    pub fn wake_and_attach(&self) -> Result<(), MobileError> {
        self.tokio.block_on(async {
            let _ = self
                .client
                .request(RemoteCommand::ChatLoad {
                    chat_id: self.chat_id.clone(),
                })
                .await?;

            self.attach_live(None).await;

            Ok::<(), MobileError>(())
        })
    }

    pub fn load_older_page(&self) -> Result<bool, MobileError> {
        let before = {
            let st = self.state.lock();

            let Some(replica) = &st.replica else {
                return Ok(false);
            };

            if !replica.has_older_items() {
                return Ok(false);
            }

            replica.cursor().start_index as u32
        };

        let val = self
            .tokio
            .block_on(self.client.request(RemoteCommand::ChatLoadPage {
                chat_id: self.chat_id.clone(),
                before_index: before,
                page_size: Some(OLDER_PAGE_SIZE),
            }))?;

        let page: ChatSnapshot =
            serde_json::from_value(val).map_err(|err| MobileError::Internal {
                message: err.to_string(),
            })?;

        let loaded = !page.items.is_empty();

        {
            let mut st = self.state.lock();

            if let Some(replica) = st.replica.as_mut() {
                replica.prepend_older_page(page);
            }
        }

        self.notify_immediate();

        Ok(loaded)
    }

    pub fn load_history_until_item(&self, item_id: String) -> Result<bool, MobileError> {
        for _ in 0..MAX_OUTLINE_JUMP_PAGES {
            let found = {
                let st = self.state.lock();

                st.replica
                    .as_ref()
                    .is_some_and(|r| r.items().iter().any(|item| item.id().as_str() == item_id))
            };

            if found {
                return Ok(true);
            }

            if !self.load_older_page()? {
                return Ok(false);
            }
        }

        Ok(false)
    }

    pub fn outline_json(&self) -> Result<String, MobileError> {
        let val = self
            .tokio
            .block_on(self.client.request(RemoteCommand::ChatOutline {
                chat_id: self.chat_id.clone(),
            }))?;

        let outline: ConversationOutline =
            serde_json::from_value(val).map_err(|err| MobileError::Internal {
                message: err.to_string(),
            })?;

        serde_json::to_string(&outline).map_err(|err| MobileError::Internal {
            message: err.to_string(),
        })
    }

    pub fn submit_prompt(
        &self,
        text: String,
        attachments_json: String,
        references_json: String,
        intent: PromptIntent,
    ) -> Result<(), MobileError> {
        let attachments: Vec<BlobRef> = serde_json::from_str(&attachments_json).unwrap_or_default();

        let references: Vec<FileReference> =
            serde_json::from_str(&references_json).unwrap_or_default();

        self.tokio.block_on(async {
            if self.state.lock().is_hibernated_preview {
                let _ = self
                    .client
                    .request(RemoteCommand::ChatLoad {
                        chat_id: self.chat_id.clone(),
                    })
                    .await?;

                self.attach_live(None).await;
            }

            self.client
                .request(RemoteCommand::PromptSubmit {
                    chat_id: self.chat_id.clone(),
                    text,
                    attachments,
                    references,
                    intent: intent.into(),
                })
                .await?;

            Ok::<(), MobileError>(())
        })
    }

    pub fn cancel_turn(&self) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::TurnCancel {
                chat_id: self.chat_id.clone(),
            }))?;

        Ok(())
    }

    pub fn queue_steer(&self, item_id: String) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::QueueSteer {
                chat_id: self.chat_id.clone(),
                item_id,
            }))?;

        Ok(())
    }

    pub fn queue_remove(&self, item_id: String) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::QueueRemove {
                chat_id: self.chat_id.clone(),
                item_id,
            }))?;

        Ok(())
    }

    pub fn queue_update(&self, item_id: String, text: String) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::QueueUpdate {
                chat_id: self.chat_id.clone(),
                item_id,
                text,
            }))?;

        Ok(())
    }

    pub fn queue_reorder(&self, item_id: String, target_index: u32) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::QueueReorder {
                chat_id: self.chat_id.clone(),
                item_id,
                target_index,
            }))?;

        Ok(())
    }

    pub fn queue_set_editing(&self, item_id: Option<String>) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::QueueSetEditing {
                chat_id: self.chat_id.clone(),
                item_id,
            }))?;

        Ok(())
    }

    pub fn queue_pause(&self) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::QueuePause {
                chat_id: self.chat_id.clone(),
            }))?;

        Ok(())
    }

    pub fn queue_resume(&self) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::QueueResume {
                chat_id: self.chat_id.clone(),
            }))?;

        Ok(())
    }

    pub fn queue_clear(&self) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::QueueClear {
                chat_id: self.chat_id.clone(),
            }))?;

        Ok(())
    }

    pub fn set_config_option(&self, config_id: String, value: String) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::ConfigSet {
                chat_id: self.chat_id.clone(),
                config_id,
                value,
            }))?;

        Ok(())
    }

    pub fn set_mode(&self, mode_id: String) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::ModeSet {
                chat_id: self.chat_id.clone(),
                mode_id,
            }))?;

        Ok(())
    }

    pub fn save_draft(
        &self,
        text: String,
        attachments_json: String,
        references_json: String,
    ) -> Result<(), MobileError> {
        let attachments: Vec<BlobRef> = serde_json::from_str(&attachments_json).unwrap_or_default();

        let references: Vec<FileReference> =
            serde_json::from_str(&references_json).unwrap_or_default();

        self.tokio
            .block_on(self.client.request(RemoteCommand::DraftSet {
                chat_id: self.chat_id.clone(),
                text,
                attachments,
                references,
            }))?;

        Ok(())
    }

    pub fn respond_permission(
        &self,
        request_id: String,
        option_id: Option<String>,
    ) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::PermissionRespond {
                chat_id: self.chat_id.clone(),
                request_id,
                option_id,
            }))?;

        Ok(())
    }

    pub fn respond_question(
        &self,
        request_id: String,
        answers_json: Option<String>,
    ) -> Result<(), MobileError> {
        let answers: Option<BTreeMap<String, Value>> = match answers_json {
            Some(raw) => {
                Some(
                    serde_json::from_str(&raw).map_err(|err| MobileError::InvalidInput {
                        message: err.to_string(),
                    })?,
                )
            }
            None => None,
        };

        self.tokio
            .block_on(self.client.request(RemoteCommand::QuestionRespond {
                chat_id: self.chat_id.clone(),
                request_id,
                answers,
            }))?;

        Ok(())
    }

    pub fn respond_url(&self, request_id: String, action: UrlAction) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::UrlElicitationRespond {
                chat_id: self.chat_id.clone(),
                request_id,
                action: action.into(),
            }))?;

        Ok(())
    }

    pub fn review_artifact(
        &self,
        artifact_id: String,
        action: ArtifactAction,
    ) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::ArtifactReview {
                chat_id: self.chat_id.clone(),
                artifact_id,
                action: action.into(),
            }))?;

        Ok(())
    }

    pub fn fork(&self, target_turn: Option<u32>) -> Result<ChatSummaryRecord, MobileError> {
        let val = self
            .tokio
            .block_on(self.client.request(RemoteCommand::ChatFork {
                chat_id: self.chat_id.clone(),
                target_turn,
            }))?;

        let summary: RemoteChatSummary =
            serde_json::from_value(val).map_err(|err| MobileError::Internal {
                message: err.to_string(),
            })?;

        Ok(ChatSummaryRecord::from_summary(&self.host_id, &summary))
    }

    pub fn rewind(
        &self,
        target_turn: u32,
        scope: RewindScopeKind,
    ) -> Result<Option<String>, MobileError> {
        let val = self
            .tokio
            .block_on(self.client.request(RemoteCommand::ChatRewind {
                chat_id: self.chat_id.clone(),
                target_turn,
                scope: scope.into(),
            }))?;

        let restored = val
            .get("restoredPromptText")
            .and_then(Value::as_str)
            .map(str::to_string);

        Ok(restored)
    }

    pub fn detach(&self) {
        let _ = self.shutdown_tx.send(true);

        let client = self.client.clone();
        let chat_id = self.chat_id.clone();

        self.tokio.spawn(async move {
            let _ = client
                .request(RemoteCommand::QueueSetEditing {
                    chat_id: chat_id.clone(),
                    item_id: None,
                })
                .await;

            let _ = client.request(RemoteCommand::ChatDetach { chat_id }).await;
        });
    }
}

impl Drop for ChatSessionHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

struct SubagentState {
    summary: Option<SubagentSummary>,
    replica: Option<ChatViewReplica>,
    subagent_id: SubagentId,
    is_loading: bool,
    error_message: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SubagentRenderPayload<'a> {
    subagent_id: &'a str,
    summary: Option<&'a SubagentSummary>,
    has_older: bool,
    is_loading: bool,
    error_message: Option<&'a str>,
    rows: Vec<MobileGroupedRow>,
}

/// Live handle to a v3 Subagent transcript stream.
#[derive(uniffi::Object)]
pub struct SubagentSessionHandle {
    tokio: TokioHandle,
    host_id: String,
    chat_id: ChatId,
    client: RemoteHostClient,
    state: Arc<Mutex<SubagentState>>,
    observer: Arc<dyn SubagentObserver>,
    shutdown_tx: watch::Sender<bool>,
}

impl SubagentSessionHandle {
    pub(crate) fn open(
        tokio: TokioHandle,
        host_id: String,
        chat_id: ChatId,
        subagent_id: SubagentId,
        client: RemoteHostClient,
        mut events_rx: broadcast::Receiver<ClientHostEvent>,
        observer: Box<dyn SubagentObserver>,
    ) -> Arc<Self> {
        let observer: Arc<dyn SubagentObserver> = Arc::from(observer);

        let state = Arc::new(Mutex::new(SubagentState {
            summary: None,
            replica: None,
            subagent_id: subagent_id.clone(),
            is_loading: true,
            error_message: None,
        }));

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let handle = Arc::new(Self {
            tokio: tokio.clone(),
            host_id,
            chat_id,
            client,
            state,
            observer,
            shutdown_tx,
        });

        let init_handle = Arc::clone(&handle);

        tokio.spawn(async move {
            let res = init_handle
                .client
                .request(RemoteCommand::SubagentAttach {
                    chat_id: init_handle.chat_id.clone(),
                    subagent_id,
                    page_size: Some(INITIAL_PAGE_SIZE),
                })
                .await;

            match res {
                Ok(val) => match serde_json::from_value::<SubagentViewSnapshot>(val) {
                    Ok(snap) => {
                        let mut st = init_handle.state.lock();

                        st.subagent_id = snap.subagent_id;
                        st.summary = Some(snap.summary);
                        st.replica = Some(ChatViewReplica::from_snapshot(snap.view));
                        st.is_loading = false;
                        st.error_message = None;
                    }
                    Err(err) => {
                        let mut st = init_handle.state.lock();

                        st.is_loading = false;
                        st.error_message = Some(err.to_string());
                    }
                },
                Err(err) => {
                    let mut st = init_handle.state.lock();

                    st.is_loading = false;
                    st.error_message = Some(err.to_string());
                }
            }

            init_handle.observer.changed();
        });

        let ev_handle = Arc::clone(&handle);

        tokio.spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    event = events_rx.recv() => {
                        if let Ok(ClientHostEvent::RemoteEvent { host_id, event }) = event
                            && host_id.as_str() == ev_handle.host_id
                        {
                            let mut changed = false;

                            match *event {
                                RemoteEvent::SubagentPatch {
                                    chat_id,
                                    subagent_id,
                                    patch,
                                } if chat_id == ev_handle.chat_id => {
                                    let mut st = ev_handle.state.lock();

                                    if st.subagent_id == subagent_id
                                        && let Some(replica) = st.replica.as_mut()
                                    {
                                        let _ = replica.apply_patch(&patch);

                                        changed = true;
                                    }
                                }
                                RemoteEvent::SubagentSummaryUpdated { chat_id, summary }
                                    if chat_id == ev_handle.chat_id =>
                                {
                                    let mut st = ev_handle.state.lock();

                                    if st.subagent_id == summary.subagent_id {
                                        st.summary = Some(*summary);
                                        changed = true;
                                    }
                                }
                                RemoteEvent::SubagentRebound {
                                    chat_id,
                                    old_id,
                                    new_id,
                                } if chat_id == ev_handle.chat_id => {
                                    let mut st = ev_handle.state.lock();

                                    if st.subagent_id == old_id {
                                        st.subagent_id = new_id;
                                        changed = true;
                                    }
                                }
                                _ => {}
                            }

                            if changed {
                                ev_handle.observer.changed();
                            }
                        }
                    }
                }
            }
        });

        handle
    }
}

#[uniffi::export]
impl SubagentSessionHandle {
    pub fn render_state_json(&self) -> String {
        let st = self.state.lock();

        let (has_older, rows) = if let Some(replica) = &st.replica {
            let grouped = group_transcript(replica.items(), None)
                .into_iter()
                .map(to_mobile_row)
                .collect();

            (replica.has_older_items(), grouped)
        } else {
            (false, Vec::new())
        };

        let payload = SubagentRenderPayload {
            subagent_id: st.subagent_id.as_str(),
            summary: st.summary.as_ref(),
            has_older,
            is_loading: st.is_loading,
            error_message: st.error_message.as_deref(),
            rows,
        };

        serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn load_older_page(&self) -> Result<bool, MobileError> {
        let (sub_id, before) = {
            let st = self.state.lock();

            let Some(replica) = &st.replica else {
                return Ok(false);
            };

            if !replica.has_older_items() {
                return Ok(false);
            }

            (st.subagent_id.clone(), replica.cursor().start_index as u32)
        };

        let val = self
            .tokio
            .block_on(self.client.request(RemoteCommand::SubagentLoadPage {
                chat_id: self.chat_id.clone(),
                subagent_id: sub_id,
                before_index: before,
                page_size: Some(OLDER_PAGE_SIZE),
            }))?;

        let page: ChatSnapshot =
            serde_json::from_value(val).map_err(|err| MobileError::Internal {
                message: err.to_string(),
            })?;

        let loaded = !page.items.is_empty();

        {
            let mut st = self.state.lock();

            if let Some(replica) = st.replica.as_mut() {
                replica.prepend_older_page(page);
            }
        }

        self.observer.changed();

        Ok(loaded)
    }

    pub fn stop(&self) -> Result<(), MobileError> {
        let sub_id = self.state.lock().subagent_id.clone();

        self.tokio
            .block_on(self.client.request(RemoteCommand::SubagentStop {
                chat_id: self.chat_id.clone(),
                subagent_id: sub_id,
            }))?;

        Ok(())
    }

    pub fn detach(&self) {
        let _ = self.shutdown_tx.send(true);

        let sub_id = self.state.lock().subagent_id.clone();
        let client = self.client.clone();
        let chat_id = self.chat_id.clone();

        self.tokio.spawn(async move {
            let _ = client
                .request(RemoteCommand::SubagentDetach {
                    chat_id,
                    subagent_id: sub_id,
                })
                .await;
        });
    }
}

impl Drop for SubagentSessionHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Live handle to a v3 Background Task output stream.
#[derive(uniffi::Object)]
pub struct BackgroundTaskHandle {
    tokio: TokioHandle,
    host_id: String,
    chat_id: ChatId,
    task_id: BackgroundTaskId,
    client: RemoteHostClient,
    snapshot: Arc<Mutex<Option<BackgroundTaskOutputSnapshot>>>,
    observer: Arc<dyn BackgroundTaskObserver>,
    shutdown_tx: watch::Sender<bool>,
}

impl BackgroundTaskHandle {
    pub(crate) fn open(
        tokio: TokioHandle,
        host_id: String,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        client: RemoteHostClient,
        mut events_rx: broadcast::Receiver<ClientHostEvent>,
        observer: Box<dyn BackgroundTaskObserver>,
    ) -> Arc<Self> {
        let observer: Arc<dyn BackgroundTaskObserver> = Arc::from(observer);
        let snapshot = Arc::new(Mutex::new(None));

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let handle = Arc::new(Self {
            tokio: tokio.clone(),
            host_id,
            chat_id,
            task_id,
            client,
            snapshot,
            observer,
            shutdown_tx,
        });

        let init_handle = Arc::clone(&handle);

        tokio.spawn(async move {
            let _ = init_handle.fetch_snapshot().await;
        });

        let ev_handle = Arc::clone(&handle);

        tokio.spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    event = events_rx.recv() => {
                        if let Ok(ClientHostEvent::RemoteEvent { host_id, event }) = event
                            && host_id.as_str() == ev_handle.host_id
                            && let RemoteEvent::BackgroundTaskOutput { chat_id, delta } = *event
                            && chat_id == ev_handle.chat_id
                            && delta.task_id == ev_handle.task_id
                        {
                            {
                                let mut slot = ev_handle.snapshot.lock();

                                if let Some(existing) = slot.as_mut() {
                                    if let Some(summary) = delta.summary {
                                        existing.summary = summary;
                                    }

                                    if delta.replace == Some(true) {
                                        existing.chunks = delta.chunks;
                                    } else {
                                        existing.chunks.extend(delta.chunks);
                                    }

                                    if let Some(truncated) = delta.truncated {
                                        existing.truncated = truncated;
                                    }

                                    if let Some(streaming) = delta.streaming {
                                        existing.streaming = streaming;
                                    }
                                }
                            }

                            ev_handle.observer.changed();
                        }
                    }
                }
            }
        });

        handle
    }

    async fn fetch_snapshot(&self) -> Result<(), MobileError> {
        let val = self
            .client
            .request(RemoteCommand::BackgroundTaskAttach {
                chat_id: self.chat_id.clone(),
                task_id: self.task_id.clone(),
            })
            .await?;

        let snap: BackgroundTaskOutputSnapshot =
            serde_json::from_value(val).map_err(|err| MobileError::Internal {
                message: err.to_string(),
            })?;

        *self.snapshot.lock() = Some(snap);

        self.observer.changed();

        Ok(())
    }
}

#[uniffi::export]
impl BackgroundTaskHandle {
    pub fn snapshot_json(&self) -> String {
        let slot = self.snapshot.lock();

        match slot.as_ref() {
            Some(snap) => serde_json::to_string(snap).unwrap_or_else(|_| "{}".to_string()),
            None => "{}".to_string(),
        }
    }

    pub fn refresh(&self) -> Result<(), MobileError> {
        self.tokio.block_on(self.fetch_snapshot())
    }

    pub fn stop(&self) -> Result<(), MobileError> {
        self.tokio
            .block_on(self.client.request(RemoteCommand::BackgroundTaskStop {
                chat_id: self.chat_id.clone(),
                task_id: self.task_id.clone(),
            }))?;

        Ok(())
    }

    pub fn detach(&self) {
        let _ = self.shutdown_tx.send(true);

        let client = self.client.clone();
        let chat_id = self.chat_id.clone();
        let task_id = self.task_id.clone();

        self.tokio.spawn(async move {
            let _ = client
                .request(RemoteCommand::BackgroundTaskDetach { chat_id, task_id })
                .await;
        });
    }
}

impl Drop for BackgroundTaskHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Computes render-ready unified diff lines and unified patch string from a serialized `ToolDiff`.
#[uniffi::export]
pub fn compute_tool_diff_json(diff_json: String) -> Result<String, MobileError> {
    let diff: ToolDiff =
        serde_json::from_str(&diff_json).map_err(|err| MobileError::InvalidInput {
            message: err.to_string(),
        })?;

    let lines = compute_diff_lines(&diff)
        .into_iter()
        .map(to_mobile_diff_line)
        .collect();

    let unified_patch = format_unified_patch(&diff);

    serde_json::to_string(&DiffResultPayload {
        lines,
        unified_patch,
    })
    .map_err(|err| MobileError::Internal {
        message: err.to_string(),
    })
}

fn to_mobile_diff_line(line: DiffLine) -> MobileDiffLine {
    let kind = match line.kind {
        DiffLineKind::Context => "context",
        DiffLineKind::Added => "added",
        DiffLineKind::Deleted => "deleted",
        DiffLineKind::Gap => "gap",
    };

    MobileDiffLine {
        kind,
        old_line: line.old_line,
        new_line: line.new_line,
        text: line.text,
    }
}

fn to_mobile_row(row: GroupedRow) -> MobileGroupedRow {
    match row {
        GroupedRow::User(item) => MobileGroupedRow::User {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::Assistant(item) => MobileGroupedRow::Assistant {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::WorkGroup(group) => MobileGroupedRow::WorkGroup {
            id: group.id,
            turn: group.turn,
            is_streaming: group.is_streaming,
            completed_count: group.completed_count,
            failed_count: group.failed_count,
            active_preview: group.active_preview,
            steps: group
                .steps
                .into_iter()
                .map(|step| match step {
                    WorkStep::Thought(t) => json!({ "kind": "thought", "item": t }),
                    WorkStep::ToolCall(tc) => json!({ "kind": "tool_call", "item": tc }),
                })
                .collect(),
        },
        GroupedRow::SingleThought(item) => MobileGroupedRow::SingleThought {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::SingleToolCall(item) => MobileGroupedRow::SingleToolCall {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnDiffRollup(rollup) => MobileGroupedRow::TurnDiffRollup {
            id: rollup.id,
            turn: rollup.turn,
            total_added: rollup.total_added,
            total_deleted: rollup.total_deleted,
            partial: rollup.partial,
            files: rollup
                .files
                .into_iter()
                .map(|f| MobileFileDiffSummary {
                    path: f.path,
                    change_kind: format!("{:?}", f.change_kind).to_ascii_lowercase(),
                    added: f.added,
                    deleted: f.deleted,
                    truncated: f.truncated,
                    diff: f.diff,
                })
                .collect(),
        },
        GroupedRow::QuestionAnswer(mut item) => {
            item.entries = normalize_question_receipt_entries(&item.entries);

            MobileGroupedRow::QuestionAnswer {
                item: serde_json::to_value(item).unwrap_or(Value::Null),
            }
        }
        GroupedRow::Notice(item) => MobileGroupedRow::Notice {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnStatus(item) => MobileGroupedRow::TurnStatus {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::SubagentGroup { id, turn, items } => MobileGroupedRow::SubagentGroup {
            id,
            turn,
            items: items
                .into_iter()
                .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
                .collect(),
        },
        GroupedRow::BackgroundTaskGroup { id, turn, items } => {
            MobileGroupedRow::BackgroundTaskGroup {
                id,
                turn,
                items: items
                    .into_iter()
                    .map(|item| serde_json::to_value(item).unwrap_or(Value::Null))
                    .collect(),
            }
        }
        GroupedRow::Artifact(item) => MobileGroupedRow::Artifact {
            item: serde_json::to_value(item).unwrap_or(Value::Null),
        },
        GroupedRow::TurnDivider { id, turn } => MobileGroupedRow::TurnDivider { id, turn },
    }
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{
        NoticeItem, NoticeKind, NoticeLevel, PlanStep, PlanStepStatus, QuestionAnswerItem,
        QuestionAnswerOutcome, QuestionAnswerReceiptEntry, QuestionAnswerRequestKind, ToolCallItem,
        ToolCallKind, ToolCallStatus, TurnOutcome, TurnStatusItem,
    };
    use nmd_protocol::id::{ToolCallId, TranscriptItemId};

    use super::*;

    #[test]
    fn normalizes_question_receipt_entries_in_mobile_row() {
        let item = QuestionAnswerItem {
            id: TranscriptItemId::from("qa-1"),
            turn: 1,
            request_kind: QuestionAnswerRequestKind::Form,
            title: Some("Clarify".to_string()),
            entries: vec![
                QuestionAnswerReceiptEntry {
                    question: "Which target?".to_string(),
                    answer: "iOS".to_string(),
                    skipped: None,
                },
                QuestionAnswerReceiptEntry {
                    question: "Optional free-form answer to: Which target?".to_string(),
                    answer: "Need iPad too".to_string(),
                    skipped: None,
                },
            ],
            outcome: QuestionAnswerOutcome::Answered,
            url: None,
            display_host: None,
            elicitation_id: None,
            completed_at_ms: Some(100),
            created_at_ms: 100,
        };

        let row = to_mobile_row(GroupedRow::QuestionAnswer(Box::new(item)));
        let json = serde_json::to_value(&row).unwrap();
        let entries = json["item"]["entries"].as_array().unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["question"], "Which target?");
        assert_eq!(entries[0]["answer"], "iOS, Need iPad too (write-in)");
    }

    #[test]
    fn serializes_recent_tool_notice_and_turn_status_fields() {
        let tool = ToolCallItem {
            id: TranscriptItemId::from("tc-1"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-1"),
            name: "mcp__github__search".to_string(),
            title: "Search issues".to_string(),
            tool_kind: ToolCallKind::Search,
            status: ToolCallStatus::Completed,
            locations: vec![],
            diffs: None,
            images: None,
            html_render: None,
            input_text: Some("{\"q\":\"ios\"}".to_string()),
            output_text: Some("ok".to_string()),
            exit_code: None,
            created_at_ms: 10,
        };

        let tool_json =
            serde_json::to_value(to_mobile_row(GroupedRow::SingleToolCall(Box::new(tool))))
                .unwrap();

        assert_eq!(tool_json["item"]["inputText"], "{\"q\":\"ios\"}");

        let notice = NoticeItem {
            id: TranscriptItemId::from("n-1"),
            turn: 1,
            level: NoticeLevel::Info,
            notice_kind: NoticeKind::ContextCompacted,
            message: "Context compacted".to_string(),
            created_at_ms: 20,
        };

        let notice_json =
            serde_json::to_value(to_mobile_row(GroupedRow::Notice(Box::new(notice)))).unwrap();

        assert_eq!(notice_json["item"]["noticeKind"], "context_compacted");

        let status = TurnStatusItem {
            id: TranscriptItemId::from("ts-1"),
            turn: 1,
            status: TurnOutcome::Completed,
            started_at_ms: 10,
            ended_at_ms: 30,
            duration_ms: 20,
            plan: Some(vec![PlanStep {
                content: "Sync iOS features".to_string(),
                status: PlanStepStatus::Completed,
                priority: None,
            }]),
            created_at_ms: 30,
        };

        let status_json =
            serde_json::to_value(to_mobile_row(GroupedRow::TurnStatus(Box::new(status)))).unwrap();

        assert_eq!(
            status_json["item"]["plan"][0]["content"],
            "Sync iOS features"
        );
    }
}
