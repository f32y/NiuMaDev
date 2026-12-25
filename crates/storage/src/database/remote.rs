use nmd_base::id::DeviceId;
use nmd_protocol::remote::{RemoteDevicePlatform, RemotePushEnvironment, RemotePushType};
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};

use super::query_helpers::RowCursor;
use super::{DbRead, DbWrite, i64_to_u64, u64_to_i64};
use crate::error::StorageError;
use crate::records::{
    RemoteDeviceHandshakeUpdate, RemoteDevicePushUpdate, StoredRemoteHostConfig,
    StoredRemotePairedDevice, StoredWebTransportCert,
};

const REMOTE_PAIRED_DEVICE_COLUMNS: &str = "device_id, public_key_b64, name, platform, app_version,
  paired_at_ms, last_seen_at_ms, last_hello_ms,
  push_endpoint, push_token, push_environment, push_key_enc, push_kinds_json";

fn map_wt_cert(
    der: Option<Vec<u8>>,
    key_enc: Option<Vec<u8>>,
    expires_ms: Option<i64>,
) -> Option<StoredWebTransportCert> {
    Some(StoredWebTransportCert {
        cert_der: der?,
        key_der_enc: key_enc?,
        expires_at_ms: i64_to_u64(expires_ms?),
    })
}

fn map_remote_host_config_row(row: &Row<'_>) -> SqliteResult<StoredRemoteHostConfig> {
    let mut c = RowCursor::new(row);
    let enabled = c.bool_eq_one()?;
    let device_name = c.text()?;
    let lan_enabled = c.bool_eq_one()?;
    let lan_port = u16::try_from(c.next::<i64>()?).unwrap_or(47470);
    let lan_announce = c.bool_eq_one()?;
    let lan_wss_urls = c.json_array::<String>("remote_host_config.lan_wss_urls_json")?;
    let web_app_url = c.opt_text()?;
    let relay_url = c.opt_text()?;
    let relay_fallback_url = c.opt_text()?;
    let relay_access_key_enc: Option<Vec<u8>> = c.next()?;
    let relay_host_token_enc: Option<Vec<u8>> = c.next()?;
    let device_private_key_enc: Vec<u8> = c.next()?;
    let device_public_key_b64 = c.text()?;
    let wt_cert_current = map_wt_cert(c.next()?, c.next()?, c.next()?);
    let wt_cert_next = map_wt_cert(c.next()?, c.next()?, c.next()?);
    let updated_at_ms = c.u64_ms()?;

    Ok(StoredRemoteHostConfig {
        enabled,
        device_name,
        lan_enabled,
        lan_port,
        lan_announce,
        lan_wss_urls,
        web_app_url,
        relay_url,
        relay_fallback_url,
        relay_access_key_enc,
        relay_host_token_enc,
        device_private_key_enc,
        device_public_key_b64,
        wt_cert_current,
        wt_cert_next,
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
        let mut statement = self.raw().prepare_cached(
            "SELECT enabled, device_name, lan_enabled, lan_port, lan_announce,
                    lan_wss_urls_json, web_app_url, relay_url, relay_fallback_url,
                    relay_access_key_enc, relay_host_token_enc,
                    device_private_key_enc, device_public_key_b64,
                    wt_cert_current_der, wt_cert_current_key_enc, wt_cert_current_expires_ms,
                    wt_cert_next_der, wt_cert_next_key_enc, wt_cert_next_expires_ms,
                    updated_at_ms
             FROM remote_host_config
             WHERE id = 1",
        )?;

        statement
            .query_row([], map_remote_host_config_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn list_remote_paired_devices(
        &self,
    ) -> Result<Vec<StoredRemotePairedDevice>, StorageError> {
        let sql = format!(
            "SELECT {REMOTE_PAIRED_DEVICE_COLUMNS}
             FROM remote_paired_devices
             ORDER BY last_seen_at_ms DESC, paired_at_ms DESC"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;
        let rows = statement.query_map([], map_remote_paired_device_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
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
        let mut statement = self.raw().prepare_cached(&sql)?;
        statement
            .query_row([device_id.as_str()], map_remote_paired_device_row)
            .optional()
            .map_err(StorageError::from)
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
        let mut statement = self.raw().prepare_cached(&sql)?;
        statement
            .query_row([public_key_b64], map_remote_paired_device_row)
            .optional()
            .map_err(StorageError::from)
    }
}

impl DbWrite<'_> {
    pub fn upsert_remote_host_config(
        &mut self,
        config: &StoredRemoteHostConfig,
    ) -> Result<(), StorageError> {
        let lan_wss_urls_json = serde_json::to_string(&config.lan_wss_urls)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO remote_host_config (
               id, enabled, device_name, lan_enabled, lan_port, lan_announce,
               lan_wss_urls_json, web_app_url, relay_url, relay_fallback_url,
               relay_access_key_enc, relay_host_token_enc,
               device_private_key_enc, device_public_key_b64,
               wt_cert_current_der, wt_cert_current_key_enc, wt_cert_current_expires_ms,
               wt_cert_next_der, wt_cert_next_key_enc, wt_cert_next_expires_ms,
               updated_at_ms
             )
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
             ON CONFLICT(id) DO UPDATE SET
               enabled = excluded.enabled,
               device_name = excluded.device_name,
               lan_enabled = excluded.lan_enabled,
               lan_port = excluded.lan_port,
               lan_announce = excluded.lan_announce,
               lan_wss_urls_json = excluded.lan_wss_urls_json,
               web_app_url = excluded.web_app_url,
               relay_url = excluded.relay_url,
               relay_fallback_url = excluded.relay_fallback_url,
               relay_access_key_enc = excluded.relay_access_key_enc,
               relay_host_token_enc = excluded.relay_host_token_enc,
               device_private_key_enc = excluded.device_private_key_enc,
               device_public_key_b64 = excluded.device_public_key_b64,
               wt_cert_current_der = excluded.wt_cert_current_der,
               wt_cert_current_key_enc = excluded.wt_cert_current_key_enc,
               wt_cert_current_expires_ms = excluded.wt_cert_current_expires_ms,
               wt_cert_next_der = excluded.wt_cert_next_der,
               wt_cert_next_key_enc = excluded.wt_cert_next_key_enc,
               wt_cert_next_expires_ms = excluded.wt_cert_next_expires_ms,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            i64::from(config.enabled),
            config.device_name,
            i64::from(config.lan_enabled),
            i64::from(config.lan_port),
            i64::from(config.lan_announce),
            lan_wss_urls_json,
            config.web_app_url.as_deref(),
            config.relay_url.as_deref(),
            config.relay_fallback_url.as_deref(),
            config.relay_access_key_enc.as_deref(),
            config.relay_host_token_enc.as_deref(),
            config.device_private_key_enc.as_slice(),
            config.device_public_key_b64,
            config
                .wt_cert_current
                .as_ref()
                .map(|c| c.cert_der.as_slice()),
            config
                .wt_cert_current
                .as_ref()
                .map(|c| c.key_der_enc.as_slice()),
            config
                .wt_cert_current
                .as_ref()
                .map(|c| u64_to_i64(c.expires_at_ms)),
            config.wt_cert_next.as_ref().map(|c| c.cert_der.as_slice()),
            config
                .wt_cert_next
                .as_ref()
                .map(|c| c.key_der_enc.as_slice()),
            config
                .wt_cert_next
                .as_ref()
                .map(|c| u64_to_i64(c.expires_at_ms)),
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
        let mut statement = self
            .raw()
            .prepare_cached("DELETE FROM remote_paired_devices WHERE device_id = ?1")?;
        let changes = statement.execute([device_id.as_str()])?;
        Ok(changes > 0)
    }
}
