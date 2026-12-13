//! Incoming connection handshakes (pairing and Noise encrypted channels) and live stream forwarders.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use nmd_protocol::chat::{BackgroundTaskOutputDelta, ChatPatch, SubagentStreamEvent};
use nmd_protocol::id::{BackgroundTaskId, ChatId, SubagentId};
use nmd_protocol::remote::{
    RemoteClientHello, RemoteConnectionPath, RemoteControlMessage, RemoteEvent,
};
use nmd_remote_core::{NoiseHandshake, PrefaceKind, derive_device_id, encode_public_key_b64};
use nmd_runtime::app_runtime::AppRuntime;
use nmd_storage::records::{RemoteDeviceHandshakeUpdate, StoredRemotePairedDevice};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use super::config::sanitize_device_name;
use super::{ConnectedClient, PendingBlobUpload, RemoteHostService, now_ms};
use crate::ws_channel::{
    ChannelInbound, EncryptedChannel, HostSocket, WS_CLOSE_DEVICE_REVOKED,
    spawn_host_encrypted_channel,
};

impl RemoteHostService {
    pub(super) async fn handle_incoming_socket(
        &self,
        mut sock: HostSocket,
        path: RemoteConnectionPath,
    ) {
        let negotiated = match sock.negotiate_preface().await {
            Ok(pref) => pref,
            Err(err) => {
                debug!(error = %err, "host preface negotiation failed");

                return;
            }
        };

        match negotiated.kind {
            PrefaceKind::Pairing => {
                self.handle_pairing_handshake(sock, &negotiated.prologue)
                    .await;
            }
            PrefaceKind::Channel => {
                self.handle_channel_handshake(sock, &negotiated.prologue, path)
                    .await;
            }
            PrefaceKind::Rejected => {}
        }
    }

    pub(super) async fn handle_pairing_handshake(&self, mut sock: HostSocket, prologue: &[u8]) {
        let Some(psk) = self.inner.pairing.lock().current_psk() else {
            let _ = sock.send_close(4401, "no active pairing").await;

            return;
        };

        let mut handshake =
            match NoiseHandshake::responder_ikpsk1(&self.inner.host_key, &psk, prologue) {
                Ok(hs) => hs,
                Err(err) => {
                    warn!(error = %err, "failed to build IKpsk1 responder");

                    return;
                }
            };

        let msg1 = match timeout(Duration::from_secs(10), sock.read_binary_msg(true)).await {
            Ok(Ok(bytes)) => bytes,
            _ => return,
        };

        let hello_raw = match handshake.read_message(&msg1) {
            Ok(raw) => raw,
            Err(_) => {
                self.inner.pairing.lock().record_failure();

                let _ = sock.send_close(4401, "pairing failed").await;

                return;
            }
        };

        let client_hello: RemoteClientHello = match serde_json::from_slice(&hello_raw) {
            Ok(hello) => hello,
            Err(_) => {
                self.inner.pairing.lock().record_failure();

                return;
            }
        };

        let Ok(client_pub) = handshake.remote_static_public() else {
            return;
        };

        let device_id = derive_device_id(&client_pub);
        let now = now_ms();

        let record = StoredRemotePairedDevice {
            device_id: device_id.clone(),
            public_key_b64: encode_public_key_b64(&client_pub),
            name: sanitize_device_name(&client_hello.device_name),
            platform: client_hello.platform,
            app_version: client_hello.app_version,
            paired_at_ms: now,
            last_seen_at_ms: now,
            last_hello_ms: client_hello.hello_ms,
            push_endpoint: None,
            push_token: None,
            push_environment: None,
            push_key_enc: None,
            push_kinds: Vec::new(),
        };

        if let Err(err) = self
            .inner
            .runtime
            .db()
            .write(move |db| db.upsert_remote_paired_device(&record))
            .await
        {
            warn!(error = %err, "failed to save paired device");

            return;
        }

        let host_hello = self.build_host_hello().await;

        let Ok(hello_json) = serde_json::to_vec(&host_hello) else {
            return;
        };

        let Ok(msg2) = handshake.write_message(&hello_json) else {
            return;
        };

        if sock.send_binary(msg2).await.is_err() {
            return;
        }

        self.inner.pairing.lock().consume_success();

        let _ = sock.send_close(1000, "paired").await;

        info!(device = %device_id.as_str(), "paired remote device");
    }

    pub(super) async fn handle_channel_handshake(
        &self,
        mut sock: HostSocket,
        prologue: &[u8],
        path: RemoteConnectionPath,
    ) {
        let mut handshake = match NoiseHandshake::responder_ik(&self.inner.host_key, prologue) {
            Ok(hs) => hs,
            Err(_) => return,
        };

        let msg1 = match timeout(Duration::from_secs(10), sock.read_binary_msg(true)).await {
            Ok(Ok(bytes)) => bytes,
            _ => return,
        };

        let hello_raw = match handshake.read_message(&msg1) {
            Ok(raw) => raw,
            Err(_) => {
                let _ = sock
                    .send_close(WS_CLOSE_DEVICE_REVOKED, "unauthorized")
                    .await;

                return;
            }
        };

        let Ok(client_pub) = handshake.remote_static_public() else {
            return;
        };

        let pub_b64 = encode_public_key_b64(&client_pub);

        let paired = self
            .inner
            .runtime
            .db()
            .read(move |db| db.find_remote_paired_device_by_public_key(&pub_b64))
            .await
            .ok()
            .flatten();

        let Some(paired) = paired else {
            let _ = sock
                .send_close(WS_CLOSE_DEVICE_REVOKED, "device not paired")
                .await;

            return;
        };

        let client_hello: RemoteClientHello = match serde_json::from_slice(&hello_raw) {
            Ok(hello) => hello,
            Err(_) => {
                let _ = sock.send_close(1002, "invalid client hello").await;

                return;
            }
        };

        if client_hello.hello_ms <= paired.last_hello_ms {
            warn!(
                device = %paired.device_id.as_str(),
                offered = client_hello.hello_ms,
                last = paired.last_hello_ms,
                "rejected replayed remote client hello"
            );

            let _ = sock.send_close(1002, "stale hello_ms").await;

            return;
        }

        let handshake_update = RemoteDeviceHandshakeUpdate {
            device_id: paired.device_id.clone(),
            name: sanitize_device_name(&client_hello.device_name),
            platform: client_hello.platform,
            app_version: client_hello.app_version,
            last_seen_at_ms: now_ms(),
            last_hello_ms: client_hello.hello_ms,
        };

        let accepted = self
            .inner
            .runtime
            .db()
            .write(move |db| db.update_remote_paired_device_handshake(&handshake_update))
            .await;

        match accepted {
            Ok(true) => {}
            Ok(false) => {
                warn!(
                    device = %paired.device_id.as_str(),
                    offered = client_hello.hello_ms,
                    "rejected concurrent or replayed remote client hello"
                );

                let _ = sock.send_close(1002, "stale hello_ms").await;

                return;
            }
            Err(err) => {
                warn!(
                    device = %paired.device_id.as_str(),
                    error = %err,
                    "failed persisting remote client hello"
                );

                let _ = sock.send_close(1011, "handshake persistence error").await;

                return;
            }
        }

        let host_hello = self.build_host_hello().await;

        let Ok(hello_json) = serde_json::to_vec(&host_hello) else {
            return;
        };

        let Ok(msg2) = handshake.write_message(&hello_json) else {
            return;
        };

        if sock.send_binary(msg2).await.is_err() {
            return;
        }

        let Ok(transport) = handshake.into_transport() else {
            return;
        };

        let (channel, mut rx) = spawn_host_encrypted_channel(sock, transport);

        let conn_id = self.inner.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let device_id = paired.device_id;

        {
            let mut clients = self.inner.clients.lock();

            clients
                .entry(device_id.clone())
                .or_default()
                .push(ConnectedClient {
                    conn_id,
                    path,
                    channel: channel.clone(),
                });
        }

        // Send initial host readiness snapshot immediately after handshake.
        let ready = RemoteControlMessage::Event {
            event: Box::new(RemoteEvent::HostReady {
                info: Box::new(self.build_host_info().await),
            }),
        };

        let _ = channel.send_control(&ready);

        // Per-connection subscription handles and pending binary uploads.
        let mut attached_chats: HashMap<ChatId, JoinHandle<()>> = HashMap::new();
        let mut attached_subagents: HashMap<(ChatId, SubagentId), JoinHandle<()>> = HashMap::new();

        let mut attached_bgtasks: HashMap<(ChatId, BackgroundTaskId), JoinHandle<()>> =
            HashMap::new();

        let mut pending_uploads: HashMap<u64, PendingBlobUpload> = HashMap::new();

        while let Some(inbound) = rx.recv().await {
            match inbound {
                ChannelInbound::Control(msg) => {
                    if let RemoteControlMessage::Request { id, command } = *msg {
                        let response = self
                            .handle_rpc_command(
                                &device_id,
                                &channel,
                                *command,
                                &mut attached_chats,
                                &mut attached_subagents,
                                &mut attached_bgtasks,
                                &mut pending_uploads,
                            )
                            .await;

                        let reply = RemoteControlMessage::Response {
                            id,
                            result: response,
                        };

                        let _ = channel.send_control_async(&reply).await;
                    }
                }
                ChannelInbound::Binary { transfer_id, bytes } => {
                    if let Some(meta) = pending_uploads.remove(&transfer_id) {
                        self.finish_blob_upload(meta, bytes).await;
                    }
                }
                ChannelInbound::Closed(_) => break,
            }
        }

        for (_, task) in attached_chats {
            task.abort();
        }

        for (_, task) in attached_subagents {
            task.abort();
        }

        for (_, task) in attached_bgtasks {
            task.abort();
        }

        {
            let mut clients = self.inner.clients.lock();

            if let Some(list) = clients.get_mut(&device_id) {
                list.retain(|entry| entry.conn_id != conn_id);

                if list.is_empty() {
                    clients.remove(&device_id);
                }
            }
        }
    }
}

pub(super) async fn send_remote_event(channel: &EncryptedChannel, event: RemoteEvent) -> bool {
    let msg = RemoteControlMessage::Event {
        event: Box::new(event),
    };

    channel.send_control_async(&msg).await.is_ok()
}

pub(super) fn spawn_chat_patch_forwarder(
    channel: EncryptedChannel,
    mut patch_rx: broadcast::Receiver<ChatPatch>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match patch_rx.recv().await {
                Ok(patch) => {
                    if !send_remote_event(&channel, RemoteEvent::ChatPatch { patch }).await {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

pub(super) fn spawn_subagent_forwarder(
    channel: EncryptedChannel,
    chat_id: ChatId,
    target_subagent_id: SubagentId,
    mut rx: broadcast::Receiver<SubagentStreamEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut active_id = target_subagent_id;

        loop {
            let event = match rx.recv().await {
                Ok(SubagentStreamEvent::Patch { subagent_id, patch })
                    if subagent_id == active_id =>
                {
                    RemoteEvent::SubagentPatch {
                        chat_id: chat_id.clone(),
                        subagent_id,
                        patch,
                    }
                }
                Ok(SubagentStreamEvent::SummaryUpdated(summary))
                    if summary.subagent_id == active_id =>
                {
                    RemoteEvent::SubagentSummaryUpdated {
                        chat_id: chat_id.clone(),
                        summary,
                    }
                }
                Ok(SubagentStreamEvent::Rebound {
                    from_subagent_id,
                    to_subagent_id,
                }) if from_subagent_id == active_id => {
                    active_id = to_subagent_id.clone();

                    RemoteEvent::SubagentRebound {
                        chat_id: chat_id.clone(),
                        old_id: from_subagent_id,
                        new_id: to_subagent_id,
                    }
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            };

            if !send_remote_event(&channel, event).await {
                break;
            }
        }
    })
}

pub(super) fn spawn_bgtask_poller(
    runtime: Arc<AppRuntime>,
    channel: EncryptedChannel,
    chat_id: ChatId,
    task_id: BackgroundTaskId,
    mut last_len: usize,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            sleep(Duration::from_millis(750)).await;

            let Ok(Some(snap)) = runtime
                .load_background_task_output(&chat_id, &task_id)
                .await
            else {
                break;
            };

            let current_len: usize = snap.chunks.iter().map(|c| c.text.len()).sum();

            if current_len != last_len || !snap.streaming {
                last_len = current_len;

                let delta = BackgroundTaskOutputDelta {
                    chat_id: chat_id.clone(),
                    task_id: task_id.clone(),
                    summary: Some(snap.summary),
                    chunks: snap.chunks,
                    truncated: Some(snap.truncated),
                    streaming: Some(snap.streaming),
                    replace: Some(true),
                };

                if !send_remote_event(
                    &channel,
                    RemoteEvent::BackgroundTaskOutput {
                        chat_id: chat_id.clone(),
                        delta: Box::new(delta),
                    },
                )
                .await
                {
                    break;
                }
            }

            if !snap.streaming {
                break;
            }
        }
    })
}
