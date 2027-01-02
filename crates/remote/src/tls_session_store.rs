//! Shared `rustls::client::ClientSessionStore` with encrypted `kx_hint` disk persistence.
//!
//! - Shares one bounded in-memory TLS 1.3 session ticket store across all [`crate::RelayQuicMuxPool`]
//!   `ClientConfig` entries so recreating a config (e.g., cert hash refresh or pool reconnect) keeps
//!   live single-use 0-RTT tickets intact.
//! - Persists learned TLS 1.3 `NamedGroup` key-exchange hints (`kx_hint`) encrypted at rest via
//!   [`crate::PairedHostStore`] / [`crate::ClientSecretStore`] asynchronously off the handshake path
//!   so cold starts avoid HelloRetryRequest extra RTTs.
//! - Note: `rustls 0.23` keeps `Tls13ClientSessionValue` opaque without a public
//!   serialization API, so TLS 1.3 PSK tickets remain strictly in-process memory while `kx_hint`
//!   persists across restarts.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui_tokio::run_blocking;
use parking_lot::Mutex;
use rustls::NamedGroup;
use rustls::client::{
    ClientSessionMemoryCache, ClientSessionStore, Tls12ClientSessionValue, Tls13ClientSessionValue,
};
use rustls::pki_types::ServerName;
use tokio::sync::{mpsc, watch};
use tracing::debug;

use crate::store::PairedHostStore;

const MAX_KX_HINTS: usize = 64;
const PERSIST_QUEUE_CAP: usize = 8;

/// Lock-free runtime statistics for [`PersistentTlsSessionStore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TlsSessionStoreStats {
    pub tickets_stored: u64,
    pub tickets_taken: u64,
    pub kx_hints_loaded: u64,
    pub kx_hints_persisted: u64,
}

#[derive(Default)]
struct StoreCounters {
    tickets_stored: AtomicU64,
    tickets_taken: AtomicU64,
    kx_hints_loaded: AtomicU64,
    kx_hints_persisted: AtomicU64,
}

/// Shared TLS session store combining in-memory TLS 1.3 0-RTT tickets with encrypted `kx_hint`
/// persistence across restarts.
pub struct PersistentTlsSessionStore {
    inner: Arc<ClientSessionMemoryCache>,
    kx_hints: Arc<Mutex<HashMap<String, u16>>>,
    persist_tx: Option<mpsc::Sender<HashMap<String, u16>>>,
    loaded_rx: watch::Receiver<bool>,
    counters: Arc<StoreCounters>,
}

impl fmt::Debug for PersistentTlsSessionStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistentTlsSessionStore")
            .field("kx_hint_count", &self.kx_hints.lock().len())
            .field("persistent", &self.persist_tx.is_some())
            .finish()
    }
}

impl PersistentTlsSessionStore {
    /// Creates an in-memory session store shared across configs within one process.
    pub fn in_memory() -> Arc<Self> {
        let (_tx, loaded_rx) = watch::channel(true);

        Arc::new(Self {
            inner: Arc::new(ClientSessionMemoryCache::new(64)),
            kx_hints: Arc::new(Mutex::new(HashMap::new())),
            persist_tx: None,
            loaded_rx,
            counters: Arc::new(StoreCounters::default()),
        })
    }

    /// Opens a session store backed by `store` for encrypted `tls_hints.sealed` persistence.
    ///
    /// Both the initial encrypted load and subsequent writes execute asynchronously via
    /// `run_blocking` off the caller and TLS handshake threads.
    pub fn with_paired_store(store: Arc<PairedHostStore>) -> Arc<Self> {
        let kx_hints = Arc::new(Mutex::new(HashMap::new()));
        let counters = Arc::new(StoreCounters::default());
        let (loaded_tx, loaded_rx) = watch::channel(false);

        let load_store = Arc::clone(&store);
        let load_hints = Arc::clone(&kx_hints);
        let load_counters = Arc::clone(&counters);

        tokio::spawn(async move {
            let loaded: HashMap<String, u16> = run_blocking(move || load_store.load_tls_kx_hints())
                .await
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .unwrap_or_default();

            if !loaded.is_empty() {
                let mut guard = load_hints.lock();
                let mut inserted = 0u64;

                for (host, group) in loaded {
                    if guard.len() >= MAX_KX_HINTS {
                        break;
                    }

                    guard.entry(host).or_insert_with(|| {
                        inserted += 1;
                        group
                    });
                }

                load_counters
                    .kx_hints_loaded
                    .store(inserted, Ordering::Relaxed);
            }

            let _ = loaded_tx.send(true);
        });

        let (persist_tx, mut persist_rx) = mpsc::channel::<HashMap<String, u16>>(PERSIST_QUEUE_CAP);
        let persist_store = Arc::clone(&store);
        let persist_counters = Arc::clone(&counters);

        tokio::spawn(async move {
            while let Some(mut latest) = persist_rx.recv().await {
                // Coalesce burst updates so rapid handshakes only trigger one atomic write.
                while let Ok(newer) = persist_rx.try_recv() {
                    latest = newer;
                }

                let Ok(bytes) = serde_json::to_vec(&latest) else {
                    continue;
                };

                let store_for_io = Arc::clone(&persist_store);

                match run_blocking(move || store_for_io.save_tls_kx_hints(&bytes)).await {
                    Ok(Ok(())) => {
                        persist_counters
                            .kx_hints_persisted
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(Err(err)) => {
                        debug!(error = %err, "failed persisting TLS kx hints");
                    }
                    Err(err) => {
                        debug!(error = %err, "TLS kx hints persistence task cancelled");
                    }
                }
            }
        });

        Arc::new(Self {
            inner: Arc::new(ClientSessionMemoryCache::new(64)),
            kx_hints,
            persist_tx: Some(persist_tx),
            loaded_rx,
            counters,
        })
    }

    /// Waits until the initial background disk load of encrypted `kx_hint`s has completed.
    pub async fn wait_loaded(&self) {
        let mut rx = self.loaded_rx.clone();
        let _ = rx.wait_for(|done| *done).await;
    }

    pub fn stats(&self) -> TlsSessionStoreStats {
        TlsSessionStoreStats {
            tickets_stored: self.counters.tickets_stored.load(Ordering::Relaxed),
            tickets_taken: self.counters.tickets_taken.load(Ordering::Relaxed),
            kx_hints_loaded: self.counters.kx_hints_loaded.load(Ordering::Relaxed),
            kx_hints_persisted: self.counters.kx_hints_persisted.load(Ordering::Relaxed),
        }
    }
}

impl ClientSessionStore for PersistentTlsSessionStore {
    fn set_kx_hint(&self, server_name: ServerName<'static>, group: NamedGroup) {
        let key = server_name.to_str().into_owned();
        let code = u16::from(group);
        self.inner.set_kx_hint(server_name, group);

        let snapshot = {
            let mut hints = self.kx_hints.lock();

            if hints.get(&key).copied() == Some(code) {
                None
            } else {
                if hints.len() >= MAX_KX_HINTS
                    && !hints.contains_key(&key)
                    && let Some(evict_key) = hints.keys().next().cloned()
                {
                    hints.remove(&evict_key);
                }

                hints.insert(key, code);

                Some(hints.clone())
            }
        };

        if let (Some(tx), Some(map)) = (&self.persist_tx, snapshot) {
            let _ = tx.try_send(map);
        }
    }

    fn kx_hint(&self, server_name: &ServerName<'_>) -> Option<NamedGroup> {
        let key = server_name.to_str();

        if let Some(&code) = self.kx_hints.lock().get(key.as_ref()) {
            return Some(NamedGroup::from(code));
        }

        self.inner.kx_hint(server_name)
    }

    fn set_tls12_session(&self, server_name: ServerName<'static>, value: Tls12ClientSessionValue) {
        self.inner.set_tls12_session(server_name, value);
    }

    fn tls12_session(&self, server_name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        self.inner.tls12_session(server_name)
    }

    fn remove_tls12_session(&self, server_name: &ServerName<'static>) {
        self.inner.remove_tls12_session(server_name);
    }

    fn insert_tls13_ticket(
        &self,
        server_name: ServerName<'static>,
        value: Tls13ClientSessionValue,
    ) {
        self.counters.tickets_stored.fetch_add(1, Ordering::Relaxed);
        self.inner.insert_tls13_ticket(server_name, value);
    }

    fn take_tls13_ticket(
        &self,
        server_name: &ServerName<'static>,
    ) -> Option<Tls13ClientSessionValue> {
        let ticket = self.inner.take_tls13_ticket(server_name);

        if ticket.is_some() {
            self.counters.tickets_taken.fetch_add(1, Ordering::Relaxed);
        }

        ticket
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rustls::NamedGroup;
    use rustls::client::ClientSessionStore;
    use rustls::pki_types::ServerName;
    use tempfile::tempdir;
    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::store::ClientSecretStore;

    #[tokio::test]
    async fn persistent_tls_session_store_persists_encrypted_kx_hints_across_reopen() {
        let dir = tempdir().unwrap();
        let key = [0x42u8; 32];

        let secrets1 = ClientSecretStore::open_with_key(dir.path().to_path_buf(), key).unwrap();
        let paired1 = Arc::new(PairedHostStore::open(secrets1).unwrap());
        let tls1 = PersistentTlsSessionStore::with_paired_store(paired1);

        let server = ServerName::try_from("relay.example.com").unwrap();
        tls1.set_kx_hint(server.clone(), NamedGroup::X25519);

        timeout(Duration::from_secs(2), async {
            while tls1.stats().kx_hints_persisted == 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("kx hint persisted asynchronously");

        // Reopen fresh store from disk (simulating cold app restart) -> encrypted hint restored.
        let secrets2 = ClientSecretStore::open_with_key(dir.path().to_path_buf(), key).unwrap();
        let paired2 = Arc::new(PairedHostStore::open(secrets2).unwrap());
        let tls2 = PersistentTlsSessionStore::with_paired_store(paired2);
        tls2.wait_loaded().await;

        assert_eq!(tls2.stats().kx_hints_loaded, 1);
        assert_eq!(tls2.kx_hint(&server), Some(NamedGroup::X25519));
    }
}
