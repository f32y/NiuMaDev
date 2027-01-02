//! Client-side identity and paired host persistence sealed with an Apple Keychain key on Apple OSes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, mem};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use gpui_tokio::run_blocking;
use nmd_base::id::DeviceId;
use nmd_platform::capabilities::capabilities;
use nmd_platform::fs::{AtomicWriteOptions, write_file_atomically};
use nmd_platform::secret_protect::{load_ios_keychain_key, store_ios_keychain_key};
use nmd_remote_core::protocol::{RemoteDevicePlatform, RemoteHostHello, RemoteRelayHint};
use nmd_remote_core::transport_policy::{
    PairedHostEndpoints, allocate_monotonic_hello_ms, merge_host_hello_endpoints,
};
use nmd_remote_core::{DeviceKey, decode_public_key_b64, encode_public_key_b64};
#[cfg(feature = "host")]
use nmd_storage::{Database, records::StoredRemoteOutboundPeer, secret_cipher::SecretCipher};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
#[cfg(feature = "host")]
use tokio::sync::Mutex as AsyncMutex;
use zeroize::{Zeroize, Zeroizing};

use crate::error::RemoteTransportError;
#[cfg(feature = "host")]
use crate::utils::OUTBOUND_RELAY_KEY_AAD;

const IDENTITY_FILE: &str = "identity.sealed";
const HOSTS_FILE: &str = "hosts.sealed";
const TLS_HINTS_FILE: &str = "tls_hints.sealed";
const IDENTITY_AAD: &[u8] = b"nmd:mobile:identity:v3";
const HOSTS_AAD: &[u8] = b"nmd:mobile:hosts:v3";
const TLS_HINTS_AAD: &[u8] = b"nmd:mobile:tls_hints:v4";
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

    pub fn load_tls_kx_hints(&self) -> Result<Option<Vec<u8>>, RemoteTransportError> {
        let path = self.state_dir.join(TLS_HINTS_FILE);

        if !path.exists() {
            return Ok(None);
        }

        let raw = fs::read(&path)?;
        self.unseal(&raw, TLS_HINTS_AAD).map(Some)
    }

    pub fn save_tls_kx_hints(&self, plain: &[u8]) -> Result<(), RemoteTransportError> {
        let path = self.state_dir.join(TLS_HINTS_FILE);
        let sealed = self.seal(plain, TLS_HINTS_AAD)?;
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

/// Desktop SQLite-backed persistence for outbound paired peer computers, reusing the host's
/// canonical `DeviceKey` and encrypting relay access keys via `SecretCipher`.
#[cfg(feature = "host")]
#[derive(Clone)]
pub struct SqlitePairedPeerStore {
    db: Database,
    cipher: Arc<SecretCipher>,
    device_key: DeviceKey,
}

#[cfg(feature = "host")]
impl SqlitePairedPeerStore {
    pub fn new(db: Database, cipher: Arc<SecretCipher>, device_key: DeviceKey) -> Self {
        Self {
            db,
            cipher,
            device_key,
        }
    }

    pub fn device_key(&self) -> DeviceKey {
        self.device_key.clone()
    }

    pub async fn load_paired_hosts(&self) -> Result<Vec<PairedHostRecord>, RemoteTransportError> {
        let rows = self
            .db
            .read(|db| db.list_remote_outbound_peers())
            .await
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

        let mut out = Vec::with_capacity(rows.len());

        for row in rows {
            let relay = match (row.relay_url, row.relay_access_key_enc.as_deref()) {
                (Some(url), Some(enc)) if !url.trim().is_empty() => self
                    .cipher
                    .decrypt_with_aad(enc, OUTBOUND_RELAY_KEY_AAD)
                    .map(|access_key| RemoteRelayHint {
                        url,
                        access_key,
                        fallback_urls: row.relay_fallback_urls,
                    }),
                _ => None,
            };

            out.push(PairedHostRecord {
                host_id: row.host_id,
                host_public_key_b64: row.host_public_key_b64,
                host_name: row.host_name,
                platform: row.platform,
                app_version: row.app_version,
                lan_addresses: row.lan_addresses,
                lan_wt_cert_hashes: row.lan_wt_cert_hashes,
                lan_wss_urls: row.lan_wss_urls,
                relay,
                paired_at_ms: row.paired_at_ms,
                last_connected_at_ms: row.last_connected_at_ms,
                last_sent_hello_ms: row.last_sent_hello_ms,
            });
        }

        Ok(out)
    }

    pub async fn save_paired_hosts(
        &self,
        hosts: &[PairedHostRecord],
    ) -> Result<(), RemoteTransportError> {
        let mut stored = Vec::with_capacity(hosts.len());

        for host in hosts {
            let (relay_url, relay_fallback_urls, relay_access_key_enc) = match host.relay.as_ref() {
                Some(relay) if !relay.url.trim().is_empty() => {
                    let enc = self
                        .cipher
                        .encrypt_with_aad(&relay.access_key, OUTBOUND_RELAY_KEY_AAD)
                        .map_err(|err| RemoteTransportError::Storage(err.to_string()))?;

                    (
                        Some(relay.url.clone()),
                        relay.fallback_urls.clone(),
                        Some(enc),
                    )
                }
                _ => (None, Vec::new(), None),
            };

            stored.push(StoredRemoteOutboundPeer {
                host_id: host.host_id.clone(),
                host_public_key_b64: host.host_public_key_b64.clone(),
                host_name: host.host_name.clone(),
                platform: host.platform,
                app_version: host.app_version.clone(),
                lan_addresses: host.lan_addresses.clone(),
                lan_wt_cert_hashes: host.lan_wt_cert_hashes.clone(),
                lan_wss_urls: host.lan_wss_urls.clone(),
                relay_url,
                relay_fallback_urls,
                relay_access_key_enc,
                paired_at_ms: host.paired_at_ms,
                last_connected_at_ms: host.last_connected_at_ms,
                last_sent_hello_ms: host.last_sent_hello_ms,
            });
        }

        self.db
            .write(move |db| db.replace_remote_outbound_peers(&stored))
            .await
            .map_err(|err| RemoteTransportError::Storage(err.to_string()))
    }
}

enum PairedHostBackend {
    File {
        secrets: ClientSecretStore,
        persist_lock: Mutex<()>,
    },
    #[cfg(feature = "host")]
    Sqlite {
        store: SqlitePairedPeerStore,
        persist_lock: AsyncMutex<()>,
    },
}

/// Thread-safe paired hosts store maintaining monotonic `hello_ms` per host.
///
/// In-memory reads (`list`, `get`) acquire only `hosts` and never stall behind encryption or
/// disk persistence. Writes are serialized per backend and committed to `hosts` only after
/// persistence succeeds.
pub struct PairedHostStore {
    backend: PairedHostBackend,
    hosts: Mutex<Vec<PairedHostRecord>>,
}

impl PairedHostStore {
    pub fn open(secrets: ClientSecretStore) -> Result<Self, RemoteTransportError> {
        let hosts = secrets.load_paired_hosts()?;

        Ok(Self {
            backend: PairedHostBackend::File {
                secrets,
                persist_lock: Mutex::new(()),
            },
            hosts: Mutex::new(hosts),
        })
    }

    /// Opens a desktop SQLite-backed paired peer store sharing the host's canonical `DeviceKey`.
    #[cfg(feature = "host")]
    pub async fn open_sqlite(
        db: Database,
        cipher: Arc<SecretCipher>,
        device_key: DeviceKey,
    ) -> Result<Self, RemoteTransportError> {
        let store = SqlitePairedPeerStore::new(db, cipher, device_key);
        let hosts = store.load_paired_hosts().await?;

        Ok(Self {
            backend: PairedHostBackend::Sqlite {
                store,
                persist_lock: AsyncMutex::new(()),
            },
            hosts: Mutex::new(hosts),
        })
    }

    pub fn load_or_create_device_key(&self) -> Result<DeviceKey, RemoteTransportError> {
        match &self.backend {
            PairedHostBackend::File { secrets, .. } => secrets.load_or_create_device_key(),
            #[cfg(feature = "host")]
            PairedHostBackend::Sqlite { store, .. } => Ok(store.device_key()),
        }
    }

    /// Loads encrypted TLS key-exchange hints (`tls_hints.sealed`) when backed by [`ClientSecretStore`].
    pub fn load_tls_kx_hints(&self) -> Option<Vec<u8>> {
        match &self.backend {
            PairedHostBackend::File { secrets, .. } => secrets.load_tls_kx_hints().ok().flatten(),
            #[cfg(feature = "host")]
            PairedHostBackend::Sqlite { .. } => None,
        }
    }

    /// Atomically persists encrypted TLS key-exchange hints when backed by [`ClientSecretStore`].
    pub fn save_tls_kx_hints(&self, plain: &[u8]) -> Result<(), RemoteTransportError> {
        match &self.backend {
            PairedHostBackend::File { secrets, .. } => secrets.save_tls_kx_hints(plain),
            #[cfg(feature = "host")]
            PairedHostBackend::Sqlite { .. } => Ok(()),
        }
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

    /// Reloads outbound paired peers from SQLite (used after host-side mutual pairing writes a new
    /// outbound peer row directly into `remote_outbound_peers`).
    #[cfg(feature = "host")]
    pub async fn reload_from_sqlite_async(
        &self,
    ) -> Result<Vec<PairedHostRecord>, RemoteTransportError> {
        match &self.backend {
            PairedHostBackend::Sqlite {
                store,
                persist_lock,
            } => {
                let _guard = persist_lock.lock().await;
                let latest = store.load_paired_hosts().await?;
                *self.hosts.lock() = latest.clone();
                Ok(latest)
            }
            PairedHostBackend::File { .. } => Ok(self.list()),
        }
    }

    fn mutate_and_persist<T>(
        &self,
        mutate: impl FnOnce(&mut Vec<PairedHostRecord>) -> (bool, T),
    ) -> Result<T, RemoteTransportError> {
        match &self.backend {
            PairedHostBackend::File {
                secrets,
                persist_lock,
            } => {
                let _persist_guard = persist_lock.lock();
                let mut candidate = self.hosts.lock().clone();
                let (changed, output) = mutate(&mut candidate);

                if changed {
                    secrets.save_paired_hosts(&candidate)?;
                    let previous = mem::replace(&mut *self.hosts.lock(), candidate);
                    drop(previous);
                }

                Ok(output)
            }
            #[cfg(feature = "host")]
            PairedHostBackend::Sqlite { .. } => Err(RemoteTransportError::Storage(
                "SQLite-backed PairedHostStore requires async mutation methods".into(),
            )),
        }
    }

    async fn mutate_and_persist_async<T, F>(
        self: &Arc<Self>,
        mutate: F,
    ) -> Result<T, RemoteTransportError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Vec<PairedHostRecord>) -> (bool, T) + Send + 'static,
    {
        match &self.backend {
            PairedHostBackend::File { .. } => {
                let store = Arc::clone(self);
                run_blocking(move || store.mutate_and_persist(mutate))
                    .await
                    .map_err(|err| {
                        RemoteTransportError::Storage(format!("store worker failed: {err}"))
                    })?
            }
            #[cfg(feature = "host")]
            PairedHostBackend::Sqlite {
                store,
                persist_lock,
            } => {
                let _persist_guard = persist_lock.lock().await;
                let mut candidate = self.hosts.lock().clone();
                let (changed, output) = mutate(&mut candidate);

                if changed {
                    store.save_paired_hosts(&candidate).await?;
                    let previous = mem::replace(&mut *self.hosts.lock(), candidate);
                    drop(previous);
                }

                Ok(output)
            }
        }
    }

    pub fn upsert(&self, record: PairedHostRecord) -> Result<(), RemoteTransportError> {
        self.mutate_and_persist(move |hosts| upsert_record_in_vec(hosts, record))
    }

    pub async fn upsert_async(
        self: &Arc<Self>,
        record: PairedHostRecord,
    ) -> Result<(), RemoteTransportError> {
        self.mutate_and_persist_async(move |hosts| upsert_record_in_vec(hosts, record))
            .await
    }

    pub fn remove(&self, host_id: &DeviceId) -> Result<bool, RemoteTransportError> {
        self.mutate_and_persist(|hosts| remove_record_from_vec(hosts, host_id))
    }

    pub async fn remove_async(
        self: &Arc<Self>,
        host_id: DeviceId,
    ) -> Result<bool, RemoteTransportError> {
        self.mutate_and_persist_async(move |hosts| remove_record_from_vec(hosts, &host_id))
            .await
    }

    pub fn rename(&self, host_id: &DeviceId, name: String) -> Result<bool, RemoteTransportError> {
        self.mutate_and_persist(|hosts| rename_record_in_vec(hosts, host_id, name))
    }

    /// Async wrapper around `rename` that persists without blocking the caller.
    pub async fn rename_async(
        self: &Arc<Self>,
        host_id: DeviceId,
        name: String,
    ) -> Result<bool, RemoteTransportError> {
        self.mutate_and_persist_async(move |hosts| rename_record_in_vec(hosts, &host_id, name))
            .await
    }

    /// Allocates a strictly increasing `hello_ms` for `host_id` so backward clock skew never fails
    /// host anti-replay validation.
    pub fn allocate_hello_ms(
        &self,
        host_id: &DeviceId,
        now_ms: u64,
    ) -> Result<u64, RemoteTransportError> {
        self.mutate_and_persist(|hosts| allocate_hello_ms_in_vec(hosts, host_id, now_ms))
    }

    /// Async wrapper around `allocate_hello_ms` that persists without blocking the caller.
    pub async fn allocate_hello_ms_async(
        self: &Arc<Self>,
        host_id: DeviceId,
        now_ms: u64,
    ) -> Result<u64, RemoteTransportError> {
        self.mutate_and_persist_async(move |hosts| {
            allocate_hello_ms_in_vec(hosts, &host_id, now_ms)
        })
        .await
    }

    pub fn apply_host_hello(
        &self,
        host_id: &DeviceId,
        hello: &RemoteHostHello,
        connected_at_ms: u64,
    ) -> Result<Option<PairedHostRecord>, RemoteTransportError> {
        self.mutate_and_persist(|hosts| {
            apply_host_hello_in_vec(hosts, host_id, hello, connected_at_ms)
        })
    }

    /// Async wrapper around `apply_host_hello` that persists without blocking the caller.
    pub async fn apply_host_hello_async(
        self: &Arc<Self>,
        host_id: DeviceId,
        hello: RemoteHostHello,
        connected_at_ms: u64,
    ) -> Result<Option<PairedHostRecord>, RemoteTransportError> {
        self.mutate_and_persist_async(move |hosts| {
            apply_host_hello_in_vec(hosts, &host_id, &hello, connected_at_ms)
        })
        .await
    }
}

fn upsert_record_in_vec(hosts: &mut Vec<PairedHostRecord>, record: PairedHostRecord) -> (bool, ()) {
    if let Some(existing) = hosts.iter_mut().find(|h| h.host_id == record.host_id) {
        *existing = record;
    } else {
        hosts.push(record);
    }

    (true, ())
}

fn remove_record_from_vec(hosts: &mut Vec<PairedHostRecord>, host_id: &DeviceId) -> (bool, bool) {
    let before = hosts.len();
    hosts.retain(|h| &h.host_id != host_id);
    let removed = hosts.len() != before;
    (removed, removed)
}

fn rename_record_in_vec(
    hosts: &mut [PairedHostRecord],
    host_id: &DeviceId,
    name: String,
) -> (bool, bool) {
    let Some(existing) = hosts.iter_mut().find(|h| &h.host_id == host_id) else {
        return (false, false);
    };
    existing.host_name = name;
    (true, true)
}

fn allocate_hello_ms_in_vec(
    hosts: &mut [PairedHostRecord],
    host_id: &DeviceId,
    now_ms: u64,
) -> (bool, u64) {
    let Some(existing) = hosts.iter_mut().find(|h| &h.host_id == host_id) else {
        return (false, allocate_monotonic_hello_ms(0, now_ms));
    };

    let next = allocate_monotonic_hello_ms(existing.last_sent_hello_ms, now_ms);
    existing.last_sent_hello_ms = next;
    (true, next)
}

fn apply_host_hello_in_vec(
    hosts: &mut [PairedHostRecord],
    host_id: &DeviceId,
    hello: &RemoteHostHello,
    connected_at_ms: u64,
) -> (bool, Option<PairedHostRecord>) {
    let Some(existing) = hosts.iter_mut().find(|h| &h.host_id == host_id) else {
        return (false, None);
    };
    existing.apply_host_hello(hello, connected_at_ms);
    (true, Some(existing.clone()))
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

fn load_or_create_sealing_key(state_dir: &Path) -> Result<[u8; 32], RemoteTransportError> {
    if capabilities().is_ios {
        const SERVICE: &str = "io.f32.NiuMaDev.remote";
        const ACCOUNT: &str = "client-sealing-key-v3";

        if let Some(key) = load_ios_keychain_key(SERVICE, ACCOUNT) {
            return Ok(key);
        }

        let mut key = [0u8; 32];
        getrandom::fill(&mut key)
            .map_err(|_| RemoteTransportError::Storage("random failed".into()))?;

        if store_ios_keychain_key(SERVICE, ACCOUNT, &key) {
            return Ok(key);
        }
    }

    // Fallback to a local 0600 file on non-iOS platforms or if Keychain is unavailable.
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
