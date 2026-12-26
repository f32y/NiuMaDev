//! Bounded atomic disk snapshot cache for paired host catalogs and chat transcripts.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{fs, io};

use nmd_base::id::{ChatId, DeviceId};
use nmd_base::now_ms;
use nmd_protocol::chat::ChatSnapshot;
use nmd_remote_core::sync::CachedHostCatalog;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle as TokioHandle;
use tracing::warn;

pub const DEFAULT_MAX_CACHED_CHATS: usize = 64;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedChatDiskEntry {
    host_id: String,
    chat_id: String,
    accessed_at_ms: u64,
    snapshot: ChatSnapshot,
}

/// Bounded atomic on-disk cache stored under `<state_dir>/cache/`.
pub struct DiskSnapshotCache {
    hosts_dir: PathBuf,
    chats_dir: PathBuf,
    max_chats: usize,
    access_clock: AtomicU64,
    chat_lru: Mutex<HashMap<PathBuf, u64>>,
}

impl DiskSnapshotCache {
    pub fn open(cache_dir: PathBuf) -> Self {
        Self::open_with_max_chats(cache_dir, DEFAULT_MAX_CACHED_CHATS)
    }

    pub fn open_with_max_chats(cache_dir: PathBuf, max_chats: usize) -> Self {
        Self {
            hosts_dir: cache_dir.join("hosts"),
            chats_dir: cache_dir.join("chats"),
            max_chats: max_chats.max(1),
            access_clock: AtomicU64::new(now_ms()),
            chat_lru: Mutex::new(HashMap::new()),
        }
    }

    pub async fn load_host_catalog(
        self: &Arc<Self>,
        tokio: &TokioHandle,
        host_id: DeviceId,
    ) -> Option<CachedHostCatalog> {
        let cache = Arc::clone(self);
        tokio
            .spawn_blocking(move || cache.load_host_catalog_sync(&host_id))
            .await
            .ok()
            .flatten()
    }

    pub async fn save_host_catalog(
        self: &Arc<Self>,
        tokio: &TokioHandle,
        host_id: DeviceId,
        catalog: CachedHostCatalog,
    ) {
        let cache = Arc::clone(self);
        let _ = tokio
            .spawn_blocking(move || cache.save_host_catalog_sync(&host_id, &catalog))
            .await;
    }

    pub async fn load_chat_snapshot(
        self: &Arc<Self>,
        tokio: &TokioHandle,
        host_id: DeviceId,
        chat_id: ChatId,
    ) -> Option<ChatSnapshot> {
        let cache = Arc::clone(self);
        tokio
            .spawn_blocking(move || cache.load_chat_snapshot_sync(&host_id, &chat_id))
            .await
            .ok()
            .flatten()
    }

    pub async fn save_chat_snapshot(
        self: &Arc<Self>,
        tokio: &TokioHandle,
        host_id: DeviceId,
        chat_id: ChatId,
        snapshot: ChatSnapshot,
    ) {
        let cache = Arc::clone(self);
        let _ = tokio
            .spawn_blocking(move || cache.save_chat_snapshot_sync(&host_id, &chat_id, &snapshot))
            .await;
    }

    pub async fn evict_chat(
        self: &Arc<Self>,
        tokio: &TokioHandle,
        host_id: DeviceId,
        chat_id: ChatId,
    ) {
        let cache = Arc::clone(self);
        let _ = tokio
            .spawn_blocking(move || cache.evict_chat_sync(&host_id, &chat_id))
            .await;
    }

    pub async fn evict_host(self: &Arc<Self>, tokio: &TokioHandle, host_id: DeviceId) {
        let cache = Arc::clone(self);
        let _ = tokio
            .spawn_blocking(move || cache.evict_host_sync(&host_id))
            .await;
    }

    pub(crate) fn load_host_catalog_sync(&self, host_id: &DeviceId) -> Option<CachedHostCatalog> {
        let path = self.host_path(host_id);
        let bytes = fs::read(&path).ok()?;

        match serde_json::from_slice::<CachedHostCatalog>(&bytes) {
            Ok(catalog) => Some(catalog),
            Err(err) => {
                warn!(host = %host_id.as_str(), error = %err, "removing corrupt host catalog cache");
                let _ = fs::remove_file(&path);
                None
            }
        }
    }

    pub(crate) fn save_host_catalog_sync(
        &self,
        host_id: &DeviceId,
        catalog: &CachedHostCatalog,
    ) -> io::Result<()> {
        let bytes = serde_json::to_vec(catalog).map_err(io::Error::other)?;
        write_atomic(&self.host_path(host_id), &bytes)
    }

    pub(crate) fn load_chat_snapshot_sync(
        &self,
        host_id: &DeviceId,
        chat_id: &ChatId,
    ) -> Option<ChatSnapshot> {
        let path = self.chat_path(host_id, chat_id);
        let bytes = fs::read(&path).ok()?;

        match serde_json::from_slice::<CachedChatDiskEntry>(&bytes) {
            Ok(entry) => {
                let tick = self.next_access_tick();
                self.chat_lru.lock().insert(path, tick);
                Some(entry.snapshot)
            }
            Err(err) => {
                warn!(
                    host = %host_id.as_str(),
                    chat = %chat_id.as_str(),
                    error = %err,
                    "removing corrupt chat snapshot cache"
                );

                self.chat_lru.lock().remove(&path);
                let _ = fs::remove_file(&path);

                None
            }
        }
    }

    pub(crate) fn save_chat_snapshot_sync(
        &self,
        host_id: &DeviceId,
        chat_id: &ChatId,
        snapshot: &ChatSnapshot,
    ) -> io::Result<()> {
        let tick = self.next_access_tick();

        let entry = CachedChatDiskEntry {
            host_id: host_id.as_str().to_string(),
            chat_id: chat_id.as_str().to_string(),
            accessed_at_ms: tick,
            snapshot: snapshot.clone(),
        };
        let bytes = serde_json::to_vec(&entry).map_err(io::Error::other)?;
        let path = self.chat_path(host_id, chat_id);
        write_atomic(&path, &bytes)?;

        self.chat_lru.lock().insert(path, tick);
        self.prune_chats_if_needed_sync();

        Ok(())
    }

    pub(crate) fn evict_chat_sync(&self, host_id: &DeviceId, chat_id: &ChatId) {
        let path = self.chat_path(host_id, chat_id);
        self.chat_lru.lock().remove(&path);
        let _ = fs::remove_file(path);
    }

    pub(crate) fn evict_host_sync(&self, host_id: &DeviceId) {
        let _ = fs::remove_file(self.host_path(host_id));

        let prefix = format!("{}.", encode_path_key(host_id.as_str()));

        let Ok(entries) = fs::read_dir(&self.chats_dir) else {
            return;
        };

        let mut lru = self.chat_lru.lock();

        for entry in entries.flatten() {
            let file_name = entry.file_name();

            let Some(name) = file_name.to_str() else {
                continue;
            };

            if name.starts_with(&prefix) {
                let path = entry.path();
                lru.remove(&path);
                let _ = fs::remove_file(path);
            }
        }
    }

    fn next_access_tick(&self) -> u64 {
        let current_ms = now_ms();
        let mut prev = self.access_clock.load(Ordering::Relaxed);

        loop {
            let next = current_ms.max(prev.saturating_add(1));

            match self.access_clock.compare_exchange_weak(
                prev,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }

    fn host_path(&self, host_id: &DeviceId) -> PathBuf {
        self.hosts_dir
            .join(format!("{}.json", encode_path_key(host_id.as_str())))
    }

    fn chat_path(&self, host_id: &DeviceId, chat_id: &ChatId) -> PathBuf {
        self.chats_dir.join(format!(
            "{}.{}.json",
            encode_path_key(host_id.as_str()),
            encode_path_key(chat_id.as_str())
        ))
    }

    fn prune_chats_if_needed_sync(&self) {
        let Ok(read_dir) = fs::read_dir(&self.chats_dir) else {
            return;
        };

        let mut files: Vec<PathBuf> = read_dir
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| !name.starts_with('.') && name.ends_with(".json"))
            })
            .collect();

        if files.len() <= self.max_chats {
            return;
        }

        let mut ranked: Vec<(u64, PathBuf)> = Vec::with_capacity(files.len());

        {
            let mut lru = self.chat_lru.lock();

            for path in files.drain(..) {
                let rank = match lru.get(&path).copied() {
                    Some(ts) => ts,
                    None => {
                        let ts = read_disk_access_timestamp(&path);
                        lru.insert(path.clone(), ts);
                        ts
                    }
                };

                ranked.push((rank, path));
            }
        }

        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let remove_count = ranked.len().saturating_sub(self.max_chats);
        let mut lru = self.chat_lru.lock();

        for (_, path) in ranked.into_iter().take(remove_count) {
            lru.remove(&path);
            let _ = fs::remove_file(path);
        }
    }
}

fn read_disk_access_timestamp(path: &Path) -> u64 {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct AccessHeader {
        accessed_at_ms: u64,
    }

    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<AccessHeader>(&bytes).ok())
        .map(|header| header.accessed_at_ms)
        .unwrap_or(0)
}

fn encode_path_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());

    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || *byte == b'-' {
            out.push(*byte as char);
        } else {
            let _ = write!(&mut out, "_{byte:02x}");
        }
    }

    if out.is_empty() {
        "_empty".to_string()
    } else {
        out
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("cache");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{seq}"));

    if let Err(err) = fs::write(&tmp_path, bytes) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ProviderId, TranscriptItemId, WorkspaceId};
    use nmd_protocol::chat::{
        AssistantMessageItem, ChatPatch, ChatPhase, TranscriptItem, ViewCursor, ViewOp,
        ViewSlotPatch, ViewSlots,
    };
    use nmd_remote_core::protocol::{
        RemoteAttachResult, RemoteCommand, RemoteConnectionPath, RemoteWorkspaceSummary,
    };
    use nmd_remote_core::sync::{
        ChatSyncEffect, ChatSyncEngine, ChatSyncInput, ClientConnectionState, SyncRpcResult,
    };
    use tempfile::tempdir;

    use super::*;

    fn sample_snapshot(chat_id: &str, revision: u64, text: &str) -> ChatSnapshot {
        ChatSnapshot {
            chat_id: ChatId::from(chat_id),
            cursor: ViewCursor {
                revision,
                start_index: 0,
                end_index: 1,
                total_items: 1,
            },
            items: vec![TranscriptItem::AssistantMessage(Box::new(
                AssistantMessageItem {
                    id: TranscriptItemId::from("m-0"),
                    turn: 1,
                    text: text.to_string(),
                    images: None,
                    async_questions: None,
                    streaming: false,
                    created_at_ms: 100,
                },
            ))],
            slots: ViewSlots {
                phase: ChatPhase::Ready,
                ..ViewSlots::default()
            },
        }
    }

    #[test]
    fn host_catalog_and_chat_snapshot_roundtrip_and_eviction() {
        let dir = tempdir().unwrap();
        let cache = DiskSnapshotCache::open(dir.path().join("cache"));
        let h1 = DeviceId::from("host-1");
        let h2 = DeviceId::from("host-2");
        let c1 = ChatId::from("chat/with:special");
        let c2 = ChatId::from("chat-2");

        let catalog = CachedHostCatalog {
            workspaces: vec![RemoteWorkspaceSummary {
                id: WorkspaceId::from("ws-1"),
                name: "Repo".to_string(),
                root_path: "/repo".to_string(),
                default_provider_id: Some(ProviderId::from("claude")),
                git_branch: Some("main".to_string()),
                temporary: false,
                updated_at_ms: 42,
            }],
            providers: Vec::new(),
            provider_quotas: Vec::new(),
            chats: Vec::new(),
            feed: Vec::new(),
        };

        cache.save_host_catalog_sync(&h1, &catalog).unwrap();
        assert_eq!(cache.load_host_catalog_sync(&h1).as_ref(), Some(&catalog));

        let snap1 = sample_snapshot("chat/with:special", 7, "hello");
        let snap2 = sample_snapshot("chat-2", 3, "other");
        cache.save_chat_snapshot_sync(&h1, &c1, &snap1).unwrap();
        cache.save_chat_snapshot_sync(&h1, &c2, &snap2).unwrap();
        cache.save_chat_snapshot_sync(&h2, &c2, &snap2).unwrap();

        assert_eq!(cache.load_chat_snapshot_sync(&h1, &c1), Some(snap1));

        cache.evict_chat_sync(&h1, &c1);
        assert_eq!(cache.load_chat_snapshot_sync(&h1, &c1), None);
        assert!(cache.load_chat_snapshot_sync(&h1, &c2).is_some());

        cache.evict_host_sync(&h1);
        assert_eq!(cache.load_host_catalog_sync(&h1), None);
        assert_eq!(cache.load_chat_snapshot_sync(&h1, &c2), None);
        assert!(cache.load_chat_snapshot_sync(&h2, &c2).is_some());
    }

    #[test]
    fn bounded_lru_cap_evicts_least_recently_used_chat() {
        let dir = tempdir().unwrap();
        let cache = DiskSnapshotCache::open_with_max_chats(dir.path().join("cache"), 3);
        let h1 = DeviceId::from("host-1");

        let c1 = ChatId::from("c1");
        let c2 = ChatId::from("c2");
        let c3 = ChatId::from("c3");
        let c4 = ChatId::from("c4");

        cache
            .save_chat_snapshot_sync(&h1, &c1, &sample_snapshot("c1", 1, "one"))
            .unwrap();
        cache
            .save_chat_snapshot_sync(&h1, &c2, &sample_snapshot("c2", 1, "two"))
            .unwrap();
        cache
            .save_chat_snapshot_sync(&h1, &c3, &sample_snapshot("c3", 1, "three"))
            .unwrap();

        // Touch c1 so c2 becomes the least-recently-used entry.
        assert!(cache.load_chat_snapshot_sync(&h1, &c1).is_some());

        cache
            .save_chat_snapshot_sync(&h1, &c4, &sample_snapshot("c4", 1, "four"))
            .unwrap();

        assert!(cache.load_chat_snapshot_sync(&h1, &c1).is_some());
        assert!(cache.load_chat_snapshot_sync(&h1, &c2).is_none());
        assert!(cache.load_chat_snapshot_sync(&h1, &c3).is_some());
        assert!(cache.load_chat_snapshot_sync(&h1, &c4).is_some());
    }

    #[test]
    fn disk_cache_hydrates_chat_sync_engine_for_since_revision_catchup() {
        let dir = tempdir().unwrap();
        let cache = DiskSnapshotCache::open(dir.path().join("cache"));
        let host_id = DeviceId::from("host-1");
        let chat_id = ChatId::from("chat-catchup");

        cache
            .save_chat_snapshot_sync(
                &host_id,
                &chat_id,
                &sample_snapshot("chat-catchup", 5, "v5"),
            )
            .unwrap();

        let mut engine = ChatSyncEngine::default();

        let open_effs = engine.step(ChatSyncInput::Open {
            host_id: host_id.clone(),
            chat_id: chat_id.clone(),
            is_hibernated_hint: false,
            conn_state: ClientConnectionState::Online {
                path: RemoteConnectionPath::Lan,
            },
        });

        let epoch = match open_effs[0] {
            ChatSyncEffect::ReadChatCache { epoch, .. } => epoch,
            ref other => panic!("expected ReadChatCache, got {other:?}"),
        };

        let loaded = cache.load_chat_snapshot_sync(&host_id, &chat_id);
        let hydrate_effs = engine.step(ChatSyncInput::CacheLoaded {
            epoch,
            snapshot: loaded.map(Box::new),
        });
        assert_eq!(engine.replica().unwrap().revision(), 5);

        let (req_id, command) = hydrate_effs
            .iter()
            .find_map(|eff| match eff {
                ChatSyncEffect::SendRpc {
                    req_id, command, ..
                } => Some((*req_id, command.as_ref())),
                _ => None,
            })
            .expect("expected ChatAttach with since_revision");

        assert_eq!(
            command,
            &RemoteCommand::ChatAttach {
                chat_id: chat_id.clone(),
                since_revision: Some(5),
                page_size: Some(25),
            }
        );

        let done_effs = engine.step(ChatSyncInput::AttachResponse {
            req_id,
            result: SyncRpcResult::ok(RemoteAttachResult::Catchup {
                patches: vec![ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision: 5,
                    to_revision: 6,
                    ops: vec![ViewOp::ReplaceSlot {
                        slot: ViewSlotPatch::Title("Caught Up".to_string()),
                    }],
                }],
                current_revision: 6,
            }),
        });

        assert_eq!(engine.replica().unwrap().revision(), 6);
        assert_eq!(engine.replica().unwrap().slots().title, "Caught Up");

        for eff in done_effs {
            if let ChatSyncEffect::WriteChatCache {
                host_id,
                chat_id,
                snapshot,
                ..
            } = eff
            {
                cache
                    .save_chat_snapshot_sync(&host_id, &chat_id, &snapshot)
                    .unwrap();
            }
        }

        let persisted = cache.load_chat_snapshot_sync(&host_id, &chat_id).unwrap();
        assert_eq!(persisted.cursor.revision, 6);
        assert_eq!(persisted.slots.title, "Caught Up");
    }
}
