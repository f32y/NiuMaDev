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
use crate::error::{MobileError, decode_json, encode_json};
use crate::records::{
    AppPhase, ArtifactAction, BlobDownloadResult, ChatSummaryRecord, CoreObserver,
    FeedEntryPayload, NetworkMode, PairedHostPayload, ProviderRecord, PushRegistrationRecord,
    StateObserver, WorkspaceRecord,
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

    /// Pairs with a desktop host using a `nmd://pair?v=3&...` URI and returns JSON host state.
    pub fn pair_json(&self, uri: String) -> Result<String, MobileError> {
        let record =
            self.runtime
                .block_on(pair_with_uri(&self.device_key, &self.identity, &uri))?;
        let host_id = record.host_id.clone();
        info!(host = %host_id.as_str(), "paired desktop host");
        self.store.upsert(record.clone())?;
        self.ensure_host_client(host_id);
        self.observer.hosts_changed();

        let connecting = HostConnectionState::Connecting;
        encode_json(&PairedHostPayload::from_record(&record, &connecting, false))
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
        self.host_request_by_id(&id, RemoteCommand::HostRename { name: name.clone() })?;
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

    pub fn paired_hosts_json(&self) -> String {
        let records = self.store.list();

        let statuses: Vec<(HostConnectionState, bool)> = {
            let snapshots: Vec<(Option<RemoteHostClient>, bool, bool)> = {
                let st = self.state.lock();

                records
                    .iter()
                    .map(|rec| {
                        st.hosts
                            .get(&rec.host_id)
                            .map(|s| (s.client.clone(), s.cache.syncing, s.cache.has_synced))
                            .unwrap_or((None, false, false))
                    })
                    .collect()
            };

            snapshots
                .into_iter()
                .map(|(client, syncing, has_synced)| {
                    let status = client
                        .as_ref()
                        .map(RemoteHostClient::state)
                        .unwrap_or(HostConnectionState::Disconnected);
                    let is_syncing = matches!(status, HostConnectionState::Online { .. })
                        && (syncing || !has_synced);
                    (status, is_syncing)
                })
                .collect()
        };

        let payloads: Vec<PairedHostPayload<'_>> = records
            .iter()
            .zip(&statuses)
            .map(|(rec, (status, syncing))| PairedHostPayload::from_record(rec, status, *syncing))
            .collect();

        serde_json::to_string(&payloads).unwrap_or_else(|_| "[]".to_string())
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

    pub fn provider_quotas_json(&self, host_id: String) -> String {
        let id = DeviceId::from(host_id);
        let st = self.state.lock();

        st.cache(&id)
            .and_then(|c| serde_json::to_string(&c.provider_quotas).ok())
            .unwrap_or_else(|| "[]".to_string())
    }

    pub fn refresh_provider_quotas_json(
        &self,
        host_id: String,
        provider_id: Option<String>,
        force: bool,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id.clone());

        let value = self.host_request_by_id(
            &hid,
            RemoteCommand::ProviderRefreshQuota {
                provider_id: provider_id.map(ProviderId::from),
                force,
            },
        )?;

        let quotas: Vec<ProviderQuotaSnapshot> = decode_json(value)?;
        let json = encode_json(&quotas)?;

        {
            let mut st = self.state.lock();
            st.cache_entry(hid).provider_quotas = quotas;
        }

        self.observer.host_data_changed(host_id);

        Ok(json)
    }

    pub fn chats(&self, host_id: String) -> Vec<ChatSummaryRecord> {
        let id = DeviceId::from(host_id.clone());
        let st = self.state.lock();

        st.cache(&id)
            .map(|c| {
                c.chats
                    .iter()
                    .map(|s| ChatSummaryRecord::from_summary(s, &host_id))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns merged Task Feed entries as JSON sorted NeedsYou -> Working -> Unread -> Earlier.
    pub fn feed_entries_json(&self) -> String {
        let hosts: HashMap<DeviceId, String> = self
            .store
            .list()
            .into_iter()
            .map(|h| (h.host_id, h.host_name))
            .collect();

        let st = self.state.lock();
        let mut out = Vec::new();

        for (host_id, slot) in &st.hosts {
            let host_name = hosts
                .get(host_id)
                .map(String::as_str)
                .unwrap_or(host_id.as_str());

            for entry in &slot.cache.feed {
                out.push(FeedEntryPayload::from_entry(
                    host_id.as_str(),
                    host_name,
                    entry,
                ));
            }
        }

        out.sort_by(|a, b| {
            a.bucket
                .sort_rank()
                .cmp(&b.bucket.sort_rank())
                .then_with(|| b.chat.updated_at_ms.cmp(&a.chat.updated_at_ms))
        });

        serde_json::to_string(&out).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn create_chat(
        &self,
        host_id: String,
        workspace_id: String,
        provider_id: String,
        title: Option<String>,
    ) -> Result<ChatSummaryRecord, MobileError> {
        let hid = DeviceId::from(host_id.clone());

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::ChatCreate {
                workspace_id: WorkspaceId::from(workspace_id),
                provider_id: ProviderId::from(provider_id),
                title,
            },
        )?;

        let summary: RemoteChatSummary = decode_json(val)?;
        upsert_cached_chat_into(&self.state, &self.observer, &hid, summary.clone());

        Ok(ChatSummaryRecord::from_summary(&summary, &host_id))
    }

    pub fn open_chat(
        &self,
        host_id: String,
        chat_id: String,
        observer: Box<dyn StateObserver>,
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
        observer: Box<dyn StateObserver>,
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
        observer: Box<dyn StateObserver>,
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

        encode_json(&val)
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

        encode_json(&blob_ref)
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

forward_remote_cmds!(host_chat MobileCore => {
    rename_chat(title: String) via host_unit => ChatRename { title };
    hibernate_chat() via host_unit => ChatHibernate {};
    close_chat() via host_unit => ChatClose {};
    archive_chat() via host_unit => ChatArchive {};
    unarchive_chat() via host_unit => ChatUnarchive {};
    mark_chat_read() via host_unit => ChatMarkRead {};
    quick_respond_permission(request_id: String, option_id: Option<String>)
        via host_unit_and_refresh_feed => PermissionRespond { request_id, option_id };
    quick_review_artifact(artifact_id: String, action: ArtifactAction)
        via host_unit_and_refresh_feed => ArtifactReview { artifact_id, action: action.into() };
});

forward_remote_cmds!(host MobileCore => {
    register_push(host_id: String, registration: PushRegistrationRecord)
        via host_unit => RemoteCommand::PushRegister { registration: registration.into() };
    unregister_push(host_id: String) via host_unit => RemoteCommand::PushUnregister;
});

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
        {
            let mut st = self.state.lock();
            st.cache_entry(host_id.clone()).syncing = true;
        }

        self.observer.hosts_changed();

        let state = Arc::clone(&self.state);
        let observer = Arc::clone(&self.observer);
        self.runtime.spawn(async move {
            fetch_and_apply_host_sync(&state, &observer, host_id, &client, true, "refresh").await;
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
                state.lock().cache_entry(host_id.clone()).workspaces = workspaces;
                observer.host_data_changed(host_id.as_str().to_string());
            }
            RemoteEvent::ProvidersChanged { providers } => {
                state.lock().cache_entry(host_id.clone()).providers = providers;
                observer.host_data_changed(host_id.as_str().to_string());
            }
            RemoteEvent::ProviderQuotas { quotas } => {
                state.lock().cache_entry(host_id.clone()).provider_quotas = quotas;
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

async fn fetch_and_apply_host_sync(
    state: &Arc<Mutex<CoreState>>,
    observer: &Arc<dyn CoreObserver>,
    host_id: DeviceId,
    client: &RemoteHostClient,
    include_host_info: bool,
    context: &str,
) {
    let started = Instant::now();

    let (info_res, feed_res) = if include_host_info {
        let (info, feed) = tokio::join!(
            client.request(RemoteCommand::HostInfo),
            client.request(RemoteCommand::FeedSnapshot),
        );
        (Some(info), feed)
    } else {
        (None, client.request(RemoteCommand::FeedSnapshot).await)
    };

    if let Some(info_res) = info_res {
        match info_res {
            Ok(val) => match serde_json::from_value::<RemoteHostInfo>(val) {
                Ok(info) => {
                    info!(
                        host = %host_id.as_str(),
                        context,
                        workspaces = info.workspaces.len(),
                        chats = info.chats.len(),
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "synced host info"
                    );

                    apply_host_info_into(state, observer, &host_id, info);
                }
                Err(err) => {
                    warn!(host = %host_id.as_str(), context, error = %err, "HostInfo decode failed");
                    clear_host_syncing(state, observer, &host_id);
                }
            },
            Err(err) => {
                warn!(
                    host = %host_id.as_str(),
                    context,
                    error = %err,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "HostInfo RPC failed"
                );

                clear_host_syncing(state, observer, &host_id);
            }
        }
    }

    match feed_res {
        Ok(val) => match serde_json::from_value::<Vec<RemoteFeedEntry>>(val) {
            Ok(feed) => {
                debug!(
                    host = %host_id.as_str(),
                    context,
                    entries = feed.len(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "feed snapshot synced"
                );

                let visible = feed
                    .into_iter()
                    .filter(is_remote_visible_feed_entry)
                    .collect();

                {
                    let mut st = state.lock();
                    st.cache_entry(host_id).feed = visible;
                }

                observer.feed_changed();
            }
            Err(err) => {
                warn!(host = %host_id.as_str(), context, error = %err, "FeedSnapshot decode failed");
            }
        },
        Err(err) => {
            warn!(
                host = %host_id.as_str(),
                context,
                error = %err,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "FeedSnapshot RPC failed"
            );
        }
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
        fetch_and_apply_host_sync(&state, &observer, host_id, &client, true, "fallback").await;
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
        fetch_and_apply_host_sync(&state, &observer, host_id, &client, false, "feed").await;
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
        assert_eq!(core.paired_hosts_json(), "[]");
        assert_eq!(core.feed_entries_json(), "[]");
        assert_eq!(core.provider_quotas_json("missing".to_string()), "[]");
        core.shutdown();
    }

    #[test]
    fn host_status_json_matches_swift_codable_schema() {
        use nmd_remote_core::protocol::RemoteConnectionPath;
        use serde_json::Value;

        use crate::records::HostStatusPayload;

        let version_mismatch = HostConnectionState::VersionMismatch { host_major: 4 };
        let vm_val: Value =
            serde_json::to_value(HostStatusPayload::from(&version_mismatch)).unwrap();
        assert_eq!(vm_val["kind"], "version_mismatch");
        assert_eq!(vm_val["hostMajor"], 4);

        let online = HostConnectionState::Online {
            path: RemoteConnectionPath::Lan,
        };
        let online_val: Value = serde_json::to_value(HostStatusPayload::from(&online)).unwrap();
        assert_eq!(online_val["kind"], "online_lan");
    }
}
