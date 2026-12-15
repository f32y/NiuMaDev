//! Host token binding persistence and in-memory active room / pending-connection registry.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs, process};

use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;

use crate::auth::{sha256_hex, timing_safe_eq};

pub type UpgradedWs = WebSocketStream<TokioIo<Upgraded>>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostBinding {
    pub owner: String,
    pub token_hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingCheckError {
    Forbidden,
    PersistFailed,
}

/// Persists `hostId -> { owner, sha256(host_token) }` bindings to an optional JSON file.
pub struct BindingStore {
    bindings: RwLock<HashMap<String, HostBinding>>,
    path: Option<PathBuf>,
    write_lock: Mutex<()>,
}

impl BindingStore {
    pub fn load(path: Option<PathBuf>) -> Result<Self, String> {
        let bindings = if let Some(ref file_path) = path {
            if file_path.exists() {
                let raw = fs::read_to_string(file_path).map_err(|err| {
                    format!(
                        "failed to read host bindings file `{}`: {err}",
                        file_path.display()
                    )
                })?;

                serde_json::from_str::<HashMap<String, HostBinding>>(&raw).map_err(|err| {
                    format!(
                        "invalid host bindings JSON in `{}`: {err}",
                        file_path.display()
                    )
                })?
            } else {
                HashMap::new()
            }
        } else {
            HashMap::new()
        };

        Ok(Self {
            bindings: RwLock::new(bindings),
            path,
            write_lock: Mutex::new(()),
        })
    }

    pub fn get(&self, host_id: &str) -> Option<HostBinding> {
        self.bindings.read().get(host_id).cloned()
    }

    /// Verifies an existing binding or atomically binds `host_id` on first control connection.
    pub fn verify_or_bind(
        &self,
        host_id: &str,
        owner: &str,
        host_token: &str,
    ) -> Result<(), BindingCheckError> {
        let token_hash = sha256_hex(host_token.as_bytes());

        if let Some(existing) = self.bindings.read().get(host_id) {
            if existing.owner == owner
                && timing_safe_eq(existing.token_hash.as_bytes(), token_hash.as_bytes())
            {
                return Ok(());
            }

            return Err(BindingCheckError::Forbidden);
        }

        let _persist_guard = self.write_lock.lock();

        let snapshot = {
            let mut guard = self.bindings.write();

            if let Some(existing) = guard.get(host_id) {
                if existing.owner == owner
                    && timing_safe_eq(existing.token_hash.as_bytes(), token_hash.as_bytes())
                {
                    return Ok(());
                }

                return Err(BindingCheckError::Forbidden);
            }

            guard.insert(
                host_id.to_string(),
                HostBinding {
                    owner: owner.to_string(),
                    token_hash,
                },
            );

            self.path.as_ref().map(|_| guard.clone())
        };

        if let (Some(path), Some(data)) = (self.path.as_ref(), snapshot)
            && let Err(err) = atomic_write_json(path, &data)
        {
            tracing::error!(path = %path.display(), error = %err, "failed to persist host bindings");

            self.bindings.write().remove(host_id);

            return Err(BindingCheckError::PersistFailed);
        }

        Ok(())
    }

    /// Verifies an existing binding without creating a new one (used by `/accept` sockets).
    pub fn verify_existing(&self, host_id: &str, owner: &str, host_token: &str) -> bool {
        let token_hash = sha256_hex(host_token.as_bytes());

        self.bindings.read().get(host_id).is_some_and(|binding| {
            binding.owner == owner
                && timing_safe_eq(binding.token_hash.as_bytes(), token_hash.as_bytes())
        })
    }

    pub fn verify_owner(&self, host_id: &str, owner: &str) -> bool {
        self.bindings
            .read()
            .get(host_id)
            .is_some_and(|binding| binding.owner == owner)
    }
}

fn atomic_write_json(path: &Path, data: &HashMap<String, HostBinding>) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create_dir_all `{}`: {err}", parent.display()))?;
    }

    let bytes = serde_json::to_vec_pretty(data).map_err(|err| format!("serialize: {err}"))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("bindings.json");

    let tmp_path = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", process::id()));

    fs::write(&tmp_path, &bytes).map_err(|err| format!("write `{}`: {err}", tmp_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        #[cfg(windows)]
        {
            let _ = fs::remove_file(path);

            if let Err(retry_err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);

                return Err(format!("rename `{}`: {retry_err}", path.display()));
            }

            let _ = err;

            return Ok(());
        }

        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&tmp_path);

            return Err(format!("rename `{}`: {err}", path.display()));
        }
    }

    Ok(())
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub enum ControlSignal {
    IncomingConn { conn_id: String },
    Replaced,
}

struct ControlHandle {
    id: u64,
    tx: mpsc::Sender<ControlSignal>,
}

#[derive(Default)]
struct HostRoom {
    control: Option<ControlHandle>,
    pending: HashMap<String, oneshot::Sender<UpgradedWs>>,
}

pub struct RegisteredControl {
    pub control_id: u64,
    pub rx: mpsc::Receiver<ControlSignal>,
}

pub struct PendingClientRegistration {
    pub conn_id: String,
    pub accept_rx: oneshot::Receiver<UpgradedWs>,
}

/// Coordinates active host control sockets and pending client data handoffs.
pub struct RelayHub {
    rooms: Mutex<HashMap<String, HostRoom>>,
    next_control_id: AtomicU64,
}

impl Default for RelayHub {
    fn default() -> Self {
        Self {
            rooms: Mutex::new(HashMap::new()),
            next_control_id: AtomicU64::new(1),
        }
    }
}

impl RelayHub {
    pub fn register_control(&self, host_id: &str) -> RegisteredControl {
        let control_id = self.next_control_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(64);

        let previous = {
            let mut rooms = self.rooms.lock();

            let room = rooms.entry(host_id.to_string()).or_default();

            room.control.replace(ControlHandle { id: control_id, tx })
        };

        if let Some(old) = previous {
            let _ = old.tx.try_send(ControlSignal::Replaced);
        }

        RegisteredControl { control_id, rx }
    }

    pub fn unregister_control(&self, host_id: &str, control_id: u64) {
        let mut rooms = self.rooms.lock();

        if let Some(room) = rooms.get_mut(host_id) {
            if room.control.as_ref().is_some_and(|c| c.id == control_id) {
                room.control = None;
            }

            if room.control.is_none() && room.pending.is_empty() {
                rooms.remove(host_id);
            }
        }
    }

    pub fn register_pending_client(&self, host_id: &str) -> Option<PendingClientRegistration> {
        let conn_id = random_conn_id();
        let (accept_tx, accept_rx) = oneshot::channel();

        let control_tx = {
            let mut rooms = self.rooms.lock();

            let room = rooms.get_mut(host_id)?;
            let ctrl = room.control.as_ref()?;
            let tx = ctrl.tx.clone();

            room.pending.insert(conn_id.clone(), accept_tx);

            tx
        };

        if control_tx
            .try_send(ControlSignal::IncomingConn {
                conn_id: conn_id.clone(),
            })
            .is_err()
        {
            self.remove_pending_client(host_id, &conn_id);

            return None;
        }

        Some(PendingClientRegistration { conn_id, accept_rx })
    }

    pub fn take_pending_client(
        &self,
        host_id: &str,
        conn_id: &str,
    ) -> Option<oneshot::Sender<UpgradedWs>> {
        let mut rooms = self.rooms.lock();

        let room = rooms.get_mut(host_id)?;
        let tx = room.pending.remove(conn_id)?;

        if room.control.is_none() && room.pending.is_empty() {
            rooms.remove(host_id);
        }

        if tx.is_closed() { None } else { Some(tx) }
    }

    pub fn remove_pending_client(&self, host_id: &str, conn_id: &str) {
        let mut rooms = self.rooms.lock();

        if let Some(room) = rooms.get_mut(host_id) {
            room.pending.remove(conn_id);

            if room.control.is_none() && room.pending.is_empty() {
                rooms.remove(host_id);
            }
        }
    }
}

fn random_conn_id() -> String {
    let mut bytes = [0u8; 8];

    getrandom::fill(&mut bytes).expect("OS randomness available");

    hex::encode(bytes)
}
