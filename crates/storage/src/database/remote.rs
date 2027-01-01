use nmd_base::id::DeviceId;
use nmd_protocol::remote::RemoteCapabilityScopes;
use rusqlite::{Result as SqliteResult, Row, params};
use serde::{Deserialize, Serialize};

use crate::database::query_helpers::{RowCursor, exec_cached, exec_changed, query_all, query_opt};
use crate::database::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;
use crate::records::{
    RemoteDeviceHandshakeUpdate, RemoteDevicePushUpdate, StoredRemoteHostConfig,
    StoredRemoteOutboundPeer, StoredRemotePairedDevice, StoredWebTransportCert,
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredWtCertPayload {
    pub(crate) cert_der: Vec<u8>,
    pub(crate) expires_at_ms: u64,
}

impl StoredWtCertPayload {
    fn from_cert(cert: &StoredWebTransportCert) -> Self {
        Self {
            cert_der: cert.cert_der.clone(),
            expires_at_ms: cert.expires_at_ms,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteHostConfigPayload {
    pub(crate) enabled: bool,
    pub(crate) device_name: String,
    pub(crate) lan_enabled: bool,
    pub(crate) lan_port: u16,
    pub(crate) lan_announce: bool,
    #[serde(default)]
    pub(crate) lan_wss_urls: Vec<String>,
    #[serde(default)]
    pub(crate) web_app_url: Option<String>,
    #[serde(default)]
    pub(crate) relay_url: Option<String>,
    #[serde(default)]
    pub(crate) relay_fallback_url: Option<String>,
    pub(crate) device_public_key_b64: String,
    #[serde(default)]
    pub(crate) wt_cert_current: Option<StoredWtCertPayload>,
    #[serde(default)]
    pub(crate) wt_cert_next: Option<StoredWtCertPayload>,
}

fn assemble_wt_cert(
    meta: Option<StoredWtCertPayload>,
    key_der_enc: Option<Vec<u8>>,
) -> Option<StoredWebTransportCert> {
    let meta = meta?;

    Some(StoredWebTransportCert {
        cert_der: meta.cert_der,
        key_der_enc: key_der_enc?,
        expires_at_ms: meta.expires_at_ms,
    })
}

fn map_remote_host_config_row(row: &Row<'_>) -> SqliteResult<StoredRemoteHostConfig> {
    let mut c = RowCursor::new(row);
    let payload: RemoteHostConfigPayload = c.json()?;
    let relay_access_key_enc: Option<Vec<u8>> = c.next()?;
    let relay_host_token_enc: Option<Vec<u8>> = c.next()?;
    let device_private_key_enc: Vec<u8> = c.next()?;
    let wt_cert_current_key_enc: Option<Vec<u8>> = c.next()?;
    let wt_cert_next_key_enc: Option<Vec<u8>> = c.next()?;
    let updated_at_ms = c.u64_ms()?;

    Ok(StoredRemoteHostConfig {
        enabled: payload.enabled,
        device_name: payload.device_name,
        lan_enabled: payload.lan_enabled,
        lan_port: payload.lan_port,
        lan_announce: payload.lan_announce,
        lan_wss_urls: payload.lan_wss_urls,
        web_app_url: payload.web_app_url,
        relay_url: payload.relay_url,
        relay_fallback_url: payload.relay_fallback_url,
        relay_access_key_enc,
        relay_host_token_enc,
        device_private_key_enc,
        device_public_key_b64: payload.device_public_key_b64,
        wt_cert_current: assemble_wt_cert(payload.wt_cert_current, wt_cert_current_key_enc),
        wt_cert_next: assemble_wt_cert(payload.wt_cert_next, wt_cert_next_key_enc),
        updated_at_ms,
    })
}

fn map_remote_paired_device_row(row: &Row<'_>) -> SqliteResult<StoredRemotePairedDevice> {
    let mut c = RowCursor::new(row);
    let mut device: StoredRemotePairedDevice = c.json()?;
    device.paired_at_ms = c.u64_ms()?;
    device.push_key_enc = c.next()?;
    Ok(device)
}

fn map_remote_outbound_peer_row(row: &Row<'_>) -> SqliteResult<StoredRemoteOutboundPeer> {
    let mut c = RowCursor::new(row);
    let mut peer: StoredRemoteOutboundPeer = c.json()?;
    peer.paired_at_ms = c.u64_ms()?;
    peer.last_connected_at_ms = c.u64_ms()?;
    peer.last_sent_hello_ms = c.u64_ms()?;
    peer.relay_access_key_enc = c.next()?;

    Ok(peer)
}

impl DbRead<'_> {
    pub fn get_remote_host_config(&self) -> Result<Option<StoredRemoteHostConfig>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT config_json, relay_access_key_enc, relay_host_token_enc,
                    device_private_key_enc, wt_cert_current_key_enc, wt_cert_next_key_enc,
                    updated_at_ms
             FROM remote_host_config
             WHERE id = 1",
            [],
            map_remote_host_config_row,
        )
    }

    pub fn list_remote_paired_devices(
        &self,
    ) -> Result<Vec<StoredRemotePairedDevice>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, paired_at_ms, push_key_enc
             FROM remote_paired_devices
             ORDER BY last_seen_at_ms DESC, paired_at_ms DESC",
            [],
            map_remote_paired_device_row,
        )
    }

    pub fn get_remote_paired_device(
        &self,
        device_id: &DeviceId,
    ) -> Result<Option<StoredRemotePairedDevice>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, paired_at_ms, push_key_enc
             FROM remote_paired_devices WHERE device_id = ?1",
            [device_id.as_str()],
            map_remote_paired_device_row,
        )
    }

    pub fn find_remote_paired_device_by_public_key(
        &self,
        public_key_b64: &str,
    ) -> Result<Option<StoredRemotePairedDevice>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, paired_at_ms, push_key_enc
             FROM remote_paired_devices WHERE public_key_b64 = ?1",
            [public_key_b64],
            map_remote_paired_device_row,
        )
    }

    pub fn list_remote_outbound_peers(
        &self,
    ) -> Result<Vec<StoredRemoteOutboundPeer>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, paired_at_ms, last_connected_at_ms, last_sent_hello_ms,
                    relay_access_key_enc
             FROM remote_outbound_peers
             ORDER BY last_connected_at_ms DESC, paired_at_ms DESC",
            [],
            map_remote_outbound_peer_row,
        )
    }

    pub fn get_remote_outbound_peer(
        &self,
        host_id: &DeviceId,
    ) -> Result<Option<StoredRemoteOutboundPeer>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, paired_at_ms, last_connected_at_ms, last_sent_hello_ms,
                    relay_access_key_enc
             FROM remote_outbound_peers
             WHERE host_id = ?1",
            [host_id.as_str()],
            map_remote_outbound_peer_row,
        )
    }
}

impl DbWrite<'_> {
    pub fn upsert_remote_host_config(
        &mut self,
        config: &StoredRemoteHostConfig,
    ) -> Result<(), StorageError> {
        let payload = RemoteHostConfigPayload {
            enabled: config.enabled,
            device_name: config.device_name.clone(),
            lan_enabled: config.lan_enabled,
            lan_port: config.lan_port,
            lan_announce: config.lan_announce,
            lan_wss_urls: config.lan_wss_urls.clone(),
            web_app_url: config.web_app_url.clone(),
            relay_url: config.relay_url.clone(),
            relay_fallback_url: config.relay_fallback_url.clone(),
            device_public_key_b64: config.device_public_key_b64.clone(),
            wt_cert_current: config
                .wt_cert_current
                .as_ref()
                .map(StoredWtCertPayload::from_cert),
            wt_cert_next: config
                .wt_cert_next
                .as_ref()
                .map(StoredWtCertPayload::from_cert),
        };
        let config_json = serde_json::to_string(&payload)?;

        exec_cached(
            self.raw(),
            "INSERT INTO remote_host_config (
               id, config_json, relay_access_key_enc, relay_host_token_enc,
               device_private_key_enc, wt_cert_current_key_enc, wt_cert_next_key_enc,
               updated_at_ms
             )
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               config_json = excluded.config_json,
               relay_access_key_enc = excluded.relay_access_key_enc,
               relay_host_token_enc = excluded.relay_host_token_enc,
               device_private_key_enc = excluded.device_private_key_enc,
               wt_cert_current_key_enc = excluded.wt_cert_current_key_enc,
               wt_cert_next_key_enc = excluded.wt_cert_next_key_enc,
               updated_at_ms = excluded.updated_at_ms",
            params![
                config_json,
                config.relay_access_key_enc.as_deref(),
                config.relay_host_token_enc.as_deref(),
                config.device_private_key_enc.as_slice(),
                config
                    .wt_cert_current
                    .as_ref()
                    .map(|c| c.key_der_enc.as_slice()),
                config
                    .wt_cert_next
                    .as_ref()
                    .map(|c| c.key_der_enc.as_slice()),
                u64_to_i64(config.updated_at_ms),
            ],
        )?;

        Ok(())
    }

    pub fn upsert_remote_paired_device(
        &mut self,
        device: &StoredRemotePairedDevice,
    ) -> Result<(), StorageError> {
        let payload_json = serde_json::to_string(device)?;

        exec_cached(
            self.raw(),
            "INSERT INTO remote_paired_devices (
               device_id, public_key_b64, paired_at_ms, last_seen_at_ms,
               last_hello_ms, push_key_enc, payload_json
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(device_id) DO UPDATE SET
               public_key_b64 = excluded.public_key_b64,
               last_seen_at_ms = excluded.last_seen_at_ms,
               last_hello_ms = excluded.last_hello_ms,
               push_key_enc = excluded.push_key_enc,
               payload_json = excluded.payload_json",
            params![
                device.device_id.as_str(),
                device.public_key_b64,
                u64_to_i64(device.paired_at_ms),
                u64_to_i64(device.last_seen_at_ms),
                u64_to_i64(device.last_hello_ms),
                device.push_key_enc.as_deref(),
                payload_json,
            ],
        )?;

        Ok(())
    }

    fn mutate_paired_device(
        &mut self,
        device_id: &DeviceId,
        mutate: impl FnOnce(&mut StoredRemotePairedDevice) -> bool,
    ) -> Result<bool, StorageError> {
        self.transaction(|tx| {
            let Some(mut device) = tx.read().get_remote_paired_device(device_id)? else {
                return Ok(false);
            };

            if !mutate(&mut device) {
                return Ok(false);
            }

            let payload_json = serde_json::to_string(&device)?;

            exec_changed(
                tx.raw(),
                "UPDATE remote_paired_devices
                 SET last_seen_at_ms = ?1, last_hello_ms = ?2, push_key_enc = ?3, payload_json = ?4
                 WHERE device_id = ?5",
                params![
                    u64_to_i64(device.last_seen_at_ms),
                    u64_to_i64(device.last_hello_ms),
                    device.push_key_enc.as_deref(),
                    payload_json,
                    device.device_id.as_str(),
                ],
            )
        })
    }

    /// Atomically updates paired-device metadata and advances `last_hello_ms` only when the
    /// offered timestamp is strictly greater than the previously persisted value, preventing
    /// concurrent or replayed handshakes from bypassing anti-replay protection.
    pub fn update_remote_paired_device_handshake(
        &mut self,
        update: &RemoteDeviceHandshakeUpdate,
    ) -> Result<bool, StorageError> {
        self.mutate_paired_device(&update.device_id, |device| {
            if device.last_hello_ms >= update.last_hello_ms {
                return false;
            }

            device.name = update.name.clone();
            device.platform = update.platform;
            device.app_version = update.app_version.clone();
            device.last_seen_at_ms = update.last_seen_at_ms;
            device.last_hello_ms = update.last_hello_ms;

            true
        })
    }

    pub fn update_remote_paired_device_push(
        &mut self,
        update: &RemoteDevicePushUpdate,
    ) -> Result<bool, StorageError> {
        self.mutate_paired_device(&update.device_id, |device| {
            device.push_endpoint = update.push_endpoint.clone();
            device.push_token = update.push_token.clone();
            device.push_environment = update.push_environment;
            device.push_key_enc = update.push_key_enc.clone();
            device.push_types = update.push_types.clone();
            true
        })
    }

    pub fn update_remote_paired_device_scopes(
        &mut self,
        device_id: &DeviceId,
        scopes: RemoteCapabilityScopes,
    ) -> Result<bool, StorageError> {
        self.mutate_paired_device(device_id, |device| {
            if device.scopes == scopes {
                return false;
            }
            device.scopes = scopes;
            true
        })
    }

    pub fn delete_remote_paired_device(
        &mut self,
        device_id: &DeviceId,
    ) -> Result<bool, StorageError> {
        exec_changed(
            self.raw(),
            "DELETE FROM remote_paired_devices WHERE device_id = ?1",
            [device_id.as_str()],
        )
    }

    pub fn upsert_remote_outbound_peer(
        &mut self,
        peer: &StoredRemoteOutboundPeer,
    ) -> Result<(), StorageError> {
        let payload_json = serde_json::to_string(peer)?;

        exec_cached(
            self.raw(),
            "INSERT INTO remote_outbound_peers (
               host_id, host_public_key_b64, paired_at_ms, last_connected_at_ms,
               last_sent_hello_ms, relay_access_key_enc, payload_json
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(host_id) DO UPDATE SET
               host_public_key_b64 = excluded.host_public_key_b64,
               last_connected_at_ms = excluded.last_connected_at_ms,
               last_sent_hello_ms = excluded.last_sent_hello_ms,
               relay_access_key_enc = excluded.relay_access_key_enc,
               payload_json = excluded.payload_json",
            params![
                peer.host_id.as_str(),
                peer.host_public_key_b64,
                u64_to_i64(peer.paired_at_ms),
                u64_to_i64(peer.last_connected_at_ms),
                u64_to_i64(peer.last_sent_hello_ms),
                peer.relay_access_key_enc.as_deref(),
                payload_json,
            ],
        )?;

        Ok(())
    }

    pub fn replace_remote_outbound_peers(
        &mut self,
        peers: &[StoredRemoteOutboundPeer],
    ) -> Result<(), StorageError> {
        self.transaction(|tx| {
            tx.raw().execute("DELETE FROM remote_outbound_peers", [])?;

            for peer in peers {
                tx.upsert_remote_outbound_peer(peer)?;
            }

            Ok(())
        })
    }

    pub fn delete_remote_outbound_peer(
        &mut self,
        host_id: &DeviceId,
    ) -> Result<bool, StorageError> {
        exec_changed(
            self.raw(),
            "DELETE FROM remote_outbound_peers WHERE host_id = ?1",
            [host_id.as_str()],
        )
    }
}
