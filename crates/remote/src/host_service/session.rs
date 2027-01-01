//! Incoming connection handshakes (pairing and Noise encrypted channels) and live stream forwarders.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nmd_base::id::{BackgroundTaskId, ChatId, DeviceId, SubagentId};
use nmd_chat::SubagentStreamHandle;
use nmd_chat::runtime::ChatRuntime;
use nmd_protocol::chat::{BackgroundTaskOutputDelta, ChatDelta, SubagentStreamEvent};
use nmd_remote_core::protocol::{
    REMOTE_CAP_DUPLEX_V1, RemoteCapabilityScopes, RemoteClientHello, RemoteConnectionPath,
    RemoteControlMessage, RemoteDirectPairOutcome, RemoteEvent, RemoteHostOffer, RemotePairingMode,
};
use nmd_remote_core::transport_policy::{
    HANDSHAKE_TIMEOUT_MS, WS_CLOSE_DEVICE_REVOKED, WS_CLOSE_PAIRING_FAILED,
};
use nmd_remote_core::{
    NoiseHandshake, NoiseTransport, PrefaceType, derive_device_id, encode_public_key_b64,
};
use nmd_storage::records::{
    RemoteDeviceHandshakeUpdate, StoredRemoteOutboundPeer, StoredRemotePairedDevice,
};
use parking_lot::Mutex;
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use crate::host_service::config::sanitize_device_name;
use crate::host_service::rpc::RpcSessionState;
use crate::host_service::{ConnectedClient, PairingApprovalRequest, RemoteHostService, now_ms};
use crate::utils::OUTBOUND_RELAY_KEY_AAD;
use crate::ws_channel::{ChannelInbound, EncryptedChannel, HostSocket, spawn_encrypted_socket};

const PAIRING_APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
const DIRECT_PAIR_RATE_WINDOW_MS: u64 = 60_000;
const DIRECT_PAIR_MAX_ATTEMPTS_PER_WINDOW: usize = 5;

struct DirectPairInFlightGuard {
    host: RemoteHostService,
}

impl Drop for DirectPairInFlightGuard {
    fn drop(&mut self) {
        self.host.inner.direct_pair.lock().in_flight = false;
    }
}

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

        match negotiated.ty {
            PrefaceType::Pairing => {
                self.handle_pairing_handshake(sock, &negotiated.prologue)
                    .await;
            }
            PrefaceType::DirectPairing => {
                self.handle_direct_pairing_handshake(sock, &negotiated.prologue)
                    .await;
            }
            PrefaceType::Channel => {
                self.handle_channel_handshake(sock, &negotiated.prologue, path)
                    .await;
            }
            PrefaceType::Rejected => {}
        }
    }

    pub(super) async fn handle_pairing_handshake(&self, mut sock: HostSocket, prologue: &[u8]) {
        let Some((psk, pairing_mode)) = self.inner.pairing.lock().current_session() else {
            let _ = sock
                .send_close(WS_CLOSE_PAIRING_FAILED, "no active pairing")
                .await;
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

        let msg1 = match timeout(
            Duration::from_millis(HANDSHAKE_TIMEOUT_MS),
            sock.read_binary_msg(true),
        )
        .await
        {
            Ok(Ok(bytes)) => bytes,
            _ => return,
        };

        let hello_raw = match handshake.read_message(&msg1) {
            Ok(raw) => raw,
            Err(_) => {
                self.inner.pairing.lock().record_failure();
                let _ = sock
                    .send_close(WS_CLOSE_PAIRING_FAILED, "pairing failed")
                    .await;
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
        let client_pub_b64 = encode_public_key_b64(&client_pub);
        let device_name = sanitize_device_name(&client_hello.device_name);

        // Cryptographically bind the initiator's mutual host offer to its authenticated Noise key.
        let mutual_offer = match (pairing_mode, client_hello.host_offer.as_ref()) {
            (RemotePairingMode::Mutual, Some(offer)) if offer.host_id == device_id => Some(offer),
            _ => None,
        };

        // When an interactive approver is installed on desktop, require host confirmation with
        // the 6-digit SAS code before accepting mutual computer-to-computer pairing.
        let approver = if mutual_offer.is_some() {
            self.inner.pairing_approver.lock().clone()
        } else {
            None
        };

        if let Some(approver) = approver {
            let sas_code = handshake.pairing_sas_code();
            let (resp_tx, resp_rx) = oneshot::channel();

            let req = PairingApprovalRequest {
                device_id: device_id.clone(),
                device_name: device_name.clone(),
                platform: client_hello.platform,
                sas_code,
                mutual: true,
                respond: resp_tx,
            };

            let approved = if approver.send(req).await.is_ok() {
                timeout(PAIRING_APPROVAL_TIMEOUT, resp_rx)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(false)
            } else {
                false
            };

            if !approved {
                let _ = sock
                    .send_close(WS_CLOSE_PAIRING_FAILED, "pairing rejected")
                    .await;
                return;
            }
        }

        let mutual_accepted = match self
            .persist_paired_device_and_mutual_peer(
                &device_id,
                &client_pub_b64,
                &device_name,
                &client_hello,
                mutual_offer,
            )
            .await
        {
            Ok(mutual) => mutual,
            Err(err) => {
                warn!(error = %err, "failed to save paired device");
                return;
            }
        };

        let host_hello = self.build_host_hello(mutual_accepted).await;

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

        if mutual_accepted {
            let _ = self.inner.mutual_peer_tx.send(device_id.clone());
        }

        info!(device = %device_id.as_str(), mutual = mutual_accepted, "paired remote device");
    }

    pub(super) async fn handle_direct_pairing_handshake(
        &self,
        mut sock: HostSocket,
        prologue: &[u8],
    ) {
        // Direct pairing requires an interactive desktop approval UI so unattended hosts cannot
        // silently accept new peers without human SAS verification.
        let Some(approver) = self.inner.pairing_approver.lock().clone() else {
            let _ = sock
                .send_close(WS_CLOSE_PAIRING_FAILED, "direct pairing unavailable")
                .await;
            return;
        };

        let guard_result: Result<DirectPairInFlightGuard, &'static str> = {
            let mut state = self.inner.direct_pair.lock();
            let now = now_ms();

            while let Some(&ts) = state.recent_attempts_ms.front() {
                if now.saturating_sub(ts) > DIRECT_PAIR_RATE_WINDOW_MS {
                    state.recent_attempts_ms.pop_front();
                } else {
                    break;
                }
            }

            if state.in_flight {
                Err("pairing already in progress")
            } else if state.recent_attempts_ms.len() >= DIRECT_PAIR_MAX_ATTEMPTS_PER_WINDOW {
                Err("too many pairing attempts")
            } else {
                state.recent_attempts_ms.push_back(now);
                state.in_flight = true;

                Ok(DirectPairInFlightGuard { host: self.clone() })
            }
        };

        let _in_flight_guard = match guard_result {
            Ok(guard) => guard,
            Err(reason) => {
                let _ = sock.send_close(WS_CLOSE_PAIRING_FAILED, reason).await;
                return;
            }
        };

        let mut handshake = match NoiseHandshake::responder_xx(&self.inner.host_key, prologue) {
            Ok(hs) => hs,
            Err(err) => {
                warn!(error = %err, "failed to build XX responder");
                return;
            }
        };

        // Message 1: -> e
        let msg1 = match timeout(
            Duration::from_millis(HANDSHAKE_TIMEOUT_MS),
            sock.read_binary_msg(true),
        )
        .await
        {
            Ok(Ok(bytes)) => bytes,
            _ => return,
        };

        if handshake.read_message(&msg1).is_err() {
            let _ = sock
                .send_close(WS_CLOSE_PAIRING_FAILED, "direct pairing failed")
                .await;
            return;
        }

        // Message 2: <- e, ee, s, es (empty payload; host hello is only revealed after approval).
        let Ok(msg2) = handshake.write_message(&[]) else {
            return;
        };

        if sock.send_binary(msg2).await.is_err() {
            return;
        }

        // Message 3: -> s, se (encrypted client static key + RemoteClientHello with host_offer).
        let msg3 = match timeout(
            Duration::from_millis(HANDSHAKE_TIMEOUT_MS),
            sock.read_binary_msg(true),
        )
        .await
        {
            Ok(Ok(bytes)) => bytes,
            _ => return,
        };

        let hello_raw = match handshake.read_message(&msg3) {
            Ok(raw) => raw,
            Err(_) => {
                let _ = sock
                    .send_close(WS_CLOSE_PAIRING_FAILED, "direct pairing failed")
                    .await;
                return;
            }
        };

        let client_hello: RemoteClientHello = match serde_json::from_slice(&hello_raw) {
            Ok(hello) => hello,
            Err(_) => {
                let _ = sock
                    .send_close(WS_CLOSE_PAIRING_FAILED, "invalid pairing hello")
                    .await;
                return;
            }
        };

        let Ok(client_pub) = handshake.remote_static_public() else {
            return;
        };

        let device_id = derive_device_id(&client_pub);
        let client_pub_b64 = encode_public_key_b64(&client_pub);
        let device_name = sanitize_device_name(&client_hello.device_name);

        // Require a mutual host offer cryptographically bound to the authenticated client key.
        let Some(offer) = client_hello
            .host_offer
            .as_ref()
            .filter(|offer| offer.host_id == device_id)
        else {
            let _ = sock
                .send_close(WS_CLOSE_PAIRING_FAILED, "missing mutual host offer")
                .await;
            return;
        };

        let sas_code = handshake.pairing_sas_code();

        let Ok(mut transport) = handshake.into_transport() else {
            return;
        };

        let (resp_tx, resp_rx) = oneshot::channel();

        let req = PairingApprovalRequest {
            device_id: device_id.clone(),
            device_name: device_name.clone(),
            platform: client_hello.platform,
            sas_code,
            mutual: true,
            respond: resp_tx,
        };

        if approver.send(req).await.is_err() {
            let _ = send_direct_pair_outcome(
                &mut sock,
                &mut transport,
                &RemoteDirectPairOutcome {
                    accepted: false,
                    host_hello: None,
                    reason: Some("host approval unavailable".to_string()),
                },
            )
            .await;

            let _ = sock
                .send_close(WS_CLOSE_PAIRING_FAILED, "pairing unavailable")
                .await;

            return;
        }

        // Wait for local user approval while also releasing promptly if the initiator disconnects.
        let approved = tokio::select! {
            decision = timeout(PAIRING_APPROVAL_TIMEOUT, resp_rx) => {
                decision.ok().and_then(Result::ok).unwrap_or(false)
            }
            _ = sock.read_binary_msg(true) => false,
        };

        if !approved {
            let _ = send_direct_pair_outcome(
                &mut sock,
                &mut transport,
                &RemoteDirectPairOutcome {
                    accepted: false,
                    host_hello: None,
                    reason: Some("pairing rejected".to_string()),
                },
            )
            .await;

            let _ = sock
                .send_close(WS_CLOSE_PAIRING_FAILED, "pairing rejected")
                .await;

            return;
        }

        if let Err(err) = self
            .persist_paired_device_and_mutual_peer(
                &device_id,
                &client_pub_b64,
                &device_name,
                &client_hello,
                Some(offer),
            )
            .await
        {
            warn!(error = %err, "failed to save directly paired device");

            let _ = send_direct_pair_outcome(
                &mut sock,
                &mut transport,
                &RemoteDirectPairOutcome {
                    accepted: false,
                    host_hello: None,
                    reason: Some("failed saving pairing".to_string()),
                },
            )
            .await;

            let _ = sock
                .send_close(WS_CLOSE_PAIRING_FAILED, "storage error")
                .await;

            return;
        }

        let host_hello = self.build_host_hello(true).await;

        let outcome = RemoteDirectPairOutcome {
            accepted: true,
            host_hello: Some(host_hello),
            reason: None,
        };

        if send_direct_pair_outcome(&mut sock, &mut transport, &outcome)
            .await
            .is_err()
        {
            return;
        }

        let _ = sock.send_close(1000, "paired").await;
        let _ = self.inner.mutual_peer_tx.send(device_id.clone());

        info!(device = %device_id.as_str(), "directly paired mutual remote computer");
    }

    async fn persist_paired_device_and_mutual_peer(
        &self,
        device_id: &DeviceId,
        client_pub_b64: &str,
        device_name: &str,
        client_hello: &RemoteClientHello,
        mutual_offer: Option<&RemoteHostOffer>,
    ) -> Result<bool, String> {
        let now = now_ms();

        let record = StoredRemotePairedDevice {
            device_id: device_id.clone(),
            public_key_b64: client_pub_b64.to_string(),
            name: device_name.to_string(),
            platform: client_hello.platform,
            app_version: client_hello.app_version.clone(),
            paired_at_ms: now,
            last_seen_at_ms: now,
            last_hello_ms: client_hello.hello_ms,
            push_endpoint: None,
            push_token: None,
            push_environment: None,
            push_key_enc: None,
            push_types: Vec::new(),
            scopes: RemoteCapabilityScopes::personal_default(),
        };

        let outbound_peer = if let Some(offer) = mutual_offer {
            let (relay_url, relay_fallback_urls, relay_access_key_enc) = match offer.relay.as_ref()
            {
                Some(relay) if !relay.url.trim().is_empty() => {
                    let enc = self
                        .inner
                        .runtime
                        .cipher()
                        .encrypt_with_aad(&relay.access_key, OUTBOUND_RELAY_KEY_AAD)
                        .map_err(|err| format!("failed encrypting mutual peer relay key: {err}"))?;

                    (
                        Some(relay.url.clone()),
                        relay.fallback_urls.clone(),
                        Some(enc),
                    )
                }
                _ => (None, Vec::new(), None),
            };

            Some(StoredRemoteOutboundPeer {
                host_id: offer.host_id.clone(),
                host_public_key_b64: client_pub_b64.to_string(),
                host_name: sanitize_device_name(&offer.host_name),
                platform: offer.platform,
                app_version: offer.app_version.clone(),
                lan_addresses: offer.lan_addresses.clone(),
                lan_wt_cert_hashes: offer.lan_wt_cert_hashes.clone(),
                lan_wss_urls: offer.lan_wss_urls.clone(),
                relay_url,
                relay_fallback_urls,
                relay_access_key_enc,
                paired_at_ms: now,
                last_connected_at_ms: now,
                last_sent_hello_ms: 0,
            })
        } else {
            None
        };

        let mutual_accepted = outbound_peer.is_some();

        self.inner
            .runtime
            .db()
            .write(move |db| {
                db.transaction(|tx| {
                    tx.upsert_remote_paired_device(&record)?;
                    if let Some(peer) = outbound_peer.as_ref() {
                        tx.upsert_remote_outbound_peer(peer)?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|err| err.to_string())?;

        Ok(mutual_accepted)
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

        let msg1 = match timeout(
            Duration::from_millis(HANDSHAKE_TIMEOUT_MS),
            sock.read_binary_msg(true),
        )
        .await
        {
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

        let client_name = sanitize_device_name(&client_hello.device_name);
        let client_platform = client_hello.platform;
        let client_duplex = client_hello
            .capabilities
            .iter()
            .any(|cap| cap == REMOTE_CAP_DUPLEX_V1);

        let handshake_update = RemoteDeviceHandshakeUpdate {
            device_id: paired.device_id.clone(),
            name: client_name.clone(),
            platform: client_platform,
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

        let host_hello = self.build_host_hello(false).await;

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

        let (channel, mut rx) = spawn_encrypted_socket(sock, transport);
        let conn_id = self.inner.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let device_id = paired.device_id;
        let scopes = Arc::new(AtomicU32::new(paired.scopes.bits()));
        let duplex_waiters = Arc::new(Mutex::new(HashMap::new()));

        {
            let mut clients = self.inner.clients.lock();

            clients
                .entry(device_id.clone())
                .or_default()
                .push(ConnectedClient {
                    conn_id,
                    name: client_name,
                    platform: client_platform,
                    path,
                    channel: channel.clone(),
                    scopes: Arc::clone(&scopes),
                    duplex_enabled: client_duplex,
                    duplex_waiters: Arc::clone(&duplex_waiters),
                });
        }

        self.publish_inbound_connections();

        // Send initial host readiness snapshot immediately after handshake.
        let ready = RemoteControlMessage::Event {
            event: Box::new(RemoteEvent::HostReady {
                info: Box::new(self.build_host_info().await),
            }),
        };
        let _ = channel.send_control(&ready);

        // Per-connection subscription handles, live scopes, and pending binary uploads.
        let mut session = RpcSessionState::new(scopes);

        while let Some(inbound) = rx.recv().await {
            match inbound {
                ChannelInbound::Control(msg) => match *msg {
                    RemoteControlMessage::Request { id, command } => {
                        let response = self
                            .handle_rpc_command(&device_id, &channel, *command, &mut session)
                            .await;

                        let reply = RemoteControlMessage::Response {
                            id,
                            result: response,
                        };
                        let _ = channel.send_control_async(&reply).await;
                    }
                    RemoteControlMessage::Response { id, result } => {
                        if let Some(tx) = duplex_waiters.lock().remove(&id) {
                            let _ = tx.send(result);
                        }
                    }
                    RemoteControlMessage::Event { .. } => {}
                },
                ChannelInbound::Binary { transfer_id, bytes } => {
                    if let Some(meta) = session.pending_uploads.remove(&transfer_id) {
                        self.finish_blob_upload(meta, bytes).await;
                    }
                }
                ChannelInbound::StreamData { stream, bytes } => {
                    self.handle_stream_data(&channel, stream, bytes, &mut session)
                        .await;
                }
                ChannelInbound::StreamControl { stream, bytes } => {
                    self.handle_stream_control(&channel, stream, bytes, &mut session)
                        .await;
                }
                ChannelInbound::StreamWindowUpdate {
                    stream,
                    credit_bytes,
                } => {
                    self.handle_stream_window_update(stream, credit_bytes, &mut session);
                }
                ChannelInbound::StreamClose {
                    stream,
                    code,
                    reason,
                } => {
                    self.handle_stream_close(stream, code, reason, &mut session)
                        .await;
                }
                ChannelInbound::Closed(_) => break,
            }
        }

        session.abort_all();
        duplex_waiters.lock().clear();

        {
            let mut clients = self.inner.clients.lock();

            if let Some(list) = clients.get_mut(&device_id) {
                list.retain(|entry| entry.conn_id != conn_id);
                if list.is_empty() {
                    clients.remove(&device_id);
                }
            }
        }

        self.publish_inbound_connections();
    }
}

pub(super) async fn send_remote_event(channel: &EncryptedChannel, event: RemoteEvent) -> bool {
    let msg = RemoteControlMessage::Event {
        event: Box::new(event),
    };
    channel.send_control_async(&msg).await.is_ok()
}

pub(super) fn spawn_chat_delta_forwarder(
    service: RemoteHostService,
    channel: EncryptedChannel,
    mut delta_rx: broadcast::Receiver<ChatDelta>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match delta_rx.recv().await {
                Ok(mut delta) => {
                    service.enrich_chat_delta_config_options(&mut delta).await;

                    if !send_remote_event(&channel, RemoteEvent::ChatDelta { delta }).await {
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
    mut stream_handle: SubagentStreamHandle,
    mut rx: broadcast::Receiver<SubagentStreamEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut active_id = target_subagent_id;

        loop {
            let event = match rx.recv().await {
                Ok(SubagentStreamEvent::Delta { subagent_id, delta })
                    if subagent_id == active_id =>
                {
                    RemoteEvent::SubagentDelta {
                        chat_id: chat_id.clone(),
                        subagent_id,
                        delta,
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
                    stream_handle.update_subagent_id(to_subagent_id.clone());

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

        drop(stream_handle);
    })
}

pub(super) fn spawn_bgtask_poller(
    runtime: Arc<ChatRuntime>,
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

async fn send_direct_pair_outcome(
    sock: &mut HostSocket,
    transport: &mut NoiseTransport,
    outcome: &RemoteDirectPairOutcome,
) -> Result<(), ()> {
    let plaintext = serde_json::to_vec(outcome).map_err(|_| ())?;
    let ciphertext = transport.encrypt(&plaintext).map_err(|_| ())?;
    sock.send_binary(ciphertext).await.map_err(|_| ())
}
