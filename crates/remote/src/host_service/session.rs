//! Incoming connection handshakes (pairing and Noise encrypted channels) and live stream forwarders.

use std::collections::HashMap;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use nmd_base::id::{BackgroundTaskId, ChatId, DeviceId, SubagentId};
use nmd_chat::SubagentStreamHandle;
use nmd_chat::runtime::ChatRuntime;
use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskOutputChunk, BackgroundTaskOutputDelta, ChatDelta,
    SubagentStreamEvent, ViewOp, ViewSlotDelta,
};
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
use tokio::sync::{Semaphore, broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant as TokioInstant, sleep, sleep_until, timeout};
use tracing::{debug, info, warn};

use crate::host_service::compaction::compact_chat_delta;
use crate::host_service::config::sanitize_device_name;
use crate::host_service::resume::{
    ParkedSession, SESSION_RESUME_TTL, SessionEventSink, generate_session_id,
};
use crate::host_service::rpc::RpcSessionState;
use crate::host_service::{ConnectedClient, RemoteHostService, now_ms};
use crate::utils::OUTBOUND_RELAY_KEY_AAD;
use crate::ws_channel::{ChannelCloseReason, ChannelInbound, HostSocket, spawn_encrypted_socket};

const DIRECT_PAIR_RATE_WINDOW_MS: u64 = 60_000;
const DIRECT_PAIR_MAX_ATTEMPTS_PER_WINDOW: usize = 5;
const MAX_CONCURRENT_READ_RPCS: usize = 8;
const CHAT_DELTA_COALESCE_LAN: Duration = Duration::from_millis(12);
const CHAT_DELTA_COALESCE_RELAY: Duration = Duration::from_millis(45);
const CHAT_DELTA_COALESCE_FLUSH_BYTES: usize = 16 * 1024;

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
        prefetched_init: Option<Vec<u8>>,
    ) {
        let negotiated = match sock
            .read_v4_init_packet_with_prefetched(prefetched_init)
            .await
        {
            Ok(init) => init,
            Err(err) => {
                debug!(error = %err, "host v4 init packet failed");
                return;
            }
        };

        match negotiated.ty {
            PrefaceType::Pairing => {
                self.handle_pairing_handshake(sock, &negotiated.prologue, &negotiated.noise_msg1)
                    .await;
            }
            PrefaceType::DirectPairing => {
                self.handle_direct_pairing_handshake(
                    sock,
                    &negotiated.prologue,
                    &negotiated.noise_msg1,
                )
                .await;
            }
            PrefaceType::Channel => {
                self.handle_channel_handshake(
                    sock,
                    &negotiated.prologue,
                    &negotiated.noise_msg1,
                    path,
                )
                .await;
            }
            PrefaceType::Rejected => {}
        }
    }

    pub(super) async fn handle_pairing_handshake(
        &self,
        mut sock: HostSocket,
        prologue: &[u8],
        msg1: &[u8],
    ) {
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

        let hello_raw = match handshake.read_message(msg1) {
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

        let host_hello = self.build_host_hello(mutual_accepted, None, false).await;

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
        msg1: &[u8],
    ) {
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

        // Message 1: -> e (already included in the combined v4 init packet).
        if handshake.read_message(msg1).is_err() {
            let _ = sock
                .send_close(WS_CLOSE_PAIRING_FAILED, "direct pairing failed")
                .await;
            return;
        }

        // Message 2: <- e, ee, s, es (empty payload; host hello follows in encrypted reply).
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

        let Ok(mut transport) = handshake.into_transport() else {
            return;
        };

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

        let host_hello = self.build_host_hello(true, None, false).await;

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
        msg1: &[u8],
        path: RemoteConnectionPath,
    ) {
        let mut handshake = match NoiseHandshake::responder_ik(&self.inner.host_key, prologue) {
            Ok(hs) => hs,
            Err(_) => return,
        };

        let hello_raw = match handshake.read_message(msg1) {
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

        let client_cursor = client_hello.catalog_cursor;
        let client_resume = client_hello.resume;
        let client_initial_attach = client_hello.initial_attach;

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

        let device_id = paired.device_id;

        // Check whether a parked session for this device can seamlessly resume within its replay window.
        let resumed_parked = if let Some(resume_cursor) = client_resume {
            let parked = self
                .inner
                .parked_sessions
                .lock()
                .remove(&(device_id.clone(), resume_cursor.session_id.clone()));

            match parked {
                Some(entry) if entry.sink.can_resume(resume_cursor.last_acked_seq) => {
                    Some((entry, resume_cursor.last_acked_seq))
                }
                Some(stale) => {
                    stale.shutdown();
                    None
                }
                None => None,
            }
        } else {
            None
        };

        let (session_id, is_resumed) = match &resumed_parked {
            Some((parked, _)) => (parked.session_id.clone(), true),
            None => (generate_session_id(), false),
        };

        let host_hello = self
            .build_host_hello(false, Some(session_id.clone()), is_resumed)
            .await;

        let Ok(hello_json) = serde_json::to_vec(&host_hello) else {
            if let Some((parked, _)) = resumed_parked {
                parked.shutdown();
            }
            return;
        };
        let Ok(msg2) = handshake.write_message(&hello_json) else {
            if let Some((parked, _)) = resumed_parked {
                parked.shutdown();
            }
            return;
        };
        if sock.send_binary(msg2).await.is_err() {
            if let Some((parked, _)) = resumed_parked {
                parked.shutdown();
            }
            return;
        }
        let Ok(transport) = handshake.into_transport() else {
            if let Some((parked, _)) = resumed_parked {
                parked.shutdown();
            }
            return;
        };

        let (channel, mut rx) = spawn_encrypted_socket(sock, transport);
        let conn_id = self.inner.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let scopes = Arc::new(AtomicU32::new(paired.scopes.bits()));
        let duplex_waiters = Arc::new(Mutex::new(HashMap::new()));

        let (event_sink, mut session, did_resume) = match resumed_parked {
            Some((mut parked, last_acked_seq)) => {
                if parked
                    .sink
                    .resume_attach(last_acked_seq, channel.clone())
                    .is_ok()
                {
                    parked
                        .rpc_session
                        .rebind_connection(Arc::clone(&scopes), path);
                    (parked.sink, parked.rpc_session, true)
                } else {
                    parked.shutdown();
                    let sink = Arc::new(SessionEventSink::new(channel.clone()));
                    let rpc = RpcSessionState::new(Arc::clone(&scopes), path, Arc::clone(&sink));
                    (sink, rpc, false)
                }
            }
            None => {
                let sink = Arc::new(SessionEventSink::new(channel.clone()));
                let rpc = RpcSessionState::new(Arc::clone(&scopes), path, Arc::clone(&sink));
                (sink, rpc, false)
            }
        };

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
                    event_sink: Arc::clone(&event_sink),
                    scopes: Arc::clone(&scopes),
                    duplex_enabled: client_duplex,
                    duplex_waiters: Arc::clone(&duplex_waiters),
                });
        }

        self.publish_inbound_connections();

        if !did_resume {
            // Send initial host readiness snapshot or incremental delta immediately after handshake.
            let ready_event = self.build_host_ready_or_delta(client_cursor.as_ref()).await;
            let _ = event_sink.emit_event(ready_event);

            // If client piggybacked an idempotent read-only initial chat attach in msg1, fulfill it
            // in the same first burst to eliminate an extra round trip.
            if let Some(attach) = client_initial_attach
                && let Ok(result) = self
                    .attach_chat_for_session(
                        attach.chat_id.clone(),
                        attach.since_revision,
                        attach.page_size,
                        &mut session,
                    )
                    .await
            {
                let _ = event_sink.emit_event(RemoteEvent::InitialChatAttached {
                    chat_id: attach.chat_id,
                    result: Box::new(result),
                });
            }
        }

        let read_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_READ_RPCS));
        let (session_closed_tx, session_closed_rx) = watch::channel(false);
        let mut close_reason = ChannelCloseReason::Normal;

        while let Some(inbound) = rx.recv().await {
            match inbound {
                ChannelInbound::Control(msg) => match *msg {
                    RemoteControlMessage::Request { id, command } => {
                        let command = *command;

                        if Self::is_concurrent_read_only(&command) {
                            let host = self.clone();
                            let ch = channel.clone();
                            let granted = session.current_scopes();
                            let sem = Arc::clone(&read_sem);
                            let mut closed_rx = session_closed_rx.clone();

                            tokio::spawn(async move {
                                let permit = tokio::select! {
                                    biased;
                                    _ = closed_rx.changed() => return,
                                    permit = sem.acquire_owned() => permit,
                                };

                                let Ok(_permit) = permit else {
                                    return;
                                };

                                let response = tokio::select! {
                                    biased;
                                    _ = closed_rx.changed() => return,
                                    res = host.handle_concurrent_read_rpc(granted, command) => res,
                                };

                                let reply = RemoteControlMessage::Response {
                                    id,
                                    result: response,
                                };
                                let _ = ch.send_response_async(&reply).await;
                            });
                        } else {
                            let response = self
                                .handle_rpc_command(&device_id, &channel, command, &mut session)
                                .await;

                            let reply = RemoteControlMessage::Response {
                                id,
                                result: response,
                            };
                            let _ = channel.send_response_async(&reply).await;
                        }
                    }
                    RemoteControlMessage::Response { id, result } => {
                        if let Some(tx) = duplex_waiters.lock().remove(&id) {
                            let _ = tx.send(result);
                        }
                    }
                    RemoteControlMessage::Event { .. } => {}
                },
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
                ChannelInbound::Closed(reason) => {
                    close_reason = reason;
                    break;
                }
            }
        }

        let _ = session_closed_tx.send(true);
        duplex_waiters.lock().clear();

        let was_active = {
            let mut clients = self.inner.clients.lock();
            let mut found = false;

            if let Some(list) = clients.get_mut(&device_id) {
                let before = list.len();
                list.retain(|entry| entry.conn_id != conn_id);
                found = list.len() < before;
                if list.is_empty() {
                    clients.remove(&device_id);
                }
            }

            found
        };

        self.publish_inbound_connections();

        // Keep subscriptions and replay buffer alive briefly after transient disconnects so a
        // fast reconnect can resume without re-sending HostReady or re-attaching active chats.
        let can_park = was_active
            && !*self.inner.shutdown_tx.borrow()
            && !matches!(close_reason, ChannelCloseReason::DeviceRevoked);

        if can_park {
            event_sink.detach_channel();
            session.abort_transfers_only();

            let park_token = self.inner.next_park_token.fetch_add(1, Ordering::Relaxed);
            let key = (device_id.clone(), session_id.clone());

            let replaced = self.inner.parked_sessions.lock().insert(
                key.clone(),
                ParkedSession {
                    session_id,
                    sink: event_sink,
                    rpc_session: session,
                    park_token,
                },
            );

            if let Some(prev) = replaced {
                prev.shutdown();
            }

            let weak = Arc::downgrade(&self.inner);
            let mut shutdown_rx = self.inner.shutdown_tx.subscribe();

            tokio::spawn(async move {
                tokio::select! {
                    _ = shutdown_rx.changed() => {}

                    _ = sleep(SESSION_RESUME_TTL) => {}
                }

                let Some(inner) = weak.upgrade() else {
                    return;
                };

                let expired = {
                    let mut parked = inner.parked_sessions.lock();

                    if parked
                        .get(&key)
                        .is_some_and(|entry| entry.park_token == park_token)
                    {
                        parked.remove(&key)
                    } else {
                        None
                    }
                };

                if let Some(entry) = expired {
                    entry.shutdown();
                }
            });
        } else {
            event_sink.close();
            session.abort_all();
        }
    }
}

pub(super) fn send_remote_event(sink: &SessionEventSink, event: RemoteEvent) -> bool {
    sink.emit_event(event)
}

fn is_urgent_delta(delta: &ChatDelta) -> bool {
    delta.ops.iter().any(|op| {
        matches!(
            op,
            ViewOp::SetStreaming {
                streaming: false,
                ..
            } | ViewOp::ReplaceSlot {
                slot: ViewSlotDelta::Phase(_)
                    | ViewSlotDelta::PendingPermissions(_)
                    | ViewSlotDelta::PendingQuestions(_)
                    | ViewSlotDelta::PendingUrlElicitations(_)
                    | ViewSlotDelta::LastError(_)
                    | ViewSlotDelta::LatestPlanArtifact(_),
            }
        )
    })
}

fn estimated_delta_text_bytes(delta: &ChatDelta) -> usize {
    delta
        .ops
        .iter()
        .map(|op| match op {
            ViewOp::AppendText { delta, .. } => delta.len(),
            ViewOp::SpliceItems { items, .. } => items.len() * 256,
            _ => 32,
        })
        .sum()
}

/// Attempts to coalesce `incoming` into `acc` when both target the same chat and carry contiguous
/// revisions. Returns `Err(incoming)` when the revisions are non-contiguous so callers flush `acc`
/// first and send `incoming` separately.
fn coalesce_chat_delta(acc: &mut ChatDelta, incoming: ChatDelta) -> Result<(), ChatDelta> {
    if acc.chat_id != incoming.chat_id || acc.to_revision != incoming.from_revision {
        return Err(incoming);
    }

    acc.to_revision = incoming.to_revision;

    for op in incoming.ops {
        match op {
            ViewOp::AppendText { item_id, delta } => {
                if let Some(ViewOp::AppendText {
                    item_id: prev_id,
                    delta: prev_delta,
                }) = acc.ops.last_mut()
                    && *prev_id == item_id
                {
                    prev_delta.push_str(&delta);
                    continue;
                }

                acc.ops.push(ViewOp::AppendText { item_id, delta });
            }
            ViewOp::ReplaceSlot { slot } => {
                if let Some(ViewOp::ReplaceSlot { slot: prev_slot }) = acc.ops.last_mut()
                    && mem::discriminant(prev_slot) == mem::discriminant(&slot)
                {
                    *prev_slot = slot;
                    continue;
                }

                acc.ops.push(ViewOp::ReplaceSlot { slot });
            }
            other => acc.ops.push(other),
        }
    }

    Ok(())
}

pub(super) fn spawn_chat_delta_forwarder(
    service: RemoteHostService,
    sink: Arc<SessionEventSink>,
    mut delta_rx: broadcast::Receiver<ChatDelta>,
    path: RemoteConnectionPath,
) -> JoinHandle<()> {
    let coalesce_window = match path {
        RemoteConnectionPath::Lan => CHAT_DELTA_COALESCE_LAN,
        RemoteConnectionPath::Relay | RemoteConnectionPath::Offline => CHAT_DELTA_COALESCE_RELAY,
    };

    tokio::spawn(async move {
        let mut pending: Option<ChatDelta> = None;
        let mut flush_deadline: Option<TokioInstant> = None;

        loop {
            if let Some(deadline) = flush_deadline {
                tokio::select! {
                    biased;

                    recv = delta_rx.recv() => {
                        match recv {
                            Ok(mut delta) => {
                                service.enrich_chat_delta_config_options(&mut delta).await;
                                compact_chat_delta(&mut delta);
                                let urgent = is_urgent_delta(&delta);

                                if let Some(acc) = pending.as_mut() {
                                    match coalesce_chat_delta(acc, delta) {
                                        Ok(()) => {
                                            if urgent
                                                || estimated_delta_text_bytes(acc)
                                                    >= CHAT_DELTA_COALESCE_FLUSH_BYTES
                                            {
                                                let to_send = pending.take().unwrap();
                                                flush_deadline = None;

                                                if !send_remote_event(
                                                    &sink,
                                                    RemoteEvent::ChatDelta { delta: to_send },
                                                ) {
                                                    break;
                                                }
                                            }
                                        }
                                        Err(next_delta) => {
                                            let prev = pending.take().unwrap();
                                            flush_deadline = None;

                                            if !send_remote_event(
                                                &sink,
                                                RemoteEvent::ChatDelta { delta: prev },
                                            ) {
                                                break;
                                            }

                                            if urgent
                                                || estimated_delta_text_bytes(&next_delta)
                                                    >= CHAT_DELTA_COALESCE_FLUSH_BYTES
                                            {
                                                if !send_remote_event(
                                                    &sink,
                                                    RemoteEvent::ChatDelta { delta: next_delta },
                                                ) {
                                                    break;
                                                }
                                            } else {
                                                pending = Some(next_delta);
                                                flush_deadline =
                                                    Some(TokioInstant::now() + coalesce_window);
                                            }
                                        }
                                    }
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => {
                                if let Some(to_send) = pending.take() {
                                    let _ = send_remote_event(
                                        &sink,
                                        RemoteEvent::ChatDelta { delta: to_send },
                                    );
                                }

                                break;
                            }
                        }
                    }

                    _ = sleep_until(deadline) => {
                        flush_deadline = None;

                        if let Some(to_send) = pending.take()
                            && !send_remote_event(
                                &sink,
                                RemoteEvent::ChatDelta { delta: to_send },
                            )
                        {
                            break;
                        }
                    }
                }
            } else {
                match delta_rx.recv().await {
                    Ok(mut delta) => {
                        service.enrich_chat_delta_config_options(&mut delta).await;
                        compact_chat_delta(&mut delta);

                        if is_urgent_delta(&delta)
                            || estimated_delta_text_bytes(&delta) >= CHAT_DELTA_COALESCE_FLUSH_BYTES
                        {
                            if !send_remote_event(&sink, RemoteEvent::ChatDelta { delta }) {
                                break;
                            }
                        } else {
                            pending = Some(delta);
                            flush_deadline = Some(TokioInstant::now() + coalesce_window);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    })
}

pub(super) fn spawn_subagent_forwarder(
    sink: Arc<SessionEventSink>,
    chat_id: ChatId,
    target_subagent_id: SubagentId,
    mut stream_handle: SubagentStreamHandle,
    mut rx: broadcast::Receiver<SubagentStreamEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut active_id = target_subagent_id;

        loop {
            let event = match rx.recv().await {
                Ok(SubagentStreamEvent::Delta {
                    subagent_id,
                    mut delta,
                }) if subagent_id == active_id => {
                    compact_chat_delta(&mut delta);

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

            if !send_remote_event(&sink, event) {
                break;
            }
        }

        drop(stream_handle);
    })
}

/// Computes a minimal incremental chunk delta between `prev` and `next`.
///
/// Returns `None` when chunks are identical, `Some((false, appended))` when `next` strictly extends
/// `prev`, or `Some((true, full_next))` when the head diverged (e.g., ring-buffer truncation).
fn compute_bgtask_output_delta(
    prev: &[BackgroundTaskOutputChunk],
    next: &[BackgroundTaskOutputChunk],
) -> Option<(bool, Vec<BackgroundTaskOutputChunk>)> {
    if prev == next {
        return None;
    }

    if prev.is_empty() {
        return Some((false, next.to_vec()));
    }

    if next.len() < prev.len() {
        return Some((true, next.to_vec()));
    }

    let prefix_len = prev.len() - 1;

    if prev[..prefix_len] != next[..prefix_len] {
        return Some((true, next.to_vec()));
    }

    let prev_last = &prev[prefix_len];
    let next_last = &next[prefix_len];

    if prev_last.channel != next_last.channel
        || prev_last.gap_before != next_last.gap_before
        || !next_last.text.starts_with(&prev_last.text)
    {
        return Some((true, next.to_vec()));
    }

    let mut appended = Vec::new();

    if next_last.text.len() > prev_last.text.len() {
        appended.push(BackgroundTaskOutputChunk {
            text: next_last.text[prev_last.text.len()..].to_string(),
            channel: next_last.channel,
            at_ms: next_last.at_ms,
            gap_before: None,
        });
    }

    appended.extend_from_slice(&next[prev.len()..]);

    if appended.is_empty() {
        None
    } else {
        Some((false, appended))
    }
}

pub(super) fn spawn_bgtask_poller(
    runtime: Arc<ChatRuntime>,
    sink: Arc<SessionEventSink>,
    chat_id: ChatId,
    task_id: BackgroundTaskId,
    mut last_chunks: Vec<BackgroundTaskOutputChunk>,
    mut last_summary: BackgroundTask,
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

            let chunk_delta = compute_bgtask_output_delta(&last_chunks, &snap.chunks);
            let summary_changed = snap.summary != last_summary;

            if chunk_delta.is_some() || summary_changed || !snap.streaming {
                let (replace, chunks) = match chunk_delta {
                    Some((replace, chunks)) => {
                        last_chunks = snap.chunks;
                        (Some(replace), chunks)
                    }
                    None => (Some(false), Vec::new()),
                };

                let summary = if summary_changed {
                    last_summary = snap.summary.clone();
                    Some(snap.summary)
                } else {
                    None
                };

                let delta = BackgroundTaskOutputDelta {
                    chat_id: chat_id.clone(),
                    task_id: task_id.clone(),
                    summary,
                    chunks,
                    truncated: Some(snap.truncated),
                    streaming: Some(snap.streaming),
                    replace,
                };

                if !send_remote_event(
                    &sink,
                    RemoteEvent::BackgroundTaskOutput {
                        chat_id: chat_id.clone(),
                        delta: Box::new(delta),
                    },
                ) {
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

#[cfg(test)]
mod tests {
    use std::slice;

    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{BackgroundTaskOutputChannel, ChatPhase};

    use super::*;

    #[test]
    fn coalesce_chat_delta_merges_append_text_and_dedups_adjacent_slots() {
        let chat_id = ChatId::from("chat-1");
        let item_id = TranscriptItemId::from("msg-1");

        let mut acc = ChatDelta {
            chat_id: chat_id.clone(),
            from_revision: 1,
            to_revision: 2,
            ops: vec![
                ViewOp::AppendText {
                    item_id: item_id.clone(),
                    delta: "Hel".to_string(),
                },
                ViewOp::ReplaceSlot {
                    slot: ViewSlotDelta::LastModelActivityAtMs(Some(100)),
                },
            ],
        };

        let next = ChatDelta {
            chat_id: chat_id.clone(),
            from_revision: 2,
            to_revision: 3,
            ops: vec![
                ViewOp::ReplaceSlot {
                    slot: ViewSlotDelta::LastModelActivityAtMs(Some(200)),
                },
                ViewOp::AppendText {
                    item_id: item_id.clone(),
                    delta: "lo ".to_string(),
                },
                ViewOp::AppendText {
                    item_id: item_id.clone(),
                    delta: "world".to_string(),
                },
            ],
        };

        coalesce_chat_delta(&mut acc, next).unwrap();

        assert_eq!(acc.from_revision, 1);
        assert_eq!(acc.to_revision, 3);
        assert_eq!(acc.ops.len(), 3);
        assert_eq!(
            acc.ops[1],
            ViewOp::ReplaceSlot {
                slot: ViewSlotDelta::LastModelActivityAtMs(Some(200)),
            }
        );
        assert_eq!(
            acc.ops[2],
            ViewOp::AppendText {
                item_id,
                delta: "lo world".to_string(),
            }
        );

        let gap = ChatDelta {
            chat_id,
            from_revision: 9,
            to_revision: 10,
            ops: vec![ViewOp::ReplaceSlot {
                slot: ViewSlotDelta::Phase(ChatPhase::Ready),
            }],
        };
        assert!(coalesce_chat_delta(&mut acc, gap).is_err());
    }

    #[test]
    fn bgtask_delta_sends_incremental_append_and_falls_back_on_truncation() {
        let c1 = BackgroundTaskOutputChunk {
            text: "line 1\n".to_string(),
            channel: Some(BackgroundTaskOutputChannel::Stdout),
            at_ms: Some(1),
            gap_before: None,
        };

        let c1_extended = BackgroundTaskOutputChunk {
            text: "line 1\nline 2\n".to_string(),
            channel: Some(BackgroundTaskOutputChannel::Stdout),
            at_ms: Some(2),
            gap_before: None,
        };

        let c2 = BackgroundTaskOutputChunk {
            text: "err\n".to_string(),
            channel: Some(BackgroundTaskOutputChannel::Stderr),
            at_ms: Some(3),
            gap_before: None,
        };

        // Identical produces no delta.
        assert_eq!(
            compute_bgtask_output_delta(slice::from_ref(&c1), slice::from_ref(&c1)),
            None
        );

        // Extending last chunk + appending new chunk produces replace=false incremental delta.
        let (replace, appended) =
            compute_bgtask_output_delta(slice::from_ref(&c1), &[c1_extended.clone(), c2.clone()])
                .unwrap();
        assert!(!replace);
        assert_eq!(appended.len(), 2);
        assert_eq!(appended[0].text, "line 2\n");
        assert_eq!(appended[1], c2);

        // Head eviction/truncation falls back to replace=true.
        let truncated = BackgroundTaskOutputChunk {
            text: "line 2\nline 3\n".to_string(),
            channel: Some(BackgroundTaskOutputChannel::Stdout),
            at_ms: Some(4),
            gap_before: Some(true),
        };
        let (replace, full) =
            compute_bgtask_output_delta(&[c1_extended, c2], slice::from_ref(&truncated)).unwrap();
        assert!(replace);
        assert_eq!(full, vec![truncated]);
    }
}
