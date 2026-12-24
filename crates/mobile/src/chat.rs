//! Live chat, subagent, and background task session handles backed by `RemoteHostClient`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nmd_base::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_protocol::chat::{
    BackgroundTaskOutputSnapshot, BlobRef, ChatSnapshot, ConversationOutline, FileReference,
    SubagentSummary, SubagentViewSnapshot,
};
use nmd_remote::{ClientHostEvent, HostConnectionState, RemoteHostClient, RemoteTransportError};
use nmd_remote_core::protocol::{
    RemoteAttachResult, RemoteChatSummary, RemoteCommand, RemoteEvent,
};
use nmd_remote_core::{
    ChatViewReplica, DiffPayloadError, GroupedRowPayload, PatchApplyOutcome,
    compute_diff_payload_json, group_replica_rows, render_chat_payload_json,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Notify, broadcast, watch};
use tokio::time::sleep;

use crate::error::MobileError;
use crate::records::{
    ArtifactAction, BackgroundTaskObserver, ChatObserver, ChatSummaryRecord, PromptIntent,
    RewindScopeType, SubagentObserver, UrlAction,
};

const INITIAL_PAGE_SIZE: u32 = 25;
const OLDER_PAGE_SIZE: u32 = 40;
const COALESCE_INTERVAL: Duration = Duration::from_millis(16);
const MAX_OUTLINE_JUMP_PAGES: usize = 50;

struct ChatState {
    replica: Option<Arc<ChatViewReplica>>,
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
    state: Mutex<ChatState>,
    observer: Arc<dyn ChatObserver>,
    dirty: Arc<AtomicBool>,
    dirty_notify: Arc<Notify>,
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

        let state = Mutex::new(ChatState {
            replica: None,
            is_hibernated_preview: is_hibernated,
            is_loading: true,
            error_message: None,
        });

        let dirty = Arc::new(AtomicBool::new(false));
        let dirty_notify = Arc::new(Notify::new());

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let handle = Arc::new(Self {
            tokio: tokio.clone(),
            host_id,
            chat_id,
            client,
            state,
            observer,
            dirty,
            dirty_notify,
            shutdown_tx,
        });

        // Live event stream subscriber for `ChatPatch`, `ChatSnapshot`, and reconnect resync.
        // Use Weak references in background tasks so dropping the UniFFI handle runs Drop
        // and signals shutdown even if the caller did not invoke `detach()`.
        let wake_dirty = Arc::clone(&handle.dirty);
        let wake_notify = Arc::clone(&handle.dirty_notify);
        let wake_observer = Arc::clone(&handle.observer);

        let mut wake_shutdown = handle.shutdown_tx.subscribe();

        // Event-driven 16ms coalescing loop that stays parked while idle.
        tokio.spawn(async move {
            loop {
                tokio::select! {
                    changed = wake_shutdown.changed() => {
                        if changed.is_err() || *wake_shutdown.borrow() {
                            break;
                        }
                    }

                    _ = wake_notify.notified() => {
                        tokio::select! {
                            changed = wake_shutdown.changed() => {
                                if changed.is_err() || *wake_shutdown.borrow() {
                                    break;
                                }
                            }

                            _ = sleep(COALESCE_INTERVAL) => {}
                        }

                        if wake_dirty.swap(false, Ordering::AcqRel) {
                            wake_observer.changed();
                        }
                    }
                }
            }
        });

        let ev_handle = Arc::downgrade(&handle);

        tokio.spawn(async move {
            if let Some(init_handle) = ev_handle.upgrade() {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return;
                        }
                    }

                    () = init_handle.initial_attach(is_hibernated) => {}
                }
            } else {
                return;
            }

            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    event = events_rx.recv() => {
                        let Some(ev_handle) = ev_handle.upgrade() else {
                            break;
                        };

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
                                                    Arc::make_mut(replica).apply_patch(&patch),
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
                                        let next_replica =
                                            Arc::new(ChatViewReplica::from_snapshot(*snapshot));

                                        let previous = {
                                            let mut st = ev_handle.state.lock();

                                            let prev = st.replica.replace(next_replica);

                                            st.is_loading = false;
                                            st.error_message = None;

                                            prev
                                        };

                                        drop(previous);

                                        ev_handle.notify_immediate();
                                    }
                                    _ => {}
                                }
                            }
                            Ok(ClientHostEvent::StateChanged { host_id, state })
                                if host_id.as_str() == ev_handle.host_id =>
                            {
                                ev_handle.handle_connection_state_changed(state).await;
                            }
                            Ok(_) => {}
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                if matches!(ev_handle.client.state(), HostConnectionState::Online { .. }) {
                                    ev_handle.attach_after_online().await;
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        handle
    }

    async fn handle_connection_state_changed(&self, state: HostConnectionState) {
        match state {
            HostConnectionState::Online { .. } => {
                self.attach_after_online().await;
            }
            HostConnectionState::Connecting | HostConnectionState::Reconnecting => {
                let changed = {
                    let mut st = self.state.lock();

                    if st.replica.is_none() && (!st.is_loading || st.error_message.is_some()) {
                        st.is_loading = true;
                        st.error_message = None;

                        true
                    } else {
                        false
                    }
                };

                if changed {
                    self.notify_immediate();
                }
            }
            HostConnectionState::Offline
            | HostConnectionState::Refused
            | HostConnectionState::VersionMismatch { .. }
            | HostConnectionState::Unreachable { .. } => {
                let changed = {
                    let mut st = self.state.lock();

                    if st.replica.is_none() {
                        st.is_loading = false;
                        st.error_message = Some(connection_state_error_message(&state));

                        true
                    } else {
                        false
                    }
                };

                if changed {
                    self.notify_immediate();
                }
            }
            HostConnectionState::Disconnected => {}
        }
    }

    async fn attach_after_online(&self) {
        let (rev, hibernated_preview) = {
            let st = self.state.lock();

            (
                st.replica.as_deref().map(ChatViewReplica::revision),
                st.replica.is_none() && st.is_hibernated_preview,
            )
        };

        if hibernated_preview {
            self.initial_attach(true).await;
        } else {
            self.attach_live(rev).await;
        }
    }

    async fn initial_attach(&self, is_hibernated: bool) {
        match self.client.state() {
            HostConnectionState::Online { .. } => {}
            HostConnectionState::Disconnected
            | HostConnectionState::Connecting
            | HostConnectionState::Reconnecting => {
                // Wait for `StateChanged(Online)` instead of failing immediately with
                // "host is not connected" during cold start or background resume.
                return;
            }
            state @ (HostConnectionState::Offline
            | HostConnectionState::Refused
            | HostConnectionState::VersionMismatch { .. }
            | HostConnectionState::Unreachable { .. }) => {
                {
                    let mut st = self.state.lock();

                    if st.replica.is_none() {
                        st.is_loading = false;
                        st.error_message = Some(connection_state_error_message(&state));
                    }
                }

                self.notify_immediate();

                return;
            }
        }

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
                        let next_replica = Arc::new(ChatViewReplica::from_snapshot(snapshot));

                        let previous = {
                            let mut st = self.state.lock();

                            let prev = st.replica.replace(next_replica);

                            st.is_hibernated_preview = true;
                            st.is_loading = false;
                            st.error_message = None;

                            prev
                        };

                        drop(previous);
                    }
                }
                Err(err) => {
                    self.record_attach_error(err);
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
                    let next_replica = Arc::new(ChatViewReplica::from_snapshot(*snapshot));

                    let previous = {
                        let mut st = self.state.lock();

                        let prev = st.replica.replace(next_replica);

                        st.is_hibernated_preview = false;
                        st.is_loading = false;
                        st.error_message = None;

                        prev
                    };

                    drop(previous);
                }
                Ok(RemoteAttachResult::Catchup { patches, .. }) => {
                    let mut gap = false;

                    {
                        let mut st = self.state.lock();

                        if let Some(replica) = st.replica.as_mut() {
                            let replica = Arc::make_mut(replica);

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
                self.record_attach_error(err);
            }
        }

        self.notify_immediate();
    }

    fn record_attach_error(&self, err: RemoteTransportError) {
        let current_state = self.client.state();

        let mut st = self.state.lock();

        if st.replica.is_none()
            && matches!(err, RemoteTransportError::ChannelClosed(_))
            && matches!(
                current_state,
                HostConnectionState::Disconnected
                    | HostConnectionState::Connecting
                    | HostConnectionState::Reconnecting
            )
        {
            st.is_loading = true;
            st.error_message = None;
        } else {
            st.is_loading = false;
            st.error_message = Some(err.to_string());
        }
    }

    fn mark_dirty(&self, coalesced: bool) {
        if coalesced {
            self.dirty.store(true, Ordering::Release);
            self.dirty_notify.notify_one();
        } else {
            self.notify_immediate();
        }
    }

    fn notify_immediate(&self) {
        self.dirty.store(false, Ordering::Release);
        self.observer.changed();
    }

    fn request_value(&self, command: RemoteCommand) -> Result<Value, MobileError> {
        Ok(self.tokio.block_on(self.client.request(command))?)
    }

    fn send_unit(&self, command: RemoteCommand) -> Result<(), MobileError> {
        self.request_value(command)?;

        Ok(())
    }

    fn request_decoded<T: DeserializeOwned>(
        &self,
        command: RemoteCommand,
    ) -> Result<T, MobileError> {
        decode_internal(self.request_value(command)?)
    }
}

fn connection_state_error_message(state: &HostConnectionState) -> String {
    match state {
        HostConnectionState::Offline => "Host is currently offline.".to_string(),
        HostConnectionState::Refused => {
            "This device was revoked on the host. Forget and pair again.".to_string()
        }
        HostConnectionState::VersionMismatch { host_major } => {
            format!("Host uses incompatible protocol v{host_major}.")
        }
        HostConnectionState::Unreachable { message } => message.clone(),
        _ => "Host is not connected.".to_string(),
    }
}

fn decode_internal<T: DeserializeOwned>(value: Value) -> Result<T, MobileError> {
    serde_json::from_value(value).map_err(|err| MobileError::Internal {
        message: err.to_string(),
    })
}

fn encode_internal<T: Serialize>(value: &T) -> Result<String, MobileError> {
    serde_json::to_string(value).map_err(|err| MobileError::Internal {
        message: err.to_string(),
    })
}

#[uniffi::export]
impl ChatSessionHandle {
    /// Returns the full render-ready JSON payload (slots + grouped rows + paging cursor).
    pub fn render_state_json(&self) -> String {
        let (replica, is_hibernated_preview, is_loading, error_message) = {
            let st = self.state.lock();

            (
                st.replica.clone(),
                st.is_hibernated_preview,
                st.is_loading,
                st.error_message.clone(),
            )
        };

        render_chat_payload_json(
            self.chat_id.as_str(),
            replica.as_deref(),
            is_hibernated_preview,
            is_loading,
            error_message.as_deref(),
        )
    }

    pub fn reload(&self) -> Result<(), MobileError> {
        if !matches!(self.client.state(), HostConnectionState::Online { .. }) {
            {
                let mut st = self.state.lock();

                if st.replica.is_none() {
                    st.is_loading = true;
                    st.error_message = None;
                }
            }

            self.notify_immediate();
            self.client.retry_now();

            return Ok(());
        }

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

        let page: ChatSnapshot = self.request_decoded(RemoteCommand::ChatLoadPage {
            chat_id: self.chat_id.clone(),
            before_index: before,
            page_size: Some(OLDER_PAGE_SIZE),
        })?;

        let loaded = !page.items.is_empty();

        {
            let mut st = self.state.lock();

            if let Some(replica) = st.replica.as_mut() {
                Arc::make_mut(replica).prepend_older_page(page);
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
        let outline: ConversationOutline = self.request_decoded(RemoteCommand::ChatOutline {
            chat_id: self.chat_id.clone(),
        })?;

        encode_internal(&outline)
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
        self.send_unit(RemoteCommand::TurnCancel {
            chat_id: self.chat_id.clone(),
        })
    }

    pub fn queue_steer(&self, item_id: String) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::QueueSteer {
            chat_id: self.chat_id.clone(),
            item_id,
        })
    }

    pub fn queue_remove(&self, item_id: String) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::QueueRemove {
            chat_id: self.chat_id.clone(),
            item_id,
        })
    }

    pub fn queue_update(&self, item_id: String, text: String) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::QueueUpdate {
            chat_id: self.chat_id.clone(),
            item_id,
            text,
        })
    }

    pub fn queue_reorder(&self, item_id: String, target_index: u32) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::QueueReorder {
            chat_id: self.chat_id.clone(),
            item_id,
            target_index,
        })
    }

    pub fn queue_set_editing(&self, item_id: Option<String>) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::QueueSetEditing {
            chat_id: self.chat_id.clone(),
            item_id,
        })
    }

    pub fn queue_pause(&self) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::QueuePause {
            chat_id: self.chat_id.clone(),
        })
    }

    pub fn queue_resume(&self) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::QueueResume {
            chat_id: self.chat_id.clone(),
        })
    }

    pub fn queue_clear(&self) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::QueueClear {
            chat_id: self.chat_id.clone(),
        })
    }

    pub fn set_config_option(&self, config_id: String, value: String) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::ConfigSet {
            chat_id: self.chat_id.clone(),
            config_id,
            value,
        })
    }

    pub fn set_mode(&self, mode_id: String) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::ModeSet {
            chat_id: self.chat_id.clone(),
            mode_id,
        })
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

        self.send_unit(RemoteCommand::DraftSet {
            chat_id: self.chat_id.clone(),
            text,
            attachments,
            references,
        })
    }

    pub fn respond_permission(
        &self,
        request_id: String,
        option_id: Option<String>,
    ) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::PermissionRespond {
            chat_id: self.chat_id.clone(),
            request_id,
            option_id,
        })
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

        self.send_unit(RemoteCommand::QuestionRespond {
            chat_id: self.chat_id.clone(),
            request_id,
            answers,
        })
    }

    pub fn respond_url(&self, request_id: String, action: UrlAction) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::UrlElicitationRespond {
            chat_id: self.chat_id.clone(),
            request_id,
            action: action.into(),
        })
    }

    pub fn review_artifact(
        &self,
        artifact_id: String,
        action: ArtifactAction,
    ) -> Result<(), MobileError> {
        self.send_unit(RemoteCommand::ArtifactReview {
            chat_id: self.chat_id.clone(),
            artifact_id,
            action: action.into(),
        })
    }

    pub fn fork(&self, target_turn: Option<u32>) -> Result<ChatSummaryRecord, MobileError> {
        let summary: RemoteChatSummary = self.request_decoded(RemoteCommand::ChatFork {
            chat_id: self.chat_id.clone(),
            target_turn,
        })?;

        Ok(ChatSummaryRecord::from_summary(&self.host_id, &summary))
    }

    pub fn rewind(
        &self,
        target_turn: u32,
        scope: RewindScopeType,
    ) -> Result<Option<String>, MobileError> {
        let val = self.request_value(RemoteCommand::ChatRewind {
            chat_id: self.chat_id.clone(),
            target_turn,
            scope: scope.into(),
        })?;

        Ok(val
            .get("restoredPromptText")
            .and_then(Value::as_str)
            .map(str::to_string))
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
    replica: Option<Arc<ChatViewReplica>>,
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
    rows: Vec<GroupedRowPayload>,
}

/// Live handle to a v3 Subagent transcript stream.
#[derive(uniffi::Object)]
pub struct SubagentSessionHandle {
    tokio: TokioHandle,
    host_id: String,
    chat_id: ChatId,
    client: RemoteHostClient,
    state: Mutex<SubagentState>,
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

        let state = Mutex::new(SubagentState {
            summary: None,
            replica: None,
            subagent_id: subagent_id.clone(),
            is_loading: true,
            error_message: None,
        });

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

        let init_handle = Arc::downgrade(&handle);

        tokio.spawn(async move {
            let Some(init_handle) = init_handle.upgrade() else {
                return;
            };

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
                        let next_replica = Arc::new(ChatViewReplica::from_snapshot(snap.view));

                        let previous = {
                            let mut st = init_handle.state.lock();

                            st.subagent_id = snap.subagent_id;
                            st.summary = Some(snap.summary);

                            let prev = st.replica.replace(next_replica);

                            st.is_loading = false;
                            st.error_message = None;

                            prev
                        };

                        drop(previous);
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

        let ev_handle = Arc::downgrade(&handle);

        tokio.spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    event = events_rx.recv() => {
                        let Some(ev_handle) = ev_handle.upgrade() else {
                            break;
                        };

                        match event {
                            Ok(ClientHostEvent::RemoteEvent { host_id, event })
                                if host_id.as_str() == ev_handle.host_id =>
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
                                            let _ = Arc::make_mut(replica).apply_patch(&patch);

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
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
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
        let (subagent_id, summary, replica, is_loading, error_message) = {
            let st = self.state.lock();

            (
                st.subagent_id.clone(),
                st.summary.clone(),
                st.replica.clone(),
                st.is_loading,
                st.error_message.clone(),
            )
        };

        let (has_older, rows) = if let Some(replica) = replica.as_deref() {
            (replica.has_older_items(), group_replica_rows(replica, None))
        } else {
            (false, Vec::new())
        };

        let payload = SubagentRenderPayload {
            subagent_id: subagent_id.as_str(),
            summary: summary.as_ref(),
            has_older,
            is_loading,
            error_message: error_message.as_deref(),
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

        let page: ChatSnapshot = decode_internal(val)?;

        let loaded = !page.items.is_empty();

        {
            let mut st = self.state.lock();

            if let Some(replica) = st.replica.as_mut() {
                Arc::make_mut(replica).prepend_older_page(page);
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
    snapshot: Mutex<Option<Arc<BackgroundTaskOutputSnapshot>>>,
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
        let snapshot = Mutex::new(None);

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

        let init_handle = Arc::downgrade(&handle);

        tokio.spawn(async move {
            if let Some(init_handle) = init_handle.upgrade() {
                let _ = init_handle.fetch_snapshot().await;
            }
        });

        let ev_handle = Arc::downgrade(&handle);

        tokio.spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    event = events_rx.recv() => {
                        let Some(ev_handle) = ev_handle.upgrade() else {
                            break;
                        };

                        match event {
                            Ok(ClientHostEvent::RemoteEvent { host_id, event })
                                if host_id.as_str() == ev_handle.host_id =>
                            {
                                if let RemoteEvent::BackgroundTaskOutput { chat_id, delta } = *event
                                    && chat_id == ev_handle.chat_id
                                    && delta.task_id == ev_handle.task_id
                                {
                                    {
                                        let mut slot = ev_handle.snapshot.lock();

                                        if let Some(existing) = slot.as_mut() {
                                            let existing = Arc::make_mut(existing);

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
                            Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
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

        let snap: BackgroundTaskOutputSnapshot = decode_internal(val)?;
        let next = Arc::new(snap);
        let previous = self.snapshot.lock().replace(next);

        drop(previous);

        self.observer.changed();

        Ok(())
    }
}

#[uniffi::export]
impl BackgroundTaskHandle {
    pub fn snapshot_json(&self) -> String {
        let snapshot = self.snapshot.lock().clone();

        match snapshot.as_deref() {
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
    compute_diff_payload_json(&diff_json).map_err(|err| match err {
        DiffPayloadError::InvalidInput(err) => MobileError::InvalidInput {
            message: err.to_string(),
        },
        DiffPayloadError::Serialize(err) => MobileError::Internal {
            message: err.to_string(),
        },
    })
}
