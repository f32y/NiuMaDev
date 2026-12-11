//! Desktop v3 remote host service coordinating LAN WS, mDNS, Relay, pairing, push, and RPCs.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTaskOutputDelta, BackgroundTaskStatus, BlobRef, ChatPatch, ChatPhase,
    ChatSnapshot, PermissionDecision, PlanStepStatus, QuestionDecision, StoredComposerDraft,
    SubagentStreamEvent, TranscriptItem, UrlDecision, ViewCursor, ViewSlots,
    format_assistant_reply_preview,
};
use nmd_protocol::error::DomainErrorCode;
use nmd_protocol::id::{
    BackgroundTaskId, BlobId, ChatId, DeviceId, ProviderId, SubagentId, WorkspaceId,
};
use nmd_protocol::provider::ProviderConfig;
use nmd_protocol::remote::{
    ArtifactReviewAction, PromptSubmitIntent, REMOTE_DEFAULT_LAN_PORT, REMOTE_DEFAULT_WEB_APP_URL,
    REMOTE_PROTOCOL_MAJOR, RemoteActivePairing, RemoteAttachResult, RemoteBinaryTransferMeta,
    RemoteBlobPutResult, RemoteChatSummary, RemoteClientHello, RemoteCommand, RemoteConnectionPath,
    RemoteControlMessage, RemoteDevicePlatform, RemoteError, RemoteErrorCode, RemoteEvent,
    RemoteFeedBlocker, RemoteFeedBucket, RemoteFeedEntry, RemoteHostConfigPatch, RemoteHostHello,
    RemoteHostInfo, RemoteHostStatus, RemotePairedDeviceSummary, RemoteProviderSummary,
    RemoteRelayConfigSummary, RemoteRelayHint, RemoteRelayStatus, RemoteResponseResult,
    RemoteWorkspaceSummary, UrlElicitationAction,
};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_remote_core::{
    DeviceKey, NoiseHandshake, PrefaceKind, decode_public_key_b64, derive_device_id,
    encode_public_key_b64,
};
use nmd_runtime::app_runtime::{
    AppRuntime, CreateChatRequest, ForkChatRequest, ResumeChatRequest, RewindRuntimeRequest,
};
use nmd_runtime::error::RuntimeError;
use nmd_runtime::host_events::HostEvent;
use nmd_storage::records::{
    ChatListFilter, ChatRecord, RemoteDeviceHandshakeUpdate, RemoteDevicePushUpdate,
    StoredRemoteHostConfig, StoredRemotePairedDevice,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use crate::discovery::LanAnnouncer;
use crate::error::RemoteTransportError;
use crate::lan::{IncomingLanSocket, LanWebSocketServer, enumerate_lan_addresses};
use crate::lan_wt::{
    IncomingWebTransportStream, LanWebTransportServer, advertised_cert_hashes, generate_wt_cert,
    reconcile_wt_cert_rotation, seal_wt_cert, unseal_wt_identity,
};
use crate::pairing::PairingSessionManager;
use crate::push_sender::{PushDispatcher, push_key_aad};
use crate::relay_host::{IncomingRelaySocket, RelayHostClient, RelayRuntimeStatus};
use crate::ws_channel::{
    ChannelInbound, EncryptedChannel, HostSocket, WS_CLOSE_DEVICE_REVOKED,
    spawn_host_encrypted_channel,
};

const HOST_PRIVKEY_AAD: &[u8] = b"remote:host_private_key";
pub(crate) const RELAY_ACCESS_KEY_AAD: &[u8] = b"remote:relay_access_key";
const RELAY_HOST_TOKEN_AAD: &[u8] = b"remote:relay_host_token";
const DEFAULT_CHAT_PAGE_SIZE: usize = 80;
const STATUS_BROADCAST_CAP: usize = 64;
const WT_ROTATION_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const WT_BIND_RETRY_ATTEMPTS: usize = 10;
const WT_BIND_RETRY_DELAY: Duration = Duration::from_millis(20);

struct ConnectedClient {
    conn_id: u64,
    path: RemoteConnectionPath,
    channel: EncryptedChannel,
}

struct PendingBlobUpload {
    media_type: String,
    byte_length: u64,
    sha256: String,
}

struct ActiveHostTransport {
    lan_server: Option<LanWebSocketServer>,
    lan_wt_server: Option<LanWebTransportServer>,
    announcer: Option<LanAnnouncer>,
    announcer_key: Option<(String, u16)>,
    relay_client: Option<RelayHostClient>,
    relay_key: Option<(String, String, String)>,
    relay_status_rx: watch::Receiver<RelayRuntimeStatus>,
    bound_lan_addr: Option<SocketAddr>,
    bound_lan_wt_addr: Option<SocketAddr>,
}

struct HostInner {
    runtime: Arc<AppRuntime>,
    host_key: DeviceKey,
    app_version: String,
    bind_ip_override: Option<IpAddr>,
    allow_mdns: bool,
    pairing: Mutex<PairingSessionManager>,
    clients: Mutex<HashMap<DeviceId, Vec<ConnectedClient>>>,
    reconcile_lock: tokio::sync::Mutex<()>,
    transport: Mutex<ActiveHostTransport>,
    unread_chats: Mutex<HashSet<ChatId>>,
    next_conn_id: AtomicU64,
    next_transfer_id: AtomicU64,
    status_tx: broadcast::Sender<RemoteHostStatus>,
    lan_incoming_tx: mpsc::Sender<IncomingLanSocket>,
    lan_wt_incoming_tx: mpsc::Sender<IncomingWebTransportStream>,
    relay_incoming_tx: mpsc::Sender<IncomingRelaySocket>,
    _push_dispatcher: PushDispatcher,
    shutdown_tx: watch::Sender<bool>,
}

/// Top-level v3 desktop remote host coordinator owned by `RuntimeBridge`.
#[derive(Clone)]
pub struct RemoteHostService {
    inner: Arc<HostInner>,
}

impl RemoteHostService {
    /// Starts the desktop remote host service using persisted SQLite config.
    pub async fn start(
        runtime: Arc<AppRuntime>,
        app_version: String,
    ) -> Result<Self, RemoteTransportError> {
        Self::start_with_options(runtime, app_version, None, true).await
    }

    /// Starts the host service with custom bind IP and mDNS toggle (used by loopback tests).
    pub async fn start_with_options(
        runtime: Arc<AppRuntime>,
        app_version: String,
        bind_ip_override: Option<IpAddr>,
        allow_mdns: bool,
    ) -> Result<Self, RemoteTransportError> {
        let host_key = load_or_create_host_identity(&runtime)?;
        let host_id = host_key.device_id();

        let (lan_incoming_tx, mut lan_incoming_rx) = mpsc::channel::<IncomingLanSocket>(64);

        let (lan_wt_incoming_tx, mut lan_wt_incoming_rx) =
            mpsc::channel::<IncomingWebTransportStream>(64);

        let (relay_incoming_tx, mut relay_incoming_rx) = mpsc::channel::<IncomingRelaySocket>(64);

        let (status_tx, _) = broadcast::channel(STATUS_BROADCAST_CAP);

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let (_relay_tx, relay_status_rx) = watch::channel(RelayRuntimeStatus {
            status: RemoteRelayStatus::Disabled,
            last_error: None,
        });

        let push_dispatcher = PushDispatcher::start(Arc::clone(&runtime), host_id);

        let inner = Arc::new(HostInner {
            runtime: Arc::clone(&runtime),
            host_key,
            app_version,
            bind_ip_override,
            allow_mdns,
            pairing: Mutex::new(PairingSessionManager::default()),
            clients: Mutex::new(HashMap::new()),
            reconcile_lock: tokio::sync::Mutex::new(()),
            transport: Mutex::new(ActiveHostTransport {
                lan_server: None,
                lan_wt_server: None,
                announcer: None,
                announcer_key: None,
                relay_client: None,
                relay_key: None,
                relay_status_rx,
                bound_lan_addr: None,
                bound_lan_wt_addr: None,
            }),
            unread_chats: Mutex::new(HashSet::new()),
            next_conn_id: AtomicU64::new(1),
            next_transfer_id: AtomicU64::new(1),
            status_tx,
            lan_incoming_tx,
            lan_wt_incoming_tx,
            relay_incoming_tx,
            _push_dispatcher: push_dispatcher,
            shutdown_tx,
        });

        let service = Self { inner };

        service.reconcile_transports().await?;

        // Incoming LAN (WS + WebTransport) and Relay socket dispatcher.
        let accept_service = service.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    lan_sock = lan_incoming_rx.recv() => {
                        let Some(sock) = lan_sock else { break };

                        let svc = accept_service.clone();

                        tokio::spawn(async move {
                            svc.handle_incoming_socket(
                                HostSocket::LanWs(Box::new(sock.stream)),
                                RemoteConnectionPath::Lan,
                            )
                            .await;
                        });
                    }

                    wt_sock = lan_wt_incoming_rx.recv() => {
                        let Some(sock) = wt_sock else { break };

                        let svc = accept_service.clone();

                        tokio::spawn(async move {
                            svc.handle_incoming_socket(
                                HostSocket::LanWt(sock),
                                RemoteConnectionPath::Lan,
                            )
                            .await;
                        });
                    }

                    relay_sock = relay_incoming_rx.recv() => {
                        let Some(sock) = relay_sock else { break };

                        let svc = accept_service.clone();

                        tokio::spawn(async move {
                            svc.handle_incoming_socket(
                                HostSocket::RelayWs(Box::new(sock.stream)),
                                RemoteConnectionPath::Relay,
                            )
                            .await;
                        });
                    }
                }
            }
        });

        // Periodic check for overlapping Day-7 pre-generation and Day-12 WebTransport cert cutover.
        let wt_rot_service = service.clone();

        let mut wt_rot_shutdown = service.inner.shutdown_tx.subscribe();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = wt_rot_shutdown.changed() => {
                        if changed.is_err() || *wt_rot_shutdown.borrow() {
                            break;
                        }
                    }

                    _ = sleep(WT_ROTATION_CHECK_INTERVAL) => {
                        wt_rot_service.check_wt_cert_rotation();
                    }
                }
            }
        });

        // Broadcast runtime host events to all connected remote clients.
        let fanout_service = service.clone();

        let mut host_events_rx = runtime.subscribe_host_events();
        let mut fanout_shutdown = service.inner.shutdown_tx.subscribe();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = fanout_shutdown.changed() => {
                        if changed.is_err() || *fanout_shutdown.borrow() {
                            break;
                        }
                    }

                    event = host_events_rx.recv() => {
                        match event {
                            Ok(host_event) => fanout_service.handle_host_event(host_event),
                            Err(broadcast::error::RecvError::Lagged(_)) => {}
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        Ok(service)
    }

    pub fn host_id(&self) -> DeviceId {
        self.inner.host_key.device_id()
    }

    /// Returns the actual bound LAN TCP socket address if the LAN listener is active.
    pub fn bound_lan_addr(&self) -> Option<SocketAddr> {
        self.inner.transport.lock().bound_lan_addr
    }

    /// Returns the actual bound LAN UDP WebTransport socket address if active.
    pub fn bound_lan_wt_addr(&self) -> Option<SocketAddr> {
        self.inner.transport.lock().bound_lan_wt_addr
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<RemoteHostStatus> {
        self.inner.status_tx.subscribe()
    }

    /// Returns the current desktop status snapshot for Settings › Remote.
    pub fn status(&self) -> RemoteHostStatus {
        let cfg = self.load_stored_config();

        let paired_rows = self
            .inner
            .runtime
            .db()
            .lock()
            .list_remote_paired_devices()
            .unwrap_or_default();

        let (lan_addresses, lan_wt_active, relay_state) = {
            let transport = self.inner.transport.lock();
            let addrs = self.resolve_advertised_lan_addresses(&cfg, transport.bound_lan_addr);
            let wt_active = transport.bound_lan_wt_addr.is_some();
            let relay = transport.relay_status_rx.borrow().clone();

            (addrs, wt_active, relay)
        };

        let lan_wt_cert_hashes = if lan_wt_active {
            advertised_cert_hashes(cfg.wt_cert_current.as_ref(), cfg.wt_cert_next.as_ref())
        } else {
            Vec::new()
        };

        let active_paths: HashMap<DeviceId, (RemoteConnectionPath, u32)> = {
            let clients = self.inner.clients.lock();

            clients
                .iter()
                .filter_map(|(id, list)| {
                    if list.is_empty() {
                        return None;
                    }

                    let path = if list.iter().any(|c| c.path == RemoteConnectionPath::Lan) {
                        RemoteConnectionPath::Lan
                    } else {
                        RemoteConnectionPath::Relay
                    };

                    Some((id.clone(), (path, list.len() as u32)))
                })
                .collect()
        };

        let paired_devices = paired_rows
            .into_iter()
            .map(|row| {
                let (connection_path, active_connections) = active_paths
                    .get(&row.device_id)
                    .copied()
                    .unwrap_or((RemoteConnectionPath::Offline, 0));

                RemotePairedDeviceSummary {
                    device_id: row.device_id,
                    name: row.name,
                    platform: row.platform,
                    app_version: row.app_version,
                    paired_at_ms: row.paired_at_ms,
                    last_seen_at_ms: row.last_seen_at_ms,
                    connection_path,
                    active_connections,
                    push_enabled: row.push_token.is_some() && !row.push_kinds.is_empty(),
                    push_kinds: row.push_kinds,
                }
            })
            .collect();

        let active_pairing = self.inner.pairing.lock().active_summary();

        RemoteHostStatus {
            enabled: cfg.enabled,
            host_id: self.host_id(),
            device_name: cfg.device_name,
            lan_enabled: cfg.lan_enabled,
            lan_port: cfg.lan_port,
            lan_announce: cfg.lan_announce,
            lan_addresses,
            lan_wt_active,
            lan_wt_cert_hashes,
            lan_wss_urls: cfg.lan_wss_urls,
            web_app_url: cfg.web_app_url,
            relay: RemoteRelayConfigSummary {
                url: cfg.relay_url,
                has_access_key: cfg.relay_access_key_enc.is_some(),
                status: relay_state.status,
                last_error: relay_state.last_error,
            },
            paired_devices,
            active_pairing,
        }
    }

    /// Applies a partial host configuration update from desktop Settings and reconciles listeners.
    pub async fn update_config(
        &self,
        patch: RemoteHostConfigPatch,
    ) -> Result<RemoteHostStatus, RemoteTransportError> {
        let mut cfg = self.load_stored_config();
        let mut renamed_to: Option<String> = None;

        if let Some(enabled) = patch.enabled {
            cfg.enabled = enabled;
        }

        if let Some(name) = patch.device_name {
            let trimmed = name.trim();

            if !trimmed.is_empty() && trimmed != cfg.device_name {
                cfg.device_name = trimmed.to_string();
                renamed_to = Some(cfg.device_name.clone());
            }
        }

        if let Some(lan_enabled) = patch.lan_enabled {
            cfg.lan_enabled = lan_enabled;
        }

        if let Some(lan_port) = patch.lan_port {
            if lan_port == 0 {
                return Err(RemoteTransportError::Config(
                    "LAN port must be between 1 and 65535".into(),
                ));
            }

            cfg.lan_port = lan_port;
        }

        if let Some(lan_announce) = patch.lan_announce {
            cfg.lan_announce = lan_announce;
        }

        if let Some(lan_wss_urls) = patch.lan_wss_urls {
            cfg.lan_wss_urls = lan_wss_urls
                .into_iter()
                .map(|raw| raw.trim().to_string())
                .filter(|raw| !raw.is_empty())
                .collect();
        }

        if let Some(web_app_url_opt) = patch.web_app_url {
            cfg.web_app_url = web_app_url_opt
                .map(|raw| raw.trim().trim_end_matches('/').to_string())
                .filter(|raw| !raw.is_empty());
        }

        if let Some(relay_url_opt) = patch.relay_url {
            cfg.relay_url = relay_url_opt
                .map(|raw| raw.trim().to_string())
                .filter(|raw| !raw.is_empty());

            if cfg.relay_url.is_none() {
                cfg.relay_access_key_enc = None;
            }
        }

        if let Some(relay_key_opt) = patch.relay_access_key {
            cfg.relay_access_key_enc = match relay_key_opt
                .map(|raw| raw.trim().to_string())
                .filter(|raw| !raw.is_empty())
            {
                Some(plain) => Some(
                    self.inner
                        .runtime
                        .cipher()
                        .encrypt_with_aad(&plain, RELAY_ACCESS_KEY_AAD)
                        .map_err(|err| RemoteTransportError::Storage(err.to_string()))?,
                ),
                None => None,
            };
        }

        if cfg.relay_url.is_some() && cfg.relay_host_token_enc.is_none() {
            let mut token_bytes = [0u8; 32];

            getrandom::fill(&mut token_bytes)
                .map_err(|_| RemoteTransportError::Storage("random failed".into()))?;

            let token_hex = hex::encode(token_bytes);

            cfg.relay_host_token_enc = Some(
                self.inner
                    .runtime
                    .cipher()
                    .encrypt_with_aad(&token_hex, RELAY_HOST_TOKEN_AAD)
                    .map_err(|err| RemoteTransportError::Storage(err.to_string()))?,
            );
        }

        cfg.updated_at_ms = now_ms();

        self.inner
            .runtime
            .db()
            .lock()
            .upsert_remote_host_config(&cfg)
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

        if !cfg.enabled {
            self.inner.pairing.lock().cancel();
            self.disconnect_all_clients(1000, "remote host disabled");
        }

        self.reconcile_transports().await?;

        if let Some(new_name) = renamed_to {
            self.broadcast_event(RemoteEvent::HostRenamed {
                host_name: new_name,
            });
        }

        let status = self.status();

        self.publish_status(status.clone());

        Ok(status)
    }

    /// Starts a new 5-minute single-use `nmd://pair?v=3&...` (and Web `#pair=...`) pairing session.
    pub fn start_pairing(&self) -> Result<RemoteActivePairing, RemoteTransportError> {
        let cfg = self.load_stored_config();

        if !cfg.enabled {
            return Err(RemoteTransportError::Config(
                "Enable Remote Access before pairing a device".into(),
            ));
        }

        let (bound_addr, lan_wt_active) = {
            let transport = self.inner.transport.lock();

            (
                transport.bound_lan_addr,
                transport.bound_lan_wt_addr.is_some(),
            )
        };

        let lan_addresses = self.resolve_advertised_lan_addresses(&cfg, bound_addr);

        let lan_wt_cert_hashes = if lan_wt_active {
            advertised_cert_hashes(cfg.wt_cert_current.as_ref(), cfg.wt_cert_next.as_ref())
        } else {
            Vec::new()
        };

        let relay = self.decrypt_relay_hint(&cfg);

        if lan_addresses.is_empty() && cfg.lan_wss_urls.is_empty() && relay.is_none() {
            return Err(RemoteTransportError::Config(
                "No LAN address or Cloudflare Relay configured".into(),
            ));
        }

        let web_origin = cfg
            .web_app_url
            .as_deref()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or(REMOTE_DEFAULT_WEB_APP_URL);

        let active = self.inner.pairing.lock().start(
            self.host_id(),
            *self.inner.host_key.public_bytes(),
            cfg.device_name,
            lan_addresses,
            lan_wt_cert_hashes,
            cfg.lan_wss_urls,
            relay,
            web_origin,
        )?;

        self.publish_status(self.status());

        Ok(active)
    }

    pub fn cancel_pairing(&self) {
        self.inner.pairing.lock().cancel();
        self.publish_status(self.status());
    }

    /// Revokes a paired device, immediately closing all its sockets with `4403`.
    pub fn revoke_device(&self, device_id: &DeviceId) -> Result<bool, RemoteTransportError> {
        let removed_channels = self.inner.clients.lock().remove(device_id);

        if let Some(list) = removed_channels {
            for client in list {
                client
                    .channel
                    .close(WS_CLOSE_DEVICE_REVOKED, "device revoked");
            }
        }

        let deleted = self
            .inner
            .runtime
            .db()
            .lock()
            .delete_remote_paired_device(device_id)
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

        self.publish_status(self.status());

        Ok(deleted)
    }

    pub fn shutdown(&self) {
        let _ = self.inner.shutdown_tx.send(true);

        self.disconnect_all_clients(1000, "host shutting down");

        let mut transport = self.inner.transport.lock();

        transport.lan_server = None;
        transport.lan_wt_server = None;
        transport.announcer = None;
        transport.announcer_key = None;
        transport.relay_client = None;
        transport.relay_key = None;
        transport.bound_lan_addr = None;
        transport.bound_lan_wt_addr = None;
    }

    fn ensure_and_load_wt_identity(
        &self,
        cfg: &mut StoredRemoteHostConfig,
    ) -> Result<(wtransport::Identity, bool), RemoteTransportError> {
        let cipher = self.inner.runtime.cipher();
        let now = now_ms();

        let outcome = reconcile_wt_cert_rotation(
            cfg.wt_cert_current.clone(),
            cfg.wt_cert_next.clone(),
            now,
            |ts| seal_wt_cert(cipher, generate_wt_cert(ts)?),
        )?;

        let identity = match unseal_wt_identity(cipher, &outcome.current) {
            Ok(id) => {
                if outcome.changed {
                    cfg.wt_cert_current = Some(outcome.current);
                    cfg.wt_cert_next = outcome.next;
                    cfg.updated_at_ms = now;

                    let _ = self
                        .inner
                        .runtime
                        .db()
                        .lock()
                        .upsert_remote_host_config(cfg);
                }

                (id, outcome.current_replaced)
            }
            Err(_) => {
                // Regenerate cleanly if the persisted cert cannot be unsealed under the current cipher.
                let fresh = seal_wt_cert(cipher, generate_wt_cert(now)?)?;
                let id = unseal_wt_identity(cipher, &fresh)?;

                cfg.wt_cert_current = Some(fresh);
                cfg.wt_cert_next = None;
                cfg.updated_at_ms = now;

                let _ = self
                    .inner
                    .runtime
                    .db()
                    .lock()
                    .upsert_remote_host_config(cfg);

                (id, true)
            }
        };

        Ok(identity)
    }

    fn check_wt_cert_rotation(&self) {
        let mut cfg = self.load_stored_config();

        if !cfg.enabled || !cfg.lan_enabled {
            return;
        }

        let prev_hashes =
            advertised_cert_hashes(cfg.wt_cert_current.as_ref(), cfg.wt_cert_next.as_ref());

        let Ok((identity, current_replaced)) = self.ensure_and_load_wt_identity(&mut cfg) else {
            return;
        };

        if current_replaced {
            let transport = self.inner.transport.lock();

            if let Some(wt_server) = transport.lan_wt_server.as_ref()
                && let Err(err) = wt_server.reload_identity(identity)
            {
                warn!(error = %err, "failed to hot-reload WebTransport LAN certificate");
            }
        }

        let next_hashes =
            advertised_cert_hashes(cfg.wt_cert_current.as_ref(), cfg.wt_cert_next.as_ref());

        if prev_hashes != next_hashes {
            self.publish_status(self.status());
        }
    }

    async fn reconcile_transports(&self) -> Result<(), RemoteTransportError> {
        let _reconcile_guard = self.inner.reconcile_lock.lock().await;

        if *self.inner.shutdown_tx.borrow() {
            return Ok(());
        }

        let mut cfg = self.load_stored_config();

        let bind_ip = self
            .inner
            .bind_ip_override
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

        let desired_lan_addr =
            (cfg.enabled && cfg.lan_enabled).then(|| SocketAddr::new(bind_ip, cfg.lan_port));

        let desired_relay = if cfg.enabled {
            match (
                self.decrypt_relay_hint(&cfg),
                self.decrypt_relay_host_token(&cfg),
            ) {
                (Some(hint), Some(host_token)) => Some((hint.url, hint.access_key, host_token)),
                _ => None,
            }
        } else {
            None
        };

        let (keep_lan, keep_wt, keep_relay, old_lan, old_wt, old_relay) = {
            let mut transport = self.inner.transport.lock();

            let keep_lan = desired_lan_addr.is_some_and(|want| {
                transport.lan_server.is_some() && transport.bound_lan_addr == Some(want)
            });

            let keep_wt = keep_lan
                && transport.lan_wt_server.is_some()
                && transport.bound_lan_wt_addr == desired_lan_addr;

            let keep_relay = desired_relay.is_some()
                && transport.relay_client.is_some()
                && transport.relay_key == desired_relay;

            let old_lan = if keep_lan {
                None
            } else {
                transport.bound_lan_addr = None;
                transport.lan_server.take()
            };

            let old_wt = if keep_wt {
                None
            } else {
                transport.bound_lan_wt_addr = None;
                transport.lan_wt_server.take()
            };

            let old_relay = if keep_relay {
                None
            } else {
                transport.relay_key = None;

                if desired_relay.is_none() {
                    let (_tx, disabled_rx) = watch::channel(RelayRuntimeStatus {
                        status: RemoteRelayStatus::Disabled,
                        last_error: None,
                    });

                    transport.relay_status_rx = disabled_rx;
                }

                transport.relay_client.take()
            };

            if desired_lan_addr.is_none() {
                transport.announcer = None;
                transport.announcer_key = None;
            }

            (keep_lan, keep_wt, keep_relay, old_lan, old_wt, old_relay)
        };

        // Always await clean socket teardown before rebinding the same TCP/UDP port.
        if let Some(wt) = old_wt {
            wt.shutdown().await;
        }

        if let Some(lan) = old_lan {
            lan.shutdown().await;
        }

        drop(old_relay);

        if !cfg.enabled || *self.inner.shutdown_tx.borrow() {
            return Ok(());
        }

        let mut new_lan_server = None;
        let mut new_bound_lan_addr = None;
        let mut new_lan_wt_server = None;
        let mut new_bound_lan_wt_addr = None;
        let mut active_lan_addr = desired_lan_addr.filter(|_| keep_lan);

        if let Some(requested) = desired_lan_addr {
            if !keep_lan {
                let server = match LanWebSocketServer::bind(
                    requested,
                    self.inner.lan_incoming_tx.clone(),
                )
                .await
                {
                    Ok(server) => server,
                    Err(err) if self.inner.bind_ip_override.is_none() => {
                        warn!(port = cfg.lan_port, error = %err, "configured LAN port busy, binding ephemeral port");

                        LanWebSocketServer::bind(
                            SocketAddr::new(bind_ip, 0),
                            self.inner.lan_incoming_tx.clone(),
                        )
                        .await?
                    }
                    Err(err) => return Err(err),
                };

                let actual_addr = server.local_addr();

                active_lan_addr = Some(actual_addr);
                new_bound_lan_addr = Some(actual_addr);
                new_lan_server = Some(server);
            }

            if !keep_wt && let Some(actual_addr) = active_lan_addr {
                // Start LAN WebTransport (HTTP/3 QUIC) on the exact same UDP port as TCP WebSocket.
                match self.ensure_and_load_wt_identity(&mut cfg) {
                    Ok((identity, _)) => {
                        let mut bind_result = None;

                        for attempt in 0..WT_BIND_RETRY_ATTEMPTS {
                            match LanWebTransportServer::bind(
                                actual_addr,
                                identity.clone_identity(),
                                self.inner.lan_wt_incoming_tx.clone(),
                            ) {
                                Ok(wt) => {
                                    bind_result = Some(Ok(wt));

                                    break;
                                }
                                Err(RemoteTransportError::Io(ref err))
                                    if err.kind() == io::ErrorKind::AddrInUse
                                        && attempt + 1 < WT_BIND_RETRY_ATTEMPTS =>
                                {
                                    sleep(WT_BIND_RETRY_DELAY).await;
                                }
                                Err(err) => {
                                    bind_result = Some(Err(err));

                                    break;
                                }
                            }
                        }

                        match bind_result {
                            Some(Ok(wt)) => {
                                new_bound_lan_wt_addr = Some(wt.local_addr());
                                new_lan_wt_server = Some(wt);
                            }
                            Some(Err(err)) => {
                                warn!(addr = %actual_addr, error = %err, "LAN WebTransport UDP listener unavailable; continuing with TCP WebSocket only");
                            }
                            None => {}
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to prepare LAN WebTransport certificate");
                    }
                }
            }
        }

        let desired_announcer_key = if cfg.lan_announce && self.inner.allow_mdns {
            active_lan_addr.map(|addr| (cfg.device_name.clone(), addr.port()))
        } else {
            None
        };

        let mut new_relay: Option<(
            RelayHostClient,
            (String, String, String),
            watch::Receiver<RelayRuntimeStatus>,
        )> = None;

        if !keep_relay && let Some((relay_url, access_key, host_token)) = desired_relay {
            let (relay_status_tx, relay_status_rx) = watch::channel(RelayRuntimeStatus {
                status: RemoteRelayStatus::Disabled,
                last_error: None,
            });

            let status_watcher_service = self.clone();

            let mut status_rx_clone = relay_status_rx.clone();
            let mut shutdown_rx = self.inner.shutdown_tx.subscribe();

            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }

                        res = status_rx_clone.changed() => {
                            if res.is_err() {
                                break;
                            }

                            status_watcher_service.publish_status(status_watcher_service.status());
                        }
                    }
                }
            });

            match RelayHostClient::start(
                relay_url.clone(),
                access_key.clone(),
                host_token.clone(),
                self.host_id(),
                self.inner.relay_incoming_tx.clone(),
                relay_status_tx,
            ) {
                Ok(client) => {
                    new_relay =
                        Some((client, (relay_url, access_key, host_token), relay_status_rx));
                }
                Err(err) => {
                    warn!(error = %err, "failed to start Cloudflare Relay client");
                }
            }
        }

        if *self.inner.shutdown_tx.borrow() {
            if let Some(wt) = new_lan_wt_server {
                wt.shutdown().await;
            }

            if let Some(lan) = new_lan_server {
                lan.shutdown().await;
            }

            drop(new_relay);

            return Ok(());
        }

        let mut transport = self.inner.transport.lock();

        if !keep_lan {
            transport.lan_server = new_lan_server;
            transport.bound_lan_addr = new_bound_lan_addr;
        }

        if !keep_wt {
            transport.lan_wt_server = new_lan_wt_server;
            transport.bound_lan_wt_addr = new_bound_lan_wt_addr;
        }

        if transport.announcer_key != desired_announcer_key {
            transport.announcer = None;
            transport.announcer_key = None;

            if let Some((ref name, port)) = desired_announcer_key {
                transport.announcer = LanAnnouncer::start(&self.host_id(), name, port);
                transport.announcer_key = Some((name.clone(), port));
            }
        }

        if !keep_relay && let Some((client, key, status_rx)) = new_relay {
            transport.relay_client = Some(client);
            transport.relay_key = Some(key);
            transport.relay_status_rx = status_rx;
        }

        Ok(())
    }

    async fn handle_incoming_socket(&self, mut sock: HostSocket, path: RemoteConnectionPath) {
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

    async fn handle_pairing_handshake(&self, mut sock: HostSocket, prologue: &[u8]) {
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
                self.publish_status(self.status());

                let _ = sock.send_close(4401, "pairing failed").await;

                return;
            }
        };

        let client_hello: RemoteClientHello = match serde_json::from_slice(&hello_raw) {
            Ok(hello) => hello,
            Err(_) => {
                self.inner.pairing.lock().record_failure();
                self.publish_status(self.status());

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
            .lock()
            .upsert_remote_paired_device(&record)
        {
            warn!(error = %err, "failed to save paired device");

            return;
        }

        let host_hello = self.build_host_hello();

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

        self.publish_status(self.status());
    }

    async fn handle_channel_handshake(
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
            .lock()
            .find_remote_paired_device_by_public_key(&pub_b64)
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

        let _ = self
            .inner
            .runtime
            .db()
            .lock()
            .update_remote_paired_device_handshake(&RemoteDeviceHandshakeUpdate {
                device_id: paired.device_id.clone(),
                name: sanitize_device_name(&client_hello.device_name),
                platform: client_hello.platform,
                app_version: client_hello.app_version,
                last_seen_at_ms: now_ms(),
                last_hello_ms: client_hello.hello_ms,
            });

        let host_hello = self.build_host_hello();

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

        self.publish_status(self.status());

        // Send initial host readiness snapshot immediately after handshake.
        let ready = RemoteControlMessage::Event {
            event: Box::new(RemoteEvent::HostReady {
                info: Box::new(self.build_host_info()),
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
                        self.finish_blob_upload(meta, &bytes);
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

        self.publish_status(self.status());
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_rpc_command(
        &self,
        device_id: &DeviceId,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        attached_chats: &mut HashMap<ChatId, JoinHandle<()>>,
        attached_subagents: &mut HashMap<(ChatId, SubagentId), JoinHandle<()>>,
        attached_bgtasks: &mut HashMap<(ChatId, BackgroundTaskId), JoinHandle<()>>,
        pending_uploads: &mut HashMap<u64, PendingBlobUpload>,
    ) -> RemoteResponseResult {
        match self
            .dispatch_rpc(
                device_id,
                channel,
                command,
                attached_chats,
                attached_subagents,
                attached_bgtasks,
                pending_uploads,
            )
            .await
        {
            Ok(data) => RemoteResponseResult::Ok { data },
            Err(error) => RemoteResponseResult::Err { error },
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_rpc(
        &self,
        device_id: &DeviceId,
        channel: &EncryptedChannel,
        command: RemoteCommand,
        attached_chats: &mut HashMap<ChatId, JoinHandle<()>>,
        attached_subagents: &mut HashMap<(ChatId, SubagentId), JoinHandle<()>>,
        attached_bgtasks: &mut HashMap<(ChatId, BackgroundTaskId), JoinHandle<()>>,
        pending_uploads: &mut HashMap<u64, PendingBlobUpload>,
    ) -> Result<Value, RemoteError> {
        let rt = &self.inner.runtime;

        match command {
            RemoteCommand::Ping => Ok(json!({ "ok": true, "atMs": now_ms() })),
            RemoteCommand::HostInfo => to_json_value(self.build_host_info()),
            RemoteCommand::HostRename { name } => {
                let status = self
                    .update_config(RemoteHostConfigPatch {
                        device_name: Some(name),
                        ..RemoteHostConfigPatch::default()
                    })
                    .await
                    .map_err(|err| {
                        RemoteError::new(RemoteErrorCode::BadRequest, err.to_string())
                    })?;

                Ok(json!({ "hostName": status.device_name }))
            }
            RemoteCommand::WorkspaceList => to_json_value(self.list_remote_workspaces()),
            RemoteCommand::WorkspaceSearchFiles {
                workspace_id,
                query,
                limit,
            } => {
                let workspace = rt
                    .list_workspaces()
                    .map_err(runtime_err)?
                    .into_iter()
                    .find(|ws| ws.id == workspace_id)
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Workspace not found")
                    })?;

                let max_results = limit.unwrap_or(25).clamp(1, 100) as usize;

                let result = rt
                    .file_index()
                    .search(&workspace, &query, max_results)
                    .await;

                to_json_value(result.files)
            }
            RemoteCommand::ProviderList => to_json_value(self.list_remote_providers()),
            RemoteCommand::FeedSnapshot => to_json_value(self.build_feed_snapshot()),
            RemoteCommand::ChatList { workspace_id } => {
                let mut chats = self.list_remote_chats();

                if let Some(ws_id) = workspace_id {
                    chats.retain(|chat| chat.workspace_id == ws_id);
                }

                to_json_value(chats)
            }
            RemoteCommand::ChatCreate {
                workspace_id,
                provider_id,
                title,
            } => {
                let workspace = rt
                    .list_workspaces()
                    .map_err(runtime_err)?
                    .into_iter()
                    .find(|ws| ws.id == workspace_id)
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Workspace not found")
                    })?;

                let provider = rt
                    .list_providers()
                    .map_err(runtime_err)?
                    .into_iter()
                    .find(|p| p.id == provider_id)
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Provider not found")
                    })?;

                let mcp_servers = rt.effective_mcp_servers(&workspace_id).unwrap_or_default();

                let active = rt
                    .create_chat(CreateChatRequest {
                        workspace_id,
                        provider,
                        cwd: workspace.root_path,
                        title,
                        mcp_servers,
                        allow_html_file_read: true,
                    })
                    .await
                    .map_err(runtime_err)?;

                let summary = self.build_chat_summary(&active.chat_id()).ok_or_else(|| {
                    RemoteError::new(RemoteErrorCode::Internal, "Chat summary missing")
                })?;

                to_json_value(summary)
            }
            RemoteCommand::ChatLoad { chat_id } => {
                let record = rt
                    .get_chat(&chat_id)
                    .map_err(runtime_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

                let provider = self.resolve_chat_provider(&record)?;

                let mcp_servers = rt
                    .effective_mcp_servers(&record.workspace_id)
                    .unwrap_or_default();

                rt.begin_resume_chat(&chat_id);

                rt.resume_chat(ResumeChatRequest {
                    chat_id: chat_id.clone(),
                    provider,
                    mcp_servers,
                    allow_html_file_read: true,
                })
                .await
                .map_err(runtime_err)?;

                let summary = self
                    .build_chat_summary(&chat_id)
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

                to_json_value(summary)
            }
            RemoteCommand::ChatGetCachedView { chat_id, page_size } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                let snapshot = self.build_cached_chat_snapshot(&chat_id, limit)?;

                to_json_value(snapshot)
            }
            RemoteCommand::ChatAttach {
                chat_id,
                since_revision,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;

                self.inner.unread_chats.lock().remove(&chat_id);

                if let Some(prev) = attached_chats.remove(&chat_id) {
                    prev.abort();
                }

                let (attach_result, patch_rx) = if let Some(since_rev) = since_revision
                    && let Some((patches, current_revision, rx)) =
                        rt.attach_chat_since(&chat_id, since_rev)
                {
                    (
                        RemoteAttachResult::Catchup {
                            patches,
                            current_revision,
                        },
                        rx,
                    )
                } else {
                    let (snapshot, rx) =
                        rt.attach_chat(&chat_id, Some(limit)).map_err(runtime_err)?;

                    (
                        RemoteAttachResult::Snapshot {
                            snapshot: Box::new(snapshot),
                        },
                        rx,
                    )
                };

                let forward_handle = spawn_chat_patch_forwarder(channel.clone(), patch_rx);

                attached_chats.insert(chat_id, forward_handle);

                to_json_value(attach_result)
            }
            RemoteCommand::ChatLoadPage {
                chat_id,
                before_index,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;

                let page = rt
                    .load_history_page_before(&chat_id, before_index as i64, limit)
                    .map_err(runtime_err)?;

                let start_index = page.first_seq.unwrap_or(0).max(0) as usize;
                let end_index = start_index + page.items.len();

                let snapshot = ChatSnapshot {
                    chat_id,
                    cursor: ViewCursor {
                        revision: 0,
                        start_index,
                        end_index,
                        total_items: page.total_items,
                    },
                    items: page.items,
                    slots: ViewSlots::default(),
                };

                to_json_value(snapshot)
            }
            RemoteCommand::ChatDetach { chat_id } => {
                if let Some(handle) = attached_chats.remove(&chat_id) {
                    handle.abort();
                }

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ChatOutline { chat_id } => {
                let outline = rt.outline(&chat_id).map_err(runtime_err)?;

                to_json_value(outline)
            }
            RemoteCommand::ChatRename { chat_id, title } => {
                let updated = rt
                    .rename_chat(&chat_id, Some(title.trim()))
                    .map_err(runtime_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

                Ok(json!({ "title": updated.effective_title() }))
            }
            RemoteCommand::ChatHibernate { chat_id } => {
                rt.hibernate_chat(&chat_id).await;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ChatClose { chat_id } => {
                rt.close_chat(&chat_id).await;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ChatArchive { chat_id } => {
                rt.archive_chat(&chat_id).await;

                if let Some(summary) = self.build_chat_summary(&chat_id) {
                    self.broadcast_event(RemoteEvent::ChatSummaryChanged {
                        summary: Box::new(summary),
                    });
                }

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ChatUnarchive { chat_id } => {
                rt.set_chat_lifecycle(&chat_id, ChatLifecycle::Open)
                    .map_err(runtime_err)?;

                if let Some(summary) = self.build_chat_summary(&chat_id) {
                    self.broadcast_event(RemoteEvent::ChatSummaryChanged {
                        summary: Box::new(summary),
                    });
                }

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ChatDelete { chat_id } => {
                let deleted = rt.delete_chat(&chat_id).await.map_err(runtime_err)?;

                Ok(json!({ "deleted": deleted }))
            }
            RemoteCommand::ChatFork {
                chat_id,
                target_turn,
            } => {
                let record = rt
                    .get_chat(&chat_id)
                    .map_err(runtime_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

                let provider = self.resolve_chat_provider(&record)?;

                let mcp_servers = rt
                    .effective_mcp_servers(&record.workspace_id)
                    .unwrap_or_default();

                let forked = rt
                    .fork_chat(ForkChatRequest {
                        source_chat_id: chat_id,
                        provider,
                        max_seq_inclusive: target_turn.map(|t| t as usize),
                        mcp_servers,
                        allow_html_file_read: true,
                    })
                    .await
                    .map_err(runtime_err)?;

                let summary = self.build_chat_summary(&forked.chat_id()).ok_or_else(|| {
                    RemoteError::new(RemoteErrorCode::Internal, "Fork summary missing")
                })?;

                to_json_value(summary)
            }
            RemoteCommand::ChatRewind {
                chat_id,
                target_turn,
                scope,
            } => {
                let record = rt
                    .get_chat(&chat_id)
                    .map_err(runtime_err)?
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

                let provider = self.resolve_chat_provider(&record)?;

                let mcp_servers = rt
                    .effective_mcp_servers(&record.workspace_id)
                    .unwrap_or_default();

                let outcome = rt
                    .rewind_chat(RewindRuntimeRequest {
                        chat_id,
                        target_turn,
                        scope,
                        provider,
                        mcp_servers,
                        allow_html_file_read: true,
                    })
                    .await
                    .map_err(runtime_err)?;

                Ok(json!({
                    "ok": true,
                    "targetTurn": outcome.target_turn,
                    "restoredPromptText": outcome.restored_prompt.map(|draft| draft.text),
                    "filesChanged": outcome.files_changed,
                }))
            }
            RemoteCommand::ChatMarkRead { chat_id } => {
                self.inner.unread_chats.lock().remove(&chat_id);

                if let Some(summary) = self.build_chat_summary(&chat_id) {
                    self.broadcast_event(RemoteEvent::ChatSummaryChanged {
                        summary: Box::new(summary),
                    });
                }

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::PromptSubmit {
                chat_id,
                text,
                attachments,
                references,
                intent,
            } => {
                self.ensure_chat_live(&chat_id).await?;

                match intent {
                    PromptSubmitIntent::Steer => {
                        rt.steer_prompt(&chat_id, text, attachments, references)
                            .await
                            .map_err(runtime_err)?;
                    }
                    PromptSubmitIntent::Auto | PromptSubmitIntent::Queue => {
                        rt.submit_prompt(&chat_id, text, attachments, references)
                            .map_err(runtime_err)?;
                    }
                }

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::TurnCancel { chat_id } => {
                rt.cancel_turn(&chat_id).await.map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::QueueSteer { chat_id, item_id } => {
                rt.steer_queued_prompt(&chat_id, &item_id)
                    .await
                    .map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::QueueRemove { chat_id, item_id } => {
                let removed = rt
                    .remove_queued_prompt(&chat_id, &item_id)
                    .map_err(runtime_err)?;

                Ok(json!({ "removed": removed }))
            }
            RemoteCommand::QueueUpdate {
                chat_id,
                item_id,
                text,
            } => {
                let updated = rt
                    .update_queued_prompt(&chat_id, &item_id, text, Vec::new(), Vec::new())
                    .map_err(runtime_err)?;

                Ok(json!({ "updated": updated }))
            }
            RemoteCommand::QueueReorder {
                chat_id,
                item_id,
                target_index,
            } => {
                let current_idx = rt
                    .chat_slots(&chat_id)
                    .and_then(|slots| {
                        slots
                            .queued_prompts
                            .and_then(|list| list.iter().position(|entry| entry.id == item_id))
                    })
                    .unwrap_or(target_index as usize);

                let delta = target_index as isize - current_idx as isize;

                let moved = rt
                    .move_queued_prompt(&chat_id, &item_id, delta)
                    .map_err(runtime_err)?;

                Ok(json!({ "moved": moved }))
            }
            RemoteCommand::QueueSetEditing { chat_id, item_id } => {
                let updated = if let Some(id) = item_id {
                    rt.set_queued_prompt_editing(&chat_id, &id, true)
                        .map_err(runtime_err)?
                } else {
                    let _ = rt.clear_queued_prompt_editing(&chat_id);

                    true
                };

                Ok(json!({ "updated": updated }))
            }
            RemoteCommand::QueuePause { chat_id } => {
                rt.pause_queue(&chat_id).map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::QueueResume { chat_id } => {
                rt.resume_queue(&chat_id).map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::QueueClear { chat_id } => {
                rt.clear_queue(&chat_id).map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ConfigSet {
                chat_id,
                config_id,
                value,
            } => {
                self.ensure_chat_live(&chat_id).await?;

                rt.set_config_option(&chat_id, config_id, value)
                    .await
                    .map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::ModeSet { chat_id, mode_id } => {
                self.ensure_chat_live(&chat_id).await?;
                rt.set_mode(&chat_id, mode_id).await.map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::DraftSet {
                chat_id,
                text,
                attachments,
                references,
            } => {
                let draft = StoredComposerDraft {
                    text,
                    attachments,
                    references,
                };

                rt.set_draft(&chat_id, &draft).map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::PermissionRespond {
                chat_id,
                request_id,
                option_id,
            } => {
                let decision = match option_id {
                    Some(id) => PermissionDecision::Selected { option_id: id },
                    None => PermissionDecision::Cancelled,
                };

                match rt.respond_permission(&chat_id, &request_id, decision) {
                    Ok(()) => Ok(json!({ "status": "resolved" })),
                    Err(err)
                        if matches!(
                            err.code(),
                            DomainErrorCode::NotFound | DomainErrorCode::AlreadyResolved
                        ) =>
                    {
                        Ok(json!({ "status": "already_resolved" }))
                    }
                    Err(err) => Err(runtime_err(err)),
                }
            }
            RemoteCommand::QuestionRespond {
                chat_id,
                request_id,
                answers,
            } => {
                let decision = match answers {
                    Some(map) => QuestionDecision::Accepted { answers: map },
                    None => QuestionDecision::Cancelled,
                };

                match rt.respond_question(&chat_id, &request_id, decision) {
                    Ok(()) => Ok(json!({ "status": "resolved" })),
                    Err(err)
                        if matches!(
                            err.code(),
                            DomainErrorCode::NotFound | DomainErrorCode::AlreadyResolved
                        ) =>
                    {
                        Ok(json!({ "status": "already_resolved" }))
                    }
                    Err(err) => Err(runtime_err(err)),
                }
            }
            RemoteCommand::UrlElicitationRespond {
                chat_id,
                request_id,
                action,
            } => {
                let decision = match action {
                    UrlElicitationAction::Accept => UrlDecision::Accepted,
                    UrlElicitationAction::Decline => UrlDecision::Declined,
                    UrlElicitationAction::Cancel => UrlDecision::Cancelled,
                };

                match rt.respond_url(&chat_id, &request_id, decision) {
                    Ok(()) => Ok(json!({ "status": "resolved" })),
                    Err(err)
                        if matches!(
                            err.code(),
                            DomainErrorCode::NotFound | DomainErrorCode::AlreadyResolved
                        ) =>
                    {
                        Ok(json!({ "status": "already_resolved" }))
                    }
                    Err(err) => Err(runtime_err(err)),
                }
            }
            RemoteCommand::ArtifactReview {
                chat_id,
                artifact_id,
                action,
            } => {
                self.ensure_chat_live(&chat_id).await?;

                let target_status = match action {
                    ArtifactReviewAction::Approve => ArtifactStatus::Approved,
                    ArtifactReviewAction::Dismiss => ArtifactStatus::Dismissed,
                };

                let _ = rt.set_artifact_status(&chat_id, &artifact_id, target_status);

                let title = rt
                    .chat_slots(&chat_id)
                    .and_then(|slots| slots.latest_plan_artifact)
                    .filter(|art| art.artifact_id == artifact_id)
                    .map(|art| art.title)
                    .unwrap_or(artifact_id);

                let prompt = match action {
                    ArtifactReviewAction::Approve => format!("Proceed with {title}"),
                    ArtifactReviewAction::Dismiss => format!("Dismiss plan {title}"),
                };

                rt.submit_prompt(&chat_id, prompt, Vec::new(), Vec::new())
                    .map_err(runtime_err)?;

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::SubagentAttach {
                chat_id,
                subagent_id,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;
                let key = (chat_id.clone(), subagent_id.clone());

                if let Some(prev) = attached_subagents.remove(&key) {
                    prev.abort();
                }

                let (snapshot, _stream_handle) = rt
                    .open_subagent(&chat_id, subagent_id.clone(), Some(limit))
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Subagent not found")
                    })?;

                if let Some(sub_rx) = rt.subscribe_subagent_events(&chat_id) {
                    let handle =
                        spawn_subagent_forwarder(channel.clone(), chat_id, subagent_id, sub_rx);

                    attached_subagents.insert(key, handle);
                }

                to_json_value(snapshot)
            }
            RemoteCommand::SubagentLoadPage {
                chat_id,
                subagent_id,
                before_index,
                page_size,
            } => {
                let limit = page_size.unwrap_or(DEFAULT_CHAT_PAGE_SIZE as u32) as usize;

                let page = rt
                    .load_subagent_page(&chat_id, &subagent_id, before_index as usize, limit)
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Subagent page not found")
                    })?;

                to_json_value(page)
            }
            RemoteCommand::SubagentDetach {
                chat_id,
                subagent_id,
            } => {
                if let Some(handle) = attached_subagents.remove(&(chat_id, subagent_id)) {
                    handle.abort();
                }

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::SubagentStop {
                chat_id,
                subagent_id,
            } => {
                let outcome = rt
                    .stop_subagent(&chat_id, subagent_id)
                    .await
                    .map_err(runtime_err)?;

                to_json_value(outcome)
            }
            RemoteCommand::BackgroundTaskAttach { chat_id, task_id } => {
                let key = (chat_id.clone(), task_id.clone());

                if let Some(prev) = attached_bgtasks.remove(&key) {
                    prev.abort();
                }

                let snapshot = rt
                    .load_background_task_output(&chat_id, &task_id)
                    .map_err(runtime_err)?
                    .ok_or_else(|| {
                        RemoteError::new(RemoteErrorCode::NotFound, "Background task not found")
                    })?;

                if snapshot.streaming {
                    let poll_handle = spawn_bgtask_poller(
                        Arc::clone(rt),
                        channel.clone(),
                        chat_id,
                        task_id,
                        snapshot.chunks.iter().map(|c| c.text.len()).sum(),
                    );

                    attached_bgtasks.insert(key, poll_handle);
                }

                to_json_value(snapshot)
            }
            RemoteCommand::BackgroundTaskDetach { chat_id, task_id } => {
                if let Some(handle) = attached_bgtasks.remove(&(chat_id, task_id)) {
                    handle.abort();
                }

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::BackgroundTaskStop { chat_id, task_id } => {
                let outcome = rt
                    .stop_background_task(&chat_id, task_id)
                    .await
                    .map_err(runtime_err)?;

                to_json_value(outcome)
            }
            RemoteCommand::BlobPutInit {
                media_type,
                byte_length,
                sha256,
            } => {
                let blob_id = BlobId::from(sha256.clone());

                if rt.blobs().has(&blob_id) {
                    let result = RemoteBlobPutResult::AlreadyPresent {
                        blob: BlobRef {
                            blob_id,
                            media_type,
                            byte_length,
                        },
                    };

                    return to_json_value(result);
                }

                let transfer_id = self.inner.next_transfer_id.fetch_add(1, Ordering::Relaxed);

                pending_uploads.insert(
                    transfer_id,
                    PendingBlobUpload {
                        media_type,
                        byte_length,
                        sha256,
                    },
                );

                to_json_value(RemoteBlobPutResult::UploadReady { transfer_id })
            }
            RemoteCommand::BlobGet { blob_id } => {
                let stored = rt
                    .blobs()
                    .get(&blob_id)
                    .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Blob not found"))?;

                let transfer_id = self.inner.next_transfer_id.fetch_add(1, Ordering::Relaxed);

                let meta = RemoteBinaryTransferMeta {
                    transfer_id,
                    media_type: stored.reference.media_type,
                    byte_length: stored.bytes.len() as u64,
                    title: None,
                };

                let ch = channel.clone();
                let bytes = stored.bytes;

                tokio::spawn(async move {
                    let _ = ch.send_binary_transfer(transfer_id, bytes).await;
                });

                to_json_value(meta)
            }
            RemoteCommand::HtmlRenderGet { render_id } => {
                let stored = rt.html_renders().get(&render_id).ok_or_else(|| {
                    RemoteError::new(RemoteErrorCode::NotFound, "HTML render not found")
                })?;

                let bytes = stored.html.into_bytes();
                let transfer_id = self.inner.next_transfer_id.fetch_add(1, Ordering::Relaxed);

                let meta = RemoteBinaryTransferMeta {
                    transfer_id,
                    media_type: "text/html; charset=utf-8".to_string(),
                    byte_length: bytes.len() as u64,
                    title: None,
                };

                let ch = channel.clone();

                tokio::spawn(async move {
                    let _ = ch.send_binary_transfer(transfer_id, bytes).await;
                });

                to_json_value(meta)
            }
            RemoteCommand::PushRegister { registration } => {
                let endpoint = registration.endpoint.trim().to_string();

                let parsed_endpoint = url::Url::parse(&endpoint).map_err(|_| {
                    RemoteError::new(RemoteErrorCode::BadRequest, "Invalid push endpoint URL")
                })?;

                let is_loopback_http = parsed_endpoint.scheme() == "http"
                    && matches!(
                        parsed_endpoint.host_str(),
                        Some("127.0.0.1" | "localhost" | "[::1]")
                    );

                if parsed_endpoint.scheme() != "https" && !is_loopback_http {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Push endpoint must use HTTPS",
                    ));
                }

                let raw_key = STANDARD
                    .decode(registration.key_base64.trim())
                    .map_err(|_| {
                        RemoteError::new(RemoteErrorCode::BadRequest, "Invalid push key")
                    })?;

                if raw_key.len() != 32 {
                    return Err(RemoteError::new(
                        RemoteErrorCode::BadRequest,
                        "Push key must be 32 bytes",
                    ));
                }

                let aad = push_key_aad(device_id);

                let enc_key = rt
                    .cipher()
                    .encrypt_bytes_with_aad(&raw_key, aad.as_bytes())
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                rt.db()
                    .lock()
                    .update_remote_paired_device_push(&RemoteDevicePushUpdate {
                        device_id: device_id.clone(),
                        push_endpoint: Some(endpoint),
                        push_token: Some(registration.token),
                        push_environment: Some(registration.environment),
                        push_key_enc: Some(enc_key),
                        push_kinds: registration.kinds,
                    })
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                self.publish_status(self.status());

                Ok(json!({ "ok": true }))
            }
            RemoteCommand::PushUnregister => {
                rt.db()
                    .lock()
                    .update_remote_paired_device_push(&RemoteDevicePushUpdate {
                        device_id: device_id.clone(),
                        push_endpoint: None,
                        push_token: None,
                        push_environment: None,
                        push_key_enc: None,
                        push_kinds: Vec::new(),
                    })
                    .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

                self.publish_status(self.status());

                Ok(json!({ "ok": true }))
            }
        }
    }

    fn finish_blob_upload(&self, meta: PendingBlobUpload, bytes: &[u8]) {
        if bytes.len() as u64 != meta.byte_length {
            warn!("discarded blob upload: byte length mismatch");

            return;
        }

        let digest = hex::encode(Sha256::digest(bytes));

        if digest != meta.sha256 {
            warn!("discarded blob upload: sha256 mismatch");

            return;
        }

        if let Err(err) = self.inner.runtime.blobs().put(bytes, &meta.media_type) {
            warn!(error = %err, "failed storing uploaded blob");
        }
    }

    async fn ensure_chat_live(&self, chat_id: &ChatId) -> Result<(), RemoteError> {
        let rt = &self.inner.runtime;

        if rt.is_chat_live(chat_id) {
            return Ok(());
        }

        let record = rt
            .get_chat(chat_id)
            .map_err(runtime_err)?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

        let provider = self.resolve_chat_provider(&record)?;

        let mcp_servers = rt
            .effective_mcp_servers(&record.workspace_id)
            .unwrap_or_default();

        rt.begin_resume_chat(chat_id);

        rt.resume_chat(ResumeChatRequest {
            chat_id: chat_id.clone(),
            provider,
            mcp_servers,
            allow_html_file_read: true,
        })
        .await
        .map_err(runtime_err)?;

        Ok(())
    }

    fn resolve_chat_provider(&self, record: &ChatRecord) -> Result<ProviderConfig, RemoteError> {
        let providers = self.inner.runtime.list_providers().map_err(runtime_err)?;

        let matched = record
            .provider_id
            .as_ref()
            .and_then(|id| providers.iter().find(|p| &p.id == id))
            .or_else(|| providers.iter().find(|p| p.kind() == record.provider_kind))
            .cloned();

        matched.ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Provider not found"))
    }

    fn handle_host_event(&self, event: HostEvent) {
        match event {
            HostEvent::WorkspacesChanged => {
                self.broadcast_event(RemoteEvent::WorkspacesChanged {
                    workspaces: self.list_remote_workspaces(),
                });
            }
            HostEvent::ProvidersChanged => {
                self.broadcast_event(RemoteEvent::ProvidersChanged {
                    providers: self.list_remote_providers(),
                });
            }
            HostEvent::ProviderStatus(status) => {
                self.broadcast_event(RemoteEvent::ProviderStatus { status });
            }
            HostEvent::ChatSummaryChanged { chat_id } => {
                if let Some(summary) = self.build_chat_summary(&chat_id) {
                    self.broadcast_event(RemoteEvent::ChatSummaryChanged {
                        summary: Box::new(summary),
                    });
                }
            }
            HostEvent::ChatDeleted { chat_id } => {
                self.inner.unread_chats.lock().remove(&chat_id);
                self.broadcast_event(RemoteEvent::ChatDeleted { chat_id });
            }
            HostEvent::Attention(attention) => {
                self.inner
                    .unread_chats
                    .lock()
                    .insert(attention.chat_id.clone());

                if let Some(summary) = self.build_chat_summary(&attention.chat_id) {
                    self.broadcast_event(RemoteEvent::ChatSummaryChanged {
                        summary: Box::new(summary),
                    });
                }
            }
        }
    }

    fn broadcast_event(&self, event: RemoteEvent) {
        let channels: Vec<EncryptedChannel> = self
            .inner
            .clients
            .lock()
            .values()
            .flat_map(|list| list.iter().map(|entry| entry.channel.clone()))
            .collect();

        if channels.is_empty() {
            return;
        }

        let message = RemoteControlMessage::Event {
            event: Box::new(event),
        };

        let Ok(encoded) = serde_json::to_vec(&message) else {
            return;
        };

        let shared = Arc::new(encoded);

        for ch in channels {
            let _ = ch.send_control_preencoded(Arc::clone(&shared));
        }
    }

    fn disconnect_all_clients(&self, code: u16, reason: &str) {
        let channels: Vec<EncryptedChannel> = self
            .inner
            .clients
            .lock()
            .drain()
            .flat_map(|(_, list)| list.into_iter().map(|entry| entry.channel))
            .collect();

        for ch in channels {
            ch.close(code, reason);
        }
    }

    fn publish_status(&self, status: RemoteHostStatus) {
        let _ = self.inner.status_tx.send(status);
    }

    fn load_stored_config(&self) -> StoredRemoteHostConfig {
        self.inner
            .runtime
            .db()
            .lock()
            .get_remote_host_config()
            .ok()
            .flatten()
            .unwrap_or_else(|| StoredRemoteHostConfig {
                enabled: false,
                device_name: default_host_name(),
                lan_enabled: true,
                lan_port: REMOTE_DEFAULT_LAN_PORT,
                lan_announce: true,
                lan_wss_urls: Vec::new(),
                web_app_url: None,
                relay_url: None,
                relay_access_key_enc: None,
                relay_host_token_enc: None,
                device_private_key_enc: Vec::new(),
                device_public_key_b64: self.inner.host_key.public_key_b64(),
                wt_cert_current: None,
                wt_cert_next: None,
                updated_at_ms: now_ms(),
            })
    }

    fn resolve_advertised_lan_addresses(
        &self,
        cfg: &StoredRemoteHostConfig,
        bound: Option<SocketAddr>,
    ) -> Vec<String> {
        if !cfg.enabled || !cfg.lan_enabled {
            return Vec::new();
        }

        let Some(bound_addr) = bound else {
            return Vec::new();
        };

        if let Some(ip) = self.inner.bind_ip_override {
            return vec![SocketAddr::new(ip, bound_addr.port()).to_string()];
        }

        enumerate_lan_addresses(bound_addr.port())
    }

    fn decrypt_relay_hint(&self, cfg: &StoredRemoteHostConfig) -> Option<RemoteRelayHint> {
        let url = cfg.relay_url.as_ref()?.trim();
        let enc = cfg.relay_access_key_enc.as_ref()?;

        let access_key = self
            .inner
            .runtime
            .cipher()
            .decrypt_with_aad(enc, RELAY_ACCESS_KEY_AAD)?;

        if url.is_empty() || access_key.is_empty() {
            return None;
        }

        Some(RemoteRelayHint {
            url: url.to_string(),
            access_key,
        })
    }

    fn decrypt_relay_host_token(&self, cfg: &StoredRemoteHostConfig) -> Option<String> {
        let enc = cfg.relay_host_token_enc.as_ref()?;

        self.inner
            .runtime
            .cipher()
            .decrypt_with_aad(enc, RELAY_HOST_TOKEN_AAD)
    }

    fn build_host_hello(&self) -> RemoteHostHello {
        let cfg = self.load_stored_config();

        let (bound, lan_wt_active) = {
            let transport = self.inner.transport.lock();

            (
                transport.bound_lan_addr,
                transport.bound_lan_wt_addr.is_some(),
            )
        };

        let lan_wt_cert_hashes = if lan_wt_active {
            advertised_cert_hashes(cfg.wt_cert_current.as_ref(), cfg.wt_cert_next.as_ref())
        } else {
            Vec::new()
        };

        RemoteHostHello {
            host_id: self.host_id(),
            host_name: cfg.device_name.clone(),
            platform: current_platform(),
            app_version: self.inner.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: self.resolve_advertised_lan_addresses(&cfg, bound),
            lan_wt_cert_hashes,
            lan_wss_urls: cfg.lan_wss_urls.clone(),
            relay: self.decrypt_relay_hint(&cfg),
        }
    }

    fn build_host_info(&self) -> RemoteHostInfo {
        let cfg = self.load_stored_config();
        let bound = self.inner.transport.lock().bound_lan_addr;

        RemoteHostInfo {
            host_id: self.host_id(),
            host_name: cfg.device_name.clone(),
            platform: current_platform(),
            app_version: self.inner.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: self.resolve_advertised_lan_addresses(&cfg, bound),
            workspaces: self.list_remote_workspaces(),
            providers: self.list_remote_providers(),
            chats: self.list_remote_chats(),
        }
    }

    fn list_remote_workspaces(&self) -> Vec<RemoteWorkspaceSummary> {
        let rt = &self.inner.runtime;

        rt.list_workspaces()
            .unwrap_or_default()
            .into_iter()
            .map(|ws| RemoteWorkspaceSummary {
                id: ws.id,
                name: ws.name,
                root_path: ws.root_path,
                default_provider_id: ws.default_provider_id,
                git_branch: None,
                temporary: ws.temporary,
                updated_at_ms: ws.updated_at_ms,
            })
            .collect()
    }

    fn list_remote_providers(&self) -> Vec<RemoteProviderSummary> {
        self.inner
            .runtime
            .list_providers()
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                let kind = p.kind();

                RemoteProviderSummary {
                    id: p.id,
                    kind,
                    name: p.name,
                    icon: if p.icon.trim().is_empty() {
                        None
                    } else {
                        Some(p.icon)
                    },
                    accent_color: p.accent_color,
                    enabled: p.enabled,
                }
            })
            .collect()
    }

    fn list_remote_chats(&self) -> Vec<RemoteChatSummary> {
        let records = self
            .inner
            .runtime
            .list_chats(&ChatListFilter {
                include_archived: true,
                ..ChatListFilter::default()
            })
            .unwrap_or_default();

        records
            .into_iter()
            .map(|record| self.record_to_summary(record))
            .collect()
    }

    fn build_chat_summary(&self, chat_id: &ChatId) -> Option<RemoteChatSummary> {
        let record = self.inner.runtime.get_chat(chat_id).ok().flatten()?;

        Some(self.record_to_summary(record))
    }

    fn record_to_summary(&self, record: ChatRecord) -> RemoteChatSummary {
        let rt = &self.inner.runtime;
        let has_unread = self.inner.unread_chats.lock().contains(&record.chat_id);

        let provider_id = record
            .provider_id
            .clone()
            .unwrap_or_else(|| ProviderId::from(record.provider_kind.as_str()));

        let mut phase = if record.hibernated {
            ChatPhase::Idle
        } else {
            ChatPhase::Ready
        };

        let mut is_hibernated = record.hibernated;
        let mut has_pending_permission = false;
        let mut has_pending_question = false;
        let mut has_pending_url_elicitation = false;
        let mut has_artifact_review = false;
        let mut active_subagent_count = 0u32;
        let mut active_bg_task_count = 0u32;
        let mut plan_completed = 0u32;
        let mut plan_total = record.plan.len() as u32;
        let mut latest_preview = None;

        for step in &record.plan {
            if step.status == PlanStepStatus::Completed {
                plan_completed += 1;
            }
        }

        if let Some(snap) = rt.chat_snapshot(&record.chat_id, Some(10)) {
            phase = snap.slots.phase;
            is_hibernated = !rt.is_chat_live(&record.chat_id) && record.hibernated;
            has_pending_permission = !snap.slots.pending_permissions.is_empty();

            has_pending_question = snap
                .slots
                .pending_questions
                .as_ref()
                .is_some_and(|list| !list.is_empty());

            has_pending_url_elicitation = snap
                .slots
                .pending_url_elicitations
                .as_ref()
                .is_some_and(|list| !list.is_empty());

            has_artifact_review = snap.slots.latest_plan_artifact.as_ref().is_some_and(|art| {
                art.request_feedback && art.status == ArtifactStatus::AwaitingReview
            });

            active_subagent_count = snap
                .slots
                .subagents
                .as_ref()
                .map(|list| list.iter().filter(|s| s.status.is_active()).count() as u32)
                .unwrap_or(0);

            active_bg_task_count = snap
                .slots
                .background_tasks
                .as_ref()
                .map(|list| {
                    list.iter()
                        .filter(|t| {
                            matches!(
                                t.status,
                                BackgroundTaskStatus::Pending
                                    | BackgroundTaskStatus::Running
                                    | BackgroundTaskStatus::Stopping
                            )
                        })
                        .count() as u32
                })
                .unwrap_or(0);

            plan_total = snap.slots.plan.len() as u32;

            plan_completed = snap
                .slots
                .plan
                .iter()
                .filter(|step| step.status == PlanStepStatus::Completed)
                .count() as u32;

            for item in snap.items.iter().rev() {
                if let TranscriptItem::AssistantMessage(msg) = item {
                    latest_preview = format_assistant_reply_preview(&msg.text, 140);

                    break;
                }
            }
        }

        RemoteChatSummary {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            provider_id,
            title: record.title,
            custom_title: record.custom_title,
            lifecycle: record.lifecycle,
            kind: record.chat_kind,
            parent_chat_id: record.parent_chat_id,
            phase,
            is_hibernated,
            has_pending_permission,
            has_pending_question,
            has_pending_url_elicitation,
            has_artifact_review,
            has_unread,
            active_subagent_count,
            active_bg_task_count,
            latest_preview,
            plan_completed,
            plan_total,
            changed_files_count: 0,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
        }
    }

    fn build_feed_snapshot(&self) -> Vec<RemoteFeedEntry> {
        let workspaces: HashMap<WorkspaceId, String> = self
            .list_remote_workspaces()
            .into_iter()
            .map(|ws| (ws.id, ws.name))
            .collect();

        let providers: HashMap<ProviderId, String> = self
            .list_remote_providers()
            .into_iter()
            .map(|p| (p.id, p.name))
            .collect();

        let mut entries = Vec::new();

        for chat in self.list_remote_chats() {
            if chat.lifecycle != ChatLifecycle::Open {
                continue;
            }

            let blocker = self.extract_feed_blocker(&chat.chat_id);

            let bucket = if blocker.is_some() || chat.needs_attention() {
                RemoteFeedBucket::NeedsYou
            } else if chat.is_working() {
                RemoteFeedBucket::Working
            } else if chat.has_unread {
                RemoteFeedBucket::Unread
            } else {
                RemoteFeedBucket::Earlier
            };

            let workspace_name = workspaces
                .get(&chat.workspace_id)
                .cloned()
                .unwrap_or_else(|| "Workspace".to_string());

            let provider_name = providers
                .get(&chat.provider_id)
                .cloned()
                .unwrap_or_else(|| chat.provider_id.as_str().to_string());

            entries.push(RemoteFeedEntry {
                chat,
                workspace_name,
                provider_name,
                bucket,
                blocker,
            });
        }

        entries.sort_by(|a, b| {
            let rank = |bucket: RemoteFeedBucket| match bucket {
                RemoteFeedBucket::NeedsYou => 0,
                RemoteFeedBucket::Working => 1,
                RemoteFeedBucket::Unread => 2,
                RemoteFeedBucket::Earlier => 3,
            };

            rank(a.bucket)
                .cmp(&rank(b.bucket))
                .then_with(|| b.chat.updated_at_ms.cmp(&a.chat.updated_at_ms))
        });

        entries
    }

    fn extract_feed_blocker(&self, chat_id: &ChatId) -> Option<RemoteFeedBlocker> {
        let slots = self.inner.runtime.chat_slots(chat_id)?;

        if let Some(perm) = slots.pending_permissions.first() {
            return Some(RemoteFeedBlocker::Permission {
                request_id: perm.permission_request_id.clone(),
                tool_name: format!("{:?}", perm.tool_kind).to_ascii_lowercase(),
                title: perm.title.clone(),
                options: perm.options.clone(),
            });
        }

        if let Some(question) = slots
            .pending_questions
            .as_ref()
            .and_then(|list| list.first())
        {
            let title = question
                .questions
                .first()
                .map(|q| q.prompt.clone())
                .or_else(|| question.message.clone())
                .unwrap_or_else(|| "Question".to_string());

            return Some(RemoteFeedBlocker::Question {
                request_id: question.question_request_id.clone(),
                title,
            });
        }

        if let Some(url_prompt) = slots
            .pending_url_elicitations
            .as_ref()
            .and_then(|list| list.first())
        {
            return Some(RemoteFeedBlocker::UrlElicitation {
                request_id: url_prompt.elicitation_request_id.clone(),
                display_host: url_prompt.display_host.clone(),
                message: url_prompt.message.clone(),
            });
        }

        if let Some(art) = slots.latest_plan_artifact.as_ref()
            && art.request_feedback
            && art.status == ArtifactStatus::AwaitingReview
        {
            return Some(RemoteFeedBlocker::ArtifactReview {
                artifact_id: art.artifact_id.clone(),
                title: art.title.clone(),
            });
        }

        None
    }

    fn build_cached_chat_snapshot(
        &self,
        chat_id: &ChatId,
        page_size: usize,
    ) -> Result<ChatSnapshot, RemoteError> {
        let rt = &self.inner.runtime;

        if let Some(snapshot) = rt.chat_snapshot(chat_id, Some(page_size)) {
            return Ok(snapshot);
        }

        let record = rt
            .get_chat(chat_id)
            .map_err(runtime_err)?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

        let page = rt
            .load_history_tail(chat_id, page_size)
            .map_err(runtime_err)?;

        let start_index = page.first_seq.unwrap_or(0).max(0) as usize;
        let end_index = start_index + page.items.len();

        Ok(ChatSnapshot {
            chat_id: record.chat_id.clone(),
            cursor: ViewCursor {
                revision: 0,
                start_index,
                end_index,
                total_items: page.total_items,
            },
            items: page.items,
            slots: ViewSlots {
                phase: ChatPhase::Idle,
                title: record.effective_title().to_string(),
                plan: record.plan,
                usage: record.usage,
                ..ViewSlots::default()
            },
        })
    }
}

fn spawn_chat_patch_forwarder(
    channel: EncryptedChannel,
    mut patch_rx: broadcast::Receiver<ChatPatch>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match patch_rx.recv().await {
                Ok(patch) => {
                    let event = RemoteControlMessage::Event {
                        event: Box::new(RemoteEvent::ChatPatch { patch }),
                    };

                    if channel.send_control_async(&event).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

fn spawn_subagent_forwarder(
    channel: EncryptedChannel,
    chat_id: ChatId,
    target_subagent_id: SubagentId,
    mut rx: broadcast::Receiver<SubagentStreamEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut active_id = target_subagent_id;

        loop {
            match rx.recv().await {
                Ok(SubagentStreamEvent::Patch { subagent_id, patch })
                    if subagent_id == active_id =>
                {
                    let msg = RemoteControlMessage::Event {
                        event: Box::new(RemoteEvent::SubagentPatch {
                            chat_id: chat_id.clone(),
                            subagent_id,
                            patch,
                        }),
                    };

                    if channel.send_control_async(&msg).await.is_err() {
                        break;
                    }
                }
                Ok(SubagentStreamEvent::SummaryUpdated(summary))
                    if summary.subagent_id == active_id =>
                {
                    let msg = RemoteControlMessage::Event {
                        event: Box::new(RemoteEvent::SubagentSummaryUpdated {
                            chat_id: chat_id.clone(),
                            summary,
                        }),
                    };

                    if channel.send_control_async(&msg).await.is_err() {
                        break;
                    }
                }
                Ok(SubagentStreamEvent::Rebound {
                    from_subagent_id,
                    to_subagent_id,
                }) if from_subagent_id == active_id => {
                    active_id = to_subagent_id.clone();

                    let msg = RemoteControlMessage::Event {
                        event: Box::new(RemoteEvent::SubagentRebound {
                            chat_id: chat_id.clone(),
                            old_id: from_subagent_id,
                            new_id: to_subagent_id,
                        }),
                    };

                    if channel.send_control_async(&msg).await.is_err() {
                        break;
                    }
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

fn spawn_bgtask_poller(
    runtime: Arc<AppRuntime>,
    channel: EncryptedChannel,
    chat_id: ChatId,
    task_id: BackgroundTaskId,
    mut last_len: usize,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            sleep(Duration::from_millis(750)).await;

            let Ok(Some(snap)) = runtime.load_background_task_output(&chat_id, &task_id) else {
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

                let msg = RemoteControlMessage::Event {
                    event: Box::new(RemoteEvent::BackgroundTaskOutput {
                        chat_id: chat_id.clone(),
                        delta: Box::new(delta),
                    }),
                };

                if channel.send_control_async(&msg).await.is_err() {
                    break;
                }
            }

            if !snap.streaming {
                break;
            }
        }
    })
}

fn load_or_create_host_identity(runtime: &AppRuntime) -> Result<DeviceKey, RemoteTransportError> {
    let db = runtime.db().lock();
    let cipher = runtime.cipher();

    if let Some(existing) = db
        .get_remote_host_config()
        .map_err(|err| RemoteTransportError::Storage(err.to_string()))?
        && !existing.device_private_key_enc.is_empty()
        && let Some(priv_bytes) =
            cipher.decrypt_bytes_with_aad(&existing.device_private_key_enc, HOST_PRIVKEY_AAD)
        && let Ok(priv_arr) = <[u8; 32]>::try_from(priv_bytes)
        && let Ok(pub_arr) = decode_public_key_b64(&existing.device_public_key_b64)
    {
        return Ok(DeviceKey::from_parts(priv_arr, pub_arr));
    }

    let key = DeviceKey::generate()?;

    let enc_priv = cipher
        .encrypt_bytes_with_aad(key.private_bytes(), HOST_PRIVKEY_AAD)
        .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

    let initial = StoredRemoteHostConfig {
        enabled: false,
        device_name: default_host_name(),
        lan_enabled: true,
        lan_port: REMOTE_DEFAULT_LAN_PORT,
        lan_announce: true,
        lan_wss_urls: Vec::new(),
        web_app_url: None,
        relay_url: None,
        relay_access_key_enc: None,
        relay_host_token_enc: None,
        device_private_key_enc: enc_priv,
        device_public_key_b64: key.public_key_b64(),
        wt_cert_current: None,
        wt_cert_next: None,
        updated_at_ms: now_ms(),
    };

    db.upsert_remote_host_config(&initial)
        .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

    Ok(key)
}

fn default_host_name() -> String {
    gethostname::gethostname()
        .to_string_lossy()
        .trim()
        .trim_end_matches(".local")
        .to_string()
}

fn sanitize_device_name(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        "Mobile Device".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn current_platform() -> RemoteDevicePlatform {
    #[cfg(target_os = "macos")]
    {
        RemoteDevicePlatform::Macos
    }

    #[cfg(target_os = "windows")]
    {
        RemoteDevicePlatform::Windows
    }

    #[cfg(target_os = "linux")]
    {
        RemoteDevicePlatform::Linux
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        RemoteDevicePlatform::Other
    }
}

fn to_json_value<T: serde::Serialize>(value: T) -> Result<Value, RemoteError> {
    serde_json::to_value(value)
        .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))
}

fn runtime_err(err: RuntimeError) -> RemoteError {
    let msg = err.user_message();

    let code = match err.code() {
        DomainErrorCode::NotFound => RemoteErrorCode::NotFound,
        DomainErrorCode::InvalidRequest => RemoteErrorCode::BadRequest,
        DomainErrorCode::NotReady => RemoteErrorCode::Unavailable,
        _ => RemoteErrorCode::Internal,
    };

    RemoteError::new(code, msg)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
