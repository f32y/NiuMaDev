//! Live chat, subagent, and background task session handles backed by `RemoteHostClient`.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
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
    ChatViewReplica, DiffPayloadError, GroupedRow, PagePrependRequest, PatchApplyOutcome,
    PrependOutcome, PrependRejectReason, TranscriptStreamKey, compute_diff_payload_json,
    group_replica_rows, render_chat_payload_json,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Notify, broadcast, watch};
use tokio::time::sleep;

use crate::error::{MobileError, decode_json, encode_json};
use crate::records::{
    ArtifactAction, ChatSummaryRecord, PromptIntent, RewindScope, StateObserver, UrlAction,
};

const INITIAL_PAGE_SIZE: u32 = 25;
const OLDER_PAGE_SIZE: u32 = 40;
const COALESCE_INTERVAL: Duration = Duration::from_millis(16);
const MAX_OUTLINE_JUMP_PAGES: usize = 50;

struct SessionBase {
    tokio: TokioHandle,
    host_id: String,
    chat_id: ChatId,
    client: RemoteHostClient,
    observer: Arc<dyn StateObserver>,
    shutdown_tx: watch::Sender<bool>,
}

impl SessionBase {
    fn new(
        tokio: TokioHandle,
        host_id: String,
        chat_id: ChatId,
        client: RemoteHostClient,
        observer: Box<dyn StateObserver>,
    ) -> (Self, watch::Receiver<bool>) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        (
            Self {
                tokio,
                host_id,
                chat_id,
                client,
                observer: Arc::from(observer),
                shutdown_tx,
            },
            shutdown_rx,
        )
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
        decode_json(self.request_value(command)?)
    }

    fn detach_with(&self, command: RemoteCommand) {
        self.shutdown();

        let client = self.client.clone();

        self.tokio.spawn(async move {
            let _ = client.request(command).await;
        });
    }

    fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for SessionBase {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Runs a shutdown-aware `ClientHostEvent` subscription loop holding only a `Weak<H>` to the
/// exported UniFFI handle so dropping the handle cleanly terminates the background task.
fn spawn_session_event_loop<H, Init, InitFut, OnEv, OnEvFut, OnLag, OnLagFut>(
    tokio: &TokioHandle,
    weak: Weak<H>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut events_rx: broadcast::Receiver<ClientHostEvent>,
    init: Init,
    mut on_event: OnEv,
    mut on_lagged: OnLag,
) where
    H: Send + Sync + 'static,
    Init: FnOnce(Arc<H>) -> InitFut + Send + 'static,
    InitFut: Future<Output = ()> + Send,
    OnEv: FnMut(Arc<H>, ClientHostEvent) -> OnEvFut + Send + 'static,
    OnEvFut: Future<Output = ()> + Send,
    OnLag: FnMut(Arc<H>) -> OnLagFut + Send + 'static,
    OnLagFut: Future<Output = ()> + Send,
{
    tokio.spawn(async move {
        let Some(init_handle) = weak.upgrade() else {
            return;
        };

        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    return;
                }
            }

            () = init(init_handle) => {}
        }

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }

                event = events_rx.recv() => {
                    let Some(handle) = weak.upgrade() else {
                        break;
                    };

                    match event {
                        Ok(client_event) => on_event(handle, client_event).await,
                        Err(broadcast::error::RecvError::Lagged(_)) => on_lagged(handle).await,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });
}

struct LoadingPageGuard<'a>(&'a AtomicBool);

impl Drop for LoadingPageGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn prepend_older_page_into(
    base: &SessionBase,
    command: RemoteCommand,
    apply_page: impl FnOnce(ChatSnapshot) -> PrependOutcome,
    notify: impl FnOnce(),
) -> Result<bool, MobileError> {
    let page: ChatSnapshot = base.request_decoded(command)?;
    let outcome = apply_page(page);

    match outcome {
        PrependOutcome::Prepended { inserted_count, .. } => {
            notify();
            Ok(inserted_count > 0)
        }
        PrependOutcome::ReachedStart => {
            notify();
            Ok(false)
        }
        PrependOutcome::Rejected(_) => Ok(false),
    }
}

struct ChatState {
    replica: Option<Arc<ChatViewReplica>>,
    is_hibernated_preview: bool,
    is_loading: bool,
    error_message: Option<String>,
}

/// Live handle to one remote Agent chat with automatic reconnect catch-up and 16ms coalescing.
#[derive(uniffi::Object)]
pub struct ChatSessionHandle {
    base: SessionBase,
    state: Mutex<ChatState>,
    loading_older_page: AtomicBool,
    dirty: Arc<AtomicBool>,
    dirty_notify: Arc<Notify>,
}

impl ChatSessionHandle {
    pub(crate) fn open(
        tokio: TokioHandle,
        host_id: String,
        chat_id: ChatId,
        is_hibernated: bool,
        client: RemoteHostClient,
        events_rx: broadcast::Receiver<ClientHostEvent>,
        observer: Box<dyn StateObserver>,
    ) -> Arc<Self> {
        let (base, shutdown_rx) =
            SessionBase::new(tokio.clone(), host_id, chat_id, client, observer);

        let handle = Arc::new(Self {
            base,
            state: Mutex::new(ChatState {
                replica: None,
                is_hibernated_preview: is_hibernated,
                is_loading: true,
                error_message: None,
            }),
            loading_older_page: AtomicBool::new(false),
            dirty: Arc::new(AtomicBool::new(false)),
            dirty_notify: Arc::new(Notify::new()),
        });

        let wake_dirty = Arc::clone(&handle.dirty);
        let wake_notify = Arc::clone(&handle.dirty_notify);
        let wake_observer = Arc::clone(&handle.base.observer);
        let mut wake_shutdown = handle.base.shutdown_tx.subscribe();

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

        spawn_session_event_loop(
            &tokio,
            Arc::downgrade(&handle),
            shutdown_rx,
            events_rx,
            move |h| async move { h.initial_attach(is_hibernated).await },
            |h, ev| async move { h.handle_host_event(ev).await },
            |h| async move {
                if matches!(h.base.client.state(), HostConnectionState::Online { .. }) {
                    h.attach_after_online().await;
                }
            },
        );

        handle
    }

    async fn handle_host_event(&self, event: ClientHostEvent) {
        match event {
            ClientHostEvent::RemoteEvent { host_id, event }
                if host_id.as_str() == self.base.host_id =>
            {
                match *event {
                    RemoteEvent::ChatPatch { patch } if patch.chat_id == self.base.chat_id => {
                        let outcome = {
                            let mut st = self.state.lock();

                            st.replica
                                .as_mut()
                                .map(|replica| Arc::make_mut(replica).apply_patch(&patch))
                        };

                        match outcome {
                            Some(PatchApplyOutcome::Applied) => self.mark_dirty(true),
                            Some(PatchApplyOutcome::RevisionGap { .. }) => {
                                self.attach_live(None).await;
                            }
                            Some(PatchApplyOutcome::StaleIgnored) | None => {}
                        }
                    }
                    RemoteEvent::ChatSnapshot { snapshot }
                        if snapshot.chat_id == self.base.chat_id =>
                    {
                        self.replace_replica(*snapshot, None);
                        self.notify_immediate();
                    }
                    _ => {}
                }
            }
            ClientHostEvent::StateChanged { host_id, state }
                if host_id.as_str() == self.base.host_id =>
            {
                self.handle_connection_state_changed(state).await;
            }
            _ => {}
        }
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
                if self.set_offline_error_if_empty(&state) {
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
        match self.base.client.state() {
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
                let _ = self.set_offline_error_if_empty(&state);
                self.notify_immediate();

                return;
            }
        }

        if is_hibernated {
            match self
                .base
                .client
                .request(RemoteCommand::ChatGetCachedView {
                    chat_id: self.base.chat_id.clone(),
                    page_size: Some(INITIAL_PAGE_SIZE),
                })
                .await
            {
                Ok(val) => {
                    if let Ok(snapshot) = serde_json::from_value::<ChatSnapshot>(val) {
                        self.replace_replica(snapshot, Some(true));
                    }
                }
                Err(err) => self.record_attach_error(err),
            }

            self.notify_immediate();

            return;
        }

        self.attach_live(None).await;
    }

    async fn attach_live(&self, since_revision: Option<u64>) {
        let res = self
            .base
            .client
            .request(RemoteCommand::ChatAttach {
                chat_id: self.base.chat_id.clone(),
                since_revision,
                page_size: Some(INITIAL_PAGE_SIZE),
            })
            .await;

        match res {
            Ok(val) => match serde_json::from_value::<RemoteAttachResult>(val) {
                Ok(RemoteAttachResult::Snapshot { snapshot }) => {
                    self.replace_replica(*snapshot, Some(false));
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
            Err(err) => self.record_attach_error(err),
        }

        self.notify_immediate();
    }

    fn replace_replica(&self, snapshot: ChatSnapshot, hibernated_preview: Option<bool>) {
        let next_replica = Arc::new(ChatViewReplica::from_snapshot(snapshot));

        let previous = {
            let mut st = self.state.lock();
            let prev = st.replica.replace(next_replica);
            st.is_hibernated_preview = hibernated_preview.unwrap_or(st.is_hibernated_preview);
            st.is_loading = false;
            st.error_message = None;

            prev
        };

        drop(previous);
    }

    fn set_offline_error_if_empty(&self, state: &HostConnectionState) -> bool {
        let mut st = self.state.lock();

        if st.replica.is_none() {
            st.is_loading = false;
            st.error_message = Some(connection_state_error_message(state));
            true
        } else {
            false
        }
    }

    fn record_attach_error(&self, err: RemoteTransportError) {
        let current_state = self.base.client.state();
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
        self.base.observer.changed();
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

fn parse_prompt_extras(
    attachments_json: &str,
    references_json: &str,
) -> (Vec<BlobRef>, Vec<FileReference>) {
    (
        serde_json::from_str(attachments_json).unwrap_or_default(),
        serde_json::from_str(references_json).unwrap_or_default(),
    )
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
            self.base.chat_id.as_str(),
            replica.as_deref(),
            is_hibernated_preview,
            is_loading,
            error_message.as_deref(),
        )
    }

    pub fn reload(&self) -> Result<(), MobileError> {
        if !matches!(self.base.client.state(), HostConnectionState::Online { .. }) {
            {
                let mut st = self.state.lock();
                if st.replica.is_none() {
                    st.is_loading = true;
                    st.error_message = None;
                }
            }

            self.notify_immediate();
            self.base.client.retry_now();

            return Ok(());
        }

        self.base.tokio.block_on(self.attach_live(None));

        Ok(())
    }

    pub fn wake_and_attach(&self) -> Result<(), MobileError> {
        self.base.tokio.block_on(async {
            let _ = self
                .base
                .client
                .request(RemoteCommand::ChatLoad {
                    chat_id: self.base.chat_id.clone(),
                })
                .await?;

            self.attach_live(None).await;

            Ok::<(), MobileError>(())
        })
    }

    pub fn load_older_page(&self) -> Result<bool, MobileError> {
        if self
            .loading_older_page
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(false);
        }

        let _loading_guard = LoadingPageGuard(&self.loading_older_page);

        let (request_epoch, expected_before_seq) = {
            let st = self.state.lock();

            let Some(replica) = &st.replica else {
                return Ok(false);
            };
            if !replica.has_older_items() {
                return Ok(false);
            }

            (replica.epoch(), replica.cursor().start_index)
        };

        let before_index = u32::try_from(expected_before_seq).unwrap_or(u32::MAX);

        prepend_older_page_into(
            &self.base,
            RemoteCommand::ChatLoadPage {
                chat_id: self.base.chat_id.clone(),
                before_index,
                page_size: Some(OLDER_PAGE_SIZE),
            },
            |page| {
                let req = PagePrependRequest::from_snapshot(
                    TranscriptStreamKey::Main(page.chat_id.clone()),
                    request_epoch,
                    expected_before_seq,
                    page,
                );

                self.state.lock().replica.as_mut().map_or(
                    PrependOutcome::Rejected(PrependRejectReason::StaleEpoch),
                    |replica| Arc::make_mut(replica).prepend_older_page_checked(req),
                )
            },
            || self.notify_immediate(),
        )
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
        let outline: ConversationOutline =
            self.base.request_decoded(RemoteCommand::ChatOutline {
                chat_id: self.base.chat_id.clone(),
            })?;
        encode_json(&outline)
    }

    pub fn submit_prompt(
        &self,
        text: String,
        attachments_json: String,
        references_json: String,
        intent: PromptIntent,
    ) -> Result<(), MobileError> {
        let (attachments, references) = parse_prompt_extras(&attachments_json, &references_json);

        self.base.tokio.block_on(async {
            if self.state.lock().is_hibernated_preview {
                let _ = self
                    .base
                    .client
                    .request(RemoteCommand::ChatLoad {
                        chat_id: self.base.chat_id.clone(),
                    })
                    .await?;

                self.attach_live(None).await;
            }

            self.base
                .client
                .request(RemoteCommand::PromptSubmit {
                    chat_id: self.base.chat_id.clone(),
                    text,
                    attachments,
                    references,
                    intent: intent.into(),
                })
                .await?;

            Ok::<(), MobileError>(())
        })
    }

    pub fn save_draft(
        &self,
        text: String,
        attachments_json: String,
        references_json: String,
    ) -> Result<(), MobileError> {
        let (attachments, references) = parse_prompt_extras(&attachments_json, &references_json);

        self.base.send_unit(RemoteCommand::DraftSet {
            chat_id: self.base.chat_id.clone(),
            text,
            attachments,
            references,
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

        self.base.send_unit(RemoteCommand::QuestionRespond {
            chat_id: self.base.chat_id.clone(),
            request_id,
            answers,
        })
    }

    pub fn fork(&self, target_turn: Option<u32>) -> Result<ChatSummaryRecord, MobileError> {
        let summary: RemoteChatSummary = self.base.request_decoded(RemoteCommand::ChatFork {
            chat_id: self.base.chat_id.clone(),
            target_turn,
        })?;

        Ok(ChatSummaryRecord::from_summary(
            &summary,
            &self.base.host_id,
        ))
    }

    pub fn rewind(
        &self,
        target_turn: u32,
        scope: RewindScope,
    ) -> Result<Option<String>, MobileError> {
        let val = self.base.request_value(RemoteCommand::ChatRewind {
            chat_id: self.base.chat_id.clone(),
            target_turn,
            scope: scope.into(),
        })?;

        Ok(val
            .get("restoredPromptText")
            .and_then(Value::as_str)
            .map(str::to_string))
    }

    pub fn detach(&self) {
        self.base.shutdown();

        let client = self.base.client.clone();
        let chat_id = self.base.chat_id.clone();

        self.base.tokio.spawn(async move {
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

forward_remote_cmds!(session ChatSessionHandle => {
    cancel_turn() => TurnCancel {};
    queue_steer(item_id: String) => QueueSteer { item_id };
    queue_remove(item_id: String) => QueueRemove { item_id };
    queue_update(item_id: String, text: String) => QueueUpdate { item_id, text };
    queue_reorder(item_id: String, target_index: u32) => QueueReorder { item_id, target_index };
    queue_set_editing(item_id: Option<String>) => QueueSetEditing { item_id };
    queue_pause() => QueuePause {};
    queue_resume() => QueueResume {};
    queue_clear() => QueueClear {};
    set_config_option(config_id: String, value: String) => ConfigSet { config_id, value };
    set_mode(mode_id: String) => ModeSet { mode_id };
    respond_permission(request_id: String, option_id: Option<String>) => PermissionRespond { request_id, option_id };
    respond_url(request_id: String, action: UrlAction) => UrlElicitationRespond { request_id, action: action.into() };
    review_artifact(artifact_id: String, action: ArtifactAction) => ArtifactReview { artifact_id, action: action.into() };
});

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
    rows: Vec<GroupedRow>,
}

/// Live handle to a v3 Subagent transcript stream.
#[derive(uniffi::Object)]
pub struct SubagentSessionHandle {
    base: SessionBase,
    state: Mutex<SubagentState>,
    loading_older_page: AtomicBool,
}

impl SubagentSessionHandle {
    pub(crate) fn open(
        tokio: TokioHandle,
        host_id: String,
        chat_id: ChatId,
        subagent_id: SubagentId,
        client: RemoteHostClient,
        events_rx: broadcast::Receiver<ClientHostEvent>,
        observer: Box<dyn StateObserver>,
    ) -> Arc<Self> {
        let (base, shutdown_rx) =
            SessionBase::new(tokio.clone(), host_id, chat_id, client, observer);

        let handle = Arc::new(Self {
            base,
            state: Mutex::new(SubagentState {
                summary: None,
                replica: None,
                subagent_id: subagent_id.clone(),
                is_loading: true,
                error_message: None,
            }),
            loading_older_page: AtomicBool::new(false),
        });

        spawn_session_event_loop(
            &tokio,
            Arc::downgrade(&handle),
            shutdown_rx,
            events_rx,
            move |h| async move { h.initial_attach(subagent_id).await },
            |h, ev| async move { h.handle_host_event(ev).await },
            |h| async move {
                if matches!(h.base.client.state(), HostConnectionState::Online { .. }) {
                    h.resync_snapshot().await;
                }
            },
        );

        handle
    }

    async fn resync_snapshot(&self) {
        let subagent_id = self.state.lock().subagent_id.clone();
        self.initial_attach(subagent_id).await;
    }

    async fn initial_attach(&self, subagent_id: SubagentId) {
        let res = self
            .base
            .client
            .request(RemoteCommand::SubagentAttach {
                chat_id: self.base.chat_id.clone(),
                subagent_id,
                page_size: Some(INITIAL_PAGE_SIZE),
            })
            .await;

        match res.and_then(|val| {
            serde_json::from_value::<SubagentViewSnapshot>(val)
                .map_err(|err| RemoteTransportError::Core(err.into()))
        }) {
            Ok(snap) => {
                let next_replica = Arc::new(ChatViewReplica::from_subagent_snapshot(
                    snap.subagent_id.clone(),
                    snap.view,
                ));

                let previous = {
                    let mut st = self.state.lock();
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
                let mut st = self.state.lock();
                st.is_loading = false;
                st.error_message = Some(err.to_string());
            }
        }

        self.base.observer.changed();
    }

    async fn handle_host_event(&self, event: ClientHostEvent) {
        match event {
            ClientHostEvent::StateChanged { host_id, state }
                if host_id.as_str() == self.base.host_id =>
            {
                if matches!(state, HostConnectionState::Online { .. }) {
                    self.resync_snapshot().await;
                }
            }
            ClientHostEvent::RemoteEvent { host_id, event }
                if host_id.as_str() == self.base.host_id =>
            {
                match *event {
                    RemoteEvent::SubagentPatch {
                        chat_id,
                        subagent_id,
                        patch,
                    } if chat_id == self.base.chat_id => {
                        let outcome = {
                            let mut st = self.state.lock();

                            if st.subagent_id == subagent_id {
                                st.replica
                                    .as_mut()
                                    .map(|replica| Arc::make_mut(replica).apply_patch(&patch))
                            } else {
                                None
                            }
                        };

                        match outcome {
                            Some(PatchApplyOutcome::Applied) => self.base.observer.changed(),
                            Some(PatchApplyOutcome::RevisionGap { .. }) => {
                                self.resync_snapshot().await;
                            }
                            Some(PatchApplyOutcome::StaleIgnored) | None => {}
                        }
                    }
                    RemoteEvent::SubagentSummaryUpdated { chat_id, summary }
                        if chat_id == self.base.chat_id =>
                    {
                        let changed = {
                            let mut st = self.state.lock();

                            if st.subagent_id == summary.subagent_id {
                                st.summary = Some(*summary);
                                true
                            } else {
                                false
                            }
                        };

                        if changed {
                            self.base.observer.changed();
                        }
                    }
                    RemoteEvent::SubagentRebound {
                        chat_id,
                        old_id,
                        new_id,
                    } if chat_id == self.base.chat_id => {
                        let changed = {
                            let mut st = self.state.lock();

                            if st.subagent_id == old_id {
                                st.subagent_id = new_id.clone();

                                if let Some(replica) = st.replica.as_mut() {
                                    Arc::make_mut(replica).rebind_subagent(&old_id, new_id);
                                }

                                true
                            } else {
                                false
                            }
                        };

                        if changed {
                            self.base.observer.changed();
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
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
        if self
            .loading_older_page
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(false);
        }

        let _loading_guard = LoadingPageGuard(&self.loading_older_page);

        let (sub_id, request_epoch, expected_before_seq) = {
            let st = self.state.lock();

            let Some(replica) = &st.replica else {
                return Ok(false);
            };
            if !replica.has_older_items() {
                return Ok(false);
            }

            (
                st.subagent_id.clone(),
                replica.epoch(),
                replica.cursor().start_index,
            )
        };

        let before_index = u32::try_from(expected_before_seq).unwrap_or(u32::MAX);
        let requested_sub_id = sub_id.clone();

        prepend_older_page_into(
            &self.base,
            RemoteCommand::SubagentLoadPage {
                chat_id: self.base.chat_id.clone(),
                subagent_id: sub_id,
                before_index,
                page_size: Some(OLDER_PAGE_SIZE),
            },
            |page| {
                let stream = TranscriptStreamKey::Subagent {
                    chat_id: page.chat_id.clone(),
                    subagent_id: requested_sub_id,
                };

                let req = PagePrependRequest::from_snapshot(
                    stream,
                    request_epoch,
                    expected_before_seq,
                    page,
                );

                self.state.lock().replica.as_mut().map_or(
                    PrependOutcome::Rejected(PrependRejectReason::StaleEpoch),
                    |replica| Arc::make_mut(replica).prepend_older_page_checked(req),
                )
            },
            || self.base.observer.changed(),
        )
    }

    pub fn stop(&self) -> Result<(), MobileError> {
        let sub_id = self.state.lock().subagent_id.clone();

        self.base.send_unit(RemoteCommand::SubagentStop {
            chat_id: self.base.chat_id.clone(),
            subagent_id: sub_id,
        })
    }

    pub fn detach(&self) {
        let sub_id = self.state.lock().subagent_id.clone();

        self.base.detach_with(RemoteCommand::SubagentDetach {
            chat_id: self.base.chat_id.clone(),
            subagent_id: sub_id,
        });
    }
}

/// Live handle to a v3 Background Task output stream.
#[derive(uniffi::Object)]
pub struct BackgroundTaskHandle {
    base: SessionBase,
    task_id: BackgroundTaskId,
    snapshot: Mutex<Option<Arc<BackgroundTaskOutputSnapshot>>>,
}

impl BackgroundTaskHandle {
    pub(crate) fn open(
        tokio: TokioHandle,
        host_id: String,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        client: RemoteHostClient,
        events_rx: broadcast::Receiver<ClientHostEvent>,
        observer: Box<dyn StateObserver>,
    ) -> Arc<Self> {
        let (base, shutdown_rx) =
            SessionBase::new(tokio.clone(), host_id, chat_id, client, observer);

        let handle = Arc::new(Self {
            base,
            task_id,
            snapshot: Mutex::new(None),
        });

        spawn_session_event_loop(
            &tokio,
            Arc::downgrade(&handle),
            shutdown_rx,
            events_rx,
            |h| async move {
                let _ = h.fetch_snapshot().await;
            },
            |h, ev| async move { h.handle_host_event(ev) },
            |_| async {},
        );

        handle
    }

    fn handle_host_event(&self, event: ClientHostEvent) {
        let ClientHostEvent::RemoteEvent { host_id, event } = event else {
            return;
        };
        if host_id.as_str() != self.base.host_id {
            return;
        }

        if let RemoteEvent::BackgroundTaskOutput { chat_id, delta } = *event
            && chat_id == self.base.chat_id
            && delta.task_id == self.task_id
        {
            {
                let mut slot = self.snapshot.lock();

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

            self.base.observer.changed();
        }
    }

    async fn fetch_snapshot(&self) -> Result<(), MobileError> {
        let val = self
            .base
            .client
            .request(RemoteCommand::BackgroundTaskAttach {
                chat_id: self.base.chat_id.clone(),
                task_id: self.task_id.clone(),
            })
            .await?;
        let snap: BackgroundTaskOutputSnapshot = decode_json(val)?;
        let previous = self.snapshot.lock().replace(Arc::new(snap));
        drop(previous);
        self.base.observer.changed();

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
        self.base.tokio.block_on(self.fetch_snapshot())
    }

    pub fn stop(&self) -> Result<(), MobileError> {
        self.base.send_unit(RemoteCommand::BackgroundTaskStop {
            chat_id: self.base.chat_id.clone(),
            task_id: self.task_id.clone(),
        })
    }

    pub fn detach(&self) {
        self.base.detach_with(RemoteCommand::BackgroundTaskDetach {
            chat_id: self.base.chat_id.clone(),
            task_id: self.task_id.clone(),
        });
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
