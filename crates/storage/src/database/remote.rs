use nmd_base::id::DeviceId;
use nmd_protocol::remote::{RemoteDevicePlatform, RemotePushEnvironment, RemotePushType};
use rusqlite::types::Type;
use rusqlite::{Error as SqlError, Result as SqliteResult, Row, params};
use serde::{Deserialize, Serialize};

use super::query_helpers::{RowCursor, exec_cached, query_all, query_opt};
use super::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;
use crate::records::{
    RemoteDeviceHandshakeUpdate, RemoteDevicePushUpdate, StoredRemoteHostConfig,
    StoredRemotePairedDevice, StoredWebTransportCert,
};

const REMOTE_PAIRED_DEVICE_COLUMNS: &str = "device_id, public_key_b64, name, platform, app_version,
  paired_at_ms, last_seen_at_ms, last_hello_ms,
  push_endpoint, push_token, push_environment, push_key_enc, push_kinds_json";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredWtCertPayload {
    pub(crate) cert_der: Vec<u8>,
    pub(crate) expires_at_ms: u64,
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
    let config_json = c.text()?;
    let payload: RemoteHostConfigPayload = serde_json::from_str(&config_json)
        .map_err(|err| SqlError::FromSqlConversionFailure(0, Type::Text, Box::new(err)))?;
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
    let device_id: DeviceId = c.id()?;
    let public_key_b64 = c.text()?;
    let name = c.text()?;
    let platform = RemoteDevicePlatform::parse(&c.text()?);
    let app_version = c.text()?;
    let paired_at_ms = c.u64_ms()?;
    let last_seen_at_ms = c.u64_ms()?;
    let last_hello_ms = c.u64_ms()?;
    let push_endpoint = c.opt_text()?;
    let push_token = c.opt_text()?;

    let push_environment = c
        .opt_text()?
        .as_deref()
        .and_then(RemotePushEnvironment::parse);

    let push_key_enc: Option<Vec<u8>> = c.next()?;
    let push_types = c.json_array::<RemotePushType>("remote_paired_devices.push_kinds_json")?;

    Ok(StoredRemotePairedDevice {
        device_id,
        public_key_b64,
        name,
        platform,
        app_version,
        paired_at_ms,
        last_seen_at_ms,
        last_hello_ms,
        push_endpoint,
        push_token,
        push_environment,
        push_key_enc,
        push_types,
    })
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
        let sql = format!(
            "SELECT {REMOTE_PAIRED_DEVICE_COLUMNS}
             FROM remote_paired_devices
             ORDER BY last_seen_at_ms DESC, paired_at_ms DESC"
        );
        query_all(self.raw(), &sql, [], map_remote_paired_device_row)
    }

    pub fn get_remote_paired_device(
        &self,
        device_id: &DeviceId,
    ) -> Result<Option<StoredRemotePairedDevice>, StorageError> {
        let sql = format!(
            "SELECT {REMOTE_PAIRED_DEVICE_COLUMNS}
             FROM remote_paired_devices
             WHERE device_id = ?1"
        );

        query_opt(
            self.raw(),
            &sql,
            [device_id.as_str()],
            map_remote_paired_device_row,
        )
    }

    pub fn find_remote_paired_device_by_public_key(
        &self,
        public_key_b64: &str,
    ) -> Result<Option<StoredRemotePairedDevice>, StorageError> {
        let sql = format!(
            "SELECT {REMOTE_PAIRED_DEVICE_COLUMNS}
             FROM remote_paired_devices
             WHERE public_key_b64 = ?1"
        );

        query_opt(
            self.raw(),
            &sql,
            [public_key_b64],
            map_remote_paired_device_row,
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
                .map(|c| StoredWtCertPayload {
                    cert_der: c.cert_der.clone(),
                    expires_at_ms: c.expires_at_ms,
                }),
            wt_cert_next: config.wt_cert_next.as_ref().map(|c| StoredWtCertPayload {
                cert_der: c.cert_der.clone(),
                expires_at_ms: c.expires_at_ms,
            }),
        };
        let config_json = serde_json::to_string(&payload)?;

        let mut statement = self.raw().prepare_cached(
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
        )?;

        statement.execute(params![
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
        ])?;

        Ok(())
    }

    pub fn upsert_remote_paired_device(
        &mut self,
        device: &StoredRemotePairedDevice,
    ) -> Result<(), StorageError> {
        let push_kinds_json = serde_json::to_string(&device.push_types)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO remote_paired_devices (
               device_id, public_key_b64, name, platform, app_version,
               paired_at_ms, last_seen_at_ms, last_hello_ms,
               push_endpoint, push_token, push_environment, push_key_enc, push_kinds_json
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(device_id) DO UPDATE SET
               public_key_b64 = excluded.public_key_b64,
               name = excluded.name,
               platform = excluded.platform,
               app_version = excluded.app_version,
               last_seen_at_ms = excluded.last_seen_at_ms,
               last_hello_ms = excluded.last_hello_ms,
               push_endpoint = excluded.push_endpoint,
               push_token = excluded.push_token,
               push_environment = excluded.push_environment,
               push_key_enc = excluded.push_key_enc,
               push_kinds_json = excluded.push_kinds_json",
        )?;

        statement.execute(params![
            device.device_id.as_str(),
            device.public_key_b64,
            device.name,
            device.platform.as_str(),
            device.app_version,
            u64_to_i64(device.paired_at_ms),
            u64_to_i64(device.last_seen_at_ms),
            u64_to_i64(device.last_hello_ms),
            device.push_endpoint.as_deref(),
            device.push_token.as_deref(),
            device.push_environment.map(RemotePushEnvironment::as_str),
            device.push_key_enc.as_deref(),
            push_kinds_json,
        ])?;

        Ok(())
    }

    /// Atomically updates paired-device metadata and advances `last_hello_ms` only when the
    /// offered timestamp is strictly greater than the previously persisted value, preventing
    /// concurrent or replayed handshakes from bypassing anti-replay protection.
    pub fn update_remote_paired_device_handshake(
        &mut self,
        update: &RemoteDeviceHandshakeUpdate,
    ) -> Result<bool, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "UPDATE remote_paired_devices
             SET name = ?1, platform = ?2, app_version = ?3, last_seen_at_ms = ?4, last_hello_ms = ?5
             WHERE device_id = ?6 AND last_hello_ms < ?5",
        )?;

        let changes = statement.execute(params![
            update.name,
            update.platform.as_str(),
            update.app_version,
            u64_to_i64(update.last_seen_at_ms),
            u64_to_i64(update.last_hello_ms),
            update.device_id.as_str(),
        ])?;

        Ok(changes > 0)
    }

    pub fn update_remote_paired_device_push(
        &mut self,
        update: &RemoteDevicePushUpdate,
    ) -> Result<bool, StorageError> {
        let push_kinds_json = serde_json::to_string(&update.push_types)?;

        let mut statement = self.raw().prepare_cached(
            "UPDATE remote_paired_devices
             SET push_endpoint = ?1, push_token = ?2, push_environment = ?3,
                 push_key_enc = ?4, push_kinds_json = ?5
             WHERE device_id = ?6",
        )?;

        let changes = statement.execute(params![
            update.push_endpoint.as_deref(),
            update.push_token.as_deref(),
            update.push_environment.map(RemotePushEnvironment::as_str),
            update.push_key_enc.as_deref(),
            push_kinds_json,
            update.device_id.as_str(),
        ])?;

        Ok(changes > 0)
    }

    pub fn delete_remote_paired_device(
        &mut self,
        device_id: &DeviceId,
    ) -> Result<bool, StorageError> {
        let changes = exec_cached(
            self.raw(),
            "DELETE FROM remote_paired_devices WHERE device_id = ?1",
            [device_id.as_str()],
        )?;
        Ok(changes > 0)
    }
}
