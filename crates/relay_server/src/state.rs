//! Host token binding persistence and in-memory active room / pending-connection registry.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use nmd_platform::fs::{AtomicWriteOptions, write_file_atomically};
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
    let bytes = serde_json::to_vec_pretty(data).map_err(|err| format!("serialize: {err}"))?;

    write_file_atomically(
        path,
        &bytes,
        AtomicWriteOptions {
            create_parents: true,
            mode_0600: true,
            sync_all: false,
            retry_remove_on_rename_err: true,
        },
    )
    .map_err(|err| format!("write `{}`: {err}", path.display()))
}

pub const MAX_STANDBY_PER_HOST: usize = 2;

#[derive(Debug)]
pub enum ControlSignal {
    IncomingConn { conn_id: String },
    ReplenishStandby,
    Replaced,
}

struct ControlHandle {
    id: u64,
    connected_at_ms: u64,
    name: Option<String>,
    platform: Option<String>,
    tx: mpsc::Sender<ControlSignal>,
}

/// Summary of an online host currently registered on this relay for a given owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OnlineHostEntry {
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub connected_at_ms: u64,
}

struct StandbyEntry {
    id: u64,
    claim_tx: oneshot::Sender<oneshot::Sender<UpgradedWs>>,
}

#[derive(Default)]
struct HostRoom {
    control: Option<ControlHandle>,
    standby: VecDeque<StandbyEntry>,
    pending: HashMap<String, oneshot::Sender<UpgradedWs>>,
}

pub struct RegisteredControl {
    pub control_id: u64,
    pub rx: mpsc::Receiver<ControlSignal>,
}

pub struct RegisteredStandby {
    pub standby_id: u64,
    pub claim_rx: oneshot::Receiver<oneshot::Sender<UpgradedWs>>,
}

pub struct PendingClientRegistration {
    pub conn_id: String,
    pub accept_rx: oneshot::Receiver<UpgradedWs>,
}

pub enum HostSocketAcquisition {
    Standby {
        conn_id: String,
        host_rx: oneshot::Receiver<UpgradedWs>,
    },
    Pending(PendingClientRegistration),
}

/// Coordinates active host control sockets, warm standby sockets, and pending client handoffs.
pub struct RelayHub {
    rooms: Mutex<HashMap<String, HostRoom>>,
    next_control_id: AtomicU64,
    next_standby_id: AtomicU64,
}

impl Default for RelayHub {
    fn default() -> Self {
        Self {
            rooms: Mutex::new(HashMap::new()),
            next_control_id: AtomicU64::new(1),
            next_standby_id: AtomicU64::new(1),
        }
    }
}

impl RelayHub {
    pub fn register_control(
        &self,
        host_id: &str,
        name: Option<String>,
        platform: Option<String>,
    ) -> RegisteredControl {
        let control_id = self.next_control_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(64);

        let connected_at_ms = nmd_base::now_ms();

        let previous = {
            let mut rooms = self.rooms.lock();
            let room = rooms.entry(host_id.to_string()).or_default();

            room.control.replace(ControlHandle {
                id: control_id,
                connected_at_ms,
                name,
                platform,
                tx,
            })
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
                room.standby.clear();
            }
            if room.control.is_none() && room.pending.is_empty() && room.standby.is_empty() {
                rooms.remove(host_id);
            }
        }
    }

    /// Registers an idle warm standby data socket for `host_id` when its control socket is online.
    pub fn register_standby(&self, host_id: &str) -> Option<RegisteredStandby> {
        let standby_id = self.next_standby_id.fetch_add(1, Ordering::Relaxed);
        let (claim_tx, claim_rx) = oneshot::channel();

        let mut rooms = self.rooms.lock();
        let room = rooms.get_mut(host_id)?;
        room.control.as_ref()?;

        while room.standby.len() >= MAX_STANDBY_PER_HOST {
            room.standby.pop_front();
        }

        room.standby.push_back(StandbyEntry {
            id: standby_id,
            claim_tx,
        });

        Some(RegisteredStandby {
            standby_id,
            claim_rx,
        })
    }

    pub fn unregister_standby(&self, host_id: &str, standby_id: u64) {
        let mut rooms = self.rooms.lock();

        if let Some(room) = rooms.get_mut(host_id) {
            room.standby.retain(|entry| entry.id != standby_id);
            if room.control.is_none() && room.pending.is_empty() && room.standby.is_empty() {
                rooms.remove(host_id);
            }
        }
    }

    /// Acquires a warm standby socket immediately if available, otherwise falls back to requesting
    /// a fresh `/accept/{connId}` socket from the host over its control channel.
    pub fn acquire_host_socket(&self, host_id: &str) -> Option<HostSocketAcquisition> {
        let conn_id = random_conn_id();
        let mut replenish_tx: Option<mpsc::Sender<ControlSignal>> = None;

        {
            let mut rooms = self.rooms.lock();
            let room = rooms.get_mut(host_id)?;
            let ctrl = room.control.as_ref()?;

            while let Some(entry) = room.standby.pop_front() {
                let (host_tx, host_rx) = oneshot::channel();

                if entry.claim_tx.send(host_tx).is_ok() {
                    if room.standby.is_empty() {
                        replenish_tx = Some(ctrl.tx.clone());
                    }

                    drop(rooms);

                    if let Some(tx) = replenish_tx {
                        let _ = tx.try_send(ControlSignal::ReplenishStandby);
                    }

                    return Some(HostSocketAcquisition::Standby { conn_id, host_rx });
                }
            }
        }

        self.register_pending_client_with_id(host_id, conn_id)
            .map(HostSocketAcquisition::Pending)
    }

    /// Returns all currently connected hosts belonging to `owner` (sorted by `host_id`).
    pub fn online_hosts_for_owner(
        &self,
        bindings: &BindingStore,
        owner: &str,
    ) -> Vec<OnlineHostEntry> {
        let mut online: Vec<OnlineHostEntry> = {
            let rooms = self.rooms.lock();

            rooms
                .iter()
                .filter_map(|(host_id, room)| {
                    let ctrl = room.control.as_ref()?;

                    if bindings.verify_owner(host_id, owner) {
                        Some(OnlineHostEntry {
                            host_id: host_id.clone(),
                            name: ctrl.name.clone(),
                            platform: ctrl.platform.clone(),
                            connected_at_ms: ctrl.connected_at_ms,
                        })
                    } else {
                        None
                    }
                })
                .collect()
        };

        online.sort_by(|a, b| a.host_id.cmp(&b.host_id));

        online
    }

    pub fn register_pending_client(&self, host_id: &str) -> Option<PendingClientRegistration> {
        self.register_pending_client_with_id(host_id, random_conn_id())
    }

    fn register_pending_client_with_id(
        &self,
        host_id: &str,
        conn_id: String,
    ) -> Option<PendingClientRegistration> {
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

        if room.control.is_none() && room.pending.is_empty() && room.standby.is_empty() {
            rooms.remove(host_id);
        }

        if tx.is_closed() { None } else { Some(tx) }
    }

    pub fn remove_pending_client(&self, host_id: &str, conn_id: &str) {
        let mut rooms = self.rooms.lock();

        if let Some(room) = rooms.get_mut(host_id) {
            room.pending.remove(conn_id);
            if room.control.is_none() && room.pending.is_empty() && room.standby.is_empty() {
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
