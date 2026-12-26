//! Sans-I/O sync state machines for Subagent transcript and Background Task output streams.

use nmd_base::id::{BackgroundTaskId, ChatId, DeviceId, SubagentId};
use nmd_protocol::chat::{
    BackgroundTaskOutputSnapshot, ChatSnapshot, SubagentSummary, SubagentViewSnapshot,
};
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::protocol::{RemoteCommand, RemoteEvent};
use crate::render_payload::render_subagent_payload_json;
use crate::replica::{
    ChatViewReplica, PagePrependRequest, PatchApplyOutcome, PrependOutcome, TranscriptStreamKey,
};
use crate::sync::{
    ClientConnectionState, SyncPageConfig, SyncRpcError, SyncRpcResult,
    connection_state_error_message,
};

/// Active host, chat, and subagent tracked by [`SubagentSyncEngine`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ActiveSubagentTarget {
    pub host_id: DeviceId,
    pub chat_id: ChatId,
    pub subagent_id: SubagentId,
}

/// Inputs driving [`SubagentSyncEngine::step`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentSyncInput {
    #[serde(rename_all = "camelCase")]
    Open {
        host_id: DeviceId,
        chat_id: ChatId,
        subagent_id: SubagentId,
        conn_state: ClientConnectionState,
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
        result: SyncRpcResult<Box<SubagentViewSnapshot>>,
    },
    UserLoadOlder,
    #[serde(rename_all = "camelCase")]
    LoadPageResponse {
        req_id: u64,
        result: SyncRpcResult<Box<ChatSnapshot>>,
    },
    Close,
}

/// Effects emitted by [`SubagentSyncEngine::step`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentSyncEffect {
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
    EmitRenderState,
    #[serde(rename_all = "camelCase")]
    NotifyError {
        message: String,
    },
}

#[derive(Clone, Debug)]
struct InFlightSubagentPage {
    req_id: u64,
    requested_subagent_id: SubagentId,
    request_epoch: u64,
    expected_before_seq: usize,
}

/// Sans-I/O sync state machine for a remote subagent transcript stream.
#[derive(Clone, Debug)]
pub struct SubagentSyncEngine {
    page_config: SyncPageConfig,
    epoch: u64,
    next_req_id: u64,
    active: Option<ActiveSubagentTarget>,
    conn_state: ClientConnectionState,
    summary: Option<SubagentSummary>,
    replica: Option<ChatViewReplica>,
    is_loading: bool,
    error_message: Option<String>,
    in_flight_attach: Option<u64>,
    in_flight_page: Option<InFlightSubagentPage>,
    last_page_inserted: usize,
}

impl Default for SubagentSyncEngine {
    fn default() -> Self {
        Self::new(SyncPageConfig::default())
    }
}

impl SubagentSyncEngine {
    pub fn new(page_config: SyncPageConfig) -> Self {
        Self {
            page_config,
            epoch: 0,
            next_req_id: 1,
            active: None,
            conn_state: ClientConnectionState::Disconnected,
            summary: None,
            replica: None,
            is_loading: false,
            error_message: None,
            in_flight_attach: None,
            in_flight_page: None,
            last_page_inserted: 0,
        }
    }

    pub fn active_target(&self) -> Option<&ActiveSubagentTarget> {
        self.active.as_ref()
    }

    pub fn subagent_id(&self) -> Option<&SubagentId> {
        self.active.as_ref().map(|target| &target.subagent_id)
    }

    pub fn summary(&self) -> Option<&SubagentSummary> {
        self.summary.as_ref()
    }

    pub fn replica(&self) -> Option<&ChatViewReplica> {
        self.replica.as_ref()
    }

    pub fn has_older_items(&self) -> bool {
        self.replica
            .as_ref()
            .is_some_and(ChatViewReplica::has_older_items)
    }

    pub fn is_loading(&self) -> bool {
        self.is_loading
    }

    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    pub fn last_page_inserted(&self) -> usize {
        self.last_page_inserted
    }

    pub fn render_payload_json(&self) -> String {
        let subagent_id = self
            .active
            .as_ref()
            .map(|target| target.subagent_id.as_str())
            .unwrap_or("");

        render_subagent_payload_json(
            subagent_id,
            self.summary.as_ref(),
            self.replica.as_ref(),
            self.is_loading,
            self.error_message.as_deref(),
        )
    }

    pub fn step(&mut self, input: SubagentSyncInput) -> Vec<SubagentSyncEffect> {
        let mut effects = Vec::new();

        match input {
            SubagentSyncInput::Open {
                host_id,
                chat_id,
                subagent_id,
                conn_state,
            } => {
                if let Some(prior) = self.active.take()
                    && (prior.host_id != host_id
                        || prior.chat_id != chat_id
                        || prior.subagent_id != subagent_id)
                {
                    effects.push(SubagentSyncEffect::SendFireAndForget {
                        host_id: prior.host_id,
                        command: Box::new(RemoteCommand::SubagentDetach {
                            chat_id: prior.chat_id,
                            subagent_id: prior.subagent_id,
                        }),
                    });
                }

                self.epoch = self.epoch.wrapping_add(1);

                let target = ActiveSubagentTarget {
                    host_id,
                    chat_id,
                    subagent_id,
                };
                self.active = Some(target.clone());
                self.conn_state = conn_state;

                self.summary = None;
                self.replica = None;
                self.is_loading = true;
                self.error_message = None;
                self.in_flight_attach = None;
                self.in_flight_page = None;
                self.last_page_inserted = 0;

                if self.conn_state.is_online() {
                    self.start_attach(&target, &mut effects);
                } else if self.conn_state.is_terminal_or_offline() {
                    self.is_loading = false;
                    self.error_message = connection_state_error_message(&self.conn_state);
                }

                effects.push(SubagentSyncEffect::EmitRenderState);
            }
            SubagentSyncInput::ConnectionStateChanged { state } => {
                self.conn_state = state;

                let Some(active) = self.active.clone() else {
                    return effects;
                };

                match &self.conn_state {
                    ClientConnectionState::Online { .. } => {
                        if self.replica.is_none()
                            && (!self.is_loading || self.error_message.is_some())
                        {
                            self.is_loading = true;
                            self.error_message = None;
                            effects.push(SubagentSyncEffect::EmitRenderState);
                        }

                        self.start_attach(&active, &mut effects);
                    }
                    ClientConnectionState::Connecting | ClientConnectionState::Reconnecting => {
                        if self.replica.is_none()
                            && (!self.is_loading || self.error_message.is_some())
                        {
                            self.is_loading = true;
                            self.error_message = None;
                            effects.push(SubagentSyncEffect::EmitRenderState);
                        }
                    }
                    ClientConnectionState::Offline
                    | ClientConnectionState::Refused
                    | ClientConnectionState::VersionMismatch { .. }
                    | ClientConnectionState::Unreachable { .. } => {
                        if self.replica.is_none() {
                            self.is_loading = false;
                            self.error_message = connection_state_error_message(&self.conn_state);
                            effects.push(SubagentSyncEffect::EmitRenderState);
                        }
                    }
                    ClientConnectionState::Disconnected => {}
                }
            }
            SubagentSyncInput::IncomingEvent { event } => {
                self.handle_incoming_event(*event, &mut effects);
            }
            SubagentSyncInput::EventBusLagged => {
                if let Some(active) = self.active.clone()
                    && self.conn_state.is_online()
                    && self.in_flight_attach.is_none()
                {
                    self.start_attach(&active, &mut effects);
                }
            }
            SubagentSyncInput::AttachResponse { req_id, result } => {
                if self.in_flight_attach != Some(req_id) {
                    return effects;
                }

                self.in_flight_attach = None;

                let Some(active) = self.active.as_mut() else {
                    return effects;
                };

                match result.into_result() {
                    Ok(snap) => {
                        active.subagent_id = snap.subagent_id.clone();
                        self.summary = Some(snap.summary);
                        self.replica = Some(ChatViewReplica::from_subagent_snapshot(
                            snap.subagent_id,
                            snap.view,
                        ));
                        self.is_loading = false;
                        self.error_message = None;
                        self.in_flight_page = None;
                    }
                    Err(err) => {
                        self.record_attach_error(err);
                    }
                }

                effects.push(SubagentSyncEffect::EmitRenderState);
            }
            SubagentSyncInput::UserLoadOlder => {
                let Some(active) = self.active.clone() else {
                    return effects;
                };
                if self.in_flight_page.is_some() || !self.conn_state.is_online() {
                    return effects;
                }

                let Some(replica) = &self.replica else {
                    return effects;
                };
                if !replica.has_older_items() {
                    return effects;
                }

                let request_epoch = replica.epoch();
                let expected_before_seq = replica.cursor().start_index;
                let before_index = u32::try_from(expected_before_seq).unwrap_or(u32::MAX);
                let req_id = self.alloc_req_id();

                self.in_flight_page = Some(InFlightSubagentPage {
                    req_id,
                    requested_subagent_id: active.subagent_id.clone(),
                    request_epoch,
                    expected_before_seq,
                });

                effects.push(SubagentSyncEffect::SendRpc {
                    req_id,
                    host_id: active.host_id,
                    command: Box::new(RemoteCommand::SubagentLoadPage {
                        chat_id: active.chat_id,
                        subagent_id: active.subagent_id,
                        before_index,
                        page_size: Some(self.page_config.older_page_size),
                    }),
                });
            }
            SubagentSyncInput::LoadPageResponse { req_id, result } => {
                let Some(pending) = self.in_flight_page.as_ref() else {
                    return effects;
                };
                if pending.req_id != req_id {
                    return effects;
                }

                let pending = self.in_flight_page.take().expect("checked above");
                self.last_page_inserted = 0;

                match result.into_result() {
                    Ok(page) => {
                        let Some(replica) = self.replica.as_mut() else {
                            return effects;
                        };

                        let stream = TranscriptStreamKey::Subagent {
                            chat_id: page.chat_id.clone(),
                            subagent_id: pending.requested_subagent_id,
                        };

                        let req = PagePrependRequest::from_snapshot(
                            stream,
                            pending.request_epoch,
                            pending.expected_before_seq,
                            *page,
                        );

                        match replica.prepend_older_page_checked(req) {
                            PrependOutcome::Prepended { inserted_count, .. } => {
                                self.last_page_inserted = inserted_count;
                                effects.push(SubagentSyncEffect::EmitRenderState);
                            }
                            PrependOutcome::ReachedStart => {
                                effects.push(SubagentSyncEffect::EmitRenderState);
                            }
                            PrependOutcome::Rejected(_) => {}
                        }
                    }
                    Err(err) => {
                        effects.push(SubagentSyncEffect::NotifyError {
                            message: err.message,
                        });
                    }
                }
            }
            SubagentSyncInput::Close => {
                let Some(active) = self.active.take() else {
                    return effects;
                };

                self.epoch = self.epoch.wrapping_add(1);
                self.summary = None;
                self.replica = None;
                self.is_loading = false;
                self.error_message = None;
                self.in_flight_attach = None;
                self.in_flight_page = None;
                self.last_page_inserted = 0;

                effects.push(SubagentSyncEffect::SendFireAndForget {
                    host_id: active.host_id,
                    command: Box::new(RemoteCommand::SubagentDetach {
                        chat_id: active.chat_id,
                        subagent_id: active.subagent_id,
                    }),
                });

                effects.push(SubagentSyncEffect::EmitRenderState);
            }
        }

        effects
    }

    fn alloc_req_id(&mut self) -> u64 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    fn start_attach(
        &mut self,
        active: &ActiveSubagentTarget,
        effects: &mut Vec<SubagentSyncEffect>,
    ) {
        let req_id = self.alloc_req_id();
        self.in_flight_attach = Some(req_id);

        effects.push(SubagentSyncEffect::SendRpc {
            req_id,
            host_id: active.host_id.clone(),
            command: Box::new(RemoteCommand::SubagentAttach {
                chat_id: active.chat_id.clone(),
                subagent_id: active.subagent_id.clone(),
                page_size: Some(self.page_config.initial_page_size),
            }),
        });
    }

    fn handle_incoming_event(&mut self, event: RemoteEvent, effects: &mut Vec<SubagentSyncEffect>) {
        let Some(active) = self.active.clone() else {
            return;
        };

        match event {
            RemoteEvent::SubagentPatch {
                chat_id,
                subagent_id,
                patch,
            } if chat_id == active.chat_id && subagent_id == active.subagent_id => {
                let outcome = self
                    .replica
                    .as_mut()
                    .map(|replica| replica.apply_patch(&patch));

                match outcome {
                    Some(PatchApplyOutcome::Applied) => {
                        effects.push(SubagentSyncEffect::EmitRenderState);
                    }
                    Some(PatchApplyOutcome::RevisionGap { .. }) => {
                        if self.in_flight_attach.is_none() && self.conn_state.is_online() {
                            self.start_attach(&active, effects);
                        }
                    }
                    Some(PatchApplyOutcome::StaleIgnored) | None => {}
                }
            }
            RemoteEvent::SubagentSummaryUpdated { chat_id, summary }
                if chat_id == active.chat_id && summary.subagent_id == active.subagent_id =>
            {
                self.summary = Some(*summary);
                effects.push(SubagentSyncEffect::EmitRenderState);
            }
            RemoteEvent::SubagentRebound {
                chat_id,
                old_id,
                new_id,
            } if chat_id == active.chat_id && active.subagent_id == old_id => {
                if let Some(target) = self.active.as_mut() {
                    target.subagent_id = new_id.clone();
                }

                if let Some(replica) = self.replica.as_mut() {
                    replica.rebind_subagent(&old_id, new_id.clone());
                }

                if let Some(summary) = self.summary.as_mut() {
                    summary.subagent_id = new_id;
                }

                effects.push(SubagentSyncEffect::EmitRenderState);
            }
            _ => {}
        }
    }

    fn record_attach_error(&mut self, err: SyncRpcError) {
        if self.replica.is_none()
            && err.channel_closed
            && self.conn_state.is_connecting_or_disconnected()
        {
            self.is_loading = true;
            self.error_message = None;
        } else if self.replica.is_none() {
            self.is_loading = false;
            self.error_message = Some(err.message);
        } else {
            self.is_loading = false;
        }
    }
}

/// Active host, chat, and background task tracked by [`BackgroundTaskSyncEngine`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ActiveBackgroundTaskTarget {
    pub host_id: DeviceId,
    pub chat_id: ChatId,
    pub task_id: BackgroundTaskId,
}

/// Inputs driving [`BackgroundTaskSyncEngine::step`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackgroundTaskSyncInput {
    #[serde(rename_all = "camelCase")]
    Open {
        host_id: DeviceId,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        conn_state: ClientConnectionState,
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
    UserRefresh,
    #[serde(rename_all = "camelCase")]
    AttachResponse {
        req_id: u64,
        result: SyncRpcResult<Box<BackgroundTaskOutputSnapshot>>,
    },
    Close,
}

/// Effects emitted by [`BackgroundTaskSyncEngine::step`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackgroundTaskSyncEffect {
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
    EmitRenderState,
}

/// Sans-I/O sync state machine for a remote background task output stream.
#[derive(Clone, Debug, Default)]
pub struct BackgroundTaskSyncEngine {
    epoch: u64,
    next_req_id: u64,
    active: Option<ActiveBackgroundTaskTarget>,
    conn_state: ClientConnectionState,
    snapshot: Option<BackgroundTaskOutputSnapshot>,
    is_loading: bool,
    error_message: Option<String>,
    in_flight_attach: Option<u64>,
}

impl BackgroundTaskSyncEngine {
    pub fn new() -> Self {
        Self {
            epoch: 0,
            next_req_id: 1,
            active: None,
            conn_state: ClientConnectionState::Disconnected,
            snapshot: None,
            is_loading: false,
            error_message: None,
            in_flight_attach: None,
        }
    }

    pub fn active_target(&self) -> Option<&ActiveBackgroundTaskTarget> {
        self.active.as_ref()
    }

    pub fn snapshot(&self) -> Option<&BackgroundTaskOutputSnapshot> {
        self.snapshot.as_ref()
    }

    pub fn is_loading(&self) -> bool {
        self.is_loading
    }

    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    pub fn snapshot_json(&self) -> String {
        match &self.snapshot {
            Some(snap) => serde_json::to_string(snap).unwrap_or_else(|_| "{}".to_string()),
            None => "{}".to_string(),
        }
    }

    pub fn step(&mut self, input: BackgroundTaskSyncInput) -> Vec<BackgroundTaskSyncEffect> {
        let mut effects = Vec::new();

        match input {
            BackgroundTaskSyncInput::Open {
                host_id,
                chat_id,
                task_id,
                conn_state,
            } => {
                if let Some(prior) = self.active.take()
                    && (prior.host_id != host_id
                        || prior.chat_id != chat_id
                        || prior.task_id != task_id)
                {
                    effects.push(BackgroundTaskSyncEffect::SendFireAndForget {
                        host_id: prior.host_id,
                        command: Box::new(RemoteCommand::BackgroundTaskDetach {
                            chat_id: prior.chat_id,
                            task_id: prior.task_id,
                        }),
                    });
                }

                self.epoch = self.epoch.wrapping_add(1);

                let target = ActiveBackgroundTaskTarget {
                    host_id,
                    chat_id,
                    task_id,
                };
                self.active = Some(target.clone());
                self.conn_state = conn_state;
                self.snapshot = None;
                self.is_loading = true;
                self.error_message = None;
                self.in_flight_attach = None;

                if self.conn_state.is_online() {
                    self.start_attach(&target, &mut effects);
                } else if self.conn_state.is_terminal_or_offline() {
                    self.is_loading = false;
                    self.error_message = connection_state_error_message(&self.conn_state);
                }

                effects.push(BackgroundTaskSyncEffect::EmitRenderState);
            }
            BackgroundTaskSyncInput::ConnectionStateChanged { state } => {
                self.conn_state = state;

                let Some(active) = self.active.clone() else {
                    return effects;
                };

                match &self.conn_state {
                    ClientConnectionState::Online { .. } => {
                        if self.snapshot.is_none()
                            && (!self.is_loading || self.error_message.is_some())
                        {
                            self.is_loading = true;
                            self.error_message = None;
                            effects.push(BackgroundTaskSyncEffect::EmitRenderState);
                        }

                        self.start_attach(&active, &mut effects);
                    }
                    ClientConnectionState::Connecting | ClientConnectionState::Reconnecting => {
                        if self.snapshot.is_none()
                            && (!self.is_loading || self.error_message.is_some())
                        {
                            self.is_loading = true;
                            self.error_message = None;
                            effects.push(BackgroundTaskSyncEffect::EmitRenderState);
                        }
                    }
                    ClientConnectionState::Offline
                    | ClientConnectionState::Refused
                    | ClientConnectionState::VersionMismatch { .. }
                    | ClientConnectionState::Unreachable { .. } => {
                        if self.snapshot.is_none() {
                            self.is_loading = false;
                            self.error_message = connection_state_error_message(&self.conn_state);
                            effects.push(BackgroundTaskSyncEffect::EmitRenderState);
                        }
                    }
                    ClientConnectionState::Disconnected => {}
                }
            }
            BackgroundTaskSyncInput::IncomingEvent { event } => {
                let Some(active) = self.active.as_ref() else {
                    return effects;
                };

                if let RemoteEvent::BackgroundTaskOutput { chat_id, delta } = *event
                    && chat_id == active.chat_id
                    && delta.task_id == active.task_id
                    && let Some(existing) = self.snapshot.as_mut()
                {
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

                    effects.push(BackgroundTaskSyncEffect::EmitRenderState);
                }
            }
            BackgroundTaskSyncInput::EventBusLagged => {
                if let Some(active) = self.active.clone()
                    && self.conn_state.is_online()
                    && self.in_flight_attach.is_none()
                {
                    self.start_attach(&active, &mut effects);
                }
            }
            BackgroundTaskSyncInput::UserRefresh => {
                if let Some(active) = self.active.clone()
                    && self.conn_state.is_online()
                {
                    self.start_attach(&active, &mut effects);
                }
            }
            BackgroundTaskSyncInput::AttachResponse { req_id, result } => {
                if self.in_flight_attach != Some(req_id) {
                    return effects;
                }

                self.in_flight_attach = None;

                match result.into_result() {
                    Ok(snap) => {
                        self.snapshot = Some(*snap);
                        self.is_loading = false;
                        self.error_message = None;
                    }
                    Err(err) => {
                        if self.snapshot.is_none()
                            && err.channel_closed
                            && self.conn_state.is_connecting_or_disconnected()
                        {
                            self.is_loading = true;
                            self.error_message = None;
                        } else if self.snapshot.is_none() {
                            self.is_loading = false;
                            self.error_message = Some(err.message);
                        } else {
                            self.is_loading = false;
                        }
                    }
                }

                effects.push(BackgroundTaskSyncEffect::EmitRenderState);
            }
            BackgroundTaskSyncInput::Close => {
                let Some(active) = self.active.take() else {
                    return effects;
                };

                self.epoch = self.epoch.wrapping_add(1);
                self.snapshot = None;
                self.is_loading = false;
                self.error_message = None;
                self.in_flight_attach = None;

                effects.push(BackgroundTaskSyncEffect::SendFireAndForget {
                    host_id: active.host_id,
                    command: Box::new(RemoteCommand::BackgroundTaskDetach {
                        chat_id: active.chat_id,
                        task_id: active.task_id,
                    }),
                });

                effects.push(BackgroundTaskSyncEffect::EmitRenderState);
            }
        }

        effects
    }

    fn alloc_req_id(&mut self) -> u64 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    fn start_attach(
        &mut self,
        active: &ActiveBackgroundTaskTarget,
        effects: &mut Vec<BackgroundTaskSyncEffect>,
    ) {
        let req_id = self.alloc_req_id();
        self.in_flight_attach = Some(req_id);

        effects.push(BackgroundTaskSyncEffect::SendRpc {
            req_id,
            host_id: active.host_id.clone(),
            command: Box::new(RemoteCommand::BackgroundTaskAttach {
                chat_id: active.chat_id.clone(),
                task_id: active.task_id.clone(),
            }),
        });
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{
        AssistantMessageItem, BackgroundTask, BackgroundTaskOutputChunk, BackgroundTaskOutputDelta,
        BackgroundTaskStatus, BackgroundTaskType, ChatPatch, SubagentStatus, TranscriptItem,
        ViewCursor, ViewSlots,
    };

    use super::*;
    use crate::protocol::RemoteConnectionPath;

    fn online_state() -> ClientConnectionState {
        ClientConnectionState::Online {
            path: RemoteConnectionPath::Lan,
        }
    }

    fn make_item(id: &str, text: &str) -> TranscriptItem {
        TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
            id: TranscriptItemId::from(id),
            turn: 1,
            text: text.to_string(),
            images: None,
            async_questions: None,
            streaming: false,
            created_at_ms: 100,
        }))
    }

    fn make_subagent_snap(
        sub_id: &str,
        rev: u64,
        start_index: usize,
        items: Vec<TranscriptItem>,
        total_items: usize,
    ) -> SubagentViewSnapshot {
        SubagentViewSnapshot {
            subagent_id: SubagentId::from(sub_id),
            summary: SubagentSummary {
                subagent_id: SubagentId::from(sub_id),
                parent_subagent_id: None,
                turn: 1,
                label: "Worker".to_string(),
                agent_type: None,
                model: None,
                effort: None,
                status: SubagentStatus::Running,
                started_at_ms: 100,
                settled_at_ms: None,
                tokens: None,
                tool_count: None,
                current_operation: None,
                last_message: None,
                error: None,
                is_background: false,
                can_stop: true,
                has_transcript: true,
            },
            view: ChatSnapshot {
                chat_id: ChatId::from("c1"),
                cursor: ViewCursor {
                    revision: rev,
                    start_index,
                    end_index: start_index + items.len(),
                    total_items,
                },
                items,
                slots: ViewSlots::default(),
            },
        }
    }

    #[test]
    fn subagent_singleflight_gap_resync_rebind_and_epoch_guarded_pagination() {
        let mut engine = SubagentSyncEngine::default();

        let open = engine.step(SubagentSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c1"),
            subagent_id: SubagentId::from("sub-prov"),
            conn_state: online_state(),
        });

        let req_id = open
            .iter()
            .find_map(|eff| match eff {
                SubagentSyncEffect::SendRpc { req_id, .. } => Some(*req_id),
                _ => None,
            })
            .unwrap();

        let _ = engine.step(SubagentSyncInput::AttachResponse {
            req_id,
            result: SyncRpcResult::ok(Box::new(make_subagent_snap(
                "sub-prov",
                2,
                2,
                vec![make_item("s2", "two")],
                3,
            ))),
        });

        // Two gapped patches trigger only one resync attach.
        let g1 = engine.step(SubagentSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::SubagentPatch {
                chat_id: ChatId::from("c1"),
                subagent_id: SubagentId::from("sub-prov"),
                patch: ChatPatch {
                    chat_id: ChatId::from("c1"),
                    from_revision: 5,
                    to_revision: 6,
                    ops: Vec::new(),
                },
            }),
        });

        let g2 = engine.step(SubagentSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::SubagentPatch {
                chat_id: ChatId::from("c1"),
                subagent_id: SubagentId::from("sub-prov"),
                patch: ChatPatch {
                    chat_id: ChatId::from("c1"),
                    from_revision: 6,
                    to_revision: 7,
                    ops: Vec::new(),
                },
            }),
        });

        assert_eq!(g1.len(), 1);
        assert!(g2.is_empty());

        let resync_req = match &g1[0] {
            SubagentSyncEffect::SendRpc { req_id, .. } => *req_id,
            other => panic!("unexpected effect: {other:?}"),
        };

        let _ = engine.step(SubagentSyncInput::AttachResponse {
            req_id: resync_req,
            result: SyncRpcResult::ok(Box::new(make_subagent_snap(
                "sub-prov",
                7,
                2,
                vec![make_item("s2", "two")],
                3,
            ))),
        });

        // Start older-page load, then rebind subagent mid-flight -> returning page is rejected!
        let page_effs = engine.step(SubagentSyncInput::UserLoadOlder);

        let page_req = match &page_effs[0] {
            SubagentSyncEffect::SendRpc { req_id, .. } => *req_id,
            other => panic!("unexpected effect: {other:?}"),
        };

        let _ = engine.step(SubagentSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::SubagentRebound {
                chat_id: ChatId::from("c1"),
                old_id: SubagentId::from("sub-prov"),
                new_id: SubagentId::from("sub-canon"),
            }),
        });

        assert_eq!(engine.subagent_id().unwrap().as_str(), "sub-canon");

        let stale_page = ChatSnapshot {
            chat_id: ChatId::from("c1"),
            cursor: ViewCursor {
                revision: 7,
                start_index: 0,
                end_index: 2,
                total_items: 3,
            },
            items: vec![make_item("s0", "zero"), make_item("s1", "one")],
            slots: ViewSlots::default(),
        };

        let page_resp = engine.step(SubagentSyncInput::LoadPageResponse {
            req_id: page_req,
            result: SyncRpcResult::ok(Box::new(stale_page)),
        });
        assert!(page_resp.is_empty());
        assert_eq!(engine.replica().unwrap().cursor().start_index, 2);

        // Reconnect triggers automatic re-attach under canonical subagent ID.
        let reconnect = engine.step(SubagentSyncInput::ConnectionStateChanged {
            state: online_state(),
        });

        assert!(reconnect.iter().any(|eff| matches!(
            eff,
            SubagentSyncEffect::SendRpc { command, .. }
                if matches!(command.as_ref(), RemoteCommand::SubagentAttach { subagent_id, .. } if subagent_id.as_str() == "sub-canon")
        )));
    }

    #[test]
    fn background_task_recovers_on_reconnect_and_event_bus_lag_and_applies_deltas() {
        let mut engine = BackgroundTaskSyncEngine::new();

        let open = engine.step(BackgroundTaskSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c1"),
            task_id: BackgroundTaskId::from("t1"),
            conn_state: ClientConnectionState::Offline,
        });

        assert!(!engine.is_loading());
        assert_eq!(engine.error_message(), Some("Host is currently offline."));
        assert_eq!(open.len(), 1);

        // Reconnecting automatically attaches!
        let reconnect = engine.step(BackgroundTaskSyncInput::ConnectionStateChanged {
            state: online_state(),
        });

        let req_id = reconnect
            .iter()
            .find_map(|eff| match eff {
                BackgroundTaskSyncEffect::SendRpc { req_id, .. } => Some(*req_id),
                _ => None,
            })
            .expect("should attach background task on Online");

        let snap = BackgroundTaskOutputSnapshot {
            chat_id: ChatId::from("c1"),
            task_id: BackgroundTaskId::from("t1"),
            summary: BackgroundTask {
                task_id: BackgroundTaskId::from("t1"),
                group_id: "g1".to_string(),
                turn: 1,
                task_type: BackgroundTaskType::Command,
                label: "cargo test".to_string(),
                command: Some("cargo test".to_string()),
                cwd: None,
                status: BackgroundTaskStatus::Running,
                started_at_ms: 100,
                settled_at_ms: None,
                duration_ms: None,
                exit_code: None,
                progress: None,
                summary: None,
                error: None,
                output_preview: None,
                output_file: None,
                resource_links: None,
                parent_tool_call_id: None,
                parent_subagent_id: None,
                can_stop: Some(true),
                has_output: Some(true),
                is_daemon: None,
            },
            chunks: vec![BackgroundTaskOutputChunk {
                text: "line 1\n".to_string(),
                channel: None,
                at_ms: Some(100),
                gap_before: None,
            }],
            truncated: false,
            streaming: true,
            can_refresh: Some(true),
        };

        let _ = engine.step(BackgroundTaskSyncInput::AttachResponse {
            req_id,
            result: SyncRpcResult::ok(Box::new(snap)),
        });
        assert!(!engine.is_loading());
        assert_eq!(engine.snapshot().unwrap().chunks.len(), 1);

        // Delta appends cleanly.
        let delta_effs = engine.step(BackgroundTaskSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::BackgroundTaskOutput {
                chat_id: ChatId::from("c1"),
                delta: Box::new(BackgroundTaskOutputDelta {
                    chat_id: ChatId::from("c1"),
                    task_id: BackgroundTaskId::from("t1"),
                    summary: None,
                    chunks: vec![BackgroundTaskOutputChunk {
                        text: "line 2\n".to_string(),
                        channel: None,
                        at_ms: Some(200),
                        gap_before: None,
                    }],
                    replace: None,
                    truncated: None,
                    streaming: Some(false),
                }),
            }),
        });

        assert_eq!(delta_effs.len(), 1);
        assert_eq!(engine.snapshot().unwrap().chunks.len(), 2);
        assert!(!engine.snapshot().unwrap().streaming);

        // EventBusLagged triggers singleflight re-attach!
        let lag1 = engine.step(BackgroundTaskSyncInput::EventBusLagged);
        let lag2 = engine.step(BackgroundTaskSyncInput::EventBusLagged);
        assert_eq!(lag1.len(), 1);
        assert!(lag2.is_empty());

        // Close detaches background task.
        let close = engine.step(BackgroundTaskSyncInput::Close);

        assert!(close.iter().any(|eff| matches!(
            eff,
            BackgroundTaskSyncEffect::SendFireAndForget { command, .. }
                if matches!(command.as_ref(), RemoteCommand::BackgroundTaskDetach { .. })
        )));
    }

    #[test]
    fn subagent_event_bus_lag_summary_update_and_close_detach() {
        let mut engine = SubagentSyncEngine::default();

        let _ = engine.step(SubagentSyncInput::Open {
            host_id: DeviceId::from("h1"),
            chat_id: ChatId::from("c1"),
            subagent_id: SubagentId::from("sub-1"),
            conn_state: ClientConnectionState::Offline,
        });

        assert_eq!(engine.error_message(), Some("Host is currently offline."));

        let online = engine.step(SubagentSyncInput::ConnectionStateChanged {
            state: online_state(),
        });

        let req_id = online
            .iter()
            .find_map(|eff| match eff {
                SubagentSyncEffect::SendRpc { req_id, .. } => Some(*req_id),
                _ => None,
            })
            .unwrap();

        let _ = engine.step(SubagentSyncInput::AttachResponse {
            req_id,
            result: SyncRpcResult::ok(Box::new(make_subagent_snap(
                "sub-1",
                1,
                0,
                vec![make_item("s0", "zero")],
                1,
            ))),
        });

        let mut updated_summary = engine.summary().unwrap().clone();
        updated_summary.label = "Done".to_string();
        updated_summary.status = SubagentStatus::Completed;

        let sum_effs = engine.step(SubagentSyncInput::IncomingEvent {
            event: Box::new(RemoteEvent::SubagentSummaryUpdated {
                chat_id: ChatId::from("c1"),
                summary: Box::new(updated_summary),
            }),
        });
        assert_eq!(sum_effs, vec![SubagentSyncEffect::EmitRenderState]);
        assert_eq!(engine.summary().unwrap().label, "Done");

        let lag1 = engine.step(SubagentSyncInput::EventBusLagged);
        let lag2 = engine.step(SubagentSyncInput::EventBusLagged);
        assert_eq!(lag1.len(), 1);
        assert!(lag2.is_empty());

        let close = engine.step(SubagentSyncInput::Close);

        assert!(close.iter().any(|eff| matches!(
            eff,
            SubagentSyncEffect::SendFireAndForget { command, .. }
                if matches!(command.as_ref(), RemoteCommand::SubagentDetach { .. })
        )));
    }
}
