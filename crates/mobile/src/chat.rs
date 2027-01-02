//! Live chat, subagent, and background task session handles backed by `RemoteHostClient`
//! and sans-I/O sync engines from `nmd_remote_core::sync`.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use nmd_base::id::{BackgroundTaskId, ChatId, DeviceId, SubagentId, TranscriptItemId};
use nmd_protocol::chat::{
    BackgroundTaskOutputSnapshot, BlobRef, ChatSnapshot, ConversationOutline, FileReference,
    SubagentViewSnapshot, ToolDiff,
};
use nmd_remote::{ClientHostEvent, RemoteHostClient, RemoteTransportError};
use nmd_remote_core::protocol::{
    RemoteAttachResult, RemoteChatSummary, RemoteCommand, RemoteComposerMetaPayload,
    RemoteTranscriptItemDetail,
};
use nmd_remote_core::sync::{
    BackgroundTaskSyncEffect, BackgroundTaskSyncEngine, BackgroundTaskSyncInput, ChatSyncEffect,
    ChatSyncEngine, ChatSyncInput, SubagentSyncEffect, SubagentSyncEngine, SubagentSyncInput,
    SyncPageConfig, SyncRpcError, SyncRpcResult,
};
use nmd_remote_core::{DiffPayloadError, compute_diff_payload_json};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{Notify, broadcast, watch};
use tokio::time::sleep;

use crate::cache::DiskSnapshotCache;
use crate::core::parse_detail_fields;
use crate::error::{MobileError, decode_json, encode_json};
use crate::records::{
    ArtifactAction, ChatSummaryRecord, PromptIntent, RewindScope, StateObserver, UrlAction,
};

const INITIAL_PAGE_SIZE: u32 = 25;
const OLDER_PAGE_SIZE: u32 = 40;
const COALESCE_INTERVAL: Duration = Duration::from_millis(16);
const CACHE_WRITE_DEBOUNCE: Duration = Duration::from_millis(400);
const MAX_OUTLINE_JUMP_PAGES: usize = 50;

const MOBILE_PAGE_CONFIG: SyncPageConfig = SyncPageConfig {
    initial_page_size: INITIAL_PAGE_SIZE,
    older_page_size: OLDER_PAGE_SIZE,
};

pub(crate) type HostRefreshCallback = Arc<dyn Fn(DeviceId) + Send + Sync>;

fn sync_err_from_transport(err: &RemoteTransportError) -> SyncRpcError {
    SyncRpcError {
        message: err.to_string(),
        channel_closed: matches!(err, RemoteTransportError::ChannelClosed(_)),
    }
}

fn decode_sync_rpc<T: DeserializeOwned>(
    res: Result<Value, RemoteTransportError>,
) -> (SyncRpcResult<T>, Option<MobileError>) {
    match res {
        Ok(val) => match serde_json::from_value::<T>(val) {
            Ok(parsed) => (SyncRpcResult::ok(parsed), None),
            Err(err) => {
                let message = err.to_string();
                (
                    SyncRpcResult::err(SyncRpcError::new(message.clone())),
                    Some(MobileError::Internal { message }),
                )
            }
        },
        Err(err) => (
            SyncRpcResult::err(sync_err_from_transport(&err)),
            Some(MobileError::from(err)),
        ),
    }
}

struct SessionBase {
    tokio: TokioHandle,
    host_id: DeviceId,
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
                host_id: DeviceId::from(host_id),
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

    fn spawn_fire_and_forget(&self, command: RemoteCommand) {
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

struct PendingCacheWrite {
    host_id: DeviceId,
    chat_id: ChatId,
    snapshot: ChatSnapshot,
    immediate: bool,
}

/// Live handle to one remote Agent chat with disk snapshot cache, automatic reconnect catch-up,
/// non-blocking singleflight resync, and 16ms render coalescing.
#[derive(uniffi::Object)]
pub struct ChatSessionHandle {
    base: SessionBase,
    cache: Arc<DiskSnapshotCache>,
    on_request_host_refresh: HostRefreshCallback,
    engine: Mutex<ChatSyncEngine>,
    dirty: Arc<AtomicBool>,
    dirty_notify: Arc<Notify>,
    pending_cache_write: Arc<Mutex<Option<PendingCacheWrite>>>,
    cache_write_notify: Arc<Notify>,
}

impl ChatSessionHandle {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        tokio: TokioHandle,
        host_id: String,
        chat_id: ChatId,
        is_hibernated: bool,
        client: RemoteHostClient,
        cache: Arc<DiskSnapshotCache>,
        on_request_host_refresh: HostRefreshCallback,
        events_rx: broadcast::Receiver<ClientHostEvent>,
        observer: Box<dyn StateObserver>,
    ) -> Arc<Self> {
        let initial_conn_state = client.state();
        let (base, shutdown_rx) =
            SessionBase::new(tokio.clone(), host_id, chat_id.clone(), client, observer);

        let mut engine = ChatSyncEngine::new(MOBILE_PAGE_CONFIG);

        let open_effects = engine.step(ChatSyncInput::Open {
            host_id: base.host_id.clone(),
            chat_id,
            is_hibernated_hint: is_hibernated,
            conn_state: initial_conn_state,
        });

        let handle = Arc::new(Self {
            base,
            cache,
            on_request_host_refresh,
            engine: Mutex::new(engine),
            dirty: Arc::new(AtomicBool::new(false)),
            dirty_notify: Arc::new(Notify::new()),
            pending_cache_write: Arc::new(Mutex::new(None)),
            cache_write_notify: Arc::new(Notify::new()),
        });

        // Event-driven 16ms coalescing loop that stays parked while idle.
        let wake_dirty = Arc::clone(&handle.dirty);
        let wake_notify = Arc::clone(&handle.dirty_notify);
        let wake_observer = Arc::clone(&handle.base.observer);
        let mut wake_shutdown = handle.base.shutdown_tx.subscribe();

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

        // Debounced off-thread disk cache writer that flushes pending writes on shutdown.
        let writer_cache = Arc::clone(&handle.cache);
        let writer_pending = Arc::clone(&handle.pending_cache_write);
        let writer_notify = Arc::clone(&handle.cache_write_notify);
        let writer_tokio = tokio.clone();
        let mut writer_shutdown = handle.base.shutdown_tx.subscribe();

        tokio.spawn(async move {
            loop {
                tokio::select! {
                    changed = writer_shutdown.changed() => {
                        if changed.is_err() || *writer_shutdown.borrow() {
                            flush_pending_cache_write(&writer_cache, &writer_tokio, &writer_pending).await;
                            break;
                        }
                    }

                    _ = writer_notify.notified() => {
                        let is_immediate = writer_pending
                            .lock()
                            .as_ref()
                            .is_some_and(|pending| pending.immediate);

                        if !is_immediate {
                            tokio::select! {
                                changed = writer_shutdown.changed() => {
                                    if changed.is_err() || *writer_shutdown.borrow() {
                                        flush_pending_cache_write(&writer_cache, &writer_tokio, &writer_pending).await;
                                        break;
                                    }
                                }

                                _ = sleep(CACHE_WRITE_DEBOUNCE) => {}
                            }
                        }

                        flush_pending_cache_write(&writer_cache, &writer_tokio, &writer_pending).await;
                    }
                }
            }
        });

        spawn_session_event_loop(
            &tokio,
            Arc::downgrade(&handle),
            shutdown_rx,
            events_rx,
            move |h| async move {
                h.dispatch_async_effects(open_effects);
            },
            |h, ev| async move {
                h.handle_host_event(ev);
            },
            |h| async move {
                let effects = h.engine.lock().step(ChatSyncInput::EventBusLagged);
                h.dispatch_async_effects(effects);
            },
        );

        handle
    }

    fn handle_host_event(self: &Arc<Self>, event: ClientHostEvent) {
        let input = match event {
            ClientHostEvent::RemoteEvent { host_id, event } if host_id == self.base.host_id => {
                ChatSyncInput::IncomingEvent { event }
            }
            ClientHostEvent::StateChanged { host_id, state } if host_id == self.base.host_id => {
                ChatSyncInput::ConnectionStateChanged { state }
            }
            _ => return,
        };

        let effects = self.engine.lock().step(input);
        self.dispatch_async_effects(effects);
    }

    fn dispatch_async_effects(self: &Arc<Self>, effects: Vec<ChatSyncEffect>) {
        for effect in effects {
            match effect {
                ChatSyncEffect::ReadChatCache {
                    epoch,
                    host_id,
                    chat_id,
                } => {
                    let weak = Arc::downgrade(self);
                    let cache = Arc::clone(&self.cache);
                    let tokio = self.base.tokio.clone();

                    self.base.tokio.spawn(async move {
                        let snapshot = cache.load_chat_snapshot(&tokio, host_id, chat_id).await;

                        let Some(handle) = weak.upgrade() else {
                            return;
                        };

                        let next = handle.engine.lock().step(ChatSyncInput::CacheLoaded {
                            epoch,
                            snapshot: snapshot.map(Box::new),
                        });
                        handle.dispatch_async_effects(next);
                    });
                }
                ChatSyncEffect::SendRpc {
                    req_id,
                    host_id: _,
                    command,
                } => {
                    self.spawn_rpc_effect(req_id, *command);
                }
                other => {
                    self.apply_local_effect(other);
                }
            }
        }

        self.maybe_fetch_composer_meta();
    }

    fn maybe_fetch_composer_meta(self: &Arc<Self>) {
        let Some((_host_id, chat_id, hash)) = self.engine.lock().take_composer_meta_fetch() else {
            return;
        };

        let weak = Arc::downgrade(self);
        let client = self.base.client.clone();

        self.base.tokio.spawn(async move {
            let res = client
                .request(RemoteCommand::ChatGetComposerMeta { chat_id })
                .await;

            let Some(handle) = weak.upgrade() else {
                return;
            };

            handle.engine.lock().finish_composer_meta_fetch(&hash);

            let Ok(val) = res else {
                return;
            };
            let Ok(meta) = serde_json::from_value::<RemoteComposerMetaPayload>(val) else {
                return;
            };

            let next = handle.engine.lock().step(ChatSyncInput::ApplyComposerMeta {
                meta: Box::new(meta),
            });
            handle.dispatch_async_effects(next);
        });
    }

    fn spawn_rpc_effect(self: &Arc<Self>, req_id: u64, command: RemoteCommand) {
        let weak = Arc::downgrade(self);
        let client = self.base.client.clone();

        self.base.tokio.spawn(async move {
            let input = match command {
                RemoteCommand::ChatAttach { .. } => {
                    let (result, _) =
                        decode_sync_rpc::<RemoteAttachResult>(client.request(command).await);
                    Some(ChatSyncInput::AttachResponse { req_id, result })
                }
                RemoteCommand::ChatGetCachedView { .. } => {
                    let (result, _) =
                        decode_sync_rpc::<ChatSnapshot>(client.request(command).await);
                    Some(ChatSyncInput::CachedViewResponse {
                        req_id,
                        result: map_boxed_result(result),
                    })
                }
                RemoteCommand::ChatLoadPage { .. } => {
                    let (result, _) =
                        decode_sync_rpc::<ChatSnapshot>(client.request(command).await);
                    Some(ChatSyncInput::LoadPageResponse {
                        req_id,
                        result: map_boxed_result(result),
                    })
                }
                RemoteCommand::ChatLoad { .. } => {
                    let result = match client.request(command).await {
                        Ok(_) => SyncRpcResult::ok(()),
                        Err(err) => SyncRpcResult::err(sync_err_from_transport(&err)),
                    };

                    Some(ChatSyncInput::WakeResponse { req_id, result })
                }
                other => {
                    let _ = client.request(other).await;
                    None
                }
            };

            let Some(input) = input else {
                return;
            };
            let Some(handle) = weak.upgrade() else {
                return;
            };

            let next = handle.engine.lock().step(input);
            handle.dispatch_async_effects(next);
        });
    }

    fn apply_local_effect(&self, effect: ChatSyncEffect) {
        match effect {
            ChatSyncEffect::WriteChatCache {
                host_id,
                chat_id,
                snapshot,
                debounced,
            } => {
                let immediate = !debounced;

                {
                    let mut slot = self.pending_cache_write.lock();
                    let was_immediate = slot.as_ref().is_some_and(|p| p.immediate);

                    *slot = Some(PendingCacheWrite {
                        host_id,
                        chat_id,
                        snapshot: *snapshot,
                        immediate: immediate || was_immediate,
                    });
                }

                self.cache_write_notify.notify_one();
            }
            ChatSyncEffect::SendFireAndForget {
                host_id: _,
                command,
            } => {
                self.base.spawn_fire_and_forget(*command);
            }
            ChatSyncEffect::EmitRenderState { immediate } => {
                self.mark_dirty(!immediate);
            }
            ChatSyncEffect::RetryConnection { .. } => {
                self.base.client.retry_now();
            }
            ChatSyncEffect::RequestHostRefresh { host_id } => {
                (self.on_request_host_refresh)(host_id);
            }
            ChatSyncEffect::ReadChatCache { .. }
            | ChatSyncEffect::SendRpc { .. }
            | ChatSyncEffect::NotifyError { .. }
            | ChatSyncEffect::PromptSubmitAborted { .. } => {}
        }
    }

    fn drive_sync_input(
        &self,
        input: ChatSyncInput,
        propagate_rpc_errors: bool,
    ) -> Result<bool, MobileError> {
        let initial = self.engine.lock().step(input);

        self.base.tokio.block_on(async {
            let mut queue: VecDeque<ChatSyncEffect> = initial.into();
            let mut sent_any_rpc = false;

            while let Some(effect) = queue.pop_front() {
                match effect {
                    ChatSyncEffect::SendRpc {
                        req_id,
                        host_id: _,
                        command,
                    } => {
                        sent_any_rpc = true;

                        let (next_input, rpc_err) = match *command {
                            cmd @ RemoteCommand::ChatAttach { .. } => {
                                let (result, err) = decode_sync_rpc::<RemoteAttachResult>(
                                    self.base.client.request(cmd).await,
                                );
                                (Some(ChatSyncInput::AttachResponse { req_id, result }), err)
                            }
                            cmd @ RemoteCommand::ChatGetCachedView { .. } => {
                                let (result, err) = decode_sync_rpc::<ChatSnapshot>(
                                    self.base.client.request(cmd).await,
                                );

                                (
                                    Some(ChatSyncInput::CachedViewResponse {
                                        req_id,
                                        result: map_boxed_result(result),
                                    }),
                                    err,
                                )
                            }
                            cmd @ RemoteCommand::ChatLoadPage { .. } => {
                                let (result, err) = decode_sync_rpc::<ChatSnapshot>(
                                    self.base.client.request(cmd).await,
                                );

                                (
                                    Some(ChatSyncInput::LoadPageResponse {
                                        req_id,
                                        result: map_boxed_result(result),
                                    }),
                                    err,
                                )
                            }
                            cmd @ RemoteCommand::ChatLoad { .. } => {
                                match self.base.client.request(cmd).await {
                                    Ok(_) => (
                                        Some(ChatSyncInput::WakeResponse {
                                            req_id,
                                            result: SyncRpcResult::ok(()),
                                        }),
                                        None,
                                    ),
                                    Err(err) => (
                                        Some(ChatSyncInput::WakeResponse {
                                            req_id,
                                            result: SyncRpcResult::err(sync_err_from_transport(
                                                &err,
                                            )),
                                        }),
                                        Some(MobileError::from(err)),
                                    ),
                                }
                            }
                            other => {
                                self.base.client.request(other).await?;
                                (None, None)
                            }
                        };

                        if let Some(next_input) = next_input {
                            let follow_ups = self.engine.lock().step(next_input);
                            queue.extend(follow_ups);
                        }

                        if propagate_rpc_errors && let Some(err) = rpc_err {
                            while let Some(remaining) = queue.pop_front() {
                                self.apply_local_effect(remaining);
                            }

                            return Err(err);
                        }
                    }
                    ChatSyncEffect::PromptSubmitAborted { message } => {
                        return Err(MobileError::NotConnected { message });
                    }
                    other => {
                        self.apply_local_effect(other);
                    }
                }
            }

            Ok(sent_any_rpc)
        })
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

async fn flush_pending_cache_write(
    cache: &Arc<DiskSnapshotCache>,
    tokio: &TokioHandle,
    pending: &Mutex<Option<PendingCacheWrite>>,
) {
    let next = pending.lock().take();

    if let Some(write) = next {
        cache
            .save_chat_snapshot(tokio, write.host_id, write.chat_id, write.snapshot)
            .await;
    }
}

fn map_boxed_result<T>(result: SyncRpcResult<T>) -> SyncRpcResult<Box<T>> {
    match result {
        SyncRpcResult::Ok { data } => SyncRpcResult::Ok {
            data: Box::new(data),
        },
        SyncRpcResult::Err { error } => SyncRpcResult::Err { error },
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
        self.engine.lock().render_payload_json()
    }

    pub fn reload(&self) -> Result<(), MobileError> {
        let _ = self.drive_sync_input(ChatSyncInput::UserReload, false)?;
        Ok(())
    }

    pub fn wake_and_attach(&self) -> Result<(), MobileError> {
        let _ = self.drive_sync_input(ChatSyncInput::UserWake, true)?;
        Ok(())
    }

    pub fn load_older_page(&self) -> Result<bool, MobileError> {
        let sent = self.drive_sync_input(ChatSyncInput::UserLoadOlder, true)?;
        Ok(sent && self.engine.lock().last_page_inserted() > 0)
    }

    /// Fetches L2 details for omitted transcript items and merges them into the live replica and disk cache.
    pub fn load_item_details(
        &self,
        item_ids: Vec<String>,
        fields: Vec<String>,
    ) -> Result<bool, MobileError> {
        if item_ids.is_empty() {
            return Ok(false);
        }

        let parsed_fields = parse_detail_fields(fields)?;

        let details: Vec<RemoteTranscriptItemDetail> =
            self.base
                .request_decoded(RemoteCommand::ChatGetItemDetails {
                    chat_id: self.base.chat_id.clone(),
                    item_ids: item_ids.into_iter().map(TranscriptItemId::from).collect(),
                    fields: parsed_fields,
                })?;

        if details.is_empty() {
            return Ok(false);
        }

        let _ = self.drive_sync_input(ChatSyncInput::ApplyItemDetails { details }, false)?;

        Ok(true)
    }

    /// Fetches L2 precomputed hunks for one omitted tool diff, merges it into the replica/cache,
    /// and returns the loaded `ToolDiff` JSON so callers can render it immediately.
    pub fn load_tool_diff(&self, item_id: String, path: String) -> Result<String, MobileError> {
        let typed_item_id = TranscriptItemId::from(item_id);

        let diff: ToolDiff = self.base.request_decoded(RemoteCommand::ChatGetToolDiff {
            chat_id: self.base.chat_id.clone(),
            item_id: typed_item_id.clone(),
            path,
            include_full_texts: false,
        })?;

        let _ = self.drive_sync_input(
            ChatSyncInput::ApplyToolDiff {
                item_id: typed_item_id,
                diff: Box::new(diff.clone()),
            },
            false,
        )?;

        encode_json(&diff)
    }

    pub fn load_history_until_item(&self, item_id: String) -> Result<bool, MobileError> {
        for _ in 0..MAX_OUTLINE_JUMP_PAGES {
            if self.engine.lock().contains_item(&item_id) {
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
                before_turn: None,
                limit: None,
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

        let _ = self.drive_sync_input(
            ChatSyncInput::UserSubmitPrompt {
                text,
                attachments,
                references,
                intent: intent.into(),
            },
            true,
        )?;

        Ok(())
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
            self.base.host_id.as_str(),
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
        let effects = self.engine.lock().step(ChatSyncInput::Close);

        for effect in effects {
            if let ChatSyncEffect::SendFireAndForget { command, .. } = effect {
                self.base.spawn_fire_and_forget(*command);
            }
        }

        self.base.shutdown();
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

/// Live handle to a v3 Subagent transcript stream backed by [`SubagentSyncEngine`].
#[derive(uniffi::Object)]
pub struct SubagentSessionHandle {
    base: SessionBase,
    engine: Mutex<SubagentSyncEngine>,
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
        let initial_conn_state = client.state();
        let (base, shutdown_rx) =
            SessionBase::new(tokio.clone(), host_id, chat_id.clone(), client, observer);

        let mut engine = SubagentSyncEngine::new(MOBILE_PAGE_CONFIG);

        let open_effects = engine.step(SubagentSyncInput::Open {
            host_id: base.host_id.clone(),
            chat_id,
            subagent_id,
            conn_state: initial_conn_state,
        });

        let handle = Arc::new(Self {
            base,
            engine: Mutex::new(engine),
        });

        spawn_session_event_loop(
            &tokio,
            Arc::downgrade(&handle),
            shutdown_rx,
            events_rx,
            move |h| async move {
                h.dispatch_async_effects(open_effects);
            },
            |h, ev| async move {
                h.handle_host_event(ev);
            },
            |h| async move {
                let effects = h.engine.lock().step(SubagentSyncInput::EventBusLagged);
                h.dispatch_async_effects(effects);
            },
        );

        handle
    }

    fn handle_host_event(self: &Arc<Self>, event: ClientHostEvent) {
        let input = match event {
            ClientHostEvent::StateChanged { host_id, state } if host_id == self.base.host_id => {
                SubagentSyncInput::ConnectionStateChanged { state }
            }
            ClientHostEvent::RemoteEvent { host_id, event } if host_id == self.base.host_id => {
                SubagentSyncInput::IncomingEvent { event }
            }
            _ => return,
        };

        let effects = self.engine.lock().step(input);
        self.dispatch_async_effects(effects);
    }

    fn dispatch_async_effects(self: &Arc<Self>, effects: Vec<SubagentSyncEffect>) {
        for effect in effects {
            match effect {
                SubagentSyncEffect::SendRpc {
                    req_id,
                    host_id: _,
                    command,
                } => {
                    let weak = Arc::downgrade(self);
                    let client = self.base.client.clone();

                    self.base.tokio.spawn(async move {
                        let input = match *command {
                            cmd @ RemoteCommand::SubagentAttach { .. } => {
                                let (result, _) = decode_sync_rpc::<SubagentViewSnapshot>(
                                    client.request(cmd).await,
                                );

                                Some(SubagentSyncInput::AttachResponse {
                                    req_id,
                                    result: map_boxed_result(result),
                                })
                            }
                            cmd @ RemoteCommand::SubagentLoadPage { .. } => {
                                let (result, _) =
                                    decode_sync_rpc::<ChatSnapshot>(client.request(cmd).await);
                                Some(SubagentSyncInput::LoadPageResponse {
                                    req_id,
                                    result: map_boxed_result(result),
                                })
                            }
                            other => {
                                let _ = client.request(other).await;
                                None
                            }
                        };

                        let Some(input) = input else {
                            return;
                        };
                        let Some(handle) = weak.upgrade() else {
                            return;
                        };

                        let next = handle.engine.lock().step(input);
                        handle.dispatch_async_effects(next);
                    });
                }
                SubagentSyncEffect::SendFireAndForget { command, .. } => {
                    self.base.spawn_fire_and_forget(*command);
                }
                SubagentSyncEffect::EmitRenderState => {
                    self.base.observer.changed();
                }
                SubagentSyncEffect::NotifyError { .. } => {}
            }
        }
    }
}

#[uniffi::export]
impl SubagentSessionHandle {
    pub fn render_state_json(&self) -> String {
        self.engine.lock().render_payload_json()
    }

    pub fn load_older_page(&self) -> Result<bool, MobileError> {
        let effects = self.engine.lock().step(SubagentSyncInput::UserLoadOlder);

        let rpc = effects.into_iter().find_map(|eff| match eff {
            SubagentSyncEffect::SendRpc {
                req_id, command, ..
            } => Some((req_id, *command)),
            _ => None,
        });

        let Some((req_id, command)) = rpc else {
            return Ok(false);
        };

        let res = self.base.tokio.block_on(self.base.client.request(command));
        let (sync_res, mobile_err) = decode_sync_rpc::<ChatSnapshot>(res);

        let follow_ups = self
            .engine
            .lock()
            .step(SubagentSyncInput::LoadPageResponse {
                req_id,
                result: map_boxed_result(sync_res),
            });

        for eff in follow_ups {
            if matches!(eff, SubagentSyncEffect::EmitRenderState) {
                self.base.observer.changed();
            }
        }

        if let Some(err) = mobile_err {
            return Err(err);
        }

        Ok(self.engine.lock().last_page_inserted() > 0)
    }

    /// Fetches L2 details for omitted subagent transcript items and merges them into the live subagent replica.
    pub fn load_item_details(
        &self,
        item_ids: Vec<String>,
        fields: Vec<String>,
    ) -> Result<bool, MobileError> {
        if item_ids.is_empty() {
            return Ok(false);
        }

        let Some(sub_id) = self.engine.lock().subagent_id().cloned() else {
            return Ok(false);
        };

        let parsed_fields = parse_detail_fields(fields)?;

        let details: Vec<RemoteTranscriptItemDetail> =
            self.base
                .request_decoded(RemoteCommand::SubagentGetItemDetails {
                    chat_id: self.base.chat_id.clone(),
                    subagent_id: sub_id,
                    item_ids: item_ids.into_iter().map(TranscriptItemId::from).collect(),
                    fields: parsed_fields,
                })?;

        if details.is_empty() {
            return Ok(false);
        }

        let follow_ups = self
            .engine
            .lock()
            .step(SubagentSyncInput::ApplyItemDetails { details });

        for eff in follow_ups {
            if matches!(eff, SubagentSyncEffect::EmitRenderState) {
                self.base.observer.changed();
            }
        }

        Ok(true)
    }

    pub fn stop(&self) -> Result<(), MobileError> {
        let Some(sub_id) = self.engine.lock().subagent_id().cloned() else {
            return Ok(());
        };

        self.base.send_unit(RemoteCommand::SubagentStop {
            chat_id: self.base.chat_id.clone(),
            subagent_id: sub_id,
        })
    }

    pub fn detach(&self) {
        let effects = self.engine.lock().step(SubagentSyncInput::Close);

        for effect in effects {
            if let SubagentSyncEffect::SendFireAndForget { command, .. } = effect {
                self.base.spawn_fire_and_forget(*command);
            }
        }

        self.base.shutdown();
    }
}

/// Live handle to a v3 Background Task output stream backed by [`BackgroundTaskSyncEngine`].
#[derive(uniffi::Object)]
pub struct BackgroundTaskHandle {
    base: SessionBase,
    task_id: BackgroundTaskId,
    engine: Mutex<BackgroundTaskSyncEngine>,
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
        let initial_conn_state = client.state();
        let (base, shutdown_rx) =
            SessionBase::new(tokio.clone(), host_id, chat_id.clone(), client, observer);

        let mut engine = BackgroundTaskSyncEngine::new();

        let open_effects = engine.step(BackgroundTaskSyncInput::Open {
            host_id: base.host_id.clone(),
            chat_id,
            task_id: task_id.clone(),
            conn_state: initial_conn_state,
        });

        let handle = Arc::new(Self {
            base,
            task_id,
            engine: Mutex::new(engine),
        });

        spawn_session_event_loop(
            &tokio,
            Arc::downgrade(&handle),
            shutdown_rx,
            events_rx,
            move |h| async move {
                h.dispatch_async_effects(open_effects);
            },
            |h, ev| async move {
                h.handle_host_event(ev);
            },
            |h| async move {
                let effects = h
                    .engine
                    .lock()
                    .step(BackgroundTaskSyncInput::EventBusLagged);
                h.dispatch_async_effects(effects);
            },
        );

        handle
    }

    fn handle_host_event(self: &Arc<Self>, event: ClientHostEvent) {
        let input = match event {
            ClientHostEvent::StateChanged { host_id, state } if host_id == self.base.host_id => {
                BackgroundTaskSyncInput::ConnectionStateChanged { state }
            }
            ClientHostEvent::RemoteEvent { host_id, event } if host_id == self.base.host_id => {
                BackgroundTaskSyncInput::IncomingEvent { event }
            }
            _ => return,
        };

        let effects = self.engine.lock().step(input);
        self.dispatch_async_effects(effects);
    }

    fn dispatch_async_effects(self: &Arc<Self>, effects: Vec<BackgroundTaskSyncEffect>) {
        for effect in effects {
            match effect {
                BackgroundTaskSyncEffect::SendRpc {
                    req_id,
                    host_id: _,
                    command,
                } => {
                    let weak = Arc::downgrade(self);
                    let client = self.base.client.clone();

                    self.base.tokio.spawn(async move {
                        let (result, _) = decode_sync_rpc::<BackgroundTaskOutputSnapshot>(
                            client.request(*command).await,
                        );

                        let Some(handle) = weak.upgrade() else {
                            return;
                        };

                        let next =
                            handle
                                .engine
                                .lock()
                                .step(BackgroundTaskSyncInput::AttachResponse {
                                    req_id,
                                    result: map_boxed_result(result),
                                });
                        handle.dispatch_async_effects(next);
                    });
                }
                BackgroundTaskSyncEffect::SendFireAndForget { command, .. } => {
                    self.base.spawn_fire_and_forget(*command);
                }
                BackgroundTaskSyncEffect::EmitRenderState => {
                    self.base.observer.changed();
                }
            }
        }
    }
}

#[uniffi::export]
impl BackgroundTaskHandle {
    pub fn snapshot_json(&self) -> String {
        self.engine.lock().snapshot_json()
    }

    pub fn refresh(&self) -> Result<(), MobileError> {
        let effects = self
            .engine
            .lock()
            .step(BackgroundTaskSyncInput::UserRefresh);

        let rpc = effects.into_iter().find_map(|eff| match eff {
            BackgroundTaskSyncEffect::SendRpc {
                req_id, command, ..
            } => Some((req_id, *command)),
            _ => None,
        });

        let Some((req_id, command)) = rpc else {
            return Err(MobileError::NotConnected {
                message: "Host is not connected.".to_string(),
            });
        };

        let res = self.base.tokio.block_on(self.base.client.request(command));
        let (sync_res, mobile_err) = decode_sync_rpc::<BackgroundTaskOutputSnapshot>(res);

        let follow_ups = self
            .engine
            .lock()
            .step(BackgroundTaskSyncInput::AttachResponse {
                req_id,
                result: map_boxed_result(sync_res),
            });

        for eff in follow_ups {
            if matches!(eff, BackgroundTaskSyncEffect::EmitRenderState) {
                self.base.observer.changed();
            }
        }

        if let Some(err) = mobile_err {
            return Err(err);
        }

        Ok(())
    }

    pub fn stop(&self) -> Result<(), MobileError> {
        self.base.send_unit(RemoteCommand::BackgroundTaskStop {
            chat_id: self.base.chat_id.clone(),
            task_id: self.task_id.clone(),
        })
    }

    pub fn detach(&self) {
        let effects = self.engine.lock().step(BackgroundTaskSyncInput::Close);

        for effect in effects {
            if let BackgroundTaskSyncEffect::SendFireAndForget { command, .. } = effect {
                self.base.spawn_fire_and_forget(*command);
            }
        }

        self.base.shutdown();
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
