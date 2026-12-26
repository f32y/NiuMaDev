//! Client-side identity and paired host persistence sealed with an Apple Keychain key on Apple OSes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, mem};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use gpui_tokio::run_blocking;
use nmd_base::id::DeviceId;
use nmd_platform::fs::{AtomicWriteOptions, write_file_atomically};
use nmd_remote_core::protocol::{RemoteDevicePlatform, RemoteHostHello, RemoteRelayHint};
use nmd_remote_core::transport_policy::{
    PairedHostEndpoints, allocate_monotonic_hello_ms, merge_host_hello_endpoints,
};
use nmd_remote_core::{DeviceKey, decode_public_key_b64, encode_public_key_b64};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::error::RemoteTransportError;

const IDENTITY_FILE: &str = "identity.sealed";
const HOSTS_FILE: &str = "hosts.sealed";
const IDENTITY_AAD: &[u8] = b"nmd:mobile:identity:v3";
const HOSTS_AAD: &[u8] = b"nmd:mobile:hosts:v3";
const NONCE_LEN: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedHostRecord {
    pub host_id: DeviceId,
    pub host_public_key_b64: String,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub lan_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wt_cert_hashes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_wss_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RemoteRelayHint>,
    pub paired_at_ms: u64,
    pub last_connected_at_ms: u64,
    pub last_sent_hello_ms: u64,
}

impl PairedHostRecord {
    pub fn host_public_key(&self) -> Result<[u8; 32], RemoteTransportError> {
        Ok(decode_public_key_b64(&self.host_public_key_b64)?)
    }

    pub fn from_pairing(
        host_public_key: &[u8; 32],
        hello: &RemoteHostHello,
        now_ms: u64,
        hello_ms: u64,
    ) -> Self {
        Self {
            host_id: hello.host_id.clone(),
            host_public_key_b64: encode_public_key_b64(host_public_key),
            host_name: hello.host_name.clone(),
            platform: hello.platform,
            app_version: hello.app_version.clone(),
            lan_addresses: hello.lan_addresses.clone(),
            lan_wt_cert_hashes: hello.lan_wt_cert_hashes.clone(),
            lan_wss_urls: hello.lan_wss_urls.clone(),
            relay: hello.relay.clone(),
            paired_at_ms: now_ms,
            last_connected_at_ms: now_ms,
            last_sent_hello_ms: hello_ms,
        }
    }

    /// Merges updated endpoints and metadata from `RemoteHostHello` without dropping last-known
    /// endpoints if the host reports neither LAN nor relay temporarily.
    pub fn apply_host_hello(&mut self, hello: &RemoteHostHello, connected_at_ms: u64) {
        self.host_name = hello.host_name.clone();
        self.platform = hello.platform;
        self.app_version = hello.app_version.clone();
        self.last_connected_at_ms = connected_at_ms;

        let existing = PairedHostEndpoints {
            lan_addresses: self.lan_addresses.clone(),
            lan_wt_cert_hashes: self.lan_wt_cert_hashes.clone(),
            lan_wss_urls: self.lan_wss_urls.clone(),
            relay: self.relay.clone(),
        };
        let merged = merge_host_hello_endpoints(&existing, hello);
        self.lan_addresses = merged.lan_addresses;
        self.lan_wt_cert_hashes = merged.lan_wt_cert_hashes;
        self.lan_wss_urls = merged.lan_wss_urls;
        self.relay = merged.relay;
    }
}

/// Seals client identity and paired host records at rest inside `state_dir`.
pub struct ClientSecretStore {
    state_dir: PathBuf,
    seal_key: [u8; 32],
}

impl Drop for ClientSecretStore {
    fn drop(&mut self) {
        self.seal_key.zeroize();
    }
}

impl ClientSecretStore {
    /// Opens a store backed by an OS-protected sealing key (Apple Keychain on iOS/macOS).
    pub fn open(state_dir: PathBuf) -> Result<Self, RemoteTransportError> {
        fs::create_dir_all(&state_dir)?;
        let seal_key = load_or_create_sealing_key(&state_dir)?;
        Ok(Self {
            state_dir,
            seal_key,
        })
    }

    /// Opens an isolated store with a caller-provided key (used by tests to avoid Keychain I/O).
    pub fn open_with_key(
        state_dir: PathBuf,
        seal_key: [u8; 32],
    ) -> Result<Self, RemoteTransportError> {
        fs::create_dir_all(&state_dir)?;
        Ok(Self {
            state_dir,
            seal_key,
        })
    }

    pub fn load_or_create_device_key(&self) -> Result<DeviceKey, RemoteTransportError> {
        let path = self.state_dir.join(IDENTITY_FILE);

        if path.exists() {
            let raw = fs::read(&path)?;
            let plain = Zeroizing::new(self.unseal(&raw, IDENTITY_AAD)?);
            return Ok(DeviceKey::from_combined_bytes(&plain)?);
        }

        let key = DeviceKey::generate()?;
        let combined = Zeroizing::new(key.to_combined_bytes());
        let sealed = self.seal(&*combined, IDENTITY_AAD)?;
        write_atomic(&path, &sealed)?;

        Ok(key)
    }

    pub fn load_paired_hosts(&self) -> Result<Vec<PairedHostRecord>, RemoteTransportError> {
        let path = self.state_dir.join(HOSTS_FILE);

        if !path.exists() {
            return Ok(Vec::new());
        }

        let raw = fs::read(&path)?;
        let plain = self.unseal(&raw, HOSTS_AAD)?;
        serde_json::from_slice(&plain)
            .map_err(|err| RemoteTransportError::Storage(format!("corrupt hosts store: {err}")))
    }

    pub fn save_paired_hosts(
        &self,
        hosts: &[PairedHostRecord],
    ) -> Result<(), RemoteTransportError> {
        let path = self.state_dir.join(HOSTS_FILE);
        let json = serde_json::to_vec(hosts)
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;
        let sealed = self.seal(&json, HOSTS_AAD)?;
        write_atomic(&path, &sealed)
    }

    fn seal(&self, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, RemoteTransportError> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce_bytes)
            .map_err(|_| RemoteTransportError::Storage("random failed".into()))?;
        let key = Key::from(self.seal_key);
        let cipher = ChaCha20Poly1305::new(&key);
        let nonce = Nonce::from(nonce_bytes);

        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| RemoteTransportError::Storage("seal encrypt failed".into()))?;
        let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);

        Ok(out)
    }

    fn unseal(&self, blob: &[u8], aad: &[u8]) -> Result<Vec<u8>, RemoteTransportError> {
        if blob.len() < NONCE_LEN + 16 {
            return Err(RemoteTransportError::Storage(
                "sealed blob too short".into(),
            ));
        }

        let key = Key::from(self.seal_key);
        let cipher = ChaCha20Poly1305::new(&key);
        let nonce = Nonce::try_from(&blob[..NONCE_LEN])
            .map_err(|_| RemoteTransportError::Storage("sealed blob too short".into()))?;

        cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &blob[NONCE_LEN..],
                    aad,
                },
            )
            .map_err(|_| RemoteTransportError::Storage("seal decrypt failed".into()))
    }
}

/// Thread-safe paired hosts store maintaining monotonic `hello_ms` per host.
///
/// In-memory reads (`list`, `get`) acquire only `hosts` and never stall behind encryption or
/// atomic disk fsync. Disk writes are serialized by `persist_lock` and committed to `hosts` only
/// after `save_paired_hosts` succeeds.
pub struct PairedHostStore {
    secrets: ClientSecretStore,
    hosts: Mutex<Vec<PairedHostRecord>>,
    persist_lock: Mutex<()>,
}

impl PairedHostStore {
    pub fn open(secrets: ClientSecretStore) -> Result<Self, RemoteTransportError> {
        let hosts = secrets.load_paired_hosts()?;
        Ok(Self {
            secrets,
            hosts: Mutex::new(hosts),
            persist_lock: Mutex::new(()),
        })
    }

    pub fn load_or_create_device_key(&self) -> Result<DeviceKey, RemoteTransportError> {
        self.secrets.load_or_create_device_key()
    }

    pub fn list(&self) -> Vec<PairedHostRecord> {
        self.hosts.lock().clone()
    }

    pub fn get(&self, host_id: &DeviceId) -> Option<PairedHostRecord> {
        self.hosts
            .lock()
            .iter()
            .find(|h| &h.host_id == host_id)
            .cloned()
    }

    fn mutate_and_persist<T>(
        &self,
        mutate: impl FnOnce(&mut Vec<PairedHostRecord>) -> (bool, T),
    ) -> Result<T, RemoteTransportError> {
        let _persist_guard = self.persist_lock.lock();
        let mut candidate = self.hosts.lock().clone();
        let (changed, output) = mutate(&mut candidate);

        if changed {
            self.secrets.save_paired_hosts(&candidate)?;
            let previous = mem::replace(&mut *self.hosts.lock(), candidate);
            drop(previous);
        }

        Ok(output)
    }

    pub fn upsert(&self, record: PairedHostRecord) -> Result<(), RemoteTransportError> {
        self.mutate_and_persist(|hosts| {
            if let Some(existing) = hosts.iter_mut().find(|h| h.host_id == record.host_id) {
                *existing = record;
            } else {
                hosts.push(record);
            }

            (true, ())
        })
    }

    pub fn remove(&self, host_id: &DeviceId) -> Result<bool, RemoteTransportError> {
        self.mutate_and_persist(|hosts| {
            let before = hosts.len();
            hosts.retain(|h| &h.host_id != host_id);
            let removed = hosts.len() != before;
            (removed, removed)
        })
    }

    pub fn rename(&self, host_id: &DeviceId, name: String) -> Result<bool, RemoteTransportError> {
        self.mutate_and_persist(|hosts| {
            let Some(existing) = hosts.iter_mut().find(|h| &h.host_id == host_id) else {
                return (false, false);
            };
            existing.host_name = name;
            (true, true)
        })
    }

    /// Async wrapper around `rename` that offloads encryption and atomic disk persistence to the
    /// active blocking pool.
    pub async fn rename_async(
        self: &Arc<Self>,
        host_id: DeviceId,
        name: String,
    ) -> Result<bool, RemoteTransportError> {
        let store = Arc::clone(self);
        run_blocking(move || store.rename(&host_id, name))
            .await
            .map_err(|err| RemoteTransportError::Storage(format!("store worker failed: {err}")))?
    }

    /// Allocates a strictly increasing `hello_ms` for `host_id` so backward clock skew never fails
    /// host anti-replay validation.
    pub fn allocate_hello_ms(
        &self,
        host_id: &DeviceId,
        now_ms: u64,
    ) -> Result<u64, RemoteTransportError> {
        self.mutate_and_persist(|hosts| {
            let Some(existing) = hosts.iter_mut().find(|h| &h.host_id == host_id) else {
                return (false, allocate_monotonic_hello_ms(0, now_ms));
            };

            let next = allocate_monotonic_hello_ms(existing.last_sent_hello_ms, now_ms);
            existing.last_sent_hello_ms = next;
            (true, next)
        })
    }

    /// Async wrapper around `allocate_hello_ms` that offloads encryption and atomic disk
    /// persistence to the active blocking pool.
    pub async fn allocate_hello_ms_async(
        self: &Arc<Self>,
        host_id: DeviceId,
        now_ms: u64,
    ) -> Result<u64, RemoteTransportError> {
        let store = Arc::clone(self);
        run_blocking(move || store.allocate_hello_ms(&host_id, now_ms))
            .await
            .map_err(|err| RemoteTransportError::Storage(format!("store worker failed: {err}")))?
    }

    pub fn apply_host_hello(
        &self,
        host_id: &DeviceId,
        hello: &RemoteHostHello,
        connected_at_ms: u64,
    ) -> Result<Option<PairedHostRecord>, RemoteTransportError> {
        self.mutate_and_persist(|hosts| {
            let Some(existing) = hosts.iter_mut().find(|h| &h.host_id == host_id) else {
                return (false, None);
            };
            existing.apply_host_hello(hello, connected_at_ms);
            (true, Some(existing.clone()))
        })
    }

    /// Async wrapper around `apply_host_hello` that offloads encryption and atomic disk
    /// persistence to the active blocking pool.
    pub async fn apply_host_hello_async(
        self: &Arc<Self>,
        host_id: DeviceId,
        hello: RemoteHostHello,
        connected_at_ms: u64,
    ) -> Result<Option<PairedHostRecord>, RemoteTransportError> {
        let store = Arc::clone(self);
        run_blocking(move || store.apply_host_hello(&host_id, &hello, connected_at_ms))
            .await
            .map_err(|err| RemoteTransportError::Storage(format!("store worker failed: {err}")))?
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RemoteTransportError> {
    write_file_atomically(
        path,
        bytes,
        AtomicWriteOptions {
            mode_0600: true,
            ..AtomicWriteOptions::default()
        },
    )?;

    Ok(())
}

#[cfg(target_os = "ios")]
fn load_or_create_sealing_key(state_dir: &Path) -> Result<[u8; 32], RemoteTransportError> {
    const SERVICE: &str = "io.f32.NiuMaDev.remote";
    const ACCOUNT: &str = "client-sealing-key-v3";

    if let Some(key) = nmd_platform::secret_protect::load_ios_keychain_key(SERVICE, ACCOUNT) {
        return Ok(key);
    }

    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|_| RemoteTransportError::Storage("random failed".into()))?;

    if nmd_platform::secret_protect::store_ios_keychain_key(SERVICE, ACCOUNT, &key) {
        return Ok(key);
    }

    // Fallback to a local 0600 file if Keychain is unavailable (e.g. unsigned simulator test run).
    load_or_create_file_sealing_key(state_dir)
}

#[cfg(not(target_os = "ios"))]
fn load_or_create_sealing_key(state_dir: &Path) -> Result<[u8; 32], RemoteTransportError> {
    load_or_create_file_sealing_key(state_dir)
}

fn load_or_create_file_sealing_key(state_dir: &Path) -> Result<[u8; 32], RemoteTransportError> {
    let key_path = state_dir.join("sealing.key");

    if key_path.exists() {
        let raw = Zeroizing::new(fs::read(&key_path)?);
        if let Ok(arr) = <[u8; 32]>::try_from(raw.as_slice()) {
            return Ok(arr);
        }
    }

    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|_| RemoteTransportError::Storage("random failed".into()))?;
    write_atomic(&key_path, &key)?;

    Ok(key)
}

#[cfg(test)]
mod tests {
    use nmd_remote_core::protocol::REMOTE_PROTOCOL_MAJOR;
    use tempfile::tempdir;

    use super::*;

    fn sample_hello(
        lan_addresses: Vec<String>,
        lan_wt_cert_hashes: Vec<String>,
        lan_wss_urls: Vec<String>,
        relay: Option<RemoteRelayHint>,
    ) -> RemoteHostHello {
        RemoteHostHello {
            host_id: DeviceId::from("0123456789abcdef"),
            host_name: "Desktop".to_string(),
            platform: RemoteDevicePlatform::Macos,
            app_version: "3.0.0".to_string(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses,
            lan_wt_cert_hashes,
            lan_wss_urls,
            relay,
        }
    }

    #[test]
    fn store_allocates_monotonic_hello_ms_and_merges_host_hello_endpoints() {
        let dir = tempdir().unwrap();
        let secrets =
            ClientSecretStore::open_with_key(dir.path().to_path_buf(), [0x24u8; 32]).unwrap();
        let store = PairedHostStore::open(secrets).unwrap();
        let host_id = DeviceId::from("0123456789abcdef");

        let relay = RemoteRelayHint {
            url: "https://relay.example".to_string(),
            access_key: "key".to_string(),
            fallback_urls: vec!["https://fallback.example".to_string()],
        };

        let initial_hello = sample_hello(
            vec!["192.168.1.5:47470".to_string()],
            vec!["cert-hash-1".to_string()],
            vec!["wss://lan.example/v3".to_string()],
            Some(relay.clone()),
        );
        let record = PairedHostRecord::from_pairing(&[0x11u8; 32], &initial_hello, 100, 500);
        store.upsert(record).unwrap();

        assert_eq!(store.allocate_hello_ms(&host_id, 400).unwrap(), 501);
        assert_eq!(store.allocate_hello_ms(&host_id, 501).unwrap(), 502);
        assert_eq!(store.allocate_hello_ms(&host_id, 900).unwrap(), 900);

        let empty_hello = sample_hello(Vec::new(), Vec::new(), Vec::new(), None);
        let kept = store
            .apply_host_hello(&host_id, &empty_hello, 1_000)
            .unwrap()
            .unwrap();
        assert_eq!(kept.lan_addresses, vec!["192.168.1.5:47470"]);
        assert_eq!(kept.lan_wt_cert_hashes, vec!["cert-hash-1"]);
        assert_eq!(kept.lan_wss_urls, vec!["wss://lan.example/v3"]);
        assert_eq!(kept.relay, Some(relay));
    }
}
