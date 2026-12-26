//! Top-level UniFFI `MobileCore` object coordinating paired hosts, Feed, sessions, blobs, and push.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nmd_base::id::{
    BackgroundTaskId, BlobId, ChatId, DeviceId, HtmlRenderId, ProviderId, SubagentId, WorkspaceId,
};
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_remote::{
    ClientHostEvent, ClientIdentityMeta, ClientSecretStore, HostConnectionState, NetworkPreference,
    PairedHostStore, RemoteHostClient, pair_with_uri,
};
use nmd_remote_core::protocol::{
    RemoteChatSummary, RemoteCommand, RemoteDevicePlatform, RemoteFeedEntry, RemoteHostInfo,
    RemotePushType, RemoteRelayHint,
};
use nmd_remote_core::sync::{
    CatalogSyncEffect, CatalogSyncInput, HostCatalogSyncEngine, SyncRpcError, SyncRpcResult,
};
use nmd_remote_core::{
    DeviceKey, candidate_push_relay_urls as core_candidate_push_relay_urls,
    compute_push_registration_fingerprint, format_grouped_device_id,
    normalize_provider_logo_key as core_normalize_provider_logo_key, open_push_payload,
    plan_push_registration, push_retry_delay_ms as core_push_retry_delay_ms,
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::runtime::{Builder as TokioBuilder, Handle as TokioHandle, Runtime as TokioRuntime};
use tokio::sync::{broadcast, watch};
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use crate::cache::DiskSnapshotCache;
use crate::chat::{
    BackgroundTaskHandle, ChatSessionHandle, HostRefreshCallback, SubagentSessionHandle,
};
use crate::diagnostics::init_mobile_logging;
use crate::error::{MobileError, decode_json, encode_json};
use crate::records::{
    AppPhase, ArtifactAction, BlobDownloadResult, ChatSummaryRecord, CoreObserver,
    FeedEntryPayload, NetworkMode, PairedHostPayload, ProviderRecord, PushEnvironment,
    PushRegistrationRecord, PushType, StateObserver, WorkspaceRecord,
};

const EVENT_BUS_CAP: usize = 256;

struct CoreState {
    clients: HashMap<DeviceId, RemoteHostClient>,
    catalog: HostCatalogSyncEngine,
    network_pref: NetworkPreference,
}

impl CoreState {
    fn client(&self, host_id: &DeviceId) -> Option<RemoteHostClient> {
        self.clients.get(host_id).cloned()
    }

    fn all_clients(&self) -> Vec<RemoteHostClient> {
        self.clients.values().cloned().collect()
    }
}

/// Shared Rust core owned by the iOS app's `AppModel`.
#[derive(uniffi::Object)]
pub struct MobileCore {
    runtime: TokioRuntime,
    device_key: DeviceKey,
    identity: ClientIdentityMeta,
    store: Arc<PairedHostStore>,
    cache: Arc<DiskSnapshotCache>,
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

        let state_path = PathBuf::from(&state_dir);
        let cache = Arc::new(DiskSnapshotCache::open(state_path.join("cache")));
        let secrets = ClientSecretStore::open(state_path)?;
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
            cache,
            state: Arc::new(Mutex::new(CoreState {
                clients: HashMap::new(),
                catalog: HostCatalogSyncEngine::new(),
                network_pref: NetworkPreference::Auto,
            })),
            events_tx,
            observer,
            shutdown_tx,
        });

        // Spawn clients and kick off off-thread disk cache hydration for all persisted hosts.
        let persisted_hosts = core.store.list();

        info!(
            device = %core.device_key.device_id().as_str(),
            paired_hosts = persisted_hosts.len(),
            "mobile core initialized"
        );

        for host in persisted_hosts {
            core.ensure_host_client(host.host_id);
        }

        // Background event loop feeding catalog engine and notifying Swift `CoreObserver`.
        let ev_tokio = core.runtime.handle().clone();
        let ev_state = Arc::clone(&core.state);
        let ev_cache = Arc::clone(&core.cache);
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
                                process_client_event(
                                    &ev_tokio,
                                    &ev_state,
                                    &ev_cache,
                                    &ev_observer,
                                    client_event,
                                );
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                let effects = ev_state
                                    .lock()
                                    .catalog
                                    .step(CatalogSyncInput::EventBusLagged);

                                dispatch_catalog_effects(
                                    &ev_tokio,
                                    &ev_state,
                                    &ev_cache,
                                    &ev_observer,
                                    effects,
                                );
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

        let (existing_client, effects) = {
            let mut st = self.state.lock();
            let client = st.clients.remove(&id);
            let effects = st.catalog.step(CatalogSyncInput::ForgetHost {
                host_id: id.clone(),
            });
            (client, effects)
        };

        if let Some(client) = existing_client {
            let _ = self.runtime.block_on(timeout(
                Duration::from_secs(3),
                client.request(RemoteCommand::PushUnregister),
            ));
            client.shutdown();
        }

        self.store.remove(&id)?;
        self.runtime
            .block_on(self.cache.evict_host(self.runtime.handle(), id));
        self.dispatch_effects(effects);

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
        let host_ids: Vec<DeviceId> = self.state.lock().clients.keys().cloned().collect();

        for host_id in host_ids {
            self.refresh_host_catalog(host_id);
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
                        let client = st.clients.get(&rec.host_id).cloned();

                        let (syncing, has_synced) = st
                            .catalog
                            .host(&rec.host_id)
                            .map(|h| (h.syncing, h.has_synced))
                            .unwrap_or((false, false));

                        (client, syncing, has_synced)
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
                    let is_syncing = status.is_online() && (syncing || !has_synced);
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
        st.catalog
            .host(&id)
            .map(|c| c.workspaces.iter().map(WorkspaceRecord::from).collect())
            .unwrap_or_default()
    }

    pub fn providers(&self, host_id: String) -> Vec<ProviderRecord> {
        let id = DeviceId::from(host_id);
        let st = self.state.lock();
        st.catalog
            .host(&id)
            .map(|c| c.providers.iter().map(ProviderRecord::from).collect())
            .unwrap_or_default()
    }

    pub fn provider_quotas_json(&self, host_id: String) -> String {
        let id = DeviceId::from(host_id);
        let st = self.state.lock();

        st.catalog
            .host(&id)
            .and_then(|c| serde_json::to_string(&c.provider_quotas).ok())
            .unwrap_or_else(|| "[]".to_string())
    }

    pub fn refresh_provider_quotas_json(
        &self,
        host_id: String,
        provider_id: Option<String>,
        force: bool,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let value = self.host_request_by_id(
            &hid,
            RemoteCommand::ProviderRefreshQuota {
                provider_id: provider_id.map(ProviderId::from),
                force,
            },
        )?;

        let quotas: Vec<ProviderQuotaSnapshot> = decode_json(value)?;
        let json = encode_json(&quotas)?;

        let effects = self
            .state
            .lock()
            .catalog
            .step(CatalogSyncInput::UpdateProviderQuotas {
                host_id: hid,
                quotas,
            });
        self.dispatch_effects(effects);

        Ok(json)
    }

    pub fn chats(&self, host_id: String) -> Vec<ChatSummaryRecord> {
        let id = DeviceId::from(host_id.clone());
        let st = self.state.lock();

        st.catalog
            .host(&id)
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
        let merged = st.catalog.merged_feed(&hosts);

        let out: Vec<FeedEntryPayload<'_>> = merged
            .into_iter()
            .map(|item| {
                FeedEntryPayload::from_entry(item.host_id.as_str(), item.host_name, item.entry)
            })
            .collect();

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
        let record = ChatSummaryRecord::from_summary(&summary, &host_id);

        let effects = self
            .state
            .lock()
            .catalog
            .step(CatalogSyncInput::UpsertChatSummary {
                host_id: hid,
                summary: Box::new(summary),
            });
        self.dispatch_effects(effects);

        Ok(record)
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
        let is_hibernated = self.state.lock().catalog.is_chat_hibernated(&hid, &cid);

        Ok(ChatSessionHandle::open(
            self.runtime.handle().clone(),
            host_id,
            cid,
            is_hibernated,
            client,
            Arc::clone(&self.cache),
            self.host_refresh_callback(),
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

        let effects = self
            .state
            .lock()
            .catalog
            .step(CatalogSyncInput::DeleteChatLocal {
                host_id: hid,
                chat_id: cid,
            });
        self.dispatch_effects(effects);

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
            .clients
            .drain()
            .map(|(_, client)| client)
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
        let effects = {
            let mut st = self.state.lock();

            if st.clients.contains_key(&host_id) {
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
            st.clients.insert(host_id.clone(), client);

            st.catalog.step(CatalogSyncInput::RegisterHost { host_id })
        };

        self.dispatch_effects(effects);
    }

    fn refresh_host_catalog(&self, host_id: DeviceId) {
        refresh_host_catalog(
            self.runtime.handle(),
            &self.state,
            &self.cache,
            &self.observer,
            host_id,
        );
    }

    fn host_refresh_callback(&self) -> HostRefreshCallback {
        let tokio = self.runtime.handle().clone();
        let state = Arc::downgrade(&self.state);
        let cache = Arc::downgrade(&self.cache);
        let observer = Arc::downgrade(&self.observer);

        Arc::new(move |host_id| {
            let (Some(state), Some(cache), Some(observer)) =
                (state.upgrade(), cache.upgrade(), observer.upgrade())
            else {
                return;
            };

            refresh_host_catalog(&tokio, &state, &cache, &observer, host_id);
        })
    }

    fn dispatch_effects(&self, effects: Vec<CatalogSyncEffect>) {
        dispatch_catalog_effects(
            self.runtime.handle(),
            &self.state,
            &self.cache,
            &self.observer,
            effects,
        );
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
    ) -> Result<Value, MobileError> {
        let client = self.require_client(host_id)?;
        Ok(self.runtime.block_on(client.request(command))?)
    }

    fn host_request(&self, host_id: String, command: RemoteCommand) -> Result<Value, MobileError> {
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

        let effects = self
            .state
            .lock()
            .catalog
            .step(CatalogSyncInput::UserRefreshFeed { host_id: hid });
        self.dispatch_effects(effects);

        Ok(())
    }
}

impl Drop for MobileCore {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn refresh_host_catalog(
    tokio: &TokioHandle,
    state: &Arc<Mutex<CoreState>>,
    cache: &Arc<DiskSnapshotCache>,
    observer: &Arc<dyn CoreObserver>,
    host_id: DeviceId,
) {
    let effects = state
        .lock()
        .catalog
        .step(CatalogSyncInput::UserRefreshHost { host_id });
    dispatch_catalog_effects(tokio, state, cache, observer, effects);
}

fn process_client_event(
    tokio: &TokioHandle,
    state: &Arc<Mutex<CoreState>>,
    cache: &Arc<DiskSnapshotCache>,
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

            let effects = state
                .lock()
                .catalog
                .step(CatalogSyncInput::ConnectionStateChanged {
                    host_id,
                    state: conn_state,
                });
            dispatch_catalog_effects(tokio, state, cache, observer, effects);
        }
        ClientHostEvent::HostUpdated { .. } => {
            observer.hosts_changed();
        }
        ClientHostEvent::RemoteEvent { host_id, event } => {
            let effects = state
                .lock()
                .catalog
                .step(CatalogSyncInput::IncomingEvent { host_id, event });
            dispatch_catalog_effects(tokio, state, cache, observer, effects);
        }
    }
}

fn dispatch_catalog_effects(
    tokio: &TokioHandle,
    state: &Arc<Mutex<CoreState>>,
    cache: &Arc<DiskSnapshotCache>,
    observer: &Arc<dyn CoreObserver>,
    effects: Vec<CatalogSyncEffect>,
) {
    for effect in effects {
        match effect {
            CatalogSyncEffect::ReadHostCache { host_id } => {
                let state = Arc::clone(state);
                let cache = Arc::clone(cache);
                let observer = Arc::clone(observer);
                let tokio_inner = tokio.clone();

                tokio.spawn(async move {
                    let cached = cache.load_host_catalog(&tokio_inner, host_id.clone()).await;
                    let next = state.lock().catalog.step(CatalogSyncInput::CacheLoaded {
                        host_id,
                        cached: cached.map(Box::new),
                    });
                    dispatch_catalog_effects(&tokio_inner, &state, &cache, &observer, next);
                });
            }
            CatalogSyncEffect::WriteHostCache { host_id, snapshot } => {
                let cache = Arc::clone(cache);
                let tokio_inner = tokio.clone();

                tokio.spawn(async move {
                    cache
                        .save_host_catalog(&tokio_inner, host_id, *snapshot)
                        .await;
                });
            }
            CatalogSyncEffect::EvictHostCache { host_id } => {
                let cache = Arc::clone(cache);
                let tokio_inner = tokio.clone();

                tokio.spawn(async move {
                    cache.evict_host(&tokio_inner, host_id).await;
                });
            }
            CatalogSyncEffect::EvictChatCache { host_id, chat_id } => {
                let cache = Arc::clone(cache);
                let tokio_inner = tokio.clone();

                tokio.spawn(async move {
                    cache.evict_chat(&tokio_inner, host_id, chat_id).await;
                });
            }
            CatalogSyncEffect::ScheduleHostReadyFallback {
                host_id,
                generation,
                delay_ms,
            } => {
                let state = Arc::clone(state);
                let cache = Arc::clone(cache);
                let observer = Arc::clone(observer);
                let tokio_inner = tokio.clone();

                tokio.spawn(async move {
                    sleep(Duration::from_millis(delay_ms)).await;

                    let next =
                        state
                            .lock()
                            .catalog
                            .step(CatalogSyncInput::HostReadyFallbackTimerFired {
                                host_id,
                                generation,
                            });
                    dispatch_catalog_effects(&tokio_inner, &state, &cache, &observer, next);
                });
            }
            CatalogSyncEffect::SendRpc {
                req_id,
                host_id,
                command,
            } => {
                let Some(client) = state.lock().client(&host_id) else {
                    continue;
                };

                let state = Arc::clone(state);
                let cache = Arc::clone(cache);
                let observer = Arc::clone(observer);
                let tokio_inner = tokio.clone();

                tokio.spawn(async move {
                    let started = Instant::now();

                    let next_input = match *command {
                        RemoteCommand::HostInfo => {
                            let result = match client.request(RemoteCommand::HostInfo).await {
                                Ok(val) => match serde_json::from_value::<RemoteHostInfo>(val) {
                                    Ok(info) => {
                                        info!(
                                            host = %host_id.as_str(),
                                            workspaces = info.workspaces.len(),
                                            chats = info.chats.len(),
                                            elapsed_ms = started.elapsed().as_millis() as u64,
                                            "synced host info"
                                        );

                                        SyncRpcResult::ok(Box::new(info))
                                    }
                                    Err(err) => {
                                        warn!(host = %host_id.as_str(), error = %err, "HostInfo decode failed");
                                        SyncRpcResult::err(SyncRpcError::new(err.to_string()))
                                    }
                                },
                                Err(err) => {
                                    warn!(
                                        host = %host_id.as_str(),
                                        error = %err,
                                        elapsed_ms = started.elapsed().as_millis() as u64,
                                        "HostInfo RPC failed"
                                    );

                                    SyncRpcResult::err(SyncRpcError::new(err.to_string()))
                                }
                            };

                            Some(CatalogSyncInput::HostInfoResponse {
                                host_id,
                                req_id,
                                result,
                            })
                        }
                        RemoteCommand::FeedSnapshot => {
                            let result = match client.request(RemoteCommand::FeedSnapshot).await {
                                Ok(val) => {
                                    match serde_json::from_value::<Vec<RemoteFeedEntry>>(val) {
                                        Ok(feed) => {
                                            debug!(
                                                host = %host_id.as_str(),
                                                entries = feed.len(),
                                                elapsed_ms = started.elapsed().as_millis() as u64,
                                                "feed snapshot synced"
                                            );

                                            SyncRpcResult::ok(feed)
                                        }
                                        Err(err) => {
                                            warn!(host = %host_id.as_str(), error = %err, "FeedSnapshot decode failed");
                                            SyncRpcResult::err(SyncRpcError::new(err.to_string()))
                                        }
                                    }
                                }
                                Err(err) => {
                                    warn!(
                                        host = %host_id.as_str(),
                                        error = %err,
                                        elapsed_ms = started.elapsed().as_millis() as u64,
                                        "FeedSnapshot RPC failed"
                                    );

                                    SyncRpcResult::err(SyncRpcError::new(err.to_string()))
                                }
                            };

                            Some(CatalogSyncInput::FeedSnapshotResponse {
                                host_id,
                                req_id,
                                result,
                            })
                        }
                        other => {
                            let _ = client.request(other).await;
                            None
                        }
                    };

                    if let Some(input) = next_input {
                        let next = state.lock().catalog.step(input);
                        dispatch_catalog_effects(&tokio_inner, &state, &cache, &observer, next);
                    }
                });
            }
            CatalogSyncEffect::RetryConnection { host_id } => {
                if let Some(client) = state.lock().client(&host_id) {
                    client.retry_now();
                }
            }
            CatalogSyncEffect::EmitCatalogChanged {
                host_id,
                hosts_changed,
                host_data_changed,
                feed_changed,
            } => {
                if hosts_changed {
                    observer.hosts_changed();
                }
                if host_data_changed && let Some(hid) = host_id {
                    observer.host_data_changed(hid.as_str().to_string());
                }
                if feed_changed {
                    observer.feed_changed();
                }
            }
        }
    }
}

/// Decrypts a sealed v3 ChaCha20-Poly1305 push notification payload into JSON using `host_id` as AAD.
#[uniffi::export]
pub fn decrypt_push_payload_json(
    sealed_b64: String,
    key_bytes: Vec<u8>,
    host_id: String,
) -> Result<String, MobileError> {
    let key: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| MobileError::InvalidInput {
            message: "Push key must be 32 bytes".to_string(),
        })?;
    let payload = open_push_payload(&key, &DeviceId::from(host_id), &sealed_b64)?;
    encode_json(&payload)
}

/// Computes a deterministic SHA-256 hex push registration fingerprint shared with web clients.
#[uniffi::export]
pub fn compute_push_fingerprint(
    token: String,
    kinds: Vec<PushType>,
    environment: PushEnvironment,
    relay_urls: Vec<String>,
) -> String {
    let remote_kinds: Vec<RemotePushType> = kinds.into_iter().map(Into::into).collect();
    compute_push_registration_fingerprint(&token, &remote_kinds, environment.into(), &relay_urls)
}

/// Evaluates whether a host needs push registration, unregistration, or no action,
/// returning JSON matching generated `PushRegistrationPlan`.
#[uniffi::export]
pub fn plan_push_registration_json(
    desired_fingerprint: Option<String>,
    last_registered_fingerprint: Option<String>,
    is_online: bool,
    next_retry_at_ms: Option<u64>,
    now_ms: u64,
) -> Result<String, MobileError> {
    let plan = plan_push_registration(
        desired_fingerprint.as_deref(),
        last_registered_fingerprint.as_deref(),
        is_online,
        next_retry_at_ms,
        now_ms,
    );

    encode_json(&plan)
}

/// Returns the exponential push registration retry delay in milliseconds for zero-based `attempt`.
#[uniffi::export]
pub fn push_retry_delay_ms(attempt: u32) -> u64 {
    core_push_retry_delay_ms(attempt)
}

/// Returns unique non-empty relay URLs in preference order for push endpoint discovery.
#[uniffi::export]
pub fn candidate_push_relay_urls(
    relay_url: Option<String>,
    fallback_urls: Vec<String>,
) -> Vec<String> {
    let hint = RemoteRelayHint {
        url: relay_url.unwrap_or_default(),
        access_key: String::new(),
        fallback_urls,
    };

    core_candidate_push_relay_urls(Some(&hint))
}

/// Returns whether `text` ends at a valid leading boundary before an inline `@` or `$` token
/// (treating an empty prefix as a valid start-of-input boundary).
#[uniffi::export]
pub fn is_inline_sigil_boundary(text: String) -> bool {
    text.chars()
        .next_back()
        .is_none_or(nmd_chat_core::is_inline_sigil_boundary)
}

/// Resolves a canonical provider logo key from a provider type, icon hint, or display name.
#[uniffi::export]
pub fn normalize_provider_logo_key(raw: String) -> Option<String> {
    core_normalize_provider_logo_key(&raw).map(str::to_string)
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

    #[test]
    fn decrypt_push_payload_json_verifies_aad_and_roundtrips() {
        use nmd_remote_core::protocol::RemotePushType;
        use nmd_remote_core::{build_bounded_push_payload, seal_push_payload};

        let key = [0x55u8; 32];
        let host = DeviceId::from("0123456789abcdef");

        let payload = build_bounded_push_payload(
            host.clone(),
            ChatId::from("chat-push"),
            RemotePushType::ApprovalNeeded,
            "Approval",
            "Run command",
            1_750_000_000_000,
        );
        let sealed = seal_push_payload(&key, &payload).unwrap();

        let json =
            decrypt_push_payload_json(sealed.clone(), key.to_vec(), host.as_str().to_string())
                .unwrap();
        let val: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val["chatId"], "chat-push");
        assert_eq!(val["pushType"], "approval_needed");

        assert!(
            decrypt_push_payload_json(sealed, key.to_vec(), "fedcba9876543210".to_string())
                .is_err()
        );
    }

    #[test]
    fn host_refresh_callback_steps_catalog_and_noops_after_core_drop() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use nmd_remote_core::protocol::RemoteConnectionPath;

        struct CountingObserver {
            hosts_changed: Arc<AtomicUsize>,
        }

        impl CoreObserver for CountingObserver {
            fn hosts_changed(&self) {
                self.hosts_changed.fetch_add(1, Ordering::SeqCst);
            }

            fn host_data_changed(&self, _host_id: String) {}

            fn feed_changed(&self) {}
        }

        let dir = tempdir().unwrap();
        let hosts_changed = Arc::new(AtomicUsize::new(0));

        let core = MobileCore::new(
            dir.path().to_string_lossy().into_owned(),
            "Unit Test iPhone".to_string(),
            "ios".to_string(),
            "3.0.0".to_string(),
            Box::new(CountingObserver {
                hosts_changed: Arc::clone(&hosts_changed),
            }),
        )
        .unwrap();

        let host_id = DeviceId::from("0123456789abcdef");

        {
            let mut st = core.state.lock();
            let _ = st.catalog.step(CatalogSyncInput::RegisterHost {
                host_id: host_id.clone(),
            });

            let _ = st.catalog.step(CatalogSyncInput::ConnectionStateChanged {
                host_id: host_id.clone(),
                state: HostConnectionState::Online {
                    path: RemoteConnectionPath::Lan,
                },
            });
        }

        let callback = core.host_refresh_callback();
        let before_count = hosts_changed.load(Ordering::SeqCst);
        callback(host_id.clone());

        assert!(core.state.lock().catalog.is_host_syncing(&host_id));
        assert!(hosts_changed.load(Ordering::SeqCst) > before_count);

        core.shutdown();
        drop(core);

        let after_drop_count = hosts_changed.load(Ordering::SeqCst);
        callback(host_id);
        assert_eq!(hosts_changed.load(Ordering::SeqCst), after_drop_count);
    }

    #[test]
    fn exported_push_composer_and_provider_logo_helpers_work() {
        let relays = candidate_push_relay_urls(
            Some(" https://primary.example ".to_string()),
            vec![
                "https://fallback.example".to_string(),
                "https://primary.example".to_string(),
                "".to_string(),
            ],
        );

        assert_eq!(
            relays,
            vec!["https://primary.example", "https://fallback.example"]
        );

        let fp_a = compute_push_fingerprint(
            "apns-token".to_string(),
            vec![PushType::QuestionAsked, PushType::TurnFinished],
            PushEnvironment::Production,
            relays.clone(),
        );

        let fp_b = compute_push_fingerprint(
            " apns-token ".to_string(),
            vec![PushType::TurnFinished, PushType::QuestionAsked],
            PushEnvironment::Production,
            relays,
        );

        assert_eq!(fp_a.len(), 64);
        assert_eq!(fp_a, fp_b);

        let plan_json =
            plan_push_registration_json(Some(fp_a.clone()), None, true, None, 1_000).unwrap();
        let plan_val: Value = serde_json::from_str(&plan_json).unwrap();
        assert_eq!(plan_val["action"], "register");
        assert_eq!(plan_val["fingerprint"], fp_a);

        assert_eq!(push_retry_delay_ms(0), 3_000);
        assert_eq!(push_retry_delay_ms(3), 24_000);

        assert!(is_inline_sigil_boundary(String::new()));
        assert!(is_inline_sigil_boundary("hello ".to_string()));
        assert!(is_inline_sigil_boundary("hello（".to_string()));
        assert!(!is_inline_sigil_boundary("email".to_string()));

        assert_eq!(
            normalize_provider_logo_key("Claude Code".to_string()).as_deref(),
            Some("claudecode")
        );
        assert_eq!(
            normalize_provider_logo_key("agy".to_string()).as_deref(),
            Some("antigravity")
        );
        assert_eq!(normalize_provider_logo_key("unknown".to_string()), None);
    }
}
