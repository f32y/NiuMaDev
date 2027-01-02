//! Remote host configuration updates, pairing lifecycle, device revocation, relay secrets, and host identity.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use gpui_tokio::run_blocking;
use nmd_base::FieldUpdate;
use nmd_base::id::DeviceId;
use nmd_chat::runtime::ChatRuntime;
use nmd_platform::dirs::current_os_tag;
use nmd_remote_core::protocol::{
    REMOTE_DEFAULT_LAN_PORT, REMOTE_DEFAULT_WEB_APP_URL, RemoteActivePairing,
    RemoteCapabilityScopes, RemoteConnectionPath, RemoteDevicePlatform, RemoteEvent,
    RemoteHostConfigUpdate, RemoteHostHello, RemoteHostOffer, RemoteHostStatus,
    RemotePairedDeviceSummary, RemotePairingMode, RemoteRelayConfigSummary, RemoteRelayHint,
};
use nmd_remote_core::{DeviceKey, decode_public_key_b64, encode_public_key_b64};
use nmd_storage::records::{StoredRemoteHostConfig, StoredRemotePairedDevice};
use zeroize::Zeroizing;

use crate::error::RemoteTransportError;
use crate::host_service::{
    HOST_PRIVKEY_AAD, RELAY_ACCESS_KEY_AAD, RELAY_HOST_TOKEN_AAD, RemoteHostService, now_ms,
};
use crate::lan::enumerate_lan_addresses;
use crate::lan_wt::advertised_cert_hashes;
use crate::ws_channel::WS_CLOSE_DEVICE_REVOKED;

impl RemoteHostService {
    /// Returns the current desktop status snapshot for Settings › Remote.
    pub async fn status(&self) -> RemoteHostStatus {
        let host_pub_b64 = self.inner.host_key.public_key_b64();

        let (cfg, paired_rows) = self
            .inner
            .runtime
            .db()
            .read(move |db| {
                let cfg = db
                    .get_remote_host_config()
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| default_stored_config(host_pub_b64));

                let paired = db.list_remote_paired_devices().unwrap_or_default();
                Ok((cfg, paired))
            })
            .await
            .unwrap_or_else(|_| {
                (
                    default_stored_config(self.inner.host_key.public_key_b64()),
                    Vec::new(),
                )
            });

        let (bound_lan_addr, lan_wt_active, relay_state, fallback_relay_state) = {
            let transport = self.inner.transport.lock();

            (
                transport.bound_lan_addr,
                transport.bound_lan_wt_addr.is_some(),
                transport.relays[0].status_rx.borrow().clone(),
                transport.relays[1].status_rx.borrow().clone(),
            )
        };

        let lan_addresses = self
            .resolve_advertised_lan_addresses(&cfg, bound_lan_addr)
            .await;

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
                    push_enabled: row.push_token.is_some() && !row.push_types.is_empty(),
                    push_kinds: row.push_types,
                    scopes: row.scopes,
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
                fallback_url: cfg.relay_fallback_url,
                fallback_status: fallback_relay_state.status,
                fallback_last_error: fallback_relay_state.last_error,
            },
            paired_devices,
            active_pairing,
        }
    }

    /// Applies a partial host configuration update from desktop Settings and reconciles listeners.
    pub async fn update_config(
        &self,
        patch: RemoteHostConfigUpdate,
    ) -> Result<RemoteHostStatus, RemoteTransportError> {
        let mut cfg = self.load_stored_config().await;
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

        match patch.web_app_url {
            FieldUpdate::Unchanged => {}
            FieldUpdate::Clear => cfg.web_app_url = None,
            FieldUpdate::Set(raw) => {
                let normalized = raw.trim().trim_end_matches('/').to_string();
                cfg.web_app_url = (!normalized.is_empty()).then_some(normalized);
            }
        }

        match patch.relay_url {
            FieldUpdate::Unchanged => {}
            FieldUpdate::Clear => {
                cfg.relay_url = None;
            }
            FieldUpdate::Set(raw) => {
                let normalized = raw.trim().to_string();
                cfg.relay_url = (!normalized.is_empty()).then_some(normalized);
            }
        }

        match patch.relay_fallback_url {
            FieldUpdate::Unchanged => {}
            FieldUpdate::Clear => {
                cfg.relay_fallback_url = None;
            }
            FieldUpdate::Set(raw) => {
                let normalized = raw.trim().to_string();
                cfg.relay_fallback_url = (!normalized.is_empty()).then_some(normalized);
            }
        }

        // Keep primary occupied if only fallback is set, and drop duplicates.
        if cfg.relay_url.is_none() && cfg.relay_fallback_url.is_some() {
            cfg.relay_url = cfg.relay_fallback_url.take();
        }
        if cfg.relay_url.is_some() && cfg.relay_fallback_url == cfg.relay_url {
            cfg.relay_fallback_url = None;
        }
        if cfg.relay_url.is_none() {
            cfg.relay_access_key_enc = None;
        }

        match patch.relay_access_key {
            FieldUpdate::Unchanged => {}
            FieldUpdate::Clear => cfg.relay_access_key_enc = None,
            FieldUpdate::Set(raw) => {
                let plain = raw.trim();

                cfg.relay_access_key_enc = if plain.is_empty() {
                    None
                } else {
                    Some(
                        self.inner
                            .runtime
                            .cipher()
                            .encrypt_with_aad(plain, RELAY_ACCESS_KEY_AAD)
                            .map_err(|err| RemoteTransportError::Storage(err.to_string()))?,
                    )
                };
            }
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
        let cfg_for_write = cfg.clone();

        self.inner
            .runtime
            .db()
            .write(move |db| db.upsert_remote_host_config(&cfg_for_write))
            .await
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

        Ok(self.status().await)
    }

    /// Starts a new 5-minute single-use `nmd://pair?v=3&...` (and Web `#pair=...`) pairing session.
    pub async fn start_pairing(&self) -> Result<RemoteActivePairing, RemoteTransportError> {
        self.start_pairing_with_mode(RemotePairingMode::Unidirectional)
            .await
    }

    /// Starts a new 5-minute single-use pairing session with an explicit pairing mode
    /// (`Unidirectional` for mobile/web or `Mutual` for computer-to-computer pairing).
    pub async fn start_pairing_with_mode(
        &self,
        mode: RemotePairingMode,
    ) -> Result<RemoteActivePairing, RemoteTransportError> {
        let cfg = self.load_stored_config().await;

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

        let lan_addresses = self
            .resolve_advertised_lan_addresses(&cfg, bound_addr)
            .await;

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

        let active = self.inner.pairing.lock().start_with_mode(
            self.host_id(),
            *self.inner.host_key.public_bytes(),
            cfg.device_name,
            lan_addresses,
            lan_wt_cert_hashes,
            cfg.lan_wss_urls,
            relay,
            web_origin,
            mode,
        )?;

        Ok(active)
    }

    /// Builds this host's current `RemoteHostOffer` to send during outbound mutual pairing.
    pub async fn build_host_offer(&self) -> RemoteHostOffer {
        let hello = self.build_host_hello(false, None, false).await;

        RemoteHostOffer {
            host_id: hello.host_id,
            host_name: hello.host_name,
            platform: hello.platform,
            app_version: hello.app_version,
            lan_addresses: hello.lan_addresses,
            lan_wt_cert_hashes: hello.lan_wt_cert_hashes,
            lan_wss_urls: hello.lan_wss_urls,
            relay: hello.relay,
        }
    }

    /// Persists the remote computer as an authorized inbound paired device on this host after an
    /// outbound mutual pairing handshake succeeds (`host_hello.mutual_accepted == true`).
    pub async fn register_mutual_inbound_peer(
        &self,
        host_public_key: &[u8; 32],
        host_hello: &RemoteHostHello,
        now: u64,
    ) -> Result<(), RemoteTransportError> {
        let record = StoredRemotePairedDevice {
            device_id: host_hello.host_id.clone(),
            public_key_b64: encode_public_key_b64(host_public_key),
            name: sanitize_device_name(&host_hello.host_name),
            platform: host_hello.platform,
            app_version: host_hello.app_version.clone(),
            paired_at_ms: now,
            last_seen_at_ms: now,
            last_hello_ms: 0,
            push_endpoint: None,
            push_token: None,
            push_environment: None,
            push_key_enc: None,
            push_types: Vec::new(),
            scopes: RemoteCapabilityScopes::personal_default(),
        };

        self.inner
            .runtime
            .db()
            .write(move |db| db.upsert_remote_paired_device(&record))
            .await
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))
    }

    pub fn cancel_pairing(&self) {
        self.inner.pairing.lock().cancel();
    }

    /// Updates the in-app capability scopes for a paired device, applying immediately to any
    /// currently open channels for that device without requiring a reconnect.
    pub async fn set_device_scopes(
        &self,
        device_id: &DeviceId,
        scopes: RemoteCapabilityScopes,
    ) -> Result<bool, RemoteTransportError> {
        let dev_id = device_id.clone();

        let updated = self
            .inner
            .runtime
            .db()
            .write(move |db| db.update_remote_paired_device_scopes(&dev_id, scopes))
            .await
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

        if let Some(list) = self.inner.clients.lock().get(device_id) {
            for client in list {
                client.scopes.store(scopes.bits(), Ordering::Relaxed);
            }
        }

        Ok(updated)
    }

    /// Revokes a paired device, immediately closing all its sockets with `4403`.
    pub async fn revoke_device(&self, device_id: &DeviceId) -> Result<bool, RemoteTransportError> {
        let removed_channels = self.inner.clients.lock().remove(device_id);
        let removed_parked = self.take_parked_sessions_for_device(device_id);

        for parked in removed_parked {
            parked.shutdown();
        }

        if let Some(list) = removed_channels {
            for client in list {
                client.event_sink.close();
                client
                    .channel
                    .close(WS_CLOSE_DEVICE_REVOKED, "device revoked");
            }

            self.publish_inbound_connections();
        }

        let dev_id = device_id.clone();

        let deleted = self
            .inner
            .runtime
            .db()
            .write(move |db| db.delete_remote_paired_device(&dev_id))
            .await
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

        Ok(deleted)
    }

    pub(super) async fn load_stored_config(&self) -> StoredRemoteHostConfig {
        let host_pub_b64 = self.inner.host_key.public_key_b64();

        self.inner
            .runtime
            .db()
            .read(|db| db.get_remote_host_config())
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| default_stored_config(host_pub_b64))
    }

    pub(super) async fn resolve_advertised_lan_addresses(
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

        // Interface discovery calls synchronous OS APIs such as GetAdaptersAddresses.
        run_blocking(move || {
            let start = Instant::now();
            let addresses = enumerate_lan_addresses(bound_addr.port());
            let elapsed = start.elapsed();

            if elapsed >= Duration::from_secs(1) {
                tracing::warn!(
                    elapsed_ms = elapsed.as_millis() as u64,
                    "slow LAN interface discovery"
                );
            }

            addresses
        })
        .await
        .unwrap_or_default()
    }

    pub(super) fn decrypt_relay_hint(
        &self,
        cfg: &StoredRemoteHostConfig,
    ) -> Option<RemoteRelayHint> {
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

        let mut fallback_urls = Vec::new();

        if let Some(fallback) = cfg.relay_fallback_url.as_deref().map(str::trim)
            && !fallback.is_empty()
            && fallback != url
        {
            fallback_urls.push(fallback.to_string());
        }

        Some(RemoteRelayHint {
            url: url.to_string(),
            access_key,
            fallback_urls,
        })
    }

    pub(super) fn decrypt_relay_host_token(&self, cfg: &StoredRemoteHostConfig) -> Option<String> {
        let enc = cfg.relay_host_token_enc.as_ref()?;
        self.inner
            .runtime
            .cipher()
            .decrypt_with_aad(enc, RELAY_HOST_TOKEN_AAD)
    }
}

fn default_stored_config(device_public_key_b64: String) -> StoredRemoteHostConfig {
    StoredRemoteHostConfig {
        enabled: false,
        device_name: default_host_name(),
        lan_enabled: true,
        lan_port: REMOTE_DEFAULT_LAN_PORT,
        lan_announce: true,
        lan_wss_urls: Vec::new(),
        web_app_url: None,
        relay_url: None,
        relay_fallback_url: None,
        relay_access_key_enc: None,
        relay_host_token_enc: None,
        device_private_key_enc: Vec::new(),
        device_public_key_b64,
        wt_cert_current: None,
        wt_cert_next: None,
        updated_at_ms: now_ms(),
    }
}

pub(super) async fn load_or_create_host_identity(
    runtime: &ChatRuntime,
) -> Result<DeviceKey, RemoteTransportError> {
    let cipher = runtime.cipher();

    let existing = runtime
        .db()
        .read(|db| db.get_remote_host_config())
        .await
        .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

    if let Some(existing) = existing
        && !existing.device_private_key_enc.is_empty()
        && let Some(priv_bytes) =
            cipher.decrypt_bytes_with_aad(&existing.device_private_key_enc, HOST_PRIVKEY_AAD)
    {
        let priv_bytes = Zeroizing::new(priv_bytes);

        if let Ok(priv_arr) = <[u8; 32]>::try_from(priv_bytes.as_slice())
            && let Ok(pub_arr) = decode_public_key_b64(&existing.device_public_key_b64)
        {
            let priv_arr = Zeroizing::new(priv_arr);
            return Ok(DeviceKey::from_parts(*priv_arr, pub_arr));
        }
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
        relay_fallback_url: None,
        relay_access_key_enc: None,
        relay_host_token_enc: None,
        device_private_key_enc: enc_priv,
        device_public_key_b64: key.public_key_b64(),
        wt_cert_current: None,
        wt_cert_next: None,
        updated_at_ms: now_ms(),
    };

    runtime
        .db()
        .write(move |db| db.upsert_remote_host_config(&initial))
        .await
        .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

    Ok(key)
}

pub(super) fn default_host_name() -> String {
    gethostname::gethostname()
        .to_string_lossy()
        .trim()
        .trim_end_matches(".local")
        .to_string()
}

pub(super) fn sanitize_device_name(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        "Mobile Device".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

pub(super) fn current_platform() -> RemoteDevicePlatform {
    match current_os_tag() {
        "macos" => RemoteDevicePlatform::Macos,
        "windows" => RemoteDevicePlatform::Windows,
        "linux" => RemoteDevicePlatform::Linux,
        _ => RemoteDevicePlatform::Other,
    }
}
