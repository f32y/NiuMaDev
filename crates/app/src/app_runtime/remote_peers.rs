//! Single-owner Tokio actor managing outbound desktop-to-desktop remote peer connections,
//! LAN mDNS discovery, mutual pairing synchronization, and multi-host catalog/feed projection.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, DeviceId, ProviderId,
    SubagentId, TranscriptItemId, WorkspaceId,
};
use nmd_base::now_ms;
use nmd_chat::agent_client::BoxFuture;
use nmd_chat_ui::PreparsedChatSnapshot;
use nmd_platform::dirs::current_os_tag;
use nmd_protocol::bot::{
    BotAutomationPipeline, BotAutomationPrecheck, BotAutomationSchedule, BotAutomationTargetMode,
    BotItemStatus, BotMemoryHistoryEntry, ScriptDryRunResult,
};
use nmd_protocol::chat::{ChatDelta, ChatSnapshot, ConversationOutline};
use nmd_remote::{
    ClientHostEvent, ClientIdentityMeta, DirectPairTarget, DiscoveredLanHost, HostConnectionState,
    InboundConnectionSnapshot, LanBrowser, MutualPairingOutcome, NetworkPreference,
    PairedHostRecord, PairedHostStore, PersistentTlsSessionStore, RelayOnlineHost,
    RelayQuicMuxPool, RelayWsMuxPool, RemoteDelegationBackend, RemoteDelegationPeerInfo,
    RemoteDelegationProviderRef, RemoteDelegationWorkspaceRef, RemoteHostClient, RemoteHostService,
    RemoteTransportError, fetch_relay_online_hosts, pair_direct_mutual, pair_mutual_with_uri,
};
use nmd_remote_core::duplex_tie_break_keeps_outbound;
use nmd_remote_core::protocol::{
    RemoteAttachResult, RemoteBotAutomationRunSummary, RemoteBotAutomationSummary,
    RemoteBotDetailPayload, RemoteBotFileKind, RemoteBotFilePayload, RemoteBotItemDetailPayload,
    RemoteBotItemSummary, RemoteBotMemoryHistoryPage, RemoteBotSummary, RemoteBotWriteFileResult,
    RemoteChatSummary, RemoteCommand, RemoteComposerMetaPayload, RemoteConnectionPath,
    RemoteDevicePlatform, RemoteEvent, RemoteFeedEntry, RemoteHostInfo, RemoteItemDetailField,
    RemoteProviderSummary, RemoteTranscriptItemDetail, RemoteWorkspaceSummary,
};
use nmd_remote_core::sync::{
    CatalogSyncEffect, CatalogSyncInput, HostCatalogSyncEngine, SyncRpcError, SyncRpcResult,
};
use nmd_storage::Database;
use nmd_storage::secret_cipher::SecretCipher;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::{MissedTickBehavior, interval, sleep};
use tracing::{debug, info, warn};

use crate::app_identity::APP_VERSION;
use crate::app_runtime::{AttachedChat, PreparedHistoryPage, RecoveredChatStream};

const CMD_QUEUE_CAP: usize = 64;
const EVENT_BUS_CAP: usize = 256;
const CHAT_DELTA_BUS_CAP: usize = 256;
const DISCOVERY_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Projected read-only summary for one paired remote computer.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopRemotePeerEntry {
    pub host_id: DeviceId,
    pub host_name: String,
    pub platform: RemoteDevicePlatform,
    pub app_version: String,
    pub connection_state: HostConnectionState,
    pub connection_epoch: u64,
    pub syncing: bool,
    pub lan_addresses: Vec<String>,
    pub has_relay: bool,
    pub is_mutual: bool,
    pub workspaces: Vec<RemoteWorkspaceSummary>,
    pub providers: Vec<RemoteProviderSummary>,
    pub chats: Vec<RemoteChatSummary>,
    pub bots_enabled: bool,
    pub bots: Vec<RemoteBotSummary>,
}

/// Owned cross-host Task Feed item projected for desktop display.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopMergedFeedItem {
    pub host_id: DeviceId,
    pub host_name: String,
    pub entry: RemoteFeedEntry,
}

/// Unified unpaired online computer discovered on the same Relay or over LAN mDNS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopDiscoveredPeerEntry {
    pub host_id: DeviceId,
    pub name: String,
    pub platform: Option<RemoteDevicePlatform>,
    pub via_lan: bool,
    pub lan_addresses: Vec<String>,
    pub via_relay: bool,
    pub relay_url: Option<String>,
}

/// Live progress of an outgoing one-click direct mutual pairing initiated from this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutgoingDirectPairingState {
    pub host_id: DeviceId,
    pub host_name: String,
}

/// Lock-free snapshot broadcast from [`DesktopRemoteClientManager`] to GPUI `RemotePeersStore`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesktopRemotePeersSnapshot {
    pub peers: Vec<DesktopRemotePeerEntry>,
    pub feed: Vec<DesktopMergedFeedItem>,
    pub discovered_peers: Vec<DesktopDiscoveredPeerEntry>,
    pub outgoing_pairing: Option<OutgoingDirectPairingState>,
    pub inbound: InboundConnectionSnapshot,
    pub bot_detail_epochs: BTreeMap<(DeviceId, Option<BotId>), u64>,
}

impl DesktopRemotePeersSnapshot {
    pub fn bot_detail_epoch(&self, host_id: &DeviceId, bot_id: &BotId) -> u64 {
        let host_wide = self
            .bot_detail_epochs
            .get(&(host_id.clone(), None))
            .copied()
            .unwrap_or(0);

        let per_bot = self
            .bot_detail_epochs
            .get(&(host_id.clone(), Some(bot_id.clone())))
            .copied()
            .unwrap_or(0);

        host_wide.wrapping_add(per_bot)
    }
}

pub struct RemoteBotCreateParams {
    pub name: String,
    pub provider_id: ProviderId,
    pub description: Option<String>,
    pub model_override: Option<String>,
    pub thought_level_override: Option<String>,
    pub permission_mode: Option<String>,
    pub avatar_emoji: Option<String>,
    pub avatar_color: Option<String>,
}

pub struct RemoteBotUpdateParams {
    pub bot_id: BotId,
    pub name: Option<String>,
    pub paused: Option<bool>,
    pub provider_id: Option<ProviderId>,
    pub model_override: Option<String>,
    pub thought_level_override: Option<String>,
    pub permission_mode: Option<String>,
    pub avatar_emoji: Option<String>,
    pub avatar_color: Option<String>,
}

pub struct RemoteBotAutomationUpsertParams {
    pub automation_id: Option<BotAutomationId>,
    pub bot_id: BotId,
    pub name: String,
    pub prompt: String,
    pub schedule: BotAutomationSchedule,
    pub timezone: Option<String>,
    pub target_mode: Option<BotAutomationTargetMode>,
    pub precheck: Option<BotAutomationPrecheck>,
    pub pipeline: Option<BotAutomationPipeline>,
    pub clear_precheck: bool,
    pub clear_pipeline: bool,
    pub enabled: Option<bool>,
    pub missed_run_grace_ms: Option<u64>,
}

enum PeerActorCommand {
    PairWithUri {
        uri: String,
        reply: oneshot::Sender<Result<MutualPairingOutcome, RemoteTransportError>>,
    },
    PairDiscoveredPeer {
        host_id: DeviceId,
        reply: oneshot::Sender<Result<MutualPairingOutcome, RemoteTransportError>>,
    },
    CancelOutgoingPairing,
    OutgoingPairingFinished {
        generation: u64,
    },
    PairCompleted {
        outcome: Box<MutualPairingOutcome>,
        mutual_inbound_saved: bool,
        reply: oneshot::Sender<Result<MutualPairingOutcome, RemoteTransportError>>,
    },
    RefreshDiscovery,
    SetDiscoveryPolling {
        active: bool,
    },
    RelayDiscoveryCompleted {
        generation: u64,
        hosts: Vec<RelayOnlineHost>,
    },
    ForgetPeer {
        host_id: DeviceId,
        reply: oneshot::Sender<Result<bool, RemoteTransportError>>,
    },
    RetryPeer {
        host_id: DeviceId,
    },
    RefreshPeer {
        host_id: DeviceId,
    },
    Request {
        host_id: DeviceId,
        command: Box<RemoteCommand>,
        reply: oneshot::Sender<Result<Value, RemoteTransportError>>,
    },
    SubscribeChatDeltas {
        host_id: DeviceId,
        chat_id: ChatId,
        reply: oneshot::Sender<broadcast::Receiver<ChatDelta>>,
    },
    DetachChat {
        host_id: DeviceId,
        chat_id: ChatId,
    },
    CatalogInput(CatalogSyncInput),
    Shutdown,
}

/// Handle to the single-owner Tokio actor orchestrating outbound desktop peer connections.
#[derive(Clone)]
pub struct DesktopRemoteClientManager {
    cmd_tx: mpsc::Sender<PeerActorCommand>,
    snapshot_rx: watch::Receiver<DesktopRemotePeersSnapshot>,
}

impl DesktopRemoteClientManager {
    /// Starts the desktop peer client actor sharing `host_service`'s canonical `DeviceKey`.
    pub async fn start(
        host_service: RemoteHostService,
        db: Database,
        cipher: Arc<SecretCipher>,
        allow_mdns: bool,
    ) -> Result<Self, RemoteTransportError> {
        let host_key = host_service.device_key();
        let store =
            Arc::new(PairedHostStore::open_sqlite(db.clone(), cipher, host_key.clone()).await?);
        let status = host_service.status().await;

        let identity = ClientIdentityMeta {
            device_name: status.device_name,
            platform: current_desktop_platform(),
            app_version: APP_VERSION.to_string(),
        };

        let lan_browser = if allow_mdns {
            LanBrowser::start()
        } else {
            None
        };

        let inbound_rx = host_service.subscribe_inbound_connections();
        let mutual_rx = host_service.subscribe_mutual_peers();
        let relay_cfg_rx = host_service.subscribe_relay_config_revision();
        let initial_inbound = inbound_rx.borrow().clone();

        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE_CAP);
        let (snapshot_tx, snapshot_rx) = watch::channel(DesktopRemotePeersSnapshot {
            inbound: initial_inbound,
            ..DesktopRemotePeersSnapshot::default()
        });

        let actor_cmd_tx = cmd_tx.clone();

        tokio::spawn(async move {
            let mut actor = PeerManagerActor::new(
                host_service,
                db,
                store,
                identity,
                lan_browser,
                actor_cmd_tx,
                snapshot_tx,
            );
            actor.run(cmd_rx, inbound_rx, mutual_rx, relay_cfg_rx).await;
        });

        Ok(Self {
            cmd_tx,
            snapshot_rx,
        })
    }

    pub fn subscribe(&self) -> watch::Receiver<DesktopRemotePeersSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn snapshot(&self) -> DesktopRemotePeersSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    pub async fn pair_with_uri(
        &self,
        uri: String,
    ) -> Result<MutualPairingOutcome, RemoteTransportError> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(PeerActorCommand::PairWithUri { uri, reply })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager stopped".into()))?;

        rx.await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager dropped".into()))?
    }

    pub async fn pair_discovered_peer(
        &self,
        host_id: DeviceId,
    ) -> Result<MutualPairingOutcome, RemoteTransportError> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(PeerActorCommand::PairDiscoveredPeer { host_id, reply })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager stopped".into()))?;

        rx.await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager dropped".into()))?
    }

    pub fn cancel_outgoing_pairing(&self) {
        let _ = self
            .cmd_tx
            .try_send(PeerActorCommand::CancelOutgoingPairing);
    }

    pub fn refresh_discovery(&self) {
        let _ = self.cmd_tx.try_send(PeerActorCommand::RefreshDiscovery);
    }

    pub fn set_discovery_polling(&self, active: bool) {
        let _ = self
            .cmd_tx
            .try_send(PeerActorCommand::SetDiscoveryPolling { active });
    }

    pub async fn forget_peer(&self, host_id: DeviceId) -> Result<bool, RemoteTransportError> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(PeerActorCommand::ForgetPeer { host_id, reply })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager stopped".into()))?;

        rx.await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager dropped".into()))?
    }

    pub fn retry_peer(&self, host_id: DeviceId) {
        let _ = self
            .cmd_tx
            .try_send(PeerActorCommand::RetryPeer { host_id });
    }

    pub fn refresh_peer(&self, host_id: DeviceId) {
        let _ = self
            .cmd_tx
            .try_send(PeerActorCommand::RefreshPeer { host_id });
    }

    pub async fn request(
        &self,
        host_id: DeviceId,
        command: RemoteCommand,
    ) -> Result<Value, RemoteTransportError> {
        let (reply, rx) = oneshot::channel();

        self.cmd_tx
            .send(PeerActorCommand::Request {
                host_id,
                command: Box::new(command),
                reply,
            })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager stopped".into()))?;

        rx.await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager dropped".into()))?
    }

    pub async fn get_chat_snapshot(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        page_size: Option<u32>,
    ) -> Result<ChatSnapshot, RemoteTransportError> {
        let value = self
            .request(
                host_id,
                RemoteCommand::ChatGetCachedView { chat_id, page_size },
            )
            .await?;

        serde_json::from_value(value).map_err(|err| RemoteTransportError::Core(err.into()))
    }

    async fn subscribe_chat_deltas(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
    ) -> Result<broadcast::Receiver<ChatDelta>, RemoteTransportError> {
        let (reply, rx) = oneshot::channel();

        self.cmd_tx
            .send(PeerActorCommand::SubscribeChatDeltas {
                host_id,
                chat_id,
                reply,
            })
            .await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager stopped".into()))?;

        rx.await
            .map_err(|_| RemoteTransportError::ChannelClosed("peer manager dropped".into()))
    }

    pub async fn attach_chat(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        page_size: usize,
    ) -> Result<AttachedChat, RemoteTransportError> {
        let patches_rx = self
            .subscribe_chat_deltas(host_id.clone(), chat_id.clone())
            .await?;

        let value = self
            .request(
                host_id.clone(),
                RemoteCommand::ChatAttach {
                    chat_id: chat_id.clone(),
                    since_revision: None,
                    page_size: Some(page_size as u32),
                },
            )
            .await?;

        let attach_res: RemoteAttachResult =
            serde_json::from_value(value).map_err(|err| RemoteTransportError::Core(err.into()))?;

        let snapshot = match attach_res {
            RemoteAttachResult::Snapshot { snapshot } => *snapshot,
            RemoteAttachResult::Catchup { .. } => {
                self.get_chat_snapshot(host_id, chat_id, Some(page_size as u32))
                    .await?
            }
        };

        let prepared_snapshot = spawn_blocking(move || PreparsedChatSnapshot::new(snapshot))
            .await
            .map_err(|err| RemoteTransportError::ChannelClosed(err.to_string()))?;

        Ok(AttachedChat {
            prepared_snapshot,
            patches_rx,
        })
    }

    pub async fn recover_chat_stream(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        from_revision: u64,
        page_size: usize,
    ) -> Result<RecoveredChatStream, RemoteTransportError> {
        let patches_rx = self
            .subscribe_chat_deltas(host_id.clone(), chat_id.clone())
            .await?;

        let value = self
            .request(
                host_id,
                RemoteCommand::ChatAttach {
                    chat_id,
                    since_revision: Some(from_revision),
                    page_size: Some(page_size as u32),
                },
            )
            .await?;

        let attach_res: RemoteAttachResult =
            serde_json::from_value(value).map_err(|err| RemoteTransportError::Core(err.into()))?;

        match attach_res {
            RemoteAttachResult::Catchup { deltas, .. } => Ok(RecoveredChatStream::Patches(deltas)),
            RemoteAttachResult::Snapshot { snapshot } => {
                let prepared_snapshot =
                    spawn_blocking(move || PreparsedChatSnapshot::new(*snapshot))
                        .await
                        .map_err(|err| RemoteTransportError::ChannelClosed(err.to_string()))?;

                Ok(RecoveredChatStream::Snapshot(Box::new(AttachedChat {
                    prepared_snapshot,
                    patches_rx,
                })))
            }
        }
    }

    pub fn detach_chat(&self, host_id: DeviceId, chat_id: ChatId) {
        let _ = self
            .cmd_tx
            .try_send(PeerActorCommand::DetachChat { host_id, chat_id });
    }

    pub async fn load_history_page(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        before_index: usize,
        page_size: usize,
    ) -> Result<PreparedHistoryPage, RemoteTransportError> {
        let value = self
            .request(
                host_id,
                RemoteCommand::ChatLoadPage {
                    chat_id,
                    before_index: before_index as u32,
                    page_size: Some(page_size as u32),
                },
            )
            .await?;

        let snapshot: ChatSnapshot =
            serde_json::from_value(value).map_err(|err| RemoteTransportError::Core(err.into()))?;

        spawn_blocking(move || PreparedHistoryPage::from_snapshot(snapshot))
            .await
            .map_err(|err| RemoteTransportError::ChannelClosed(err.to_string()))
    }

    pub async fn create_chat(
        &self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        provider_id: ProviderId,
    ) -> Result<RemoteChatSummary, RemoteTransportError> {
        let value = self
            .request(
                host_id,
                RemoteCommand::ChatCreate {
                    workspace_id,
                    provider_id,
                    title: None,
                },
            )
            .await?;

        serde_json::from_value(value).map_err(|err| RemoteTransportError::Core(err.into()))
    }

    pub async fn fork_chat(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        target_turn: Option<u32>,
    ) -> Result<RemoteChatSummary, RemoteTransportError> {
        let value = self
            .request(
                host_id,
                RemoteCommand::ChatFork {
                    chat_id,
                    target_turn,
                },
            )
            .await?;

        serde_json::from_value(value).map_err(|err| RemoteTransportError::Core(err.into()))
    }

    pub async fn list_chats(
        &self,
        host_id: DeviceId,
        workspace_id: Option<WorkspaceId>,
        include_closed: bool,
        include_archived: bool,
    ) -> Result<Vec<RemoteChatSummary>, RemoteTransportError> {
        let value = self
            .request(
                host_id,
                RemoteCommand::ChatList {
                    workspace_id,
                    include_closed,
                    include_archived,
                    before_updated_at_ms: None,
                    limit: None,
                },
            )
            .await?;

        serde_json::from_value(value).map_err(|err| RemoteTransportError::Core(err.into()))
    }

    async fn request_typed<T: DeserializeOwned>(
        &self,
        host_id: DeviceId,
        command: RemoteCommand,
    ) -> Result<T, RemoteTransportError> {
        let value = self.request(host_id, command).await?;

        serde_json::from_value(value).map_err(|err| RemoteTransportError::Core(err.into()))
    }

    pub async fn outline(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
    ) -> Result<ConversationOutline, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::ChatOutline {
                chat_id,
                before_turn: None,
                limit: None,
            },
        )
        .await
    }

    pub async fn open_bot_home_chat(
        &self,
        host_id: DeviceId,
        bot_id: BotId,
    ) -> Result<RemoteChatSummary, RemoteTransportError> {
        self.request_typed(host_id, RemoteCommand::BotOpenHomeChat { bot_id })
            .await
    }

    pub async fn get_bot_detail(
        &self,
        host_id: DeviceId,
        bot_id: BotId,
    ) -> Result<RemoteBotDetailPayload, RemoteTransportError> {
        self.request_typed(host_id, RemoteCommand::BotGetDetail { bot_id })
            .await
    }

    pub async fn get_chat_composer_meta(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
    ) -> Result<RemoteComposerMetaPayload, RemoteTransportError> {
        self.request_typed(host_id, RemoteCommand::ChatGetComposerMeta { chat_id })
            .await
    }

    pub async fn get_chat_item_details(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        item_ids: Vec<TranscriptItemId>,
        fields: Vec<RemoteItemDetailField>,
    ) -> Result<Vec<RemoteTranscriptItemDetail>, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::ChatGetItemDetails {
                chat_id,
                item_ids,
                fields,
            },
        )
        .await
    }

    pub async fn get_subagent_item_details(
        &self,
        host_id: DeviceId,
        chat_id: ChatId,
        subagent_id: SubagentId,
        item_ids: Vec<TranscriptItemId>,
        fields: Vec<RemoteItemDetailField>,
    ) -> Result<Vec<RemoteTranscriptItemDetail>, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::SubagentGetItemDetails {
                chat_id,
                subagent_id,
                item_ids,
                fields,
            },
        )
        .await
    }

    pub async fn get_bot_automation_detail(
        &self,
        host_id: DeviceId,
        automation_id: BotAutomationId,
    ) -> Result<RemoteBotAutomationSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotGetAutomationDetail { automation_id },
        )
        .await
    }

    pub async fn get_bot_run_detail(
        &self,
        host_id: DeviceId,
        run_id: BotAutomationRunId,
    ) -> Result<RemoteBotAutomationRunSummary, RemoteTransportError> {
        self.request_typed(host_id, RemoteCommand::BotGetRunDetail { run_id })
            .await
    }

    pub async fn create_bot(
        &self,
        host_id: DeviceId,
        params: RemoteBotCreateParams,
    ) -> Result<RemoteBotSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotCreate {
                name: params.name,
                provider_id: params.provider_id,
                description: params.description,
                model_override: params.model_override,
                thought_level_override: params.thought_level_override,
                permission_mode: params.permission_mode,
                avatar_emoji: params.avatar_emoji,
                avatar_color: params.avatar_color,
            },
        )
        .await
    }

    pub async fn update_bot(
        &self,
        host_id: DeviceId,
        params: RemoteBotUpdateParams,
    ) -> Result<RemoteBotSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotUpdate {
                bot_id: params.bot_id,
                name: params.name,
                paused: params.paused,
                provider_id: params.provider_id,
                model_override: params.model_override,
                thought_level_override: params.thought_level_override,
                permission_mode: params.permission_mode,
                avatar_emoji: params.avatar_emoji,
                avatar_color: params.avatar_color,
            },
        )
        .await
    }

    pub async fn create_bot_item(
        &self,
        host_id: DeviceId,
        bot_id: BotId,
        title: String,
        description: String,
    ) -> Result<RemoteBotItemSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotCreateItem {
                bot_id,
                title,
                description,
                done_means: String::new(),
                status: Some(BotItemStatus::Planned),
                origin_chat_id: None,
            },
        )
        .await
    }

    pub async fn get_bot_item_detail(
        &self,
        host_id: DeviceId,
        item_id: BotItemId,
    ) -> Result<RemoteBotItemDetailPayload, RemoteTransportError> {
        self.request_typed(host_id, RemoteCommand::BotGetItemDetail { item_id })
            .await
    }

    pub async fn answer_bot_item(
        &self,
        host_id: DeviceId,
        item_id: BotItemId,
        answer_text: String,
        expected_version: Option<u64>,
    ) -> Result<RemoteBotItemSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotAnswerItem {
                item_id,
                answer_text,
                expected_version,
            },
        )
        .await
    }

    pub async fn update_bot_item_status(
        &self,
        host_id: DeviceId,
        item_id: BotItemId,
        status: BotItemStatus,
        expected_version: Option<u64>,
    ) -> Result<RemoteBotItemSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotUpdateItemStatus {
                item_id,
                status,
                expected_version,
            },
        )
        .await
    }

    pub async fn set_bot_automation_enabled(
        &self,
        host_id: DeviceId,
        automation_id: BotAutomationId,
        enabled: bool,
    ) -> Result<RemoteBotAutomationSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotSetAutomationEnabled {
                automation_id,
                enabled,
            },
        )
        .await
    }

    pub async fn run_bot_automation_now(
        &self,
        host_id: DeviceId,
        automation_id: BotAutomationId,
    ) -> Result<RemoteBotAutomationRunSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotRunAutomationNow { automation_id },
        )
        .await
    }

    pub async fn cancel_bot_automation_run(
        &self,
        host_id: DeviceId,
        run_id: BotAutomationRunId,
    ) -> Result<bool, RemoteTransportError> {
        self.request_typed(host_id, RemoteCommand::BotCancelAutomationRun { run_id })
            .await
    }

    pub async fn upsert_bot_automation(
        &self,
        host_id: DeviceId,
        params: RemoteBotAutomationUpsertParams,
    ) -> Result<RemoteBotAutomationSummary, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotAutomationUpsert {
                automation_id: params.automation_id,
                bot_id: params.bot_id,
                name: params.name,
                prompt: params.prompt,
                schedule: params.schedule,
                timezone: params.timezone,
                target_mode: params.target_mode,
                precheck: params.precheck,
                pipeline: params.pipeline,
                clear_precheck: params.clear_precheck,
                clear_pipeline: params.clear_pipeline,
                enabled: params.enabled,
                missed_run_grace_ms: params.missed_run_grace_ms,
            },
        )
        .await
    }

    pub async fn delete_bot_automation(
        &self,
        host_id: DeviceId,
        automation_id: BotAutomationId,
    ) -> Result<(), RemoteTransportError> {
        let _ = self
            .request(
                host_id,
                RemoteCommand::BotAutomationDelete { automation_id },
            )
            .await?;

        Ok(())
    }

    pub async fn dry_run_bot_automation_script(
        &self,
        host_id: DeviceId,
        bot_id: BotId,
        precheck: BotAutomationPrecheck,
        pipeline: Option<BotAutomationPipeline>,
    ) -> Result<ScriptDryRunResult, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotDryRunAutomationScript {
                bot_id,
                precheck,
                pipeline,
            },
        )
        .await
    }

    pub async fn read_bot_file(
        &self,
        host_id: DeviceId,
        bot_id: BotId,
        file: RemoteBotFileKind,
    ) -> Result<RemoteBotFilePayload, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotReadFile {
                bot_id,
                file,
                offset_bytes: None,
                max_bytes: None,
            },
        )
        .await
    }

    pub async fn list_bot_memory_history(
        &self,
        host_id: DeviceId,
        bot_id: BotId,
        before_id: Option<i64>,
        limit: Option<u32>,
    ) -> Result<RemoteBotMemoryHistoryPage, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotListMemoryHistory {
                bot_id,
                before_id,
                limit,
            },
        )
        .await
    }

    pub async fn write_bot_file(
        &self,
        host_id: DeviceId,
        bot_id: BotId,
        file: RemoteBotFileKind,
        content: String,
    ) -> Result<RemoteBotWriteFileResult, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotWriteFile {
                bot_id,
                file,
                content,
            },
        )
        .await
    }

    pub async fn undo_bot_memory_history(
        &self,
        host_id: DeviceId,
        bot_id: BotId,
        history_id: i64,
    ) -> Result<BotMemoryHistoryEntry, RemoteTransportError> {
        self.request_typed(
            host_id,
            RemoteCommand::BotUndoMemoryHistory { bot_id, history_id },
        )
        .await
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.try_send(PeerActorCommand::Shutdown);
    }
}

struct PeerManagerActor {
    host_service: RemoteHostService,
    db: Database,
    store: Arc<PairedHostStore>,
    identity: ClientIdentityMeta,
    lan_browser: Option<LanBrowser>,
    http_client: reqwest::Client,
    quic_mux_pool: RelayQuicMuxPool,
    ws_mux_pool: RelayWsMuxPool,
    clients: HashMap<DeviceId, RemoteHostClient>,
    connection_epochs: HashMap<DeviceId, u64>,
    bot_detail_epochs: BTreeMap<(DeviceId, Option<BotId>), u64>,
    online_peers: HashSet<DeviceId>,
    chat_deltas: HashMap<(DeviceId, ChatId), broadcast::Sender<ChatDelta>>,
    catalog: HostCatalogSyncEngine,
    events_tx: broadcast::Sender<ClientHostEvent>,
    cmd_tx: mpsc::Sender<PeerActorCommand>,
    snapshot_tx: watch::Sender<DesktopRemotePeersSnapshot>,
    inbound_ids: HashSet<DeviceId>,
    discovered_lan: HashMap<DeviceId, DiscoveredLanHost>,
    discovered_relay: HashMap<DeviceId, RelayOnlineHost>,
    discovery_polling_active: bool,
    discovery_generation: u64,
    outgoing_pairing_generation: u64,
    outgoing_pairing: Option<OutgoingDirectPairingState>,
    outgoing_pairing_task: Option<JoinHandle<()>>,
    inbound_snapshot: InboundConnectionSnapshot,
}

impl PeerManagerActor {
    fn new(
        host_service: RemoteHostService,
        db: Database,
        store: Arc<PairedHostStore>,
        identity: ClientIdentityMeta,
        lan_browser: Option<LanBrowser>,
        cmd_tx: mpsc::Sender<PeerActorCommand>,
        snapshot_tx: watch::Sender<DesktopRemotePeersSnapshot>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(EVENT_BUS_CAP);

        let tls_store = PersistentTlsSessionStore::with_paired_store(Arc::clone(&store));

        Self {
            host_service,
            db,
            store,
            identity,
            lan_browser,
            http_client: reqwest::Client::new(),
            quic_mux_pool: RelayQuicMuxPool::spawn_with_session_store(tls_store),
            ws_mux_pool: RelayWsMuxPool::spawn(),
            clients: HashMap::new(),
            connection_epochs: HashMap::new(),
            bot_detail_epochs: BTreeMap::new(),
            online_peers: HashSet::new(),
            chat_deltas: HashMap::new(),
            catalog: HostCatalogSyncEngine::new(),
            events_tx,
            cmd_tx,
            snapshot_tx,
            inbound_ids: HashSet::new(),
            discovered_lan: HashMap::new(),
            discovered_relay: HashMap::new(),
            discovery_polling_active: false,
            discovery_generation: 0,
            outgoing_pairing_generation: 0,
            outgoing_pairing: None,
            outgoing_pairing_task: None,
            inbound_snapshot: InboundConnectionSnapshot::default(),
        }
    }

    async fn run(
        &mut self,
        mut cmd_rx: mpsc::Receiver<PeerActorCommand>,
        mut inbound_rx: watch::Receiver<InboundConnectionSnapshot>,
        mut mutual_rx: broadcast::Receiver<DeviceId>,
        mut relay_cfg_rx: watch::Receiver<u64>,
    ) {
        self.refresh_inbound_ids().await;
        self.inbound_snapshot = inbound_rx.borrow_and_update().clone();
        let _ = relay_cfg_rx.borrow_and_update();

        for record in self.store.list() {
            self.ensure_client_spawned(&record);
        }

        let mut events_rx = self.events_tx.subscribe();
        let mut browser_rx = self.lan_browser.as_ref().map(LanBrowser::subscribe);

        if let Some(rx) = browser_rx.as_mut() {
            self.apply_discovered_lan(rx.borrow_and_update().clone());
        }

        self.publish_snapshot();
        self.spawn_relay_discovery();

        let mut discovery_tick = interval(DISCOVERY_POLL_INTERVAL);
        discovery_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        discovery_tick.tick().await;

        loop {
            tokio::select! {
                biased;

                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(PeerActorCommand::Shutdown) | None => break,
                        Some(other) => self.handle_command(other).await,
                    }
                }

                changed = inbound_rx.changed() => {
                    if changed.is_ok() {
                        self.inbound_snapshot = inbound_rx.borrow_and_update().clone();
                        self.refresh_inbound_ids().await;
                        self.publish_snapshot();
                    }
                }

                changed = relay_cfg_rx.changed() => {
                    if changed.is_ok() {
                        let _ = relay_cfg_rx.borrow_and_update();
                        self.spawn_relay_discovery();
                    }
                }

                mutual = mutual_rx.recv() => {
                    match mutual {
                        Ok(peer_id) => {
                            info!(peer = %peer_id.as_str(), "mutual peer paired into host; reloading outbound peers");

                            if let Ok(records) = self.store.reload_from_sqlite_async().await {
                                self.refresh_inbound_ids().await;
                                for record in records {
                                    self.ensure_client_spawned(&record);
                                }
                                self.publish_snapshot();
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            if let Ok(records) = self.store.reload_from_sqlite_async().await {
                                self.refresh_inbound_ids().await;
                                for record in records {
                                    self.ensure_client_spawned(&record);
                                }
                                self.publish_snapshot();
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {}
                    }
                }

                ev = events_rx.recv() => {
                    match ev {
                        Ok(ClientHostEvent::StateChanged { host_id, state }) => {
                            let now_online = state.is_online();
                            let was_online = self.online_peers.contains(&host_id);

                            if now_online {
                                if !was_online {
                                    self.online_peers.insert(host_id.clone());
                                    let epoch = self
                                        .connection_epochs
                                        .entry(host_id.clone())
                                        .or_insert(0);
                                    *epoch = epoch.wrapping_add(1);
                                }
                            } else {
                                self.online_peers.remove(&host_id);
                            }

                            self.step_catalog(CatalogSyncInput::ConnectionStateChanged { host_id, state });
                        }
                        Ok(ClientHostEvent::SessionResumed { host_id }) => {
                            self.step_catalog(CatalogSyncInput::SessionResumed { host_id });
                        }
                        Ok(ClientHostEvent::HostUpdated { .. }) => {
                            self.publish_snapshot();
                        }
                        Ok(ClientHostEvent::RemoteEvent { host_id, event }) => {
                            if let RemoteEvent::ChatDelta { ref delta } = *event {
                                let key = (host_id.clone(), delta.chat_id.clone());

                                if let Some(tx) = self.chat_deltas.get(&key) {
                                    if tx.receiver_count() == 0 {
                                        self.chat_deltas.remove(&key);
                                    } else {
                                        let _ = tx.send(delta.clone());
                                    }
                                }
                            } else if let RemoteEvent::BotDetailChanged { ref bot_id } = *event {
                                let epoch = self
                                    .bot_detail_epochs
                                    .entry((host_id.clone(), bot_id.clone()))
                                    .or_insert(0);
                                *epoch = epoch.wrapping_add(1);
                                self.publish_snapshot();

                                continue;
                            }

                            self.step_catalog(CatalogSyncInput::IncomingEvent { host_id, event });
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            self.step_catalog(CatalogSyncInput::EventBusLagged);
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }

                lan_changed = wait_browser_changed(&mut browser_rx), if browser_rx.is_some() => {
                    if lan_changed
                        && let Some(rx) = browser_rx.as_mut()
                    {
                        self.apply_discovered_lan(rx.borrow_and_update().clone());
                        self.publish_snapshot();
                    }
                }

                _ = discovery_tick.tick(), if self.discovery_polling_active => {
                    if let Some(browser) = self.lan_browser.as_ref() {
                        browser.trigger_scan();
                    }
                    self.spawn_relay_discovery();
                }
            }
        }

        if let Some(task) = self.outgoing_pairing_task.take() {
            task.abort();
        }

        for (_, client) in self.clients.drain() {
            client.shutdown();
        }

        if let Some(browser) = self.lan_browser.take() {
            browser.shutdown().await;
        }
    }

    async fn handle_command(&mut self, cmd: PeerActorCommand) {
        match cmd {
            PeerActorCommand::PairWithUri { uri, reply } => {
                self.spawn_pair_with_uri(uri, reply);
            }
            PeerActorCommand::PairDiscoveredPeer { host_id, reply } => {
                self.spawn_pair_discovered_peer(host_id, reply);
            }
            PeerActorCommand::CancelOutgoingPairing => {
                if let Some(task) = self.outgoing_pairing_task.take() {
                    task.abort();
                }

                self.outgoing_pairing_generation = self.outgoing_pairing_generation.wrapping_add(1);

                if self.outgoing_pairing.take().is_some() {
                    self.publish_snapshot();
                }
            }
            PeerActorCommand::OutgoingPairingFinished { generation } => {
                if generation == self.outgoing_pairing_generation {
                    self.outgoing_pairing_task = None;
                    if self.outgoing_pairing.take().is_some() {
                        self.publish_snapshot();
                    }
                }
            }
            PeerActorCommand::PairCompleted {
                outcome,
                mutual_inbound_saved,
                reply,
            } => {
                if mutual_inbound_saved {
                    self.inbound_ids
                        .insert(outcome.outbound_host.host_id.clone());
                }

                self.ensure_client_spawned(&outcome.outbound_host);
                self.publish_snapshot();
                let _ = reply.send(Ok(*outcome));
            }
            PeerActorCommand::RefreshDiscovery => {
                if let Some(browser) = self.lan_browser.as_ref() {
                    browser.trigger_scan();
                }
                self.spawn_relay_discovery();
            }
            PeerActorCommand::SetDiscoveryPolling { active } => {
                if self.discovery_polling_active != active {
                    self.discovery_polling_active = active;

                    if active {
                        if let Some(browser) = self.lan_browser.as_ref() {
                            browser.trigger_scan();
                        }
                        self.spawn_relay_discovery();
                    }
                }
            }
            PeerActorCommand::RelayDiscoveryCompleted { generation, hosts } => {
                if generation == self.discovery_generation {
                    self.apply_discovered_relay(hosts);
                    self.publish_snapshot();
                }
            }
            PeerActorCommand::ForgetPeer { host_id, reply } => {
                if let Some(client) = self.clients.remove(&host_id) {
                    client.shutdown();
                }

                self.step_catalog(CatalogSyncInput::ForgetHost {
                    host_id: host_id.clone(),
                });
                let res = self.store.remove_async(host_id).await;
                self.publish_snapshot();
                let _ = reply.send(res);
            }
            PeerActorCommand::RetryPeer { host_id } => {
                if let Some(client) = self.clients.get(&host_id) {
                    client.retry_now();
                }
            }
            PeerActorCommand::RefreshPeer { host_id } => {
                self.step_catalog(CatalogSyncInput::UserRefreshHost { host_id });
            }
            PeerActorCommand::Request {
                host_id,
                command,
                reply,
            } => {
                let local_id = self.host_service.host_id();
                let client = self.clients.get(&host_id).cloned();
                let outbound_online = client
                    .as_ref()
                    .is_some_and(|c| matches!(c.state(), HostConnectionState::Online { .. }));
                let has_duplex = self.host_service.has_duplex_channel(&host_id);
                let prefer_duplex = has_duplex
                    && (!outbound_online || !duplex_tie_break_keeps_outbound(&local_id, &host_id));

                if prefer_duplex {
                    let host_svc = self.host_service.clone();

                    tokio::spawn(async move {
                        let res = host_svc.request_duplex_peer(&host_id, *command).await;
                        let _ = reply.send(res);
                    });

                    return;
                }

                let Some(client) = client else {
                    let _ = reply.send(Err(RemoteTransportError::Config(
                        "Remote computer is not paired".into(),
                    )));
                    return;
                };

                tokio::spawn(async move {
                    let res = client.request(*command).await;
                    let _ = reply.send(res);
                });
            }
            PeerActorCommand::SubscribeChatDeltas {
                host_id,
                chat_id,
                reply,
            } => {
                let key = (host_id, chat_id);

                let rx = self
                    .chat_deltas
                    .entry(key)
                    .or_insert_with(|| broadcast::channel(CHAT_DELTA_BUS_CAP).0)
                    .subscribe();
                let _ = reply.send(rx);
            }
            PeerActorCommand::DetachChat { host_id, chat_id } => {
                let key = (host_id.clone(), chat_id.clone());

                if self
                    .chat_deltas
                    .get(&key)
                    .is_some_and(|tx| tx.receiver_count() == 0)
                {
                    self.chat_deltas.remove(&key);
                }

                if let Some(client) = self.clients.get(&host_id).cloned()
                    && client.state().is_online()
                {
                    tokio::spawn(async move {
                        let _ = client.request(RemoteCommand::ChatDetach { chat_id }).await;
                    });
                }
            }
            PeerActorCommand::CatalogInput(input) => {
                self.step_catalog(input);
            }
            PeerActorCommand::Shutdown => {}
        }
    }

    fn spawn_pair_with_uri(
        &self,
        uri: String,
        reply: oneshot::Sender<Result<MutualPairingOutcome, RemoteTransportError>>,
    ) {
        let host_service = self.host_service.clone();
        let store = Arc::clone(&self.store);
        let identity = self.identity.clone();
        let cmd_tx = self.cmd_tx.clone();

        tokio::spawn(async move {
            let host_offer = host_service.build_host_offer().await;
            let device_key = host_service.device_key();

            let outcome =
                match pair_mutual_with_uri(&device_key, &identity, Some(host_offer), &uri).await {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                };

            finalize_mutual_pairing(host_service, store, cmd_tx, outcome, reply).await;
        });
    }

    fn spawn_pair_discovered_peer(
        &mut self,
        host_id: DeviceId,
        reply: oneshot::Sender<Result<MutualPairingOutcome, RemoteTransportError>>,
    ) {
        if host_id == self.host_service.host_id() {
            let _ = reply.send(Err(RemoteTransportError::Config(
                "cannot pair with this computer".into(),
            )));
            return;
        }

        let lan_entry = self.discovered_lan.get(&host_id).cloned();
        let relay_entry = self.discovered_relay.get(&host_id).cloned();

        if lan_entry.is_none() && relay_entry.is_none() {
            let _ = reply.send(Err(RemoteTransportError::HostOffline));
            return;
        }

        if let Some(prev) = self.outgoing_pairing_task.take() {
            prev.abort();
        }

        self.outgoing_pairing_generation = self.outgoing_pairing_generation.wrapping_add(1);
        let generation = self.outgoing_pairing_generation;

        let host_name = lan_entry
            .as_ref()
            .map(|e| e.name.clone())
            .or_else(|| relay_entry.as_ref().and_then(|e| e.name.clone()))
            .unwrap_or_else(|| format!("Computer {}", host_id.as_str()));

        self.outgoing_pairing = Some(OutgoingDirectPairingState {
            host_id: host_id.clone(),
            host_name,
        });

        self.publish_snapshot();

        let host_service = self.host_service.clone();
        let store = Arc::clone(&self.store);
        let identity = self.identity.clone();
        let cmd_tx = self.cmd_tx.clone();
        let lan_addresses = lan_entry.map(|e| e.lan_addresses).unwrap_or_default();
        let discovered_relay_url = relay_entry.map(|e| e.relay_url);

        let handle = tokio::spawn(async move {
            let host_offer = host_service.build_host_offer().await;
            let device_key = host_service.device_key();
            let configured_relay = host_service.configured_relay_hint().await;

            let relay_hint = match (discovered_relay_url, configured_relay) {
                (Some(preferred_url), Some(mut hint)) => {
                    if hint.url != preferred_url {
                        let mut fallbacks = Vec::with_capacity(hint.fallback_urls.len() + 1);
                        fallbacks.push(hint.url);

                        for url in hint.fallback_urls {
                            if url != preferred_url {
                                fallbacks.push(url);
                            }
                        }

                        hint.url = preferred_url;
                        hint.fallback_urls = fallbacks;
                    }

                    Some(hint)
                }
                (None, Some(hint)) => Some(hint),
                _ => None,
            };

            let target = DirectPairTarget {
                host_id,
                lan_addresses,
                relay: relay_hint,
            };

            let result = pair_direct_mutual(&device_key, &identity, host_offer, &target).await;

            let _ = cmd_tx
                .send(PeerActorCommand::OutgoingPairingFinished { generation })
                .await;

            match result {
                Ok(outcome) => {
                    finalize_mutual_pairing(host_service, store, cmd_tx, outcome, reply).await;
                }
                Err(err) => {
                    let _ = reply.send(Err(err));
                }
            }
        });

        self.outgoing_pairing_task = Some(handle);
    }

    fn spawn_relay_discovery(&mut self) {
        self.discovery_generation = self.discovery_generation.wrapping_add(1);
        let generation = self.discovery_generation;
        let host_service = self.host_service.clone();
        let http = self.http_client.clone();
        let cmd_tx = self.cmd_tx.clone();

        tokio::spawn(async move {
            let Some(hint) = host_service.configured_relay_hint().await else {
                let _ = cmd_tx
                    .send(PeerActorCommand::RelayDiscoveryCompleted {
                        generation,
                        hosts: Vec::new(),
                    })
                    .await;

                return;
            };

            let mut urls = Vec::with_capacity(1 + hint.fallback_urls.len());
            urls.push(hint.url);

            for url in hint.fallback_urls {
                if !urls.iter().any(|existing| existing == &url) {
                    urls.push(url);
                }
            }

            let mut collected: HashMap<DeviceId, RelayOnlineHost> = HashMap::new();

            for url in urls {
                match fetch_relay_online_hosts(&http, &url, &hint.access_key).await {
                    Ok(list) => {
                        for entry in list {
                            collected.entry(entry.host_id.clone()).or_insert(entry);
                        }
                    }
                    Err(err) => {
                        debug!(relay_url = %url, error = %err, "relay host discovery request failed");
                    }
                }
            }

            let _ = cmd_tx
                .send(PeerActorCommand::RelayDiscoveryCompleted {
                    generation,
                    hosts: collected.into_values().collect(),
                })
                .await;
        });
    }

    fn apply_discovered_relay(&mut self, hosts: Vec<RelayOnlineHost>) {
        let local_id = self.host_service.host_id();

        self.discovered_relay = hosts
            .into_iter()
            .filter(|entry| entry.host_id != local_id)
            .map(|entry| (entry.host_id.clone(), entry))
            .collect();

        // Nudge any already-paired peer that just appeared online on Relay so it reconnects
        // immediately instead of waiting out its backoff timer.
        for host_id in self.discovered_relay.keys() {
            if let Some(client) = self.clients.get(host_id)
                && !client.state().is_online()
            {
                client.retry_now();
            }
        }
    }

    fn ensure_client_spawned(&mut self, record: &PairedHostRecord) {
        if record.host_id == self.host_service.host_id() {
            return;
        }

        if let Some(existing) = self.clients.get(&record.host_id) {
            existing.retry_now();
            return;
        }

        let client = RemoteHostClient::spawn(
            record.host_id.clone(),
            self.host_service.device_key(),
            self.identity.clone(),
            Arc::clone(&self.store),
            NetworkPreference::Auto,
            self.events_tx.clone(),
        );
        client.set_relay_quic_mux_pool(Some(self.quic_mux_pool.clone()));
        client.set_relay_ws_mux_pool(Some(self.ws_mux_pool.clone()));
        client.set_duplex_host(Some(self.host_service.clone()));

        if let Some(lan) = self.discovered_lan.get(&record.host_id) {
            client.update_discovered_lan_addresses(lan.lan_addresses.clone());
        }

        self.clients.insert(record.host_id.clone(), client);
        self.step_catalog(CatalogSyncInput::RegisterHost {
            host_id: record.host_id.clone(),
        });
    }

    fn apply_discovered_lan(&mut self, discovered: HashMap<DeviceId, DiscoveredLanHost>) {
        let local_id = self.host_service.host_id();
        self.discovered_lan = discovered
            .into_iter()
            .filter(|(id, _)| *id != local_id)
            .collect();

        for (host_id, client) in &self.clients {
            let addrs = self
                .discovered_lan
                .get(host_id)
                .map(|entry| entry.lan_addresses.clone())
                .unwrap_or_default();
            client.update_discovered_lan_addresses(addrs);
        }
    }

    fn step_catalog(&mut self, input: CatalogSyncInput) {
        let effects = self.catalog.step(input);
        let mut should_publish = false;

        for effect in effects {
            match effect {
                CatalogSyncEffect::ReadHostCache { host_id } => {
                    let tx = self.cmd_tx.clone();

                    let _ = tx.try_send(PeerActorCommand::CatalogInput(
                        CatalogSyncInput::CacheLoaded {
                            host_id,
                            cached: None,
                        },
                    ));
                }
                CatalogSyncEffect::WriteHostCache { .. }
                | CatalogSyncEffect::EvictHostCache { .. }
                | CatalogSyncEffect::EvictChatCache { .. } => {}
                CatalogSyncEffect::ScheduleHostReadyFallback {
                    host_id,
                    generation,
                    delay_ms,
                } => {
                    let tx = self.cmd_tx.clone();

                    tokio::spawn(async move {
                        sleep(Duration::from_millis(delay_ms)).await;

                        let _ = tx
                            .send(PeerActorCommand::CatalogInput(
                                CatalogSyncInput::HostReadyFallbackTimerFired {
                                    host_id,
                                    generation,
                                },
                            ))
                            .await;
                    });
                }
                CatalogSyncEffect::SendRpc {
                    req_id,
                    host_id,
                    command,
                } => {
                    let Some(client) = self.clients.get(&host_id).cloned() else {
                        continue;
                    };

                    let tx = self.cmd_tx.clone();
                    let local_id = self.host_service.host_id();
                    let host_svc = self.host_service.clone();
                    let prefer_duplex = host_svc.has_duplex_channel(&host_id)
                        && (!matches!(client.state(), HostConnectionState::Online { .. })
                            || !duplex_tie_break_keeps_outbound(&local_id, &host_id));

                    tokio::spawn(async move {
                        let cmd = *command;
                        let is_host_info = matches!(cmd, RemoteCommand::HostInfo);

                        let raw = if prefer_duplex {
                            host_svc.request_duplex_peer(&host_id, cmd).await
                        } else {
                            client.request(cmd).await
                        };

                        if is_host_info {
                            let result: SyncRpcResult<Box<RemoteHostInfo>> = match raw {
                                Ok(val) => match serde_json::from_value::<RemoteHostInfo>(val) {
                                    Ok(info) => SyncRpcResult::Ok {
                                        data: Box::new(info),
                                    },
                                    Err(err) => SyncRpcResult::Err {
                                        error: SyncRpcError {
                                            message: err.to_string(),
                                            channel_closed: false,
                                        },
                                    },
                                },
                                Err(err) => SyncRpcResult::Err {
                                    error: map_transport_sync_error(&err),
                                },
                            };

                            let _ = tx
                                .send(PeerActorCommand::CatalogInput(
                                    CatalogSyncInput::HostInfoResponse {
                                        host_id,
                                        req_id,
                                        result,
                                    },
                                ))
                                .await;
                        }
                    });
                }
                CatalogSyncEffect::RetryConnection { host_id } => {
                    if let Some(client) = self.clients.get(&host_id) {
                        client.retry_now();
                    }
                }
                CatalogSyncEffect::EmitCatalogChanged { .. } => {
                    should_publish = true;
                }
            }
        }

        if should_publish {
            self.publish_snapshot();
        }
    }

    async fn refresh_inbound_ids(&mut self) {
        match self.db.read(|db| db.list_remote_paired_devices()).await {
            Ok(list) => {
                self.inbound_ids = list.into_iter().map(|d| d.device_id).collect();
            }
            Err(err) => {
                debug!(error = %err, "failed refreshing inbound paired device ids");
            }
        }
    }

    fn publish_snapshot(&self) {
        let records = self.store.list();
        let mut host_names = HashMap::with_capacity(records.len());
        let mut peers = Vec::with_capacity(records.len());

        for record in records {
            host_names.insert(record.host_id.clone(), record.host_name.clone());
            let entry = self.catalog.host(&record.host_id);

            let connection_state = self
                .clients
                .get(&record.host_id)
                .map(RemoteHostClient::state)
                .unwrap_or(HostConnectionState::Disconnected);

            let connection_epoch = self
                .connection_epochs
                .get(&record.host_id)
                .copied()
                .unwrap_or(0);

            peers.push(DesktopRemotePeerEntry {
                is_mutual: self.inbound_ids.contains(&record.host_id),
                host_id: record.host_id.clone(),
                host_name: record.host_name,
                platform: record.platform,
                app_version: record.app_version,
                connection_state,
                connection_epoch,
                syncing: entry.is_some_and(|e| e.is_syncing()),
                lan_addresses: record.lan_addresses,
                has_relay: record.relay.is_some(),
                workspaces: entry.map(|e| e.workspaces.clone()).unwrap_or_default(),
                providers: entry.map(|e| e.providers.clone()).unwrap_or_default(),
                chats: entry.map(|e| e.chats.clone()).unwrap_or_default(),
                bots_enabled: entry.is_some_and(|e| e.bots_enabled),
                bots: entry.map(|e| e.bots.clone()).unwrap_or_default(),
            });
        }

        peers.sort_by(|a, b| {
            a.host_name
                .cmp(&b.host_name)
                .then(a.host_id.cmp(&b.host_id))
        });

        let feed: Vec<DesktopMergedFeedItem> = self
            .catalog
            .merged_feed(&host_names)
            .into_iter()
            .map(|item| DesktopMergedFeedItem {
                host_id: item.host_id.clone(),
                host_name: item.host_name.to_string(),
                entry: item.entry.clone(),
            })
            .collect();

        let paired_ids: HashSet<DeviceId> = peers.iter().map(|p| p.host_id.clone()).collect();
        let mut discovered_map: HashMap<DeviceId, DesktopDiscoveredPeerEntry> = HashMap::new();

        for lan in self.discovered_lan.values() {
            if paired_ids.contains(&lan.host_id) {
                continue;
            }

            discovered_map.insert(
                lan.host_id.clone(),
                DesktopDiscoveredPeerEntry {
                    host_id: lan.host_id.clone(),
                    name: lan.name.clone(),
                    platform: None,
                    via_lan: true,
                    lan_addresses: lan.lan_addresses.clone(),
                    via_relay: false,
                    relay_url: None,
                },
            );
        }

        for relay in self.discovered_relay.values() {
            if paired_ids.contains(&relay.host_id) {
                continue;
            }

            discovered_map
                .entry(relay.host_id.clone())
                .and_modify(|entry| {
                    entry.via_relay = true;
                    entry.relay_url = Some(relay.relay_url.clone());

                    if entry.platform.is_none() {
                        entry.platform = relay.platform;
                    }

                    if let Some(ref name) = relay.name
                        && entry.name.starts_with("NiuMaDev-")
                    {
                        entry.name = name.clone();
                    }
                })
                .or_insert_with(|| DesktopDiscoveredPeerEntry {
                    host_id: relay.host_id.clone(),
                    name: relay
                        .name
                        .clone()
                        .unwrap_or_else(|| format!("Computer {}", relay.host_id.as_str())),
                    platform: relay.platform,
                    via_lan: false,
                    lan_addresses: Vec::new(),
                    via_relay: true,
                    relay_url: Some(relay.relay_url.clone()),
                });
        }

        let mut discovered_peers: Vec<DesktopDiscoveredPeerEntry> =
            discovered_map.into_values().collect();
        discovered_peers.sort_by(|a, b| a.name.cmp(&b.name).then(a.host_id.cmp(&b.host_id)));

        let next = DesktopRemotePeersSnapshot {
            peers,
            feed,
            discovered_peers,
            outgoing_pairing: self.outgoing_pairing.clone(),
            inbound: self.inbound_snapshot.clone(),
            bot_detail_epochs: self.bot_detail_epochs.clone(),
        };

        self.snapshot_tx.send_if_modified(|current| {
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        });
    }
}

async fn finalize_mutual_pairing(
    host_service: RemoteHostService,
    store: Arc<PairedHostStore>,
    cmd_tx: mpsc::Sender<PeerActorCommand>,
    outcome: MutualPairingOutcome,
    reply: oneshot::Sender<Result<MutualPairingOutcome, RemoteTransportError>>,
) {
    if let Err(err) = store.upsert_async(outcome.outbound_host.clone()).await {
        let _ = reply.send(Err(err));
        return;
    }

    let mut mutual_inbound_saved = false;

    if outcome.mutual_accepted {
        if let Err(err) = host_service
            .register_mutual_inbound_peer(&outcome.host_public_key, &outcome.host_hello, now_ms())
            .await
        {
            warn!(
                host = %outcome.outbound_host.host_id.as_str(),
                error = %err,
                "failed persisting mutual inbound peer record"
            );
        } else {
            mutual_inbound_saved = true;
        }
    }

    if let Err(err) = cmd_tx
        .send(PeerActorCommand::PairCompleted {
            outcome: Box::new(outcome),
            mutual_inbound_saved,
            reply,
        })
        .await
        && let PeerActorCommand::PairCompleted { outcome, reply, .. } = err.0
    {
        let _ = reply.send(Ok(*outcome));
    }
}

async fn wait_browser_changed(
    rx: &mut Option<watch::Receiver<HashMap<DeviceId, DiscoveredLanHost>>>,
) -> bool {
    match rx {
        Some(rx) => rx.changed().await.is_ok(),
        None => pending().await,
    }
}

fn map_transport_sync_error(err: &RemoteTransportError) -> SyncRpcError {
    SyncRpcError {
        message: err.to_string(),
        channel_closed: matches!(err, RemoteTransportError::ChannelClosed(_)),
    }
}

fn current_desktop_platform() -> RemoteDevicePlatform {
    match current_os_tag() {
        "macos" => RemoteDevicePlatform::Macos,
        "windows" => RemoteDevicePlatform::Windows,
        "linux" => RemoteDevicePlatform::Linux,
        _ => RemoteDevicePlatform::Other,
    }
}

impl RemoteDelegationBackend for DesktopRemoteClientManager {
    fn list_peers(&self) -> Vec<RemoteDelegationPeerInfo> {
        let snap = self.snapshot();

        snap.peers
            .into_iter()
            .map(|peer| {
                let (online, connection_path) = match peer.connection_state {
                    HostConnectionState::Online {
                        path: RemoteConnectionPath::Lan,
                    } => (true, "lan".to_string()),
                    HostConnectionState::Online {
                        path: RemoteConnectionPath::Relay,
                    } => (true, "relay".to_string()),
                    HostConnectionState::Online {
                        path: RemoteConnectionPath::Offline,
                    } => (false, "offline".to_string()),
                    HostConnectionState::Connecting | HostConnectionState::Reconnecting => {
                        (false, "connecting".to_string())
                    }
                    HostConnectionState::Offline => (false, "offline".to_string()),
                    HostConnectionState::Refused => (false, "refused".to_string()),
                    HostConnectionState::VersionMismatch { .. } => {
                        (false, "version_mismatch".to_string())
                    }
                    HostConnectionState::Unreachable { .. } => (false, "unreachable".to_string()),
                    HostConnectionState::Disconnected => (false, "disconnected".to_string()),
                };

                RemoteDelegationPeerInfo {
                    host_id: peer.host_id,
                    host_name: peer.host_name,
                    platform: peer.platform,
                    online,
                    connection_path,
                    workspaces: peer
                        .workspaces
                        .into_iter()
                        .map(|ws| RemoteDelegationWorkspaceRef {
                            id: ws.id,
                            name: ws.name,
                            git_branch: ws.git_branch,
                        })
                        .collect(),
                    providers: peer
                        .providers
                        .into_iter()
                        .map(|p| RemoteDelegationProviderRef {
                            id: p.id,
                            name: p.name,
                            enabled: p.enabled,
                        })
                        .collect(),
                }
            })
            .collect()
    }

    fn request(
        &self,
        host_id: DeviceId,
        command: RemoteCommand,
    ) -> BoxFuture<'_, Result<Value, RemoteTransportError>> {
        Box::pin(async move { DesktopRemoteClientManager::request(self, host_id, command).await })
    }
}
