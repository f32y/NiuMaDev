//! Top-level UniFFI `MobileCore` object coordinating paired hosts, Feed, sessions, blobs, and push.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nmd_base::id::{
    BackgroundTaskId, BlobId, ChatId, DeviceId, HtmlRenderId, ProviderId, SubagentId, WorkspaceId,
};
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_remote::{
    ClientHostEvent, ClientIdentityMeta, ClientSecretStore, HostConnectionState, NetworkPreference,
    PairedHostStore, RemoteHostClient, pair_with_uri,
};
use nmd_remote_core::protocol::{
    RemoteChatSummary, RemoteCommand, RemoteDevicePlatform, RemoteEvent, RemoteFeedEntry,
    RemoteHostInfo, RemoteProviderSummary, RemoteWorkspaceSummary,
};
use nmd_remote_core::{DeviceKey, format_grouped_device_id};
use parking_lot::Mutex;
use tokio::runtime::{Builder as TokioBuilder, Handle as TokioHandle, Runtime as TokioRuntime};
use tokio::sync::{broadcast, watch};
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use crate::chat::{BackgroundTaskHandle, ChatSessionHandle, SubagentSessionHandle};
use crate::diagnostics::init_mobile_logging;
use crate::error::MobileError;
use crate::records::{
    AppPhase, ArtifactAction, BackgroundTaskObserver, BlobDownloadResult, ChatObserver,
    ChatSummaryRecord, CoreObserver, FeedEntryRecord, NetworkMode, PairedHostRecordView,
    ProviderQuotaRecord, ProviderRecord, PushRegistrationRecord, SubagentObserver, WorkspaceRecord,
};

const EVENT_BUS_CAP: usize = 256;
const HOST_READY_FALLBACK_DELAY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct CachedHostData {
    workspaces: Vec<RemoteWorkspaceSummary>,
    providers: Vec<RemoteProviderSummary>,
    provider_quotas: Vec<ProviderQuotaSnapshot>,
    chats: Vec<RemoteChatSummary>,
    feed: Vec<RemoteFeedEntry>,
    has_synced: bool,
    syncing: bool,
    sync_generation: u64,
}

#[derive(Default)]
struct HostSlot {
    client: Option<RemoteHostClient>,
    cache: CachedHostData,
}

struct CoreState {
    hosts: HashMap<DeviceId, HostSlot>,
    network_pref: NetworkPreference,
}

impl CoreState {
    fn client(&self, host_id: &DeviceId) -> Option<RemoteHostClient> {
        self.hosts.get(host_id).and_then(|slot| slot.client.clone())
    }

    fn all_clients(&self) -> Vec<RemoteHostClient> {
        self.hosts
            .values()
            .filter_map(|slot| slot.client.clone())
            .collect()
    }

    fn cache(&self, host_id: &DeviceId) -> Option<&CachedHostData> {
        self.hosts.get(host_id).map(|slot| &slot.cache)
    }

    fn cache_mut(&mut self, host_id: &DeviceId) -> Option<&mut CachedHostData> {
        self.hosts.get_mut(host_id).map(|slot| &mut slot.cache)
    }

    fn cache_entry(&mut self, host_id: DeviceId) -> &mut CachedHostData {
        &mut self.hosts.entry(host_id).or_default().cache
    }
}

/// Shared Rust core owned by the iOS app's `AppModel`.
#[derive(uniffi::Object)]
pub struct MobileCore {
    runtime: TokioRuntime,
    device_key: DeviceKey,
    identity: ClientIdentityMeta,
    store: Arc<PairedHostStore>,
    state: Arc<Mutex<CoreState>>,
    events_tx: broadcast::Sender<ClientHostEvent>,
    observer: Arc<dyn CoreObserver>,
    shutdown_tx: watch::Sender<bool>,
}

#[uniffi::export]
impl MobileCore {
    #[uniffi::constructor]
    pub fn new(
        state_dir: String,
        device_name: String,
        platform: String,
        app_version: String,
        observer: Box<dyn CoreObserver>,
    ) -> Result<Arc<Self>, MobileError> {
        init_mobile_logging();

        let runtime = TokioBuilder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|err| MobileError::Internal {
                message: err.to_string(),
            })?;

        let secrets = ClientSecretStore::open(PathBuf::from(state_dir))?;
        let store = Arc::new(PairedHostStore::open(secrets)?);
        let device_key = store.load_or_create_device_key()?;

        let identity = ClientIdentityMeta {
            device_name,
            platform: RemoteDevicePlatform::parse(&platform.to_ascii_lowercase()),
            app_version,
        };

        let (events_tx, mut events_rx) = broadcast::channel(EVENT_BUS_CAP);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let observer: Arc<dyn CoreObserver> = Arc::from(observer);

        let core = Arc::new(Self {
            runtime,
            device_key,
            identity,
            store,
            state: Arc::new(Mutex::new(CoreState {
                hosts: HashMap::new(),
                network_pref: NetworkPreference::Auto,
            })),
            events_tx,
            observer,
            shutdown_tx,
        });

        // Spawn clients for all persisted hosts.
        let persisted_hosts = core.store.list();

        info!(
            device = %core.device_key.device_id().as_str(),
            paired_hosts = persisted_hosts.len(),
            "mobile core initialized"
        );

        for host in persisted_hosts {
            core.ensure_host_client(host.host_id);
        }

        // Background event loop updating local caches and notifying Swift `CoreObserver`.
        let ev_tokio = core.runtime.handle().clone();
        let ev_state = Arc::clone(&core.state);
        let ev_observer = Arc::clone(&core.observer);

        core.runtime.spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }

                    event = events_rx.recv() => {
                        match event {
                            Ok(client_event) => {
                                process_client_event(&ev_tokio, &ev_state, &ev_observer, client_event);
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                ev_observer.hosts_changed();
                                ev_observer.feed_changed();
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });

        Ok(core)
    }

    pub fn device_id(&self) -> String {
        self.device_key.device_id().as_str().to_string()
    }

    pub fn formatted_device_id(&self) -> String {
        format_grouped_device_id(self.device_key.device_id().as_str())
    }

    pub fn set_app_phase(&self, phase: AppPhase) {
        // Keep active sockets alive across transient iOS `.inactive` transitions
        // (such as Control Center, Notification Center, or Face ID sheets).
        let foreground = phase != AppPhase::Background;

        info!(?phase, foreground, "mobile app phase updated");

        let clients = self.state.lock().all_clients();

        for client in clients {
            client.set_foreground(foreground);
        }
    }

    pub fn set_network_mode(&self, mode: NetworkMode) {
        let pref: NetworkPreference = mode.into();

        info!(?mode, "mobile network mode updated");

        let clients: Vec<RemoteHostClient> = {
            let mut st = self.state.lock();

            st.network_pref = pref;

            st.all_clients()
        };

        for client in clients {
            client.set_network_preference(pref);
        }
    }

    pub fn network_changed(&self) {
        debug!("mobile network path update received");

        let clients = self.state.lock().all_clients();

        for client in clients {
            client.network_changed();
        }
    }

    /// Pairs with a desktop host using a `nmd://pair?v=3&...` URI.
    pub fn pair(&self, uri: String) -> Result<PairedHostRecordView, MobileError> {
        let record =
            self.runtime
                .block_on(pair_with_uri(&self.device_key, &self.identity, &uri))?;

        let host_id = record.host_id.clone();

        info!(host = %host_id.as_str(), "paired desktop host");

        self.store.upsert(record.clone())?;
        self.ensure_host_client(host_id);
        self.observer.hosts_changed();

        Ok(PairedHostRecordView::from_record(
            &record,
            HostConnectionState::Connecting,
            false,
        ))
    }

    pub fn forget_host(&self, host_id: String) -> Result<(), MobileError> {
        let id = DeviceId::from(host_id);

        let existing_client = self
            .state
            .lock()
            .hosts
            .remove(&id)
            .and_then(|slot| slot.client);

        if let Some(client) = existing_client {
            let _ = self.runtime.block_on(timeout(
                Duration::from_secs(3),
                client.request(RemoteCommand::PushUnregister),
            ));

            client.shutdown();
        }

        self.store.remove(&id)?;
        self.observer.hosts_changed();
        self.observer.feed_changed();

        Ok(())
    }

    pub fn rename_host(&self, host_id: String, name: String) -> Result<(), MobileError> {
        let id = DeviceId::from(host_id);
        let client = self.require_client(&id)?;

        self.runtime
            .block_on(client.request(RemoteCommand::HostRename { name: name.clone() }))?;

        self.store.rename(&id, name)?;
        self.observer.hosts_changed();

        Ok(())
    }

    pub fn retry_host(&self, host_id: String) {
        let id = DeviceId::from(host_id);

        if let Some(client) = self.state.lock().client(&id) {
            client.retry_now();
        }
    }

    pub fn refresh_all(&self) {
        let clients: Vec<(DeviceId, RemoteHostClient)> = self
            .state
            .lock()
            .hosts
            .iter()
            .filter_map(|(k, slot)| slot.client.clone().map(|c| (k.clone(), c)))
            .collect();

        for (host_id, client) in clients {
            if matches!(client.state(), HostConnectionState::Online { .. }) {
                self.spawn_refresh_host(host_id, client);
            } else {
                client.retry_now();
            }
        }
    }

    pub fn hosts(&self) -> Vec<PairedHostRecordView> {
        let records = self.store.list();

        let snapshots: Vec<(Option<RemoteHostClient>, bool, bool)> = {
            let st = self.state.lock();

            records
                .iter()
                .map(|rec| {
                    let (client, syncing, has_synced) = st
                        .hosts
                        .get(&rec.host_id)
                        .map(|slot| {
                            (
                                slot.client.clone(),
                                slot.cache.syncing,
                                slot.cache.has_synced,
                            )
                        })
                        .unwrap_or((None, false, false));

                    (client, syncing, has_synced)
                })
                .collect()
        };

        records
            .iter()
            .zip(snapshots)
            .map(|(rec, (client, syncing, has_synced))| {
                let status = client
                    .as_ref()
                    .map(RemoteHostClient::state)
                    .unwrap_or(HostConnectionState::Disconnected);

                let is_syncing = matches!(status, HostConnectionState::Online { .. })
                    && (syncing || !has_synced);

                PairedHostRecordView::from_record(rec, status, is_syncing)
            })
            .collect()
    }

    pub fn workspaces(&self, host_id: String) -> Vec<WorkspaceRecord> {
        let id = DeviceId::from(host_id);
        let st = self.state.lock();

        st.cache(&id)
            .map(|c| c.workspaces.iter().map(WorkspaceRecord::from).collect())
            .unwrap_or_default()
    }

    pub fn providers(&self, host_id: String) -> Vec<ProviderRecord> {
        let id = DeviceId::from(host_id);
        let st = self.state.lock();

        st.cache(&id)
            .map(|c| c.providers.iter().map(ProviderRecord::from).collect())
            .unwrap_or_default()
    }

    pub fn provider_quotas(&self, host_id: String) -> Vec<ProviderQuotaRecord> {
        let id = DeviceId::from(host_id);
        let st = self.state.lock();

        st.cache(&id)
            .map(|c| {
                c.provider_quotas
                    .iter()
                    .map(ProviderQuotaRecord::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn refresh_provider_quota(
        &self,
        host_id: String,
        provider_id: Option<String>,
        force: bool,
    ) -> Result<Vec<ProviderQuotaRecord>, MobileError> {
        let hid = DeviceId::from(host_id.clone());
        let client = self.require_client(&hid)?;

        let value = self
            .runtime
            .block_on(client.request(RemoteCommand::ProviderRefreshQuota {
                provider_id: provider_id.map(ProviderId::from),
                force,
            }))?;

        let quotas: Vec<ProviderQuotaSnapshot> =
            serde_json::from_value(value).map_err(|err| MobileError::Internal {
                message: err.to_string(),
            })?;

        let records: Vec<ProviderQuotaRecord> =
            quotas.iter().map(ProviderQuotaRecord::from).collect();

        {
            let mut st = self.state.lock();

            st.cache_entry(hid).provider_quotas = quotas;
        }

        self.observer.host_data_changed(host_id);

        Ok(records)
    }

    pub fn chats(&self, host_id: String) -> Vec<ChatSummaryRecord> {
        let id = DeviceId::from(host_id.clone());
        let st = self.state.lock();

        st.cache(&id)
            .map(|c| {
                c.chats
                    .iter()
                    .map(|s| ChatSummaryRecord::from_summary(&host_id, s))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns merged Task Feed entries across all paired hosts, sorted NeedsYou -> Working -> Unread -> Earlier.
    pub fn feed_entries(&self) -> Vec<FeedEntryRecord> {
        let hosts: HashMap<DeviceId, String> = self
            .store
            .list()
            .into_iter()
            .map(|h| (h.host_id, h.host_name))
            .collect();

        let mut out = Vec::new();

        {
            let st = self.state.lock();

            for (host_id, slot) in &st.hosts {
                let host_name = hosts
                    .get(host_id)
                    .cloned()
                    .unwrap_or_else(|| host_id.as_str().to_string());

                for entry in &slot.cache.feed {
                    out.push(FeedEntryRecord::from_entry(
                        host_id.as_str(),
                        &host_name,
                        entry,
                    ));
                }
            }
        }

        out.sort_by(|a, b| {
            let rank = |bucket: &str| match bucket {
                "needs_you" => 0,
                "working" => 1,
                "unread" => 2,
                _ => 3,
            };

            rank(&a.bucket)
                .cmp(&rank(&b.bucket))
                .then_with(|| b.chat.updated_at_ms.cmp(&a.chat.updated_at_ms))
        });

        out
    }

    pub fn create_chat(
        &self,
        host_id: String,
        workspace_id: String,
        provider_id: String,
        title: Option<String>,
    ) -> Result<ChatSummaryRecord, MobileError> {
        let hid = DeviceId::from(host_id.clone());
        let client = self.require_client(&hid)?;

        let val = self
            .runtime
            .block_on(client.request(RemoteCommand::ChatCreate {
                workspace_id: WorkspaceId::from(workspace_id),
                provider_id: ProviderId::from(provider_id),
                title,
            }))?;

        let summary: RemoteChatSummary =
            serde_json::from_value(val).map_err(|err| MobileError::Internal {
                message: err.to_string(),
            })?;

        upsert_cached_chat_into(&self.state, &self.observer, &hid, summary.clone());

        Ok(ChatSummaryRecord::from_summary(&host_id, &summary))
    }

    pub fn open_chat(
        &self,
        host_id: String,
        chat_id: String,
        observer: Box<dyn ChatObserver>,
    ) -> Result<Arc<ChatSessionHandle>, MobileError> {
        let hid = DeviceId::from(host_id.clone());
        let cid = ChatId::from(chat_id);
        let client = self.require_client(&hid)?;

        let is_hibernated = self
            .state
            .lock()
            .cache(&hid)
            .and_then(|c| c.chats.iter().find(|entry| entry.chat_id == cid))
            .is_some_and(|entry| entry.is_hibernated);

        Ok(ChatSessionHandle::open(
            self.runtime.handle().clone(),
            host_id,
            cid,
            is_hibernated,
            client,
            self.events_tx.subscribe(),
            observer,
        ))
    }

    pub fn open_subagent(
        &self,
        host_id: String,
        chat_id: String,
        subagent_id: String,
        observer: Box<dyn SubagentObserver>,
    ) -> Result<Arc<SubagentSessionHandle>, MobileError> {
        let hid = DeviceId::from(host_id.clone());
        let client = self.require_client(&hid)?;

        Ok(SubagentSessionHandle::open(
            self.runtime.handle().clone(),
            host_id,
            ChatId::from(chat_id),
            SubagentId::from(subagent_id),
            client,
            self.events_tx.subscribe(),
            observer,
        ))
    }

    pub fn open_background_task(
        &self,
        host_id: String,
        chat_id: String,
        task_id: String,
        observer: Box<dyn BackgroundTaskObserver>,
    ) -> Result<Arc<BackgroundTaskHandle>, MobileError> {
        let hid = DeviceId::from(host_id.clone());
        let client = self.require_client(&hid)?;

        Ok(BackgroundTaskHandle::open(
            self.runtime.handle().clone(),
            host_id,
            ChatId::from(chat_id),
            BackgroundTaskId::from(task_id),
            client,
            self.events_tx.subscribe(),
            observer,
        ))
    }

    pub fn rename_chat(
        &self,
        host_id: String,
        chat_id: String,
        title: String,
    ) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::ChatRename {
                chat_id: ChatId::from(chat_id),
                title,
            },
        )
    }

    pub fn hibernate_chat(&self, host_id: String, chat_id: String) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::ChatHibernate {
                chat_id: ChatId::from(chat_id),
            },
        )
    }

    pub fn close_chat(&self, host_id: String, chat_id: String) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::ChatClose {
                chat_id: ChatId::from(chat_id),
            },
        )
    }

    pub fn archive_chat(&self, host_id: String, chat_id: String) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::ChatArchive {
                chat_id: ChatId::from(chat_id),
            },
        )
    }

    pub fn unarchive_chat(&self, host_id: String, chat_id: String) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::ChatUnarchive {
                chat_id: ChatId::from(chat_id),
            },
        )
    }

    pub fn delete_chat(&self, host_id: String, chat_id: String) -> Result<(), MobileError> {
        let hid = DeviceId::from(host_id);
        let cid = ChatId::from(chat_id);

        self.host_request_by_id(
            &hid,
            RemoteCommand::ChatDelete {
                chat_id: cid.clone(),
            },
        )?;

        {
            let mut st = self.state.lock();

            if let Some(entry) = st.cache_mut(&hid) {
                entry.chats.retain(|c| c.chat_id != cid);
                entry.feed.retain(|f| f.chat.chat_id != cid);
            }
        }

        self.observer.host_data_changed(hid.as_str().to_string());
        self.observer.feed_changed();

        Ok(())
    }

    pub fn mark_chat_read(&self, host_id: String, chat_id: String) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::ChatMarkRead {
                chat_id: ChatId::from(chat_id),
            },
        )
    }

    pub fn quick_respond_permission(
        &self,
        host_id: String,
        chat_id: String,
        request_id: String,
        option_id: Option<String>,
    ) -> Result<(), MobileError> {
        self.host_unit_and_refresh_feed(
            host_id,
            RemoteCommand::PermissionRespond {
                chat_id: ChatId::from(chat_id),
                request_id,
                option_id,
            },
        )
    }

    pub fn quick_review_artifact(
        &self,
        host_id: String,
        chat_id: String,
        artifact_id: String,
        action: ArtifactAction,
    ) -> Result<(), MobileError> {
        self.host_unit_and_refresh_feed(
            host_id,
            RemoteCommand::ArtifactReview {
                chat_id: ChatId::from(chat_id),
                artifact_id,
                action: action.into(),
            },
        )
    }

    pub fn search_workspace_files_json(
        &self,
        host_id: String,
        workspace_id: String,
        query: String,
        limit: u32,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::WorkspaceSearchFiles {
                workspace_id: WorkspaceId::from(workspace_id),
                query,
                limit: Some(limit),
            },
        )?;

        serde_json::to_string(&val).map_err(|err| MobileError::Internal {
            message: err.to_string(),
        })
    }

    pub fn upload_blob(
        &self,
        host_id: String,
        media_type: String,
        bytes: Vec<u8>,
    ) -> Result<String, MobileError> {
        let client = self.require_client(&DeviceId::from(host_id))?;

        let blob_ref = self
            .runtime
            .block_on(client.upload_blob(media_type, bytes))?;

        serde_json::to_string(&blob_ref).map_err(|err| MobileError::Internal {
            message: err.to_string(),
        })
    }

    pub fn download_blob(
        &self,
        host_id: String,
        blob_id: String,
    ) -> Result<BlobDownloadResult, MobileError> {
        let client = self.require_client(&DeviceId::from(host_id))?;

        let (bytes, meta) = self
            .runtime
            .block_on(client.download_blob(BlobId::from(blob_id)))?;

        Ok(BlobDownloadResult {
            bytes,
            media_type: meta.media_type,
        })
    }

    pub fn download_html_render(
        &self,
        host_id: String,
        render_id: String,
    ) -> Result<String, MobileError> {
        let client = self.require_client(&DeviceId::from(host_id))?;

        let (bytes, _) = self
            .runtime
            .block_on(client.download_html_render(HtmlRenderId::from(render_id)))?;

        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn register_push(
        &self,
        host_id: String,
        registration: PushRegistrationRecord,
    ) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::PushRegister {
                registration: registration.into(),
            },
        )
    }

    pub fn unregister_push(&self, host_id: String) -> Result<(), MobileError> {
        self.host_unit(host_id, RemoteCommand::PushUnregister)
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);

        let clients: Vec<RemoteHostClient> = self
            .state
            .lock()
            .hosts
            .values_mut()
            .filter_map(|slot| slot.client.take())
            .collect();

        for client in clients {
            client.shutdown();
        }
    }
}

impl MobileCore {
    fn ensure_host_client(&self, host_id: DeviceId) {
        let mut st = self.state.lock();

        if st
            .hosts
            .get(&host_id)
            .is_some_and(|slot| slot.client.is_some())
        {
            return;
        }

        let _guard = self.runtime.enter();

        let client = RemoteHostClient::spawn(
            host_id.clone(),
            self.device_key.clone(),
            self.identity.clone(),
            Arc::clone(&self.store),
            st.network_pref,
            self.events_tx.clone(),
        );

        st.hosts.entry(host_id).or_default().client = Some(client);
    }

    fn require_client(&self, host_id: &DeviceId) -> Result<RemoteHostClient, MobileError> {
        self.state
            .lock()
            .client(host_id)
            .ok_or_else(|| MobileError::NotConnected {
                message: "Host is not paired".to_string(),
            })
    }

    fn host_request_by_id(
        &self,
        host_id: &DeviceId,
        command: RemoteCommand,
    ) -> Result<serde_json::Value, MobileError> {
        let client = self.require_client(host_id)?;

        Ok(self.runtime.block_on(client.request(command))?)
    }

    fn host_request(
        &self,
        host_id: String,
        command: RemoteCommand,
    ) -> Result<serde_json::Value, MobileError> {
        self.host_request_by_id(&DeviceId::from(host_id), command)
    }

    fn host_unit(&self, host_id: String, command: RemoteCommand) -> Result<(), MobileError> {
        self.host_request(host_id, command)?;

        Ok(())
    }

    fn host_unit_and_refresh_feed(
        &self,
        host_id: String,
        command: RemoteCommand,
    ) -> Result<(), MobileError> {
        let hid = DeviceId::from(host_id);
        let client = self.require_client(&hid)?;

        self.runtime.block_on(client.request(command))?;

        spawn_refresh_feed_on(
            self.runtime.handle(),
            &self.state,
            &self.observer,
            hid,
            client,
        );

        Ok(())
    }

    fn spawn_refresh_host(&self, host_id: DeviceId, client: RemoteHostClient) {
        let state = Arc::clone(&self.state);
        let observer = Arc::clone(&self.observer);

        {
            let mut st = state.lock();

            st.cache_entry(host_id.clone()).syncing = true;
        }

        observer.hosts_changed();

        self.runtime.spawn(async move {
            let started = Instant::now();

            let (info_res, feed_res) = tokio::join!(
                client.request(RemoteCommand::HostInfo),
                client.request(RemoteCommand::FeedSnapshot),
            );

            match info_res {
                Ok(val) => match serde_json::from_value::<RemoteHostInfo>(val) {
                    Ok(info) => {
                        info!(
                            host = %host_id.as_str(),
                            workspaces = info.workspaces.len(),
                            chats = info.chats.len(),
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "refreshed host info"
                        );

                        apply_host_info_into(&state, &observer, &host_id, info);
                    }
                    Err(err) => {
                        warn!(
                            host = %host_id.as_str(),
                            error = %err,
                            "failed to decode HostInfo response"
                        );

                        clear_host_syncing(&state, &observer, &host_id);
                    }
                },
                Err(err) => {
                    warn!(
                        host = %host_id.as_str(),
                        error = %err,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "HostInfo RPC failed"
                    );

                    clear_host_syncing(&state, &observer, &host_id);
                }
            }

            match feed_res {
                Ok(val) => match serde_json::from_value::<Vec<RemoteFeedEntry>>(val) {
                    Ok(feed) => {
                        debug!(
                            host = %host_id.as_str(),
                            entries = feed.len(),
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "refreshed feed snapshot"
                        );

                        {
                            let mut st = state.lock();

                            st.cache_entry(host_id).feed = feed;
                        }

                        observer.feed_changed();
                    }
                    Err(err) => {
                        warn!(
                            host = %host_id.as_str(),
                            error = %err,
                            "failed to decode FeedSnapshot response"
                        );
                    }
                },
                Err(err) => {
                    warn!(
                        host = %host_id.as_str(),
                        error = %err,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "FeedSnapshot RPC failed"
                    );
                }
            }
        });
    }
}

impl Drop for MobileCore {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn process_client_event(
    tokio: &TokioHandle,
    state: &Arc<Mutex<CoreState>>,
    observer: &Arc<dyn CoreObserver>,
    event: ClientHostEvent,
) {
    match event {
        ClientHostEvent::StateChanged {
            host_id,
            state: conn_state,
        } => {
            info!(
                host = %host_id.as_str(),
                state = ?conn_state,
                "host connection state changed"
            );

            let fallback_sync = if matches!(conn_state, HostConnectionState::Online { .. }) {
                let mut st = state.lock();

                let slot = st.hosts.entry(host_id.clone()).or_default();

                slot.cache.syncing = true;
                slot.cache.sync_generation = slot.cache.sync_generation.wrapping_add(1);

                slot.client.clone().map(|c| (c, slot.cache.sync_generation))
            } else {
                let mut st = state.lock();

                if let Some(entry) = st.cache_mut(&host_id) {
                    entry.syncing = false;
                }

                None
            };

            observer.hosts_changed();

            if let Some((client, generation)) = fallback_sync {
                spawn_initial_sync_fallback(tokio, state, observer, host_id, client, generation);
            }
        }
        ClientHostEvent::HostUpdated { .. } => {
            observer.hosts_changed();
        }
        ClientHostEvent::RemoteEvent { host_id, event } => match *event {
            RemoteEvent::HostReady { info } => {
                info!(
                    host = %host_id.as_str(),
                    workspaces = info.workspaces.len(),
                    providers = info.providers.len(),
                    chats = info.chats.len(),
                    "received HostReady snapshot"
                );

                apply_host_info_into(state, observer, &host_id, *info);

                if let Some(client) = state.lock().client(&host_id) {
                    spawn_refresh_feed_on(tokio, state, observer, host_id, client);
                }
            }
            RemoteEvent::HostRenamed { .. } => {
                observer.hosts_changed();
            }
            RemoteEvent::WorkspacesChanged { workspaces } => {
                {
                    let mut st = state.lock();

                    st.cache_entry(host_id.clone()).workspaces = workspaces;
                }

                observer.host_data_changed(host_id.as_str().to_string());
            }
            RemoteEvent::ProvidersChanged { providers } => {
                {
                    let mut st = state.lock();

                    st.cache_entry(host_id.clone()).providers = providers;
                }

                observer.host_data_changed(host_id.as_str().to_string());
            }
            RemoteEvent::ProviderQuotas { quotas } => {
                {
                    let mut st = state.lock();

                    st.cache_entry(host_id.clone()).provider_quotas = quotas;
                }

                observer.host_data_changed(host_id.as_str().to_string());
            }
            RemoteEvent::ChatSummaryChanged { summary } => {
                let is_main = summary.chat_type == ChatType::Main;

                upsert_cached_chat_into(state, observer, &host_id, *summary);

                if is_main && let Some(client) = state.lock().client(&host_id) {
                    spawn_refresh_feed_on(tokio, state, observer, host_id, client);
                }
            }
            RemoteEvent::ChatDeleted { chat_id } => {
                {
                    let mut st = state.lock();

                    if let Some(entry) = st.cache_mut(&host_id) {
                        entry.chats.retain(|c| c.chat_id != chat_id);
                        entry.feed.retain(|f| f.chat.chat_id != chat_id);
                    }
                }

                observer.host_data_changed(host_id.as_str().to_string());
                observer.feed_changed();
            }
            _ => {}
        },
    }
}

fn is_remote_visible_chat(summary: &RemoteChatSummary) -> bool {
    summary.chat_type == ChatType::Main && summary.lifecycle != ChatLifecycle::Closed
}

fn is_remote_visible_feed_entry(entry: &RemoteFeedEntry) -> bool {
    entry.chat.chat_type == ChatType::Main && entry.chat.lifecycle == ChatLifecycle::Open
}

fn apply_host_info_into(
    state: &Arc<Mutex<CoreState>>,
    observer: &Arc<dyn CoreObserver>,
    host_id: &DeviceId,
    info: RemoteHostInfo,
) {
    {
        let mut st = state.lock();

        let entry = st.cache_entry(host_id.clone());

        entry.workspaces = info.workspaces;
        entry.providers = info.providers;
        entry.provider_quotas = info.provider_quotas;

        entry.chats = info
            .chats
            .into_iter()
            .filter(is_remote_visible_chat)
            .collect();

        entry.has_synced = true;
        entry.syncing = false;
        entry.sync_generation = entry.sync_generation.wrapping_add(1);
    }

    observer.hosts_changed();
    observer.host_data_changed(host_id.as_str().to_string());
}

fn clear_host_syncing(
    state: &Arc<Mutex<CoreState>>,
    observer: &Arc<dyn CoreObserver>,
    host_id: &DeviceId,
) {
    let changed = {
        let mut st = state.lock();

        if let Some(entry) = st.cache_mut(host_id) {
            let was = entry.syncing;

            entry.syncing = false;

            was
        } else {
            false
        }
    };

    if changed {
        observer.hosts_changed();
    }
}

fn spawn_initial_sync_fallback(
    tokio: &TokioHandle,
    state: &Arc<Mutex<CoreState>>,
    observer: &Arc<dyn CoreObserver>,
    host_id: DeviceId,
    client: RemoteHostClient,
    expected_generation: u64,
) {
    let state = Arc::clone(state);
    let observer = Arc::clone(observer);

    tokio.spawn(async move {
        sleep(HOST_READY_FALLBACK_DELAY).await;

        let still_waiting = {
            let st = state.lock();

            st.cache(&host_id)
                .is_some_and(|c| c.syncing && c.sync_generation == expected_generation)
        };

        if !still_waiting || !matches!(client.state(), HostConnectionState::Online { .. }) {
            return;
        }

        info!(
            host = %host_id.as_str(),
            "HostReady not received after connect; requesting HostInfo and FeedSnapshot"
        );

        let started = Instant::now();

        let (info_res, feed_res) = tokio::join!(
            client.request(RemoteCommand::HostInfo),
            client.request(RemoteCommand::FeedSnapshot),
        );

        match info_res {
            Ok(val) => match serde_json::from_value::<RemoteHostInfo>(val) {
                Ok(info) => {
                    info!(
                        host = %host_id.as_str(),
                        workspaces = info.workspaces.len(),
                        chats = info.chats.len(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "fallback HostInfo succeeded"
                    );

                    apply_host_info_into(&state, &observer, &host_id, info);
                }
                Err(err) => {
                    warn!(host = %host_id.as_str(), error = %err, "fallback HostInfo decode failed");

                    clear_host_syncing(&state, &observer, &host_id);
                }
            },
            Err(err) => {
                warn!(
                    host = %host_id.as_str(),
                    error = %err,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "fallback HostInfo RPC failed"
                );

                clear_host_syncing(&state, &observer, &host_id);
            }
        }

        if let Ok(val) = feed_res
            && let Ok(feed) = serde_json::from_value::<Vec<RemoteFeedEntry>>(val)
        {
            let feed = feed
                .into_iter()
                .filter(is_remote_visible_feed_entry)
                .collect();

            {
                let mut st = state.lock();

                st.cache_entry(host_id).feed = feed;
            }

            observer.feed_changed();
        }
    });
}

fn upsert_cached_chat_into(
    state: &Arc<Mutex<CoreState>>,
    observer: &Arc<dyn CoreObserver>,
    host_id: &DeviceId,
    summary: RemoteChatSummary,
) {
    let changed = {
        let mut st = state.lock();

        let entry = st.cache_entry(host_id.clone());

        if !is_remote_visible_chat(&summary) {
            let before = entry.chats.len();

            entry.chats.retain(|c| c.chat_id != summary.chat_id);

            entry.chats.len() != before
        } else if let Some(existing) = entry
            .chats
            .iter_mut()
            .find(|c| c.chat_id == summary.chat_id)
        {
            *existing = summary;

            true
        } else {
            entry.chats.push(summary);

            true
        }
    };

    if changed {
        observer.host_data_changed(host_id.as_str().to_string());
    }
}

fn spawn_refresh_feed_on(
    tokio: &TokioHandle,
    state: &Arc<Mutex<CoreState>>,
    observer: &Arc<dyn CoreObserver>,
    host_id: DeviceId,
    client: RemoteHostClient,
) {
    let state = Arc::clone(state);
    let observer = Arc::clone(observer);

    tokio.spawn(async move {
        let started = Instant::now();

        match client.request(RemoteCommand::FeedSnapshot).await {
            Ok(val) => match serde_json::from_value::<Vec<RemoteFeedEntry>>(val) {
                Ok(feed) => {
                    debug!(
                        host = %host_id.as_str(),
                        entries = feed.len(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "feed snapshot updated"
                    );

                    let feed = feed
                        .into_iter()
                        .filter(is_remote_visible_feed_entry)
                        .collect();

                    {
                        let mut st = state.lock();

                        st.cache_entry(host_id).feed = feed;
                    }

                    observer.feed_changed();
                }
                Err(err) => {
                    warn!(host = %host_id.as_str(), error = %err, "failed to decode FeedSnapshot");
                }
            },
            Err(err) => {
                warn!(
                    host = %host_id.as_str(),
                    error = %err,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "FeedSnapshot RPC failed"
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    struct NoopObserver;

    impl CoreObserver for NoopObserver {
        fn hosts_changed(&self) {}

        fn host_data_changed(&self, _host_id: String) {}

        fn feed_changed(&self) {}
    }

    #[test]
    fn mobile_core_boots_and_formats_device_id() {
        let dir = tempdir().unwrap();

        let core = MobileCore::new(
            dir.path().to_string_lossy().into_owned(),
            "Unit Test iPhone".to_string(),
            "ios".to_string(),
            "3.0.0".to_string(),
            Box::new(NoopObserver),
        )
        .unwrap();

        assert_eq!(core.device_id().len(), 16);
        assert_eq!(core.formatted_device_id().len(), 19);
        assert!(core.hosts().is_empty());

        core.shutdown();
    }
}
