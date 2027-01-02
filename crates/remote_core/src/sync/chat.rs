//! Sans-I/O single active chat sync engine over [`ChatViewReplica`].

use nmd_base::id::{ChatId, DeviceId, TranscriptItemId};
use nmd_protocol::chat::{BlobRef, ChatPhase, ChatSnapshot, FileReference, ToolDiff};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::protocol::{
    PromptSubmitIntent, RemoteAttachResult, RemoteCommand, RemoteComposerMetaPayload, RemoteEvent,
    RemoteInitialChatAttach, RemoteTranscriptItemDetail,
};
use crate::render_payload::render_chat_payload_json;
use crate::replica::{
    ChatViewReplica, DeltaApplyOutcome, PagePrependRequest, PrependOutcome, TranscriptStreamKey,
};
use crate::sync::{
    ClientConnectionState, SyncPageConfig, SyncRpcError, SyncRpcResult,
    connection_state_error_message,
};

/// Active host and chat selection tracked by [`ChatSyncEngine`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ActiveChatTarget {
    pub host_id: DeviceId,
    pub chat_id: ChatId,
}

/// Inputs driving [`ChatSyncEngine::step`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChatSyncInput {
    #[serde(rename_all = "camelCase")]
    Open {
        host_id: DeviceId,
        chat_id: ChatId,
        is_hibernated_hint: bool,
        conn_state: ClientConnectionState,
    },
    #[serde(rename_all = "camelCase")]
    CacheLoaded {
        epoch: u64,
        snapshot: Option<Box<ChatSnapshot>>,
    },
    #[serde(rename_all = "camelCase")]
    ConnectionStateChanged {
        state: ClientConnectionState,
    },
    #[serde(rename_all = "camelCase")]
    IncomingEvent {
        event: Box<RemoteEvent>,
    },
    EventBusLagged,
    #[serde(rename_all = "camelCase")]
    AttachResponse {
        req_id: u64,
        result: SyncRpcResult<RemoteAttachResult>,
    },
    #[serde(rename_all = "camelCase")]
    CachedViewResponse {
        req_id: u64,
        result: SyncRpcResult<Box<ChatSnapshot>>,
    },
    #[serde(rename_all = "camelCase")]
    LoadPageResponse {
        req_id: u64,
        result: SyncRpcResult<Box<ChatSnapshot>>,
    },
    #[serde(rename_all = "camelCase")]
    WakeResponse {
        req_id: u64,
        result: SyncRpcResult<()>,
    },
    UserReload,
    UserWake,
    UserLoadOlder,
    #[serde(rename_all = "camelCase")]
    UserSubmitPrompt {
        text: String,
        #[serde(default)]
        attachments: Vec<BlobRef>,
        #[serde(default)]
        references: Vec<FileReference>,
        #[serde(default)]
        intent: PromptSubmitIntent,
    },
    IdleHiddenTimeout,
    VisibleResumed,
    #[serde(rename_all = "camelCase")]
    ApplyItemDetails {
        details: Vec<RemoteTranscriptItemDetail>,
    },
    #[serde(rename_all = "camelCase")]
    ApplyToolDiff {
        item_id: TranscriptItemId,
        diff: Box<ToolDiff>,
    },
    #[serde(rename_all = "camelCase")]
    ApplyComposerMeta {
        meta: Box<RemoteComposerMetaPayload>,
    },
    Close,
}

/// Effects emitted by [`ChatSyncEngine::step`] for native or browser I/O adapters to execute.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChatSyncEffect {
    #[serde(rename_all = "camelCase")]
    ReadChatCache {
        epoch: u64,
        host_id: DeviceId,
        chat_id: ChatId,
    },
    #[serde(rename_all = "camelCase")]
    WriteChatCache {
        host_id: DeviceId,
        chat_id: ChatId,
        snapshot: Box<ChatSnapshot>,
        debounced: bool,
    },
    #[serde(rename_all = "camelCase")]
    SendRpc {
        req_id: u64,
        host_id: DeviceId,
        command: Box<RemoteCommand>,
    },
    #[serde(rename_all = "camelCase")]
    SendFireAndForget {
        host_id: DeviceId,
        command: Box<RemoteCommand>,
    },
    #[serde(rename_all = "camelCase")]
    EmitRenderState { immediate: bool },
    #[serde(rename_all = "camelCase")]
    RetryConnection { host_id: DeviceId },
    #[serde(rename_all = "camelCase")]
    RequestHostRefresh { host_id: DeviceId },
    #[serde(rename_all = "camelCase")]
    NotifyError { message: String },
    #[serde(rename_all = "camelCase")]
    PromptSubmitAborted { message: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachKind {
    Live {
        requested_since_revision: Option<u64>,
        replica_generation_at_start: u64,
        replica_epoch_at_start: Option<u64>,
    },
    CachedView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlightAttach {
    req_id: u64,
    kind: AttachKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlightPageLoad {
    req_id: u64,
    request_epoch: u64,
    expected_before_seq: usize,
}

#[derive(Clone, Debug)]
struct PendingPromptSubmit {
    text: String,
    attachments: Vec<BlobRef>,
    references: Vec<FileReference>,
    intent: PromptSubmitIntent,
}

/// Sans-I/O state machine governing one active remote chat stream, its windowed replica,
/// cache preloading, singleflight gap resync, wake-before-prompt sequencing, and pagination.
#[derive(Clone, Debug)]
pub struct ChatSyncEngine {
    page_config: SyncPageConfig,
    epoch: u64,
    replica_generation: u64,
    next_req_id: u64,
    active: Option<ActiveChatTarget>,
    conn_state: ClientConnectionState,
    cache_loaded: bool,
    synced_from_host: bool,
    marked_read: bool,
    replica: Option<ChatViewReplica>,
    is_hibernated_preview: bool,
    is_loading: bool,
    error_message: Option<String>,
    in_flight_attach: Option<InFlightAttach>,
    in_flight_page: Option<InFlightPageLoad>,
    in_flight_wake: Option<u64>,
    pending_prompt: Option<PendingPromptSubmit>,
    last_page_inserted: usize,
    composer_meta_cache: Option<(ChatId, String, RemoteComposerMetaPayload)>,
    in_flight_composer_meta: Option<Option<String>>,
}

impl Default for ChatSyncEngine {
    fn default() -> Self {
        Self::new(SyncPageConfig::default())
    }
}

impl ChatSyncEngine {
    pub fn new(page_config: SyncPageConfig) -> Self {
        Self {
            page_config,
            epoch: 0,
            replica_generation: 0,
            next_req_id: 1,
            active: None,
            conn_state: ClientConnectionState::Disconnected,
            cache_loaded: false,
            synced_from_host: false,
            marked_read: false,
            replica: None,
            is_hibernated_preview: false,
            is_loading: false,
            error_message: None,
            in_flight_attach: None,
            in_flight_page: None,
            in_flight_wake: None,
            pending_prompt: None,
            last_page_inserted: 0,
            composer_meta_cache: None,
            in_flight_composer_meta: None,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn active_target(&self) -> Option<&ActiveChatTarget> {
        self.active.as_ref()
    }

    pub fn replica(&self) -> Option<&ChatViewReplica> {
        self.replica.as_ref()
    }

    /// Atomically claims an in-flight `ChatGetComposerMeta` fetch when the active replica has
    /// omitted composer metadata that is not yet cached or already being fetched.
    pub fn take_composer_meta_fetch(&mut self) -> Option<(DeviceId, ChatId, Option<String>)> {
        if !self.conn_state.is_online() {
            return None;
        }

        let active = self.active.as_ref()?;
        let slots = self.replica.as_ref()?.slots();

        if !slots.composer_meta_omitted {
            return None;
        }

        let hash = slots.composer_meta_hash.clone();

        if self.in_flight_composer_meta.as_ref() == Some(&hash) {
            return None;
        }

        self.in_flight_composer_meta = Some(hash.clone());

        Some((active.host_id.clone(), active.chat_id.clone(), hash))
    }

    /// Releases the in-flight `ChatGetComposerMeta` claim for `hash` after completion or failure.
    pub fn finish_composer_meta_fetch(&mut self, hash: &Option<String>) {
        if self.in_flight_composer_meta.as_ref() == Some(hash) {
            self.in_flight_composer_meta = None;
        }
    }

    pub fn is_hibernated_preview(&self) -> bool {
        self.is_hibernated_preview
    }

    pub fn is_loading(&self) -> bool {
        self.is_loading
    }

    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    pub fn has_in_flight_attach(&self) -> bool {
        self.in_flight_attach.is_some()
    }

    pub fn has_in_flight_page(&self) -> bool {
        self.in_flight_page.is_some()
    }

    pub fn active_attach_hint(&self) -> Option<RemoteInitialChatAttach> {
        let active = self.active.as_ref()?;

        if self.is_hibernated_preview {
            return None;
        }

        Some(RemoteInitialChatAttach {
            chat_id: active.chat_id.clone(),
            since_revision: self.replica.as_ref().map(ChatViewReplica::revision),
            page_size: Some(self.page_config.initial_page_size),
        })
    }

    pub fn last_page_inserted(&self) -> usize {
        self.last_page_inserted
    }

    pub fn contains_item(&self, item_id: &str) -> bool {
        self.replica
            .as_ref()
            .is_some_and(|r| r.items().iter().any(|item| item.id().as_str() == item_id))
    }

    pub fn render_payload_json(&self) -> String {
        let chat_id = self
            .active
            .as_ref()
            .map(|target| target.chat_id.as_str())
            .unwrap_or("");

        render_chat_payload_json(
            chat_id,
            self.replica.as_ref(),
            self.is_hibernated_preview,
            self.is_loading,
            self.error_message.as_deref(),
        )
    }

    pub fn step(&mut self, input: ChatSyncInput) -> Vec<ChatSyncEffect> {
        let mut effects = Vec::new();

        match input {
            ChatSyncInput::Open {
                host_id,
                chat_id,
                is_hibernated_hint,
                conn_state,
            } => {
                self.handle_open(
                    host_id,
                    chat_id,
                    is_hibernated_hint,
                    conn_state,
                    &mut effects,
                );
            }
            ChatSyncInput::CacheLoaded { epoch, snapshot } => {
                self.handle_cache_loaded(epoch, snapshot, &mut effects);
            }
            ChatSyncInput::ConnectionStateChanged { state } => {
                self.handle_connection_state_changed(state, &mut effects);
            }
            ChatSyncInput::IncomingEvent { event } => {
                self.handle_incoming_event(*event, &mut effects);
            }
            ChatSyncInput::EventBusLagged => {
                self.handle_event_bus_lagged(&mut effects);
            }
            ChatSyncInput::AttachResponse { req_id, result } => {
                self.handle_attach_response(req_id, result.into_result(), &mut effects);
            }
            ChatSyncInput::CachedViewResponse { req_id, result } => {
                self.handle_cached_view_response(req_id, result.into_result(), &mut effects);
            }
            ChatSyncInput::LoadPageResponse { req_id, result } => {
                self.handle_load_page_response(req_id, result.into_result(), &mut effects);
            }
            ChatSyncInput::WakeResponse { req_id, result } => {
                self.handle_wake_response(req_id, result.into_result(), &mut effects);
            }
            ChatSyncInput::UserReload => {
                self.handle_user_reload(&mut effects);
            }
            ChatSyncInput::UserWake => {
                self.handle_user_wake(&mut effects);
            }
            ChatSyncInput::UserLoadOlder => {
                self.handle_user_load_older(&mut effects);
            }
            ChatSyncInput::UserSubmitPrompt {
                text,
                attachments,
                references,
                intent,
            } => {
                self.handle_user_submit_prompt(text, attachments, references, intent, &mut effects);
            }
            ChatSyncInput::IdleHiddenTimeout => {
                self.handle_idle_hidden_timeout(&mut effects);
            }
            ChatSyncInput::VisibleResumed => {
                self.handle_visible_resumed(&mut effects);
            }
            ChatSyncInput::ApplyItemDetails { details } => {
                if let Some(replica) = self.replica.as_mut()
                    && replica.merge_item_details(&details)
                {
                    if let Some(active) = self.active.as_ref() {
                        effects.push(ChatSyncEffect::WriteChatCache {
                            host_id: active.host_id.clone(),
                            chat_id: active.chat_id.clone(),
                            snapshot: Box::new(replica.snapshot()),
                            debounced: true,
                        });
                    }

                    effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                }
            }
            ChatSyncInput::ApplyToolDiff { item_id, diff } => {
                if let Some(replica) = self.replica.as_mut()
                    && replica.merge_tool_diff(&item_id, *diff)
                {
                    if let Some(active) = self.active.as_ref() {
                        effects.push(ChatSyncEffect::WriteChatCache {
                            host_id: active.host_id.clone(),
                            chat_id: active.chat_id.clone(),
                            snapshot: Box::new(replica.snapshot()),
                            debounced: true,
                        });
                    }

                    effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                }
            }
            ChatSyncInput::ApplyComposerMeta { meta } => {
                if let Some(active) = self.active.as_ref()
                    && meta.chat_id == active.chat_id
                {
                    if !meta.composer_meta_hash.is_empty() {
                        self.composer_meta_cache = Some((
                            meta.chat_id.clone(),
                            meta.composer_meta_hash.clone(),
                            (*meta).clone(),
                        ));
                    }

                    if let Some(replica) = self.replica.as_mut()
                        && replica.apply_composer_meta(&meta)
                    {
                        effects.push(ChatSyncEffect::WriteChatCache {
                            host_id: active.host_id.clone(),
                            chat_id: active.chat_id.clone(),
                            snapshot: Box::new(replica.snapshot()),
                            debounced: true,
                        });

                        effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                    }
                }
            }
            ChatSyncInput::Close => {
                self.handle_close(&mut effects);
            }
        }

        effects
    }

    fn alloc_req_id(&mut self) -> u64 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    fn replace_replica(&mut self, mut snapshot: ChatSnapshot) {
        if snapshot.slots.composer_meta_omitted
            && let Some(hash) = snapshot.slots.composer_meta_hash.as_ref()
            && let Some((cached_chat, cached_hash, cached_meta)) = self.composer_meta_cache.as_ref()
            && cached_chat == &snapshot.chat_id
            && cached_hash == hash
        {
            snapshot.slots.config_options = cached_meta.config_options.clone();
            snapshot.slots.commands = cached_meta.commands.clone();
            snapshot.slots.composer_meta_omitted = false;
        }

        self.replica = Some(ChatViewReplica::from_snapshot(snapshot));
        self.replica_generation = self.replica_generation.wrapping_add(1);
        self.in_flight_page = None;
    }

    fn emit_detach_prior(prior: ActiveChatTarget, effects: &mut Vec<ChatSyncEffect>) {
        effects.push(ChatSyncEffect::SendFireAndForget {
            host_id: prior.host_id.clone(),
            command: Box::new(RemoteCommand::QueueSetEditing {
                chat_id: prior.chat_id.clone(),
                item_id: None,
            }),
        });

        effects.push(ChatSyncEffect::SendFireAndForget {
            host_id: prior.host_id,
            command: Box::new(RemoteCommand::ChatDetach {
                chat_id: prior.chat_id,
            }),
        });
    }

    fn handle_open(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        is_hibernated_hint: bool,
        conn_state: ClientConnectionState,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        if let Some(prior) = self.active.take()
            && (prior.host_id != host_id || prior.chat_id != chat_id)
        {
            Self::emit_detach_prior(prior, effects);
        }

        self.epoch = self.epoch.wrapping_add(1);
        self.replica_generation = self.replica_generation.wrapping_add(1);
        self.active = Some(ActiveChatTarget {
            host_id: host_id.clone(),
            chat_id: chat_id.clone(),
        });

        self.conn_state = conn_state;
        self.cache_loaded = false;
        self.synced_from_host = false;
        self.marked_read = false;
        self.replica = None;
        self.is_hibernated_preview = is_hibernated_hint;
        self.is_loading = true;
        self.error_message = None;
        self.in_flight_attach = None;
        self.in_flight_page = None;
        self.in_flight_wake = None;
        self.in_flight_composer_meta = None;
        self.pending_prompt = None;
        self.last_page_inserted = 0;

        effects.push(ChatSyncEffect::ReadChatCache {
            epoch: self.epoch,
            host_id,
            chat_id,
        });

        effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
    }

    fn handle_cache_loaded(
        &mut self,
        epoch: u64,
        snapshot: Option<Box<ChatSnapshot>>,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        if epoch != self.epoch || self.cache_loaded {
            return;
        }

        let Some(active) = self.active.clone() else {
            return;
        };

        self.cache_loaded = true;

        if self.synced_from_host || self.replica.is_some() {
            return;
        }

        let mut loaded_from_cache = false;

        if let Some(snap) = snapshot
            && snap.chat_id == active.chat_id
        {
            self.replace_replica(*snap);
            loaded_from_cache = true;
        }

        if self.conn_state.is_online() {
            if loaded_from_cache {
                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
            }

            if self.is_hibernated_preview {
                self.start_cached_view_fetch(&active, effects);
            } else {
                let since_revision = self.replica.as_ref().map(ChatViewReplica::revision);
                self.start_live_attach(&active, since_revision, effects);
                self.emit_mark_read_once(&active, effects);
            }
        } else if self.conn_state.is_terminal_or_offline() {
            self.is_loading = false;

            if self.replica.is_none() {
                self.error_message = connection_state_error_message(&self.conn_state);
            }

            effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
        } else if loaded_from_cache {
            effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
        }
    }

    fn handle_connection_state_changed(
        &mut self,
        state: ClientConnectionState,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        self.conn_state = state;

        let Some(active) = self.active.clone() else {
            return;
        };

        if !self.cache_loaded {
            return;
        }

        match &self.conn_state {
            ClientConnectionState::Online { .. } => {
                if self.is_hibernated_preview {
                    if self.replica.is_none() || !self.synced_from_host {
                        let needs_loading = self.replica.is_none() && !self.is_loading;
                        let had_error = self.error_message.take().is_some();

                        if needs_loading {
                            self.is_loading = true;
                        }
                        if needs_loading || had_error {
                            effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                        }

                        self.start_cached_view_fetch(&active, effects);
                    } else if self.error_message.take().is_some() {
                        effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                    }
                } else {
                    let needs_loading = self.replica.is_none() && !self.is_loading;
                    let had_error = self.error_message.take().is_some();

                    if needs_loading {
                        self.is_loading = true;
                    }
                    if needs_loading || had_error {
                        effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                    }

                    let since_revision = self.replica.as_ref().map(ChatViewReplica::revision);
                    self.start_live_attach(&active, since_revision, effects);
                    self.emit_mark_read_once(&active, effects);
                }
            }
            ClientConnectionState::Connecting | ClientConnectionState::Reconnecting => {
                let needs_loading = self.replica.is_none() && !self.is_loading;
                let had_error = self.error_message.take().is_some();

                if needs_loading {
                    self.is_loading = true;
                }
                if needs_loading || had_error {
                    effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                }
            }
            ClientConnectionState::Offline
            | ClientConnectionState::Refused
            | ClientConnectionState::VersionMismatch { .. }
            | ClientConnectionState::Unreachable { .. } => {
                if self.replica.is_none() {
                    self.is_loading = false;
                    self.error_message = connection_state_error_message(&self.conn_state);
                    effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                } else if self.is_loading {
                    self.is_loading = false;
                    effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                }
            }
            ClientConnectionState::Disconnected => {}
        }
    }

    fn handle_incoming_event(&mut self, event: RemoteEvent, effects: &mut Vec<ChatSyncEffect>) {
        let Some(active) = self.active.clone() else {
            return;
        };

        match event {
            RemoteEvent::ChatDelta { delta } if delta.chat_id == active.chat_id => {
                let outcome = self
                    .replica
                    .as_mut()
                    .map(|replica| replica.apply_delta(&delta));

                match outcome {
                    Some(DeltaApplyOutcome::Applied) => {
                        if let Some(replica) = &self.replica {
                            effects.push(ChatSyncEffect::WriteChatCache {
                                host_id: active.host_id,
                                chat_id: active.chat_id,
                                snapshot: Box::new(replica.snapshot()),
                                debounced: true,
                            });
                        }

                        effects.push(ChatSyncEffect::EmitRenderState { immediate: false });
                    }
                    Some(DeltaApplyOutcome::RevisionGap { .. }) => {
                        if self.in_flight_attach.is_none() && self.conn_state.is_online() {
                            self.start_live_attach(&active, None, effects);
                        }
                    }
                    Some(DeltaApplyOutcome::StaleIgnored) | None => {}
                }
            }
            RemoteEvent::ChatSnapshot { snapshot } if snapshot.chat_id == active.chat_id => {
                let snapshot = *snapshot;
                self.replace_replica(snapshot);
                self.is_hibernated_preview = false;
                self.is_loading = false;
                self.error_message = None;
                self.synced_from_host = true;

                if let Some(replica) = &self.replica {
                    effects.push(ChatSyncEffect::WriteChatCache {
                        host_id: active.host_id,
                        chat_id: active.chat_id,
                        snapshot: Box::new(replica.snapshot()),
                        debounced: false,
                    });
                }

                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
            }
            RemoteEvent::ChatSummaryChanged { summary } if summary.chat_id == active.chat_id => {
                if summary.is_hibernated && !self.is_hibernated_preview {
                    self.is_hibernated_preview = true;
                    effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                } else if !summary.is_hibernated
                    && self.is_hibernated_preview
                    && self.in_flight_wake.is_none()
                {
                    self.is_hibernated_preview = false;
                    effects.push(ChatSyncEffect::EmitRenderState { immediate: true });

                    if self.conn_state.is_online() && self.in_flight_attach.is_none() {
                        let since_revision = self.replica.as_ref().map(ChatViewReplica::revision);
                        self.start_live_attach(&active, since_revision, effects);
                    }
                }
            }
            RemoteEvent::InitialChatAttached { chat_id, result } if chat_id == active.chat_id => {
                self.in_flight_attach = None;
                let replica_generation = self.replica_generation;
                let replica_epoch = self.replica.as_ref().map(ChatViewReplica::epoch);
                let requested_since = self.replica.as_ref().map(ChatViewReplica::revision);

                self.apply_attach_result(
                    &active,
                    *result,
                    requested_since,
                    replica_generation,
                    replica_epoch,
                    effects,
                );

                self.emit_mark_read_once(&active, effects);
            }
            _ => {}
        }
    }

    fn handle_event_bus_lagged(&mut self, effects: &mut Vec<ChatSyncEffect>) {
        let Some(active) = self.active.clone() else {
            return;
        };

        if !self.conn_state.is_online() || self.in_flight_attach.is_some() {
            return;
        }

        if self.is_hibernated_preview {
            if self.replica.is_none() {
                self.start_cached_view_fetch(&active, effects);
            }
        } else {
            let since_revision = self.replica.as_ref().map(ChatViewReplica::revision);
            self.start_live_attach(&active, since_revision, effects);
        }
    }

    fn handle_attach_response(
        &mut self,
        req_id: u64,
        result: Result<RemoteAttachResult, SyncRpcError>,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        let Some(in_flight) = self.in_flight_attach else {
            return;
        };
        if in_flight.req_id != req_id {
            return;
        }

        let AttachKind::Live {
            requested_since_revision,
            replica_generation_at_start,
            replica_epoch_at_start,
        } = in_flight.kind
        else {
            return;
        };

        self.in_flight_attach = None;

        let Some(active) = self.active.clone() else {
            return;
        };

        match result {
            Ok(attach_result) => {
                self.apply_attach_result(
                    &active,
                    attach_result,
                    requested_since_revision,
                    replica_generation_at_start,
                    replica_epoch_at_start,
                    effects,
                );
            }
            Err(err) => {
                if self.pending_prompt.take().is_some() {
                    effects.push(ChatSyncEffect::PromptSubmitAborted {
                        message: err.message.clone(),
                    });
                }

                self.record_attach_error(err);
                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
            }
        }
    }

    fn apply_attach_result(
        &mut self,
        active: &ActiveChatTarget,
        attach_result: RemoteAttachResult,
        requested_since_revision: Option<u64>,
        replica_generation_at_start: u64,
        replica_epoch_at_start: Option<u64>,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        match attach_result {
            RemoteAttachResult::Snapshot { snapshot } => {
                self.replace_replica(*snapshot);
                self.is_hibernated_preview = false;
                self.is_loading = false;
                self.error_message = None;
                self.synced_from_host = true;

                if let Some(replica) = &self.replica {
                    effects.push(ChatSyncEffect::WriteChatCache {
                        host_id: active.host_id.clone(),
                        chat_id: active.chat_id.clone(),
                        snapshot: Box::new(replica.snapshot()),
                        debounced: false,
                    });
                }

                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                self.flush_pending_prompt(active, effects);
            }
            RemoteAttachResult::Catchup {
                deltas,
                current_revision,
            } => {
                let mut needs_full_snapshot = false;

                if let Some(replica) = self.replica.as_mut() {
                    let same_replica = self.replica_generation == replica_generation_at_start
                        && replica_epoch_at_start == Some(replica.epoch());

                    if !same_replica && replica.revision() != current_revision {
                        needs_full_snapshot = true;
                    } else {
                        for delta in &deltas {
                            if matches!(
                                replica.apply_delta(delta),
                                DeltaApplyOutcome::RevisionGap { .. }
                            ) {
                                needs_full_snapshot = true;
                                break;
                            }
                        }

                        if !needs_full_snapshot && replica.revision() != current_revision {
                            needs_full_snapshot = true;
                        }
                    }
                } else {
                    needs_full_snapshot = true;
                }

                if needs_full_snapshot && requested_since_revision.is_some() {
                    self.start_live_attach(active, None, effects);
                    return;
                }

                if needs_full_snapshot {
                    self.is_loading = false;
                    self.error_message = Some("Failed to synchronize chat revision.".to_string());

                    if self.pending_prompt.take().is_some() {
                        effects.push(ChatSyncEffect::PromptSubmitAborted {
                            message: "Failed to synchronize chat revision.".to_string(),
                        });
                    }

                    effects.push(ChatSyncEffect::EmitRenderState { immediate: true });

                    return;
                }

                self.is_hibernated_preview = false;
                self.is_loading = false;
                self.error_message = None;
                self.synced_from_host = true;

                if let Some(replica) = &self.replica {
                    effects.push(ChatSyncEffect::WriteChatCache {
                        host_id: active.host_id.clone(),
                        chat_id: active.chat_id.clone(),
                        snapshot: Box::new(replica.snapshot()),
                        debounced: false,
                    });
                }

                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                self.flush_pending_prompt(active, effects);
            }
        }
    }

    fn handle_cached_view_response(
        &mut self,
        req_id: u64,
        result: Result<Box<ChatSnapshot>, SyncRpcError>,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        let Some(in_flight) = self.in_flight_attach else {
            return;
        };
        if in_flight.req_id != req_id || in_flight.kind != AttachKind::CachedView {
            return;
        }

        self.in_flight_attach = None;

        let Some(active) = self.active.clone() else {
            return;
        };

        match result {
            Ok(snapshot) => {
                self.replace_replica(*snapshot);
                self.is_hibernated_preview = true;
                self.is_loading = false;
                self.error_message = None;
                self.synced_from_host = true;

                if let Some(replica) = &self.replica {
                    effects.push(ChatSyncEffect::WriteChatCache {
                        host_id: active.host_id,
                        chat_id: active.chat_id,
                        snapshot: Box::new(replica.snapshot()),
                        debounced: false,
                    });
                }

                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
            }
            Err(err) => {
                self.record_attach_error(err);
                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
            }
        }
    }

    fn handle_load_page_response(
        &mut self,
        req_id: u64,
        result: Result<Box<ChatSnapshot>, SyncRpcError>,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        let Some(pending) = self.in_flight_page else {
            return;
        };
        if pending.req_id != req_id {
            return;
        }

        self.in_flight_page = None;
        self.last_page_inserted = 0;

        let Some(active) = self.active.clone() else {
            return;
        };

        match result {
            Ok(page) => {
                let Some(replica) = self.replica.as_mut() else {
                    return;
                };

                let req = PagePrependRequest::from_snapshot(
                    TranscriptStreamKey::Main(page.chat_id.clone()),
                    pending.request_epoch,
                    pending.expected_before_seq,
                    *page,
                );

                match replica.prepend_older_page_checked(req) {
                    PrependOutcome::Prepended { inserted_count, .. } => {
                        self.last_page_inserted = inserted_count;

                        effects.push(ChatSyncEffect::WriteChatCache {
                            host_id: active.host_id,
                            chat_id: active.chat_id,
                            snapshot: Box::new(replica.snapshot()),
                            debounced: false,
                        });

                        effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                    }
                    PrependOutcome::ReachedStart => {
                        effects.push(ChatSyncEffect::WriteChatCache {
                            host_id: active.host_id,
                            chat_id: active.chat_id,
                            snapshot: Box::new(replica.snapshot()),
                            debounced: false,
                        });

                        effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
                    }
                    PrependOutcome::Rejected(_) => {}
                }
            }
            Err(err) => {
                effects.push(ChatSyncEffect::NotifyError {
                    message: err.message,
                });
            }
        }
    }

    fn handle_wake_response(
        &mut self,
        req_id: u64,
        result: Result<(), SyncRpcError>,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        if self.in_flight_wake != Some(req_id) {
            return;
        }

        self.in_flight_wake = None;

        let Some(active) = self.active.clone() else {
            return;
        };

        match result {
            Ok(()) => {
                self.is_hibernated_preview = false;
                self.start_live_attach(&active, None, effects);
                effects.push(ChatSyncEffect::RequestHostRefresh {
                    host_id: active.host_id,
                });
            }
            Err(err) => {
                self.is_loading = false;
                self.error_message = Some(err.message.clone());

                if self.pending_prompt.take().is_some() {
                    effects.push(ChatSyncEffect::PromptSubmitAborted {
                        message: err.message,
                    });
                }

                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
            }
        }
    }

    fn handle_user_reload(&mut self, effects: &mut Vec<ChatSyncEffect>) {
        let Some(active) = self.active.clone() else {
            return;
        };

        if !self.conn_state.is_online() {
            if self.replica.is_none() {
                self.is_loading = true;
                self.error_message = None;
            }

            effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
            effects.push(ChatSyncEffect::RetryConnection {
                host_id: active.host_id,
            });

            return;
        }

        if self.replica.is_none() {
            self.is_loading = true;
            self.error_message = None;
            effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
        }

        if self.is_hibernated_preview {
            self.start_cached_view_fetch(&active, effects);
        } else {
            self.start_live_attach(&active, None, effects);
        }
    }

    fn handle_user_wake(&mut self, effects: &mut Vec<ChatSyncEffect>) {
        let Some(active) = self.active.clone() else {
            return;
        };
        if self.in_flight_wake.is_some() {
            return;
        }

        if !self.conn_state.is_online() {
            let message = connection_state_error_message(&self.conn_state)
                .unwrap_or_else(|| "Host is not connected.".to_string());
            self.is_loading = false;
            self.error_message = Some(message);
            effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
            return;
        }

        self.is_loading = true;
        self.error_message = None;
        let req_id = self.alloc_req_id();
        self.in_flight_wake = Some(req_id);

        effects.push(ChatSyncEffect::EmitRenderState { immediate: true });

        effects.push(ChatSyncEffect::SendRpc {
            req_id,
            host_id: active.host_id,
            command: Box::new(RemoteCommand::ChatLoad {
                chat_id: active.chat_id,
            }),
        });
    }

    fn handle_user_load_older(&mut self, effects: &mut Vec<ChatSyncEffect>) {
        let Some(active) = self.active.clone() else {
            return;
        };
        if self.in_flight_page.is_some() || !self.conn_state.is_online() {
            return;
        }

        let Some(replica) = &self.replica else {
            return;
        };
        if !replica.has_older_items() {
            return;
        }

        let request_epoch = replica.epoch();
        let expected_before_seq = replica.cursor().start_index;
        let before_index = u32::try_from(expected_before_seq).unwrap_or(u32::MAX);
        let req_id = self.alloc_req_id();

        self.in_flight_page = Some(InFlightPageLoad {
            req_id,
            request_epoch,
            expected_before_seq,
        });

        effects.push(ChatSyncEffect::SendRpc {
            req_id,
            host_id: active.host_id,
            command: Box::new(RemoteCommand::ChatLoadPage {
                chat_id: active.chat_id,
                before_index,
                page_size: Some(self.page_config.older_page_size),
            }),
        });
    }

    fn handle_user_submit_prompt(
        &mut self,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        intent: PromptSubmitIntent,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        let Some(active) = self.active.clone() else {
            return;
        };

        if !self.conn_state.is_online() {
            let message = connection_state_error_message(&self.conn_state)
                .unwrap_or_else(|| "Host is not connected.".to_string());
            effects.push(ChatSyncEffect::PromptSubmitAborted { message });
            return;
        }

        if self.is_hibernated_preview {
            self.pending_prompt = Some(PendingPromptSubmit {
                text,
                attachments,
                references,
                intent,
            });

            if self.in_flight_wake.is_none() {
                self.is_loading = true;
                self.error_message = None;
                let req_id = self.alloc_req_id();
                self.in_flight_wake = Some(req_id);

                effects.push(ChatSyncEffect::EmitRenderState { immediate: true });

                effects.push(ChatSyncEffect::SendRpc {
                    req_id,
                    host_id: active.host_id,
                    command: Box::new(RemoteCommand::ChatLoad {
                        chat_id: active.chat_id,
                    }),
                });
            }

            return;
        }

        let req_id = self.alloc_req_id();

        effects.push(ChatSyncEffect::SendRpc {
            req_id,
            host_id: active.host_id,
            command: Box::new(RemoteCommand::PromptSubmit {
                chat_id: active.chat_id,
                text,
                attachments,
                references,
                intent,
            }),
        });
    }

    fn handle_idle_hidden_timeout(&mut self, effects: &mut Vec<ChatSyncEffect>) {
        let Some(active) = self.active.clone() else {
            return;
        };
        if self.is_hibernated_preview {
            return;
        }

        let Some(phase) = self.replica.as_ref().map(|r| r.slots().phase) else {
            return;
        };

        if !matches!(phase, ChatPhase::Prompting | ChatPhase::AwaitingPermission) {
            effects.push(ChatSyncEffect::SendFireAndForget {
                host_id: active.host_id,
                command: Box::new(RemoteCommand::ChatDetach {
                    chat_id: active.chat_id,
                }),
            });
        }
    }

    fn handle_visible_resumed(&mut self, effects: &mut Vec<ChatSyncEffect>) {
        let Some(active) = self.active.clone() else {
            return;
        };

        if !self.is_hibernated_preview
            && self.conn_state.is_online()
            && self.cache_loaded
            && self.in_flight_attach.is_none()
        {
            let since_revision = self.replica.as_ref().map(ChatViewReplica::revision);
            self.start_live_attach(&active, since_revision, effects);
        }
    }

    fn handle_close(&mut self, effects: &mut Vec<ChatSyncEffect>) {
        let Some(active) = self.active.take() else {
            return;
        };

        self.epoch = self.epoch.wrapping_add(1);
        self.replica_generation = self.replica_generation.wrapping_add(1);
        self.cache_loaded = false;
        self.synced_from_host = false;
        self.marked_read = false;
        self.replica = None;
        self.is_hibernated_preview = false;
        self.is_loading = false;
        self.error_message = None;
        self.in_flight_attach = None;
        self.in_flight_page = None;
        self.in_flight_wake = None;
        self.in_flight_composer_meta = None;
        self.pending_prompt = None;
        self.last_page_inserted = 0;

        Self::emit_detach_prior(active, effects);
        effects.push(ChatSyncEffect::EmitRenderState { immediate: true });
    }

    fn start_live_attach(
        &mut self,
        active: &ActiveChatTarget,
        since_revision: Option<u64>,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        let req_id = self.alloc_req_id();

        self.in_flight_attach = Some(InFlightAttach {
            req_id,
            kind: AttachKind::Live {
                requested_since_revision: since_revision,
                replica_generation_at_start: self.replica_generation,
                replica_epoch_at_start: self.replica.as_ref().map(ChatViewReplica::epoch),
            },
        });

        effects.push(ChatSyncEffect::SendRpc {
            req_id,
            host_id: active.host_id.clone(),
            command: Box::new(RemoteCommand::ChatAttach {
                chat_id: active.chat_id.clone(),
                since_revision,
                page_size: Some(self.page_config.initial_page_size),
            }),
        });
    }

    fn start_cached_view_fetch(
        &mut self,
        active: &ActiveChatTarget,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        let req_id = self.alloc_req_id();
        self.in_flight_attach = Some(InFlightAttach {
            req_id,
            kind: AttachKind::CachedView,
        });

        effects.push(ChatSyncEffect::SendRpc {
            req_id,
            host_id: active.host_id.clone(),
            command: Box::new(RemoteCommand::ChatGetCachedView {
                chat_id: active.chat_id.clone(),
                page_size: Some(self.page_config.initial_page_size),
            }),
        });
    }

    fn emit_mark_read_once(
        &mut self,
        active: &ActiveChatTarget,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        if !self.marked_read {
            self.marked_read = true;

            effects.push(ChatSyncEffect::SendFireAndForget {
                host_id: active.host_id.clone(),
                command: Box::new(RemoteCommand::ChatMarkRead {
                    chat_id: active.chat_id.clone(),
                }),
            });
        }
    }

    fn flush_pending_prompt(
        &mut self,
        active: &ActiveChatTarget,
        effects: &mut Vec<ChatSyncEffect>,
    ) {
        let Some(prompt) = self.pending_prompt.take() else {
            return;
        };

        let req_id = self.alloc_req_id();

        effects.push(ChatSyncEffect::SendRpc {
            req_id,
            host_id: active.host_id.clone(),
            command: Box::new(RemoteCommand::PromptSubmit {
                chat_id: active.chat_id.clone(),
                text: prompt.text,
                attachments: prompt.attachments,
                references: prompt.references,
                intent: prompt.intent,
            }),
        });
    }

    fn record_attach_error(&mut self, err: SyncRpcError) {
        if err.channel_closed && self.conn_state.is_connecting_or_disconnected() {
            self.is_loading = self.replica.is_none();
            self.error_message = None;
        } else {
            self.is_loading = false;
            self.error_message = Some(err.message);
        }
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatDelta, TranscriptItem, ViewCursor, ViewOp, ViewSlotDelta,
        ViewSlots,
    };

    use super::*;
    use crate::protocol::RemoteConnectionPath;

    fn online_state() -> ClientConnectionState {
        ClientConnectionState::Online {
            path: RemoteConnectionPath::Lan,
        }
    }

    fn make_item(id: &str, turn: u32, text: &str) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn,
            text: text.to_string(),
            text_bytes: None,
            text_omitted: false,
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: 100,
        }))
    }

    fn make_snapshot(
        chat_id: &str,
        revision: u64,
        start_index: usize,
        items: Vec<TranscriptItem>,
        total_items: usize,
    ) -> ChatSnapshot {
        ChatSnapshot {
            chat_id: ChatId::from(chat_id),
            cursor: ViewCursor {
                revision,
                start_index,
                end_index: start_index + items.len(),
                total_items,
            },
            items,
            slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
        }
    }

    fn find_rpc_req(effects: &[ChatSyncEffect]) -> Option<(u64, &RemoteCommand)> {
        effects.iter().find_map(|eff| match eff {
            ChatSyncEffect::SendRpc {
                req_id, command, ..
            } => Some((*req_id, command.as_ref())),
            _ => None,
        })
    }

    #[test]
    fn open_loads_cache_and_catches_up_with_since_revision_and_verifies_current_revision() {
        let mut engine = ChatSyncEngine::new(SyncPageConfig {
            initial_page_size: 25,
            older_page_size: 40,
        });

        let open_effects = engine.step(ChatSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c1"),
            is_hibernated_hint: false,
            conn_state: online_state(),
        });

        assert_eq!(engine.epoch(), 1);
        assert!(matches!(
            open_effects[0],
            ChatSyncEffect::ReadChatCache { epoch: 1, .. }
        ));

        // Stale cache epoch is ignored.
        assert!(
            engine
                .step(ChatSyncInput::CacheLoaded {
                    epoch: 99,
                    snapshot: None,
                })
                .is_empty()
        );

        let cached = make_snapshot("c1", 5, 2, vec![make_item("m2", 1, "cached")], 3);
        let cache_effects = engine.step(ChatSyncInput::CacheLoaded {
            epoch: 1,
            snapshot: Some(Box::new(cached)),
        });

        assert_eq!(engine.replica().unwrap().revision(), 5);
        let (req_id, cmd) = find_rpc_req(&cache_effects).expect("should send ChatAttach");

        assert_eq!(
            cmd,
            &RemoteCommand::ChatAttach {
                chat_id: ChatId::from("c1"),
                since_revision: Some(5),
                page_size: Some(25),
            }
        );
        assert!(cache_effects.iter().any(|eff| matches!(
            eff,
            ChatSyncEffect::SendFireAndForget { command, .. }
                if matches!(command.as_ref(), RemoteCommand::ChatMarkRead { .. })
        )));

        // Catchup with mismatched current_revision falls back once to full Snapshot.
        let mismatch_effects = engine.step(ChatSyncInput::AttachResponse {
            req_id,
            result: SyncRpcResult::ok(RemoteAttachResult::Catchup {
                deltas: Vec::new(),
                current_revision: 8,
            }),
        });

        let (fallback_req, fallback_cmd) =
            find_rpc_req(&mismatch_effects).expect("should fall back to full attach");

        assert_eq!(
            fallback_cmd,
            &RemoteCommand::ChatAttach {
                chat_id: ChatId::from("c1"),
                since_revision: None,
                page_size: Some(25),
            }
        );

        // Full snapshot completes load and persists cache.
        let full = make_snapshot(
            "c1",
            8,
            2,
            vec![make_item("m2", 1, "cached"), make_item("m3", 2, "latest")],
            4,
        );

        let done_effects = engine.step(ChatSyncInput::AttachResponse {
            req_id: fallback_req,
            result: SyncRpcResult::ok(RemoteAttachResult::Snapshot {
                snapshot: Box::new(full),
            }),
        });

        assert!(!engine.is_loading());
        assert_eq!(engine.replica().unwrap().revision(), 8);
        assert!(done_effects.iter().any(|eff| matches!(
            eff,
            ChatSyncEffect::WriteChatCache {
                debounced: false,
                ..
            }
        )));
    }

    #[test]
    fn delta_gap_triggers_singleflight_resync_and_stale_delta_is_noop() {
        let mut engine = ChatSyncEngine::default();

        let _ = engine.step(ChatSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c1"),
            is_hibernated_hint: false,
            conn_state: online_state(),
        });

        let cache_effs = engine.step(ChatSyncInput::CacheLoaded {
            epoch: engine.epoch(),
            snapshot: None,
        });
        let (req_id, _) = find_rpc_req(&cache_effs).unwrap();

        let _ = engine.step(ChatSyncInput::AttachResponse {
            req_id,
            result: SyncRpcResult::ok(RemoteAttachResult::Snapshot {
                snapshot: Box::new(make_snapshot("c1", 3, 0, vec![make_item("m0", 1, "hi")], 1)),
            }),
        });

        // Stale patch produces zero effects.
        let stale = ChatDelta {
            chat_id: ChatId::from("c1"),
            from_revision: 2,
            to_revision: 3,
            ops: Vec::new(),
        };

        assert!(
            engine
                .step(ChatSyncInput::IncomingEvent {
                    event: Box::new(RemoteEvent::ChatDelta { delta: stale }),
                })
                .is_empty()
        );

        // Applied patch emits debounced cache write and coalesced render.
        let good = ChatDelta {
            chat_id: ChatId::from("c1"),
            from_revision: 3,
            to_revision: 4,
            ops: vec![ViewOp::ReplaceSlot {
                slot: ViewSlotDelta::Title("Updated".to_string()),
            }],
        };

        let applied_effs = engine.step(ChatSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::ChatDelta { delta: good }),
        });

        assert!(applied_effs.iter().any(|eff| matches!(
            eff,
            ChatSyncEffect::WriteChatCache {
                debounced: true,
                ..
            }
        )));
        assert!(
            applied_effs
                .iter()
                .any(|eff| matches!(eff, ChatSyncEffect::EmitRenderState { immediate: false }))
        );

        // Burst of two gapped patches triggers only one singleflight attach.
        let gap1 = ChatDelta {
            chat_id: ChatId::from("c1"),
            from_revision: 7,
            to_revision: 8,
            ops: Vec::new(),
        };

        let gap2 = ChatDelta {
            chat_id: ChatId::from("c1"),
            from_revision: 8,
            to_revision: 9,
            ops: Vec::new(),
        };

        let eff1 = engine.step(ChatSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::ChatDelta { delta: gap1 }),
        });
        let eff2 = engine.step(ChatSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::ChatDelta { delta: gap2 }),
        });

        assert!(find_rpc_req(&eff1).is_some());
        assert!(eff2.is_empty());
    }

    #[test]
    fn offline_hibernated_chat_fetches_cached_view_when_coming_online_and_reports_decode_errors() {
        let mut engine = ChatSyncEngine::default();

        let _ = engine.step(ChatSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c-hib"),
            is_hibernated_hint: true,
            conn_state: ClientConnectionState::Offline,
        });

        let _ = engine.step(ChatSyncInput::CacheLoaded {
            epoch: engine.epoch(),
            snapshot: None,
        });
        assert!(!engine.is_loading());
        assert_eq!(engine.error_message(), Some("Host is currently offline."));

        // Coming online fetches ChatGetCachedView automatically.
        let online_effs = engine.step(ChatSyncInput::ConnectionStateChanged {
            state: online_state(),
        });
        let (req_id, cmd) = find_rpc_req(&online_effs).expect("should fetch cached view");
        assert!(matches!(cmd, RemoteCommand::ChatGetCachedView { .. }));
        assert!(engine.is_loading());
        assert_eq!(engine.error_message(), None);

        // Decode error stops spinner and records error instead of hanging forever.
        let _ = engine.step(ChatSyncInput::CachedViewResponse {
            req_id,
            result: SyncRpcResult::err(SyncRpcError::new("invalid snapshot JSON")),
        });
        assert!(!engine.is_loading());
        assert_eq!(engine.error_message(), Some("invalid snapshot JSON"));
    }

    #[test]
    fn submit_prompt_on_hibernated_chat_aborts_if_wake_fails_and_submits_if_wake_succeeds() {
        let mut engine = ChatSyncEngine::default();

        let _ = engine.step(ChatSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c-hib"),
            is_hibernated_hint: true,
            conn_state: online_state(),
        });

        let cache_effs = engine.step(ChatSyncInput::CacheLoaded {
            epoch: engine.epoch(),
            snapshot: None,
        });
        let (cached_req, _) = find_rpc_req(&cache_effs).unwrap();

        let _ = engine.step(ChatSyncInput::CachedViewResponse {
            req_id: cached_req,
            result: SyncRpcResult::ok(Box::new(make_snapshot(
                "c-hib",
                2,
                0,
                vec![make_item("m0", 1, "old")],
                1,
            ))),
        });

        // Submit prompt while hibernated triggers ChatLoad first.
        let wake_effs = engine.step(ChatSyncInput::UserSubmitPrompt {
            text: "Hello".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            intent: PromptSubmitIntent::Auto,
        });
        let (wake_req, cmd) = find_rpc_req(&wake_effs).unwrap();
        assert!(matches!(cmd, RemoteCommand::ChatLoad { .. }));

        // If wake fails, prompt submit is aborted and NEVER sent.
        let abort_effs = engine.step(ChatSyncInput::WakeResponse {
            req_id: wake_req,
            result: SyncRpcResult::err(SyncRpcError::new("load failed")),
        });
        assert!(abort_effs.iter().any(|eff| matches!(
            eff,
            ChatSyncEffect::PromptSubmitAborted { message } if message == "load failed"
        )));
        assert!(find_rpc_req(&abort_effs).is_none());
        assert!(engine.is_hibernated_preview());

        // Retry submit: wake succeeds -> live attach succeeds -> PromptSubmit emitted!
        let wake_effs2 = engine.step(ChatSyncInput::UserSubmitPrompt {
            text: "Hello again".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            intent: PromptSubmitIntent::Auto,
        });
        let (wake_req2, _) = find_rpc_req(&wake_effs2).unwrap();
        let attach_effs = engine.step(ChatSyncInput::WakeResponse {
            req_id: wake_req2,
            result: SyncRpcResult::ok(()),
        });
        let (attach_req, attach_cmd) = find_rpc_req(&attach_effs).unwrap();

        assert!(matches!(
            attach_cmd,
            RemoteCommand::ChatAttach {
                since_revision: None,
                ..
            }
        ));

        let submit_effs = engine.step(ChatSyncInput::AttachResponse {
            req_id: attach_req,
            result: SyncRpcResult::ok(RemoteAttachResult::Snapshot {
                snapshot: Box::new(make_snapshot(
                    "c-hib",
                    2,
                    0,
                    vec![make_item("m0", 1, "old")],
                    1,
                )),
            }),
        });
        let (_, submit_cmd) = find_rpc_req(&submit_effs).unwrap();
        assert!(matches!(
            submit_cmd,
            RemoteCommand::PromptSubmit { text, .. } if text == "Hello again"
        ));
    }

    #[test]
    fn load_older_enforces_singleflight_and_drops_stale_page_on_switch() {
        let mut engine = ChatSyncEngine::default();

        let _ = engine.step(ChatSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c1"),
            is_hibernated_hint: false,
            conn_state: online_state(),
        });

        let effs = engine.step(ChatSyncInput::CacheLoaded {
            epoch: engine.epoch(),
            snapshot: None,
        });
        let (req_id, _) = find_rpc_req(&effs).unwrap();

        let _ = engine.step(ChatSyncInput::AttachResponse {
            req_id,
            result: SyncRpcResult::ok(RemoteAttachResult::Snapshot {
                snapshot: Box::new(make_snapshot(
                    "c1",
                    4,
                    2,
                    vec![make_item("m2", 2, "two")],
                    3,
                )),
            }),
        });

        let load1 = engine.step(ChatSyncInput::UserLoadOlder);
        let load2 = engine.step(ChatSyncInput::UserLoadOlder);
        let (page_req, _) = find_rpc_req(&load1).expect("first load emits ChatLoadPage");
        assert!(load2.is_empty(), "duplicate load must be suppressed");

        // Switch chats while page is in flight -> detaches prior chat and ignores stale page.
        let switch_effs = engine.step(ChatSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c2"),
            is_hibernated_hint: false,
            conn_state: online_state(),
        });

        assert!(switch_effs.iter().any(|eff| matches!(
            eff,
            ChatSyncEffect::SendFireAndForget { command, .. }
                if matches!(command.as_ref(), RemoteCommand::QueueSetEditing { item_id: None, .. })
        )));
        assert!(switch_effs.iter().any(|eff| matches!(
            eff,
            ChatSyncEffect::SendFireAndForget { command, .. }
                if matches!(command.as_ref(), RemoteCommand::ChatDetach { chat_id } if chat_id.as_str() == "c1")
        )));

        let stale_page = make_snapshot("c1", 4, 0, vec![make_item("m0", 1, "zero")], 3);

        assert!(
            engine
                .step(ChatSyncInput::LoadPageResponse {
                    req_id: page_req,
                    result: SyncRpcResult::ok(Box::new(stale_page)),
                })
                .is_empty()
        );
    }

    #[test]
    fn event_bus_lag_idle_hidden_timeout_and_user_reload_behave_deterministically() {
        let mut engine = ChatSyncEngine::default();

        let _ = engine.step(ChatSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c1"),
            is_hibernated_hint: false,
            conn_state: ClientConnectionState::Offline,
        });

        let _ = engine.step(ChatSyncInput::CacheLoaded {
            epoch: engine.epoch(),
            snapshot: None,
        });

        // UserReload while offline triggers RetryConnection and shows loading spinner.
        let reload_offline = engine.step(ChatSyncInput::UserReload);
        assert!(engine.is_loading());
        assert!(reload_offline.iter().any(|eff| matches!(
            eff,
            ChatSyncEffect::RetryConnection { host_id } if host_id.as_str() == "h1"
        )));

        // Coming online attaches; receiving ChatSnapshot sets replica to prompting phase.
        let online = engine.step(ChatSyncInput::ConnectionStateChanged {
            state: online_state(),
        });
        let (attach_req, _) = find_rpc_req(&online).unwrap();
        let mut prompting_snap =
            make_snapshot("c1", 2, 0, vec![make_item("m0", 1, "streaming")], 1);
        prompting_snap.slots.phase = ChatPhase::Prompting;

        let _ = engine.step(ChatSyncInput::AttachResponse {
            req_id: attach_req,
            result: SyncRpcResult::ok(RemoteAttachResult::Snapshot {
                snapshot: Box::new(prompting_snap),
            }),
        });

        // IdleHiddenTimeout does NOT detach while prompting.
        assert!(engine.step(ChatSyncInput::IdleHiddenTimeout).is_empty());

        // Transition to Ready via patch -> IdleHiddenTimeout now detaches!
        let _ = engine.step(ChatSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::ChatDelta {
                delta: ChatDelta {
                    chat_id: ChatId::from("c1"),
                    from_revision: 2,
                    to_revision: 3,
                    ops: vec![ViewOp::ReplaceSlot {
                        slot: ViewSlotDelta::Phase(ChatPhase::Ready),
                    }],
                },
            }),
        });

        let idle = engine.step(ChatSyncInput::IdleHiddenTimeout);

        assert!(idle.iter().any(|eff| matches!(
            eff,
            ChatSyncEffect::SendFireAndForget { command, .. }
                if matches!(command.as_ref(), RemoteCommand::ChatDetach { .. })
        )));

        // EventBusLagged issues singleflight catchup with since_revision = Some(3).
        let lag1 = engine.step(ChatSyncInput::EventBusLagged);
        let lag2 = engine.step(ChatSyncInput::EventBusLagged);
        let (lag_req, lag_cmd) = find_rpc_req(&lag1).unwrap();

        assert_eq!(
            lag_cmd,
            &RemoteCommand::ChatAttach {
                chat_id: ChatId::from("c1"),
                since_revision: Some(3),
                page_size: Some(25),
            }
        );
        assert!(lag2.is_empty());

        // Catchup with matching current_revision succeeds without fallback.
        let catchup_done = engine.step(ChatSyncInput::AttachResponse {
            req_id: lag_req,
            result: SyncRpcResult::ok(RemoteAttachResult::Catchup {
                deltas: vec![ChatDelta {
                    chat_id: ChatId::from("c1"),
                    from_revision: 3,
                    to_revision: 4,
                    ops: Vec::new(),
                }],
                current_revision: 4,
            }),
        });
        assert!(find_rpc_req(&catchup_done).is_none());
        assert_eq!(engine.replica().unwrap().revision(), 4);
    }

    #[test]
    fn background_channel_closed_error_is_suppressed_even_when_replica_loaded() {
        let mut engine = ChatSyncEngine::new(SyncPageConfig {
            initial_page_size: 25,
            older_page_size: 40,
        });

        let _ = engine.step(ChatSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c1"),
            is_hibernated_hint: false,
            conn_state: online_state(),
        });

        let cached = make_snapshot("c1", 5, 0, vec![make_item("m0", 1, "hello")], 1);
        let loaded = engine.step(ChatSyncInput::CacheLoaded {
            epoch: engine.epoch(),
            snapshot: Some(Box::new(cached)),
        });
        let (attach_req, _) = find_rpc_req(&loaded).expect("attach request issued");

        // App enters background -> host client disconnects and fails in-flight RPC with ChannelClosed.
        let _ = engine.step(ChatSyncInput::ConnectionStateChanged {
            state: ClientConnectionState::Disconnected,
        });

        let _ = engine.step(ChatSyncInput::AttachResponse {
            req_id: attach_req,
            result: SyncRpcResult::err(SyncRpcError::channel_closed(
                "channel closed: application entered background",
            )),
        });

        assert!(engine.replica().is_some());
        assert!(engine.error_message().is_none());
        assert!(!engine.is_loading());

        // Non-disconnect errors while online are still cleared upon reconnecting/coming online.
        let online = engine.step(ChatSyncInput::ConnectionStateChanged {
            state: online_state(),
        });
        let (req2, _) = find_rpc_req(&online).expect("re-attach issued");
        let _ = engine.step(ChatSyncInput::AttachResponse {
            req_id: req2,
            result: SyncRpcResult::err(SyncRpcError::new("transient rpc failure")),
        });
        assert_eq!(engine.error_message(), Some("transient rpc failure"));

        let _ = engine.step(ChatSyncInput::ConnectionStateChanged {
            state: ClientConnectionState::Reconnecting,
        });
        assert!(engine.error_message().is_none());
    }
}
