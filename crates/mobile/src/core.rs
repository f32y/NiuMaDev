//! Top-level UniFFI `MobileCore` object coordinating paired hosts, Feed, sessions, blobs, and push.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nmd_base::id::{
    BackgroundTaskId, BlobId, BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId,
    DeviceId, HtmlRenderId, McpServerId, ProviderId, SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_protocol::bot::BotItemStatus;
use nmd_protocol::brand_catalog::resolve_icon_key;
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_remote::{
    ClientHostEvent, ClientIdentityMeta, ClientSecretStore, HostConnectionState, NetworkPreference,
    PairedHostStore, PersistentTlsSessionStore, RelayQuicMuxPool, RelayWsMuxPool, RemoteHostClient,
    pair_with_uri,
};
use nmd_remote_core::protocol::{
    RemoteBotFileKind, RemoteBotSummary, RemoteCapabilityScopes, RemoteChatSummary, RemoteCommand,
    RemoteDevicePlatform, RemoteGitActionKind, RemoteHostInfo, RemoteItemDetailField,
    RemotePushType, RemoteRelayHint,
};
use nmd_remote_core::sync::{
    CatalogSyncEffect, CatalogSyncInput, HostCatalogSyncEngine, SyncRpcError, SyncRpcResult,
};
use nmd_remote_core::{
    DeviceKey, candidate_push_relay_urls as core_candidate_push_relay_urls,
    compute_push_registration_fingerprint, format_grouped_device_id, open_push_payload,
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
    AppPhase, ArtifactAction, BlobDownloadResult, BotRecord, ChatSummaryRecord, CoreObserver,
    FeedEntryPayload, FileTransferSummaryRecord, NetworkMode, PairedHostPayload, ProviderRecord,
    PushEnvironment, PushRegistrationRecord, PushType, StateObserver, WorkspaceRecord,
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
    quic_mux_pool: RelayQuicMuxPool,
    ws_mux_pool: RelayWsMuxPool,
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

        let (quic_mux_pool, ws_mux_pool) = {
            let _guard = runtime.enter();
            let tls_store = PersistentTlsSessionStore::with_paired_store(Arc::clone(&store));
            (
                RelayQuicMuxPool::spawn_with_session_store(tls_store),
                RelayWsMuxPool::spawn(),
            )
        };

        let core = Arc::new(Self {
            runtime,
            device_key,
            identity,
            store,
            cache,
            quic_mux_pool,
            ws_mux_pool,
            state: Arc::new(Mutex::new(CoreState {
                clients: HashMap::new(),
                catalog: HostCatalogSyncEngine::new(),
                network_pref: NetworkPreference::Auto,
            })),
            events_tx,
            observer,
            shutdown_tx,
        });

        // Spawn clients and kick off off-thread disk cache loading for all persisted hosts.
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

        encode_json(&PairedHostPayload::from_record(
            &record,
            &connecting,
            false,
            false,
            false,
        ))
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

        let statuses: Vec<(HostConnectionState, bool, bool, bool)> = {
            let snapshots: Vec<(Option<RemoteHostClient>, bool, bool, bool, bool)> = {
                let st = self.state.lock();

                records
                    .iter()
                    .map(|rec| {
                        let client = st.clients.get(&rec.host_id).cloned();

                        let (syncing, has_synced, bots_enabled, has_more_chats) = st
                            .catalog
                            .host(&rec.host_id)
                            .map(|h| (h.syncing, h.has_synced, h.bots_enabled, h.has_more_chats))
                            .unwrap_or((false, false, false, false));

                        (client, syncing, has_synced, bots_enabled, has_more_chats)
                    })
                    .collect()
            };

            snapshots
                .into_iter()
                .map(
                    |(client, syncing, has_synced, bots_enabled, has_more_chats)| {
                        let status = client
                            .as_ref()
                            .map(RemoteHostClient::state)
                            .unwrap_or(HostConnectionState::Disconnected);
                        let is_syncing = status.is_online() && (syncing || !has_synced);
                        (status, is_syncing, bots_enabled, has_more_chats)
                    },
                )
                .collect()
        };

        let payloads: Vec<PairedHostPayload<'_>> = records
            .iter()
            .zip(&statuses)
            .map(|(rec, (status, syncing, bots_enabled, has_more_chats))| {
                PairedHostPayload::from_record(
                    rec,
                    status,
                    *syncing,
                    *bots_enabled,
                    *has_more_chats,
                )
            })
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

    pub fn bots(&self, host_id: String) -> Vec<BotRecord> {
        let id = DeviceId::from(host_id.clone());
        let st = self.state.lock();

        st.catalog
            .host(&id)
            .map(|c| {
                c.bots
                    .iter()
                    .map(|b| BotRecord::from_summary(b, &host_id))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn open_bot_home_chat(
        &self,
        host_id: String,
        bot_id: String,
    ) -> Result<ChatSummaryRecord, MobileError> {
        let hid = DeviceId::from(host_id.clone());

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::BotOpenHomeChat {
                bot_id: BotId::from(bot_id),
            },
        )?;

        let summary: RemoteChatSummary = decode_json(val)?;

        Ok(ChatSummaryRecord::from_summary(&summary, &host_id))
    }

    pub fn set_bot_paused(
        &self,
        host_id: String,
        bot_id: String,
        paused: bool,
    ) -> Result<BotRecord, MobileError> {
        let hid = DeviceId::from(host_id.clone());

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::BotSetPaused {
                bot_id: BotId::from(bot_id),
                paused,
            },
        )?;

        let summary: RemoteBotSummary = decode_json(val)?;

        Ok(BotRecord::from_summary(&summary, &host_id))
    }

    pub fn bot_detail_json(&self, host_id: String, bot_id: String) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::BotGetDetail {
                bot_id: BotId::from(bot_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_answer_item_json(
        &self,
        host_id: String,
        item_id: String,
        answer_text: String,
        expected_version: Option<u64>,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::BotAnswerItem {
                item_id: BotItemId::from(item_id),
                answer_text,
                expected_version,
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_update_item_status_json(
        &self,
        host_id: String,
        item_id: String,
        status: String,
        expected_version: Option<u64>,
    ) -> Result<String, MobileError> {
        let parsed = BotItemStatus::parse(&status).ok_or_else(|| MobileError::InvalidInput {
            message: format!("Unsupported bot item status: {status}"),
        })?;
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::BotUpdateItemStatus {
                item_id: BotItemId::from(item_id),
                status: parsed,
                expected_version,
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_set_automation_enabled_json(
        &self,
        host_id: String,
        automation_id: String,
        enabled: bool,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::BotSetAutomationEnabled {
                automation_id: BotAutomationId::from(automation_id),
                enabled,
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_run_automation_now_json(
        &self,
        host_id: String,
        automation_id: String,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::BotRunAutomationNow {
                automation_id: BotAutomationId::from(automation_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_cancel_automation_run(
        &self,
        host_id: String,
        run_id: String,
    ) -> Result<bool, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::BotCancelAutomationRun {
                run_id: BotAutomationRunId::from(run_id),
            },
        )?;

        decode_json(val)
    }

    pub fn fs_list_dir_json(
        &self,
        host_id: String,
        workspace_id: String,
        relative_path: Option<String>,
        show_hidden: Option<bool>,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::FsListDir {
                workspace_id: WorkspaceId::from(workspace_id),
                relative_path,
                show_hidden,
                offset: None,
                limit: None,
            },
        )?;

        encode_json(&val)
    }

    pub fn fs_stat_json(
        &self,
        host_id: String,
        workspace_id: String,
        relative_path: String,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::FsStat {
                workspace_id: WorkspaceId::from(workspace_id),
                relative_path,
            },
        )?;

        encode_json(&val)
    }

    pub fn fs_read_text_json(
        &self,
        host_id: String,
        workspace_id: String,
        relative_path: String,
        max_bytes: Option<u32>,
        offset_bytes: Option<u64>,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::FsReadText {
                workspace_id: WorkspaceId::from(workspace_id),
                relative_path,
                max_bytes,
                offset_bytes,
            },
        )?;

        encode_json(&val)
    }

    pub fn fs_write_text_json(
        &self,
        host_id: String,
        workspace_id: String,
        relative_path: String,
        content: String,
        expected_sha256: Option<String>,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::FsWriteText {
                workspace_id: WorkspaceId::from(workspace_id),
                relative_path,
                content,
                expected_sha256,
            },
        )?;

        encode_json(&val)
    }

    pub fn fs_mkdir(
        &self,
        host_id: String,
        workspace_id: String,
        relative_path: String,
    ) -> Result<(), MobileError> {
        let hid = DeviceId::from(host_id);

        let _ = self.host_request_by_id(
            &hid,
            RemoteCommand::FsMkdir {
                workspace_id: WorkspaceId::from(workspace_id),
                relative_path,
            },
        )?;

        Ok(())
    }

    pub fn fs_rename(
        &self,
        host_id: String,
        workspace_id: String,
        from_path: String,
        to_path: String,
    ) -> Result<(), MobileError> {
        let hid = DeviceId::from(host_id);

        let _ = self.host_request_by_id(
            &hid,
            RemoteCommand::FsRename {
                workspace_id: WorkspaceId::from(workspace_id),
                from_path,
                to_path,
            },
        )?;

        Ok(())
    }

    pub fn fs_delete(
        &self,
        host_id: String,
        workspace_id: String,
        relative_path: String,
        permanent: Option<bool>,
    ) -> Result<(), MobileError> {
        let hid = DeviceId::from(host_id);

        let _ = self.host_request_by_id(
            &hid,
            RemoteCommand::FsDelete {
                workspace_id: WorkspaceId::from(workspace_id),
                relative_path,
                permanent,
            },
        )?;

        Ok(())
    }

    pub fn fs_download_file(
        &self,
        host_id: String,
        workspace_id: String,
        relative_path: String,
        dest_path: String,
    ) -> Result<FileTransferSummaryRecord, MobileError> {
        let hid = DeviceId::from(host_id);
        let client = self.require_client(&hid)?;

        let summary = self.runtime.block_on(client.download_workspace_file(
            WorkspaceId::from(workspace_id),
            relative_path,
            PathBuf::from(dest_path),
            None,
        ))?;

        Ok(FileTransferSummaryRecord {
            relative_path: summary.relative_path,
            byte_length: summary.byte_length,
            sha256: summary.sha256,
        })
    }

    pub fn fs_upload_file(
        &self,
        host_id: String,
        workspace_id: String,
        relative_path: String,
        src_path: String,
    ) -> Result<FileTransferSummaryRecord, MobileError> {
        let hid = DeviceId::from(host_id);
        let client = self.require_client(&hid)?;

        let summary = self.runtime.block_on(client.upload_workspace_file(
            WorkspaceId::from(workspace_id),
            relative_path,
            PathBuf::from(src_path),
            None,
        ))?;

        Ok(FileTransferSummaryRecord {
            relative_path: summary.relative_path,
            byte_length: summary.byte_length,
            sha256: summary.sha256,
        })
    }

    pub fn workspace_git_status_json(
        &self,
        host_id: String,
        workspace_id: String,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::WorkspaceGitStatus {
                workspace_id: WorkspaceId::from(workspace_id),
                limit: None,
                include_numstat: None,
            },
        )?;

        encode_json(&val)
    }

    pub fn workspace_git_diff_json(
        &self,
        host_id: String,
        workspace_id: String,
        path: Option<String>,
        staged: Option<bool>,
        max_bytes: Option<u32>,
        offset_bytes: Option<u64>,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::WorkspaceGitDiff {
                workspace_id: WorkspaceId::from(workspace_id),
                path,
                staged,
                max_bytes,
                offset_bytes,
            },
        )?;

        encode_json(&val)
    }

    pub fn workspace_git_branches_json(
        &self,
        host_id: String,
        workspace_id: String,
    ) -> Result<String, MobileError> {
        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::WorkspaceGitBranches {
                workspace_id: WorkspaceId::from(workspace_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn workspace_git_action_json(
        &self,
        host_id: String,
        workspace_id: String,
        action: String,
        paths: Vec<String>,
        message: Option<String>,
        branch: Option<String>,
    ) -> Result<String, MobileError> {
        let parsed = match action.trim().to_ascii_lowercase().as_str() {
            "stage" => RemoteGitActionKind::Stage,
            "unstage" => RemoteGitActionKind::Unstage,
            "commit" => RemoteGitActionKind::Commit,
            "checkout" => RemoteGitActionKind::Checkout,
            "pull" => RemoteGitActionKind::Pull,
            "push" => RemoteGitActionKind::Push,
            other => {
                return Err(MobileError::InvalidInput {
                    message: format!("Unsupported git action: {other}"),
                });
            }
        };

        let hid = DeviceId::from(host_id);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::WorkspaceGitAction {
                workspace_id: WorkspaceId::from(workspace_id),
                action: parsed,
                paths,
                message,
                branch,
            },
        )?;

        encode_json(&val)
    }

    pub fn chats_search_json(
        &self,
        host_id: String,
        query: String,
        workspace_id: Option<String>,
        limit: Option<u32>,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::ChatsSearch {
                query,
                workspace_id: workspace_id.map(WorkspaceId::from),
                limit,
            },
        )?;

        encode_json(&val)
    }

    pub fn side_chat_list_json(
        &self,
        host_id: String,
        parent_chat_id: String,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::SideChatList {
                parent_chat_id: ChatId::from(parent_chat_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn side_chat_create_json(
        &self,
        host_id: String,
        parent_chat_id: String,
        title: Option<String>,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::SideChatCreate {
                parent_chat_id: ChatId::from(parent_chat_id),
                title,
            },
        )?;

        encode_json(&val)
    }

    pub fn side_chat_promote_json(
        &self,
        host_id: String,
        chat_id: String,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::SideChatPromote {
                chat_id: ChatId::from(chat_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn side_chat_delete(&self, host_id: String, chat_id: String) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::SideChatDelete {
                chat_id: ChatId::from(chat_id),
            },
        )
    }

    pub fn workspace_add_json(
        &self,
        host_id: String,
        name: String,
        root_path: String,
        default_provider_id: Option<String>,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::WorkspaceAdd {
                name,
                root_path,
                default_provider_id: default_provider_id.map(ProviderId::from),
            },
        )?;

        encode_json(&val)
    }

    pub fn workspace_remove(
        &self,
        host_id: String,
        workspace_id: String,
        keep_data: Option<bool>,
    ) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::WorkspaceRemove {
                workspace_id: WorkspaceId::from(workspace_id),
                keep_data,
            },
        )
    }

    pub fn workspace_list_removed_json(&self, host_id: String) -> Result<String, MobileError> {
        let val = self.host_request(host_id, RemoteCommand::WorkspaceListRemoved)?;

        encode_json(&val)
    }

    pub fn workspace_restore_json(
        &self,
        host_id: String,
        workspace_id: String,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::WorkspaceRestore {
                workspace_id: WorkspaceId::from(workspace_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn load_more_chats(
        &self,
        host_id: String,
        limit: Option<u32>,
    ) -> Result<bool, MobileError> {
        let hid = DeviceId::from(host_id);
        let page_limit = limit.unwrap_or(50).clamp(1, 200);
        let before_updated_at_ms = self.state.lock().catalog.oldest_chat_updated_at_ms(&hid);

        let val = self.host_request_by_id(
            &hid,
            RemoteCommand::ChatList {
                workspace_id: None,
                include_closed: false,
                include_archived: false,
                before_updated_at_ms,
                limit: Some(page_limit),
            },
        )?;
        let chats: Vec<RemoteChatSummary> = decode_json(val)?;

        let loaded_any = !chats.is_empty();
        let has_more = chats.len() >= page_limit as usize;

        let effects = self
            .state
            .lock()
            .catalog
            .step(CatalogSyncInput::AppendChatsPage {
                host_id: hid,
                chats,
                has_more,
            });

        dispatch_catalog_effects(
            self.runtime.handle(),
            &self.state,
            &self.cache,
            &self.observer,
            effects,
        );

        Ok(loaded_any)
    }

    pub fn provider_get_models_json(
        &self,
        host_id: String,
        provider_id: Option<String>,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::ProviderGetModels {
                provider_id: provider_id.map(ProviderId::from),
            },
        )?;

        encode_json(&val)
    }

    pub fn chat_get_item_details_json(
        &self,
        host_id: String,
        chat_id: String,
        item_ids: Vec<String>,
        fields: Vec<String>,
    ) -> Result<String, MobileError> {
        let parsed_fields = parse_detail_fields(fields)?;

        let val = self.host_request(
            host_id,
            RemoteCommand::ChatGetItemDetails {
                chat_id: ChatId::from(chat_id),
                item_ids: item_ids.into_iter().map(TranscriptItemId::from).collect(),
                fields: parsed_fields,
            },
        )?;

        encode_json(&val)
    }

    pub fn chat_get_tool_diff_json(
        &self,
        host_id: String,
        chat_id: String,
        item_id: String,
        path: String,
        include_full_texts: bool,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::ChatGetToolDiff {
                chat_id: ChatId::from(chat_id),
                item_id: TranscriptItemId::from(item_id),
                path,
                include_full_texts,
            },
        )?;

        encode_json(&val)
    }

    pub fn subagent_get_item_details_json(
        &self,
        host_id: String,
        chat_id: String,
        subagent_id: String,
        item_ids: Vec<String>,
        fields: Vec<String>,
    ) -> Result<String, MobileError> {
        let parsed_fields = parse_detail_fields(fields)?;

        let val = self.host_request(
            host_id,
            RemoteCommand::SubagentGetItemDetails {
                chat_id: ChatId::from(chat_id),
                subagent_id: SubagentId::from(subagent_id),
                item_ids: item_ids.into_iter().map(TranscriptItemId::from).collect(),
                fields: parsed_fields,
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_get_item_detail_json(
        &self,
        host_id: String,
        item_id: String,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::BotGetItemDetail {
                item_id: BotItemId::from(item_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_get_automation_detail_json(
        &self,
        host_id: String,
        automation_id: String,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::BotGetAutomationDetail {
                automation_id: BotAutomationId::from(automation_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_get_run_detail_json(
        &self,
        host_id: String,
        run_id: String,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::BotGetRunDetail {
                run_id: BotAutomationRunId::from(run_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_get_files_meta_json(
        &self,
        host_id: String,
        bot_id: String,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::BotGetFilesMeta {
                bot_id: BotId::from(bot_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_read_file_json(
        &self,
        host_id: String,
        bot_id: String,
        file: String,
    ) -> Result<String, MobileError> {
        let kind = match file.trim().to_ascii_lowercase().as_str() {
            "soul" => RemoteBotFileKind::Soul,
            "memory" => RemoteBotFileKind::Memory,
            "agents" => RemoteBotFileKind::Agents,
            other => {
                return Err(MobileError::InvalidInput {
                    message: format!("Unsupported bot file: {other}"),
                });
            }
        };

        let val = self.host_request(
            host_id,
            RemoteCommand::BotReadFile {
                bot_id: BotId::from(bot_id),
                file: kind,
                offset_bytes: None,
                max_bytes: None,
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_list_memory_history_json(
        &self,
        host_id: String,
        bot_id: String,
        before_id: Option<i64>,
        limit: Option<u32>,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::BotListMemoryHistory {
                bot_id: BotId::from(bot_id),
                before_id,
                limit,
            },
        )?;

        encode_json(&val)
    }

    pub fn bot_write_file(
        &self,
        host_id: String,
        bot_id: String,
        file: String,
        content: String,
    ) -> Result<(), MobileError> {
        let kind = match file.trim().to_ascii_lowercase().as_str() {
            "soul" => RemoteBotFileKind::Soul,
            "memory" => RemoteBotFileKind::Memory,
            other => {
                return Err(MobileError::InvalidInput {
                    message: format!("Unsupported bot file: {other}"),
                });
            }
        };

        self.host_unit(
            host_id,
            RemoteCommand::BotWriteFile {
                bot_id: BotId::from(bot_id),
                file: kind,
                content,
            },
        )
    }

    pub fn provider_set_enabled_json(
        &self,
        host_id: String,
        provider_id: String,
        enabled: bool,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::ProviderSetEnabled {
                provider_id: ProviderId::from(provider_id),
                enabled,
            },
        )?;

        encode_json(&val)
    }

    pub fn provider_probe_json(
        &self,
        host_id: String,
        provider_id: String,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::ProviderProbe {
                provider_id: ProviderId::from(provider_id),
            },
        )?;

        encode_json(&val)
    }

    pub fn mcp_server_list_json(
        &self,
        host_id: String,
        workspace_id: Option<String>,
    ) -> Result<String, MobileError> {
        let val = self.host_request(
            host_id,
            RemoteCommand::McpServerList {
                workspace_id: workspace_id.map(WorkspaceId::from),
            },
        )?;

        encode_json(&val)
    }

    pub fn mcp_server_delete(&self, host_id: String, server_id: String) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::McpServerDelete {
                server_id: McpServerId::from(server_id),
            },
        )
    }

    pub fn workbench_diagnostics_json(&self, host_id: String) -> Result<String, MobileError> {
        let val = self.host_request(host_id, RemoteCommand::WorkbenchDiagnostics)?;

        encode_json(&val)
    }

    pub fn remote_peers_list_json(&self, host_id: String) -> Result<String, MobileError> {
        let val = self.host_request(host_id, RemoteCommand::RemotePeersList)?;

        encode_json(&val)
    }

    pub fn remote_peer_set_read_only(
        &self,
        host_id: String,
        device_id: String,
        read_only: bool,
    ) -> Result<(), MobileError> {
        let scopes = if read_only {
            RemoteCapabilityScopes::read_only()
        } else {
            RemoteCapabilityScopes::personal_default()
        };

        self.host_unit(
            host_id,
            RemoteCommand::RemotePeerSetScopes {
                device_id: DeviceId::from(device_id),
                scopes,
            },
        )
    }

    pub fn remote_peer_revoke(
        &self,
        host_id: String,
        device_id: String,
    ) -> Result<(), MobileError> {
        self.host_unit(
            host_id,
            RemoteCommand::RemotePeerRevoke {
                device_id: DeviceId::from(device_id),
            },
        )
    }

    pub fn workbench_command_json(
        &self,
        host_id: String,
        command_json: String,
    ) -> Result<String, MobileError> {
        let cmd: RemoteCommand =
            serde_json::from_str(&command_json).map_err(|err| MobileError::InvalidInput {
                message: err.to_string(),
            })?;
        let val = self.host_request(host_id, cmd)?;

        encode_json(&val)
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
            client.set_relay_quic_mux_pool(Some(self.quic_mux_pool.clone()));
            client.set_relay_ws_mux_pool(Some(self.ws_mux_pool.clone()));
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
        ClientHostEvent::SessionResumed { host_id } => {
            let effects = state
                .lock()
                .catalog
                .step(CatalogSyncInput::SessionResumed { host_id });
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

pub(crate) fn parse_detail_fields(
    fields: Vec<String>,
) -> Result<Vec<RemoteItemDetailField>, MobileError> {
    let mut out = Vec::with_capacity(fields.len());

    for raw in fields {
        let Some(parsed) = RemoteItemDetailField::parse(&raw) else {
            return Err(MobileError::InvalidInput {
                message: format!("Unsupported item detail field: {raw}"),
            });
        };

        out.push(parsed);
    }

    Ok(out)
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
    resolve_icon_key(&raw).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
