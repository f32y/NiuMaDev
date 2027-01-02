//! Sans-I/O multi-host catalog and Task Feed sync engine.

use std::collections::HashMap;

use nmd_base::id::{ChatId, DeviceId, ProviderId, WorkspaceId};
use nmd_base::utils::is_false;
use nmd_protocol::chat::classify_chat_feed_bucket;
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::workspace::ChatLifecycle;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::protocol::{
    RemoteBotSummary, RemoteCatalogCursor, RemoteChatSummary, RemoteCommand, RemoteEvent,
    RemoteFeedBlocker, RemoteFeedEntry, RemoteHostDelta, RemoteHostInfo, RemoteProviderSummary,
    RemoteWorkspaceSummary,
};
use crate::sync::connection::HOST_READY_FALLBACK_DELAY_MS;
use crate::sync::{
    ClientConnectionState, MergedFeedEntry, SyncRpcError, SyncRpcResult, is_remote_visible_chat,
    merge_and_sort_feed_entries,
};

/// Derives Task Feed entries locally from synced workspaces, providers, and chats.
pub fn derive_feed_entries(
    workspaces: &[RemoteWorkspaceSummary],
    providers: &[RemoteProviderSummary],
    chats: &[RemoteChatSummary],
) -> Vec<RemoteFeedEntry> {
    let ws_names: HashMap<&WorkspaceId, &str> = workspaces
        .iter()
        .map(|ws| (&ws.id, ws.name.as_str()))
        .collect();
    let prov_names: HashMap<&ProviderId, &str> =
        providers.iter().map(|p| (&p.id, p.name.as_str())).collect();

    let mut entries = Vec::new();

    for chat in chats {
        if !is_remote_visible_chat(chat) || chat.lifecycle != ChatLifecycle::Open {
            continue;
        }

        let blocker = chat.blocker.clone();

        let has_explicit_blocker = matches!(
            blocker,
            Some(
                RemoteFeedBlocker::Permission { .. }
                    | RemoteFeedBlocker::Question { .. }
                    | RemoteFeedBlocker::UrlElicitation { .. }
            )
        ) || chat.has_pending_permission
            || chat.has_pending_question
            || chat.has_pending_url_elicitation;

        let bucket = classify_chat_feed_bucket(
            chat.phase,
            chat.is_hibernated,
            has_explicit_blocker,
            chat.active_subagent_count as usize,
            chat.active_bg_task_count as usize,
            chat.has_artifact_review
                || matches!(blocker, Some(RemoteFeedBlocker::ArtifactReview { .. })),
            chat.has_unread,
        );

        let workspace_name = ws_names
            .get(&chat.workspace_id)
            .copied()
            .unwrap_or("Workspace")
            .to_string();

        let provider_name = prov_names
            .get(&chat.provider_id)
            .copied()
            .unwrap_or(chat.provider_id.as_str())
            .to_string();

        entries.push(RemoteFeedEntry {
            chat: chat.clone(),
            workspace_name,
            provider_name,
            bucket,
            blocker,
        });
    }

    entries.sort_by(|a, b| {
        a.bucket
            .sort_rank()
            .cmp(&b.bucket.sort_rank())
            .then_with(|| b.chat.updated_at_ms.cmp(&a.chat.updated_at_ms))
    });

    entries
}

/// Serializable snapshot of one host's cached catalog and feed for local persistence.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CachedHostCatalog {
    pub workspaces: Vec<RemoteWorkspaceSummary>,
    pub providers: Vec<RemoteProviderSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_quotas: Vec<ProviderQuotaSnapshot>,
    pub chats: Vec<RemoteChatSummary>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more_chats: bool,
    pub feed: Vec<RemoteFeedEntry>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bots_enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bots: Vec<RemoteBotSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_cursor: Option<RemoteCatalogCursor>,
}

/// Live in-memory catalog state for one paired host.
#[derive(Clone, Debug, Default)]
pub struct HostCatalogEntry {
    pub workspaces: Vec<RemoteWorkspaceSummary>,
    pub providers: Vec<RemoteProviderSummary>,
    pub provider_quotas: Vec<ProviderQuotaSnapshot>,
    pub chats: Vec<RemoteChatSummary>,
    pub has_more_chats: bool,
    pub feed: Vec<RemoteFeedEntry>,
    pub bots_enabled: bool,
    pub bots: Vec<RemoteBotSummary>,
    pub catalog_cursor: Option<RemoteCatalogCursor>,
    pub conn_state: ClientConnectionState,
    pub has_synced: bool,
    pub syncing: bool,
    sync_generation: u64,
    latest_info_req_id: Option<u64>,
}

impl HostCatalogEntry {
    pub fn to_cached_catalog(&self) -> CachedHostCatalog {
        CachedHostCatalog {
            workspaces: self.workspaces.clone(),
            providers: self.providers.clone(),
            provider_quotas: self.provider_quotas.clone(),
            chats: self.chats.clone(),
            has_more_chats: self.has_more_chats,
            feed: self.feed.clone(),
            bots_enabled: self.bots_enabled,
            bots: self.bots.clone(),
            catalog_cursor: self.catalog_cursor.clone(),
        }
    }

    pub fn is_syncing(&self) -> bool {
        self.conn_state.is_online() && (self.syncing || !self.has_synced)
    }

    fn rebuild_feed(&mut self) -> bool {
        let next = derive_feed_entries(&self.workspaces, &self.providers, &self.chats);

        if self.feed == next {
            return false;
        }

        self.feed = next;
        true
    }
}

/// Inputs driving [`HostCatalogSyncEngine::step`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogSyncInput {
    #[serde(rename_all = "camelCase")]
    RegisterHost {
        host_id: DeviceId,
    },
    #[serde(rename_all = "camelCase")]
    CacheLoaded {
        host_id: DeviceId,
        cached: Option<Box<CachedHostCatalog>>,
    },
    #[serde(rename_all = "camelCase")]
    ConnectionStateChanged {
        host_id: DeviceId,
        state: ClientConnectionState,
    },
    #[serde(rename_all = "camelCase")]
    SessionResumed {
        host_id: DeviceId,
    },
    #[serde(rename_all = "camelCase")]
    HostReadyFallbackTimerFired {
        host_id: DeviceId,
        generation: u64,
    },
    #[serde(rename_all = "camelCase")]
    IncomingEvent {
        host_id: DeviceId,
        event: Box<RemoteEvent>,
    },
    #[serde(rename_all = "camelCase")]
    HostInfoResponse {
        host_id: DeviceId,
        req_id: u64,
        result: SyncRpcResult<Box<RemoteHostInfo>>,
    },
    #[serde(rename_all = "camelCase")]
    UserRefreshHost {
        host_id: DeviceId,
    },
    #[serde(rename_all = "camelCase")]
    UserRefreshFeed {
        host_id: DeviceId,
    },
    #[serde(rename_all = "camelCase")]
    UpsertChatSummary {
        host_id: DeviceId,
        summary: Box<RemoteChatSummary>,
    },
    #[serde(rename_all = "camelCase")]
    AppendChatsPage {
        host_id: DeviceId,
        chats: Vec<RemoteChatSummary>,
        has_more: bool,
    },
    #[serde(rename_all = "camelCase")]
    DeleteChatLocal {
        host_id: DeviceId,
        chat_id: ChatId,
    },
    #[serde(rename_all = "camelCase")]
    UpdateProviderQuotas {
        host_id: DeviceId,
        quotas: Vec<ProviderQuotaSnapshot>,
    },
    #[serde(rename_all = "camelCase")]
    ForgetHost {
        host_id: DeviceId,
    },
    EventBusLagged,
}

/// Effects emitted by [`HostCatalogSyncEngine::step`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogSyncEffect {
    #[serde(rename_all = "camelCase")]
    ReadHostCache { host_id: DeviceId },
    #[serde(rename_all = "camelCase")]
    WriteHostCache {
        host_id: DeviceId,
        snapshot: Box<CachedHostCatalog>,
    },
    #[serde(rename_all = "camelCase")]
    EvictHostCache { host_id: DeviceId },
    #[serde(rename_all = "camelCase")]
    EvictChatCache { host_id: DeviceId, chat_id: ChatId },
    #[serde(rename_all = "camelCase")]
    ScheduleHostReadyFallback {
        host_id: DeviceId,
        generation: u64,
        delay_ms: u64,
    },
    #[serde(rename_all = "camelCase")]
    SendRpc {
        req_id: u64,
        host_id: DeviceId,
        command: Box<RemoteCommand>,
    },
    #[serde(rename_all = "camelCase")]
    RetryConnection { host_id: DeviceId },
    #[serde(rename_all = "camelCase")]
    EmitCatalogChanged {
        host_id: Option<DeviceId>,
        hosts_changed: bool,
        host_data_changed: bool,
        feed_changed: bool,
    },
}

/// Sans-I/O multi-host catalog and Task Feed state machine.
#[derive(Clone, Debug, Default)]
pub struct HostCatalogSyncEngine {
    hosts: HashMap<DeviceId, HostCatalogEntry>,
    next_req_id: u64,
}

impl HostCatalogSyncEngine {
    pub fn new() -> Self {
        Self {
            hosts: HashMap::new(),
            next_req_id: 1,
        }
    }

    pub fn host(&self, host_id: &DeviceId) -> Option<&HostCatalogEntry> {
        self.hosts.get(host_id)
    }

    pub fn hosts(&self) -> &HashMap<DeviceId, HostCatalogEntry> {
        &self.hosts
    }

    pub fn catalog_cursor(&self, host_id: &DeviceId) -> Option<&RemoteCatalogCursor> {
        self.hosts
            .get(host_id)
            .and_then(|entry| entry.catalog_cursor.as_ref())
    }

    pub fn oldest_chat_updated_at_ms(&self, host_id: &DeviceId) -> Option<u64> {
        self.hosts
            .get(host_id)
            .and_then(|entry| entry.chats.iter().map(|c| c.updated_at_ms).min())
    }

    pub fn is_host_syncing(&self, host_id: &DeviceId) -> bool {
        self.hosts
            .get(host_id)
            .is_some_and(HostCatalogEntry::is_syncing)
    }

    pub fn is_chat_hibernated(&self, host_id: &DeviceId, chat_id: &ChatId) -> bool {
        self.hosts
            .get(host_id)
            .and_then(|entry| entry.chats.iter().find(|c| c.chat_id == *chat_id))
            .is_some_and(|summary| summary.is_hibernated)
    }

    pub fn merged_feed<'a>(
        &'a self,
        host_names: &'a HashMap<DeviceId, String>,
    ) -> Vec<MergedFeedEntry<'a>> {
        let sources = self.hosts.iter().map(|(host_id, entry)| {
            let name = host_names
                .get(host_id)
                .map(String::as_str)
                .unwrap_or(host_id.as_str());
            (host_id, name, entry.feed.as_slice())
        });

        merge_and_sort_feed_entries(sources)
    }

    pub fn step(&mut self, input: CatalogSyncInput) -> Vec<CatalogSyncEffect> {
        let mut effects = Vec::new();

        match input {
            CatalogSyncInput::RegisterHost { host_id } => {
                self.hosts.entry(host_id.clone()).or_default();
                effects.push(CatalogSyncEffect::ReadHostCache { host_id });
            }
            CatalogSyncInput::CacheLoaded { host_id, cached } => {
                let Some(entry) = self.hosts.get_mut(&host_id) else {
                    return effects;
                };

                if entry.has_synced {
                    return effects;
                }

                if let Some(cached) = cached {
                    entry.workspaces = cached.workspaces;
                    entry.providers = cached.providers;
                    entry.provider_quotas = cached.provider_quotas;

                    entry.chats = cached
                        .chats
                        .into_iter()
                        .filter(is_remote_visible_chat)
                        .collect();

                    entry.has_more_chats = cached.has_more_chats;

                    entry.bots_enabled = cached.bots_enabled;
                    entry.bots = cached.bots;
                    entry.catalog_cursor = cached.catalog_cursor;
                    entry.feed =
                        derive_feed_entries(&entry.workspaces, &entry.providers, &entry.chats);

                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id),
                        hosts_changed: entry.bots_enabled,
                        host_data_changed: true,
                        feed_changed: true,
                    });
                }
            }
            CatalogSyncInput::ConnectionStateChanged { host_id, state } => {
                let entry = self.hosts.entry(host_id.clone()).or_default();
                entry.conn_state = state;

                if entry.conn_state.is_online() {
                    entry.syncing = true;
                    entry.sync_generation = entry.sync_generation.wrapping_add(1);
                    let generation = entry.sync_generation;

                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id.clone()),
                        hosts_changed: true,
                        host_data_changed: false,
                        feed_changed: false,
                    });

                    effects.push(CatalogSyncEffect::ScheduleHostReadyFallback {
                        host_id,
                        generation,
                        delay_ms: HOST_READY_FALLBACK_DELAY_MS,
                    });
                } else {
                    entry.syncing = false;
                    entry.sync_generation = entry.sync_generation.wrapping_add(1);

                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id),
                        hosts_changed: true,
                        host_data_changed: false,
                        feed_changed: false,
                    });
                }
            }
            CatalogSyncInput::SessionResumed { host_id } => {
                let changed = if let Some(entry) = self.hosts.get_mut(&host_id) {
                    let was_syncing = entry.is_syncing();
                    entry.syncing = false;
                    entry.has_synced = true;
                    entry.sync_generation = entry.sync_generation.wrapping_add(1);
                    was_syncing != entry.is_syncing()
                } else {
                    false
                };

                if changed {
                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id),
                        hosts_changed: true,
                        host_data_changed: false,
                        feed_changed: false,
                    });
                }
            }
            CatalogSyncInput::HostReadyFallbackTimerFired {
                host_id,
                generation,
            } => {
                let should_fetch = self.hosts.get(&host_id).is_some_and(|entry| {
                    entry.conn_state.is_online()
                        && entry.syncing
                        && entry.sync_generation == generation
                });

                if should_fetch {
                    self.emit_host_info_rpc(&host_id, &mut effects);
                }
            }
            CatalogSyncInput::IncomingEvent { host_id, event } => {
                self.handle_incoming_event(host_id, *event, &mut effects);
            }
            CatalogSyncInput::HostInfoResponse {
                host_id,
                req_id,
                result,
            } => {
                self.handle_host_info_response(host_id, req_id, result.into_result(), &mut effects);
            }
            CatalogSyncInput::UserRefreshHost { host_id } => {
                let is_online = self
                    .hosts
                    .get(&host_id)
                    .is_some_and(|entry| entry.conn_state.is_online());

                if is_online {
                    if let Some(entry) = self.hosts.get_mut(&host_id) {
                        entry.syncing = true;
                        entry.sync_generation = entry.sync_generation.wrapping_add(1);
                    }

                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id.clone()),
                        hosts_changed: true,
                        host_data_changed: false,
                        feed_changed: false,
                    });

                    self.emit_host_info_rpc(&host_id, &mut effects);
                } else {
                    effects.push(CatalogSyncEffect::RetryConnection { host_id });
                }
            }
            CatalogSyncInput::UserRefreshFeed { host_id } => {
                if self
                    .hosts
                    .get(&host_id)
                    .is_some_and(|entry| entry.conn_state.is_online())
                {
                    self.emit_host_info_rpc(&host_id, &mut effects);
                }
            }
            CatalogSyncInput::UpsertChatSummary { host_id, summary } => {
                let (changed, feed_changed, snapshot) =
                    self.upsert_chat_summary(&host_id, *summary);

                if changed || feed_changed {
                    effects.push(CatalogSyncEffect::WriteHostCache {
                        host_id: host_id.clone(),
                        snapshot: Box::new(snapshot),
                    });

                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id),
                        hosts_changed: false,
                        host_data_changed: changed,
                        feed_changed,
                    });
                }
            }
            CatalogSyncInput::AppendChatsPage {
                host_id,
                chats,
                has_more,
            } => {
                let entry = self.hosts.entry(host_id.clone()).or_default();
                let mut changed = false;

                for incoming in chats {
                    if let Some(existing) = entry
                        .chats
                        .iter_mut()
                        .find(|chat| chat.chat_id == incoming.chat_id)
                    {
                        if *existing != incoming {
                            *existing = incoming;
                            changed = true;
                        }
                    } else {
                        entry.chats.push(incoming);
                        changed = true;
                    }
                }

                let has_more_changed = entry.has_more_chats != has_more;
                entry.has_more_chats = has_more;
                let feed_changed = entry.rebuild_feed();

                if changed || has_more_changed || feed_changed {
                    let snapshot = entry.to_cached_catalog();

                    effects.push(CatalogSyncEffect::WriteHostCache {
                        host_id: host_id.clone(),
                        snapshot: Box::new(snapshot),
                    });

                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id),
                        hosts_changed: has_more_changed,
                        host_data_changed: changed || has_more_changed,
                        feed_changed,
                    });
                }
            }
            CatalogSyncInput::DeleteChatLocal { host_id, chat_id } => {
                self.remove_chat(&host_id, &chat_id, &mut effects);
            }
            CatalogSyncInput::UpdateProviderQuotas { host_id, quotas } => {
                let entry = self.hosts.entry(host_id.clone()).or_default();
                entry.provider_quotas = quotas;
                let snapshot = entry.to_cached_catalog();

                effects.push(CatalogSyncEffect::WriteHostCache {
                    host_id: host_id.clone(),
                    snapshot: Box::new(snapshot),
                });

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: false,
                    host_data_changed: true,
                    feed_changed: false,
                });
            }
            CatalogSyncInput::ForgetHost { host_id } => {
                self.hosts.remove(&host_id);
                effects.push(CatalogSyncEffect::EvictHostCache {
                    host_id: host_id.clone(),
                });

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: true,
                    host_data_changed: true,
                    feed_changed: true,
                });
            }
            CatalogSyncInput::EventBusLagged => {
                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: None,
                    hosts_changed: true,
                    host_data_changed: false,
                    feed_changed: true,
                });
            }
        }

        effects
    }

    fn alloc_req_id(&mut self) -> u64 {
        let id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);
        id
    }

    fn emit_host_info_rpc(&mut self, host_id: &DeviceId, effects: &mut Vec<CatalogSyncEffect>) {
        let info_req_id = self.alloc_req_id();
        let entry = self.hosts.entry(host_id.clone()).or_default();
        entry.latest_info_req_id = Some(info_req_id);

        effects.push(CatalogSyncEffect::SendRpc {
            req_id: info_req_id,
            host_id: host_id.clone(),
            command: Box::new(RemoteCommand::HostInfo),
        });
    }

    fn apply_host_info(
        &mut self,
        host_id: &DeviceId,
        info: RemoteHostInfo,
    ) -> (bool, CachedHostCatalog) {
        let entry = self.hosts.entry(host_id.clone()).or_default();
        entry.workspaces = info.workspaces;
        entry.providers = info.providers;

        entry.chats = info
            .chats
            .into_iter()
            .filter(is_remote_visible_chat)
            .collect();

        entry.has_more_chats = info.has_more_chats;

        entry.bots_enabled = info.bots_enabled;
        entry.bots = info.bots;
        entry.catalog_cursor = info.catalog_cursor;

        let feed_changed = entry.rebuild_feed();

        entry.has_synced = true;
        entry.syncing = false;
        entry.sync_generation = entry.sync_generation.wrapping_add(1);
        entry.latest_info_req_id = None;

        (feed_changed, entry.to_cached_catalog())
    }

    fn apply_host_delta(
        &mut self,
        host_id: &DeviceId,
        delta: RemoteHostDelta,
    ) -> (bool, bool, bool, CachedHostCatalog) {
        let entry = self.hosts.entry(host_id.clone()).or_default();
        let mut data_changed = false;

        if let Some(workspaces) = delta.workspaces {
            entry.workspaces = workspaces;
            data_changed = true;
        }

        if let Some(providers) = delta.providers {
            entry.providers = providers;
            data_changed = true;
        }

        if let Some(bots_enabled) = delta.bots_enabled {
            if entry.bots_enabled != bots_enabled {
                data_changed = true;
            }
            entry.bots_enabled = bots_enabled;
        }

        if let Some(bots) = delta.bots {
            entry.bots = bots;
            data_changed = true;
        }

        if let Some(chats) = delta.chats {
            if delta.chats_full_replace {
                entry.chats = chats.into_iter().filter(is_remote_visible_chat).collect();
            } else {
                for chat in chats {
                    if !is_remote_visible_chat(&chat) {
                        entry.chats.retain(|c| c.chat_id != chat.chat_id);
                    } else if let Some(existing) =
                        entry.chats.iter_mut().find(|c| c.chat_id == chat.chat_id)
                    {
                        *existing = chat;
                    } else {
                        entry.chats.insert(0, chat);
                    }
                }
            }

            entry.has_more_chats = delta.has_more_chats;
            data_changed = true;
        }

        let cursor_changed = entry.catalog_cursor.as_ref() != Some(&delta.catalog_cursor);
        entry.catalog_cursor = Some(delta.catalog_cursor);
        let feed_changed = entry.rebuild_feed();

        entry.has_synced = true;
        entry.syncing = false;
        entry.sync_generation = entry.sync_generation.wrapping_add(1);
        entry.latest_info_req_id = None;

        (
            data_changed,
            feed_changed,
            cursor_changed,
            entry.to_cached_catalog(),
        )
    }

    fn upsert_chat_summary(
        &mut self,
        host_id: &DeviceId,
        summary: RemoteChatSummary,
    ) -> (bool, bool, CachedHostCatalog) {
        let entry = self.hosts.entry(host_id.clone()).or_default();

        if !is_remote_visible_chat(&summary) {
            let chats_before = entry.chats.len();
            entry.chats.retain(|c| c.chat_id != summary.chat_id);
            let feed_changed = entry.rebuild_feed();

            return (
                entry.chats.len() != chats_before,
                feed_changed,
                entry.to_cached_catalog(),
            );
        }

        if let Some(existing) = entry
            .chats
            .iter_mut()
            .find(|c| c.chat_id == summary.chat_id)
        {
            *existing = summary;
        } else {
            entry.chats.insert(0, summary);
        }

        let feed_changed = entry.rebuild_feed();

        (true, feed_changed, entry.to_cached_catalog())
    }

    fn remove_chat(
        &mut self,
        host_id: &DeviceId,
        chat_id: &ChatId,
        effects: &mut Vec<CatalogSyncEffect>,
    ) {
        let snapshot = if let Some(entry) = self.hosts.get_mut(host_id) {
            entry.chats.retain(|c| c.chat_id != *chat_id);
            entry.feed.retain(|f| f.chat.chat_id != *chat_id);
            Some(entry.to_cached_catalog())
        } else {
            None
        };

        effects.push(CatalogSyncEffect::EvictChatCache {
            host_id: host_id.clone(),
            chat_id: chat_id.clone(),
        });

        if let Some(snapshot) = snapshot {
            effects.push(CatalogSyncEffect::WriteHostCache {
                host_id: host_id.clone(),
                snapshot: Box::new(snapshot),
            });

            effects.push(CatalogSyncEffect::EmitCatalogChanged {
                host_id: Some(host_id.clone()),
                hosts_changed: false,
                host_data_changed: true,
                feed_changed: true,
            });
        }
    }

    fn handle_incoming_event(
        &mut self,
        host_id: DeviceId,
        event: RemoteEvent,
        effects: &mut Vec<CatalogSyncEffect>,
    ) {
        match event {
            RemoteEvent::HostReady { info } => {
                let (feed_changed, snapshot) = self.apply_host_info(&host_id, *info);

                effects.push(CatalogSyncEffect::WriteHostCache {
                    host_id: host_id.clone(),
                    snapshot: Box::new(snapshot),
                });

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: true,
                    host_data_changed: true,
                    feed_changed,
                });
            }
            RemoteEvent::HostDelta { delta } => {
                let (data_changed, feed_changed, cursor_changed, snapshot) =
                    self.apply_host_delta(&host_id, *delta);

                if data_changed || feed_changed || cursor_changed {
                    effects.push(CatalogSyncEffect::WriteHostCache {
                        host_id: host_id.clone(),
                        snapshot: Box::new(snapshot),
                    });
                }

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: true,
                    host_data_changed: data_changed,
                    feed_changed,
                });
            }
            RemoteEvent::HostRenamed { .. } => {
                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: true,
                    host_data_changed: false,
                    feed_changed: false,
                });
            }
            RemoteEvent::WorkspacesChanged { workspaces } => {
                let entry = self.hosts.entry(host_id.clone()).or_default();
                entry.workspaces = workspaces;
                let feed_changed = entry.rebuild_feed();
                let snapshot = entry.to_cached_catalog();

                effects.push(CatalogSyncEffect::WriteHostCache {
                    host_id: host_id.clone(),
                    snapshot: Box::new(snapshot),
                });

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: false,
                    host_data_changed: true,
                    feed_changed,
                });
            }
            RemoteEvent::ProvidersChanged { providers } => {
                let entry = self.hosts.entry(host_id.clone()).or_default();
                entry.providers = providers;
                let feed_changed = entry.rebuild_feed();
                let snapshot = entry.to_cached_catalog();

                effects.push(CatalogSyncEffect::WriteHostCache {
                    host_id: host_id.clone(),
                    snapshot: Box::new(snapshot),
                });

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: false,
                    host_data_changed: true,
                    feed_changed,
                });
            }
            RemoteEvent::ProviderQuotas { quotas } => {
                let entry = self.hosts.entry(host_id.clone()).or_default();
                entry.provider_quotas = quotas;
                let snapshot = entry.to_cached_catalog();

                effects.push(CatalogSyncEffect::WriteHostCache {
                    host_id: host_id.clone(),
                    snapshot: Box::new(snapshot),
                });

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: false,
                    host_data_changed: true,
                    feed_changed: false,
                });
            }
            RemoteEvent::ChatSummaryChanged { summary } => {
                let (changed, feed_changed, snapshot) =
                    self.upsert_chat_summary(&host_id, *summary);

                if changed || feed_changed {
                    effects.push(CatalogSyncEffect::WriteHostCache {
                        host_id: host_id.clone(),
                        snapshot: Box::new(snapshot),
                    });

                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id),
                        hosts_changed: false,
                        host_data_changed: changed,
                        feed_changed,
                    });
                }
            }
            RemoteEvent::ChatDeleted { chat_id } => {
                self.remove_chat(&host_id, &chat_id, effects);
            }
            RemoteEvent::BotsChanged { bots_enabled, bots } => {
                let entry = self.hosts.entry(host_id.clone()).or_default();
                let enabled_changed = entry.bots_enabled != bots_enabled;

                if !enabled_changed && entry.bots == bots {
                    return;
                }

                entry.bots_enabled = bots_enabled;
                entry.bots = bots;
                let snapshot = entry.to_cached_catalog();

                effects.push(CatalogSyncEffect::WriteHostCache {
                    host_id: host_id.clone(),
                    snapshot: Box::new(snapshot),
                });

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: enabled_changed,
                    host_data_changed: true,
                    feed_changed: false,
                });
            }
            _ => {}
        }
    }

    fn handle_host_info_response(
        &mut self,
        host_id: DeviceId,
        req_id: u64,
        result: Result<Box<RemoteHostInfo>, SyncRpcError>,
        effects: &mut Vec<CatalogSyncEffect>,
    ) {
        let is_current = self
            .hosts
            .get(&host_id)
            .is_some_and(|entry| entry.latest_info_req_id == Some(req_id));

        if !is_current {
            return;
        }

        match result {
            Ok(info) => {
                let (feed_changed, snapshot) = self.apply_host_info(&host_id, *info);
                effects.push(CatalogSyncEffect::WriteHostCache {
                    host_id: host_id.clone(),
                    snapshot: Box::new(snapshot),
                });

                effects.push(CatalogSyncEffect::EmitCatalogChanged {
                    host_id: Some(host_id),
                    hosts_changed: true,
                    host_data_changed: true,
                    feed_changed,
                });
            }
            Err(_) => {
                let was_syncing = if let Some(entry) = self.hosts.get_mut(&host_id) {
                    let was = entry.syncing;
                    entry.syncing = false;
                    entry.latest_info_req_id = None;
                    was
                } else {
                    false
                };

                if was_syncing {
                    effects.push(CatalogSyncEffect::EmitCatalogChanged {
                        host_id: Some(host_id),
                        hosts_changed: true,
                        host_data_changed: false,
                        feed_changed: false,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ProviderId, WorkspaceId};
    use nmd_protocol::chat::ChatPhase;
    use nmd_protocol::workspace::{ChatLifecycle, ChatType};

    use super::*;
    use crate::protocol::{RemoteConnectionPath, RemoteDevicePlatform};

    fn make_host_info(host_id: &str, chats: Vec<RemoteChatSummary>) -> RemoteHostInfo {
        RemoteHostInfo {
            host_id: DeviceId::from(host_id),
            host_name: "Studio".to_string(),
            platform: RemoteDevicePlatform::Macos,
            app_version: "4.0.0".to_string(),
            protocol_version: 4,
            lan_addresses: Vec::new(),
            workspaces: Vec::new(),
            providers: Vec::new(),
            chats,
            has_more_chats: false,
            bots_enabled: false,
            bots: Vec::new(),
            catalog_cursor: None,
        }
    }

    fn make_chat(id: &str) -> RemoteChatSummary {
        RemoteChatSummary {
            chat_id: ChatId::from(id),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("claude"),
            title: id.to_string(),
            custom_title: None,
            lifecycle: ChatLifecycle::Open,
            chat_type: ChatType::Main,
            parent_chat_id: None,
            bot_id: None,
            phase: ChatPhase::Ready,
            pinned: false,
            is_hibernated: false,
            has_pending_permission: false,
            has_pending_question: false,
            has_pending_url_elicitation: false,
            has_artifact_review: false,
            has_unread: false,
            active_subagent_count: 0,
            active_bg_task_count: 0,
            latest_preview: None,
            plan_completed: 0,
            plan_total: 0,
            changed_files_count: 0,
            created_at_ms: 100,
            updated_at_ms: 200,
            last_activity_at_ms: Some(200),
            blocker: None,
        }
    }

    #[test]
    fn host_ready_cancels_fallback_timer_and_derives_feed_locally_without_rpc() {
        let mut engine = HostCatalogSyncEngine::new();
        let host_id = DeviceId::from("host-1");

        let reg = engine.step(CatalogSyncInput::RegisterHost {
            host_id: host_id.clone(),
        });
        assert!(matches!(
            reg.as_slice(),
            [CatalogSyncEffect::ReadHostCache { .. }]
        ));

        let online = engine.step(CatalogSyncInput::ConnectionStateChanged {
            host_id: host_id.clone(),
            state: ClientConnectionState::Online {
                path: RemoteConnectionPath::Lan,
            },
        });

        assert!(engine.is_host_syncing(&host_id));
        assert!(
            !online
                .iter()
                .any(|eff| matches!(eff, CatalogSyncEffect::SendRpc { .. })),
            "online must wait for HostReady before sending HostInfo"
        );

        let generation = online
            .iter()
            .find_map(|eff| match eff {
                CatalogSyncEffect::ScheduleHostReadyFallback {
                    generation,
                    delay_ms,
                    ..
                } => {
                    assert_eq!(*delay_ms, HOST_READY_FALLBACK_DELAY_MS);
                    Some(*generation)
                }
                _ => None,
            })
            .expect("should schedule 2s fallback timer");

        // HostReady arrives before the 2s timer fires: derives feed locally with zero extra RPCs.
        let ready = engine.step(CatalogSyncInput::IncomingEvent {
            host_id: host_id.clone(),
            event: Box::new(RemoteEvent::HostReady {
                info: Box::new(make_host_info("host-1", vec![make_chat("c1")])),
            }),
        });

        assert!(!engine.is_host_syncing(&host_id));

        let rpcs: Vec<&RemoteCommand> = ready
            .iter()
            .filter_map(|eff| match eff {
                CatalogSyncEffect::SendRpc { command, .. } => Some(command.as_ref()),
                _ => None,
            })
            .collect();

        assert!(rpcs.is_empty());
        assert_eq!(engine.host(&host_id).unwrap().feed.len(), 1);
        assert_eq!(
            engine.host(&host_id).unwrap().feed[0].chat.chat_id.as_str(),
            "c1"
        );

        // When the stale 2s timer later fires, it is a no-op!
        assert!(
            engine
                .step(CatalogSyncInput::HostReadyFallbackTimerFired {
                    host_id,
                    generation,
                })
                .is_empty()
        );
    }

    #[test]
    fn bots_catalog_sync_caches_updates_and_hides_bot_chats_from_regular_list() {
        use nmd_base::id::BotId;

        use crate::protocol::RemoteBotSummary;

        let make_bot = |id: &str, paused: bool| RemoteBotSummary {
            bot_id: BotId::from(id),
            name: format!("Bot {id}"),
            slug: id.to_string(),
            workspace_id: WorkspaceId::from("ws-bot"),
            provider_id: ProviderId::from("claude"),
            model_override: None,
            thought_level_override: None,
            permission_mode: None,
            avatar_emoji: Some("🤖".to_string()),
            avatar_color: Some("#2f75c3".to_string()),
            home_chat_id: Some(ChatId::from("chat-bot-home")),
            paused,
            specialty_preview: Some("Daily standup helper".to_string()),
            needs_you_count: 1,
            active_run_count: 0,
            updated_at_ms: 500,
        };

        let mut engine = HostCatalogSyncEngine::new();
        let host_id = DeviceId::from("host-bot");
        let _ = engine.step(CatalogSyncInput::RegisterHost {
            host_id: host_id.clone(),
        });

        let mut bot_chat = make_chat("chat-bot-home");
        bot_chat.bot_id = Some(BotId::from("b1"));
        let normal_chat = make_chat("chat-normal");

        let mut info = make_host_info("host-bot", vec![normal_chat.clone(), bot_chat]);
        info.bots_enabled = true;
        info.bots = vec![make_bot("b1", false)];

        let effects = engine.step(CatalogSyncInput::IncomingEvent {
            host_id: host_id.clone(),
            event: Box::new(RemoteEvent::HostReady {
                info: Box::new(info),
            }),
        });

        let entry = engine.host(&host_id).unwrap();
        assert!(entry.bots_enabled);
        assert_eq!(entry.bots.len(), 1);
        assert_eq!(entry.bots[0].bot_id.as_str(), "b1");
        assert_eq!(entry.chats.len(), 1);
        assert_eq!(entry.chats[0].chat_id, normal_chat.chat_id);

        let cached = effects
            .iter()
            .find_map(|eff| match eff {
                CatalogSyncEffect::WriteHostCache { snapshot, .. } => Some((**snapshot).clone()),
                _ => None,
            })
            .expect("host ready writes cache");
        assert!(cached.bots_enabled);
        assert_eq!(cached.bots.len(), 1);

        // Cold restart restores bots_enabled and bots from cache.
        let mut cold_engine = HostCatalogSyncEngine::new();
        let _ = cold_engine.step(CatalogSyncInput::RegisterHost {
            host_id: host_id.clone(),
        });

        let loaded_effects = cold_engine.step(CatalogSyncInput::CacheLoaded {
            host_id: host_id.clone(),
            cached: Some(Box::new(cached)),
        });
        let cold_entry = cold_engine.host(&host_id).unwrap();

        assert!(cold_entry.bots_enabled);
        assert_eq!(cold_entry.bots.len(), 1);
        assert!(loaded_effects.iter().any(|eff| matches!(
            eff,
            CatalogSyncEffect::EmitCatalogChanged {
                hosts_changed: true,
                host_data_changed: true,
                ..
            }
        )));

        // BotsChanged updates paused state and hot-toggle disabling emits hosts_changed.
        let pause_effects = engine.step(CatalogSyncInput::IncomingEvent {
            host_id: host_id.clone(),
            event: Box::new(RemoteEvent::BotsChanged {
                bots_enabled: true,
                bots: vec![make_bot("b1", true)],
            }),
        });

        assert!(engine.host(&host_id).unwrap().bots[0].paused);
        assert!(pause_effects.iter().any(|eff| matches!(
            eff,
            CatalogSyncEffect::EmitCatalogChanged {
                hosts_changed: false,
                host_data_changed: true,
                ..
            }
        )));

        let disable_effects = engine.step(CatalogSyncInput::IncomingEvent {
            host_id: host_id.clone(),
            event: Box::new(RemoteEvent::BotsChanged {
                bots_enabled: false,
                bots: Vec::new(),
            }),
        });

        let after_disable = engine.host(&host_id).unwrap();
        assert!(!after_disable.bots_enabled);
        assert!(after_disable.bots.is_empty());
        assert!(disable_effects.iter().any(|eff| matches!(
            eff,
            CatalogSyncEffect::EmitCatalogChanged {
                hosts_changed: true,
                host_data_changed: true,
                ..
            }
        )));

        // Identical BotsChanged is a no-op (no cache write, no UI wakeup).
        let dup_disable_effects = engine.step(CatalogSyncInput::IncomingEvent {
            host_id: host_id.clone(),
            event: Box::new(RemoteEvent::BotsChanged {
                bots_enabled: false,
                bots: Vec::new(),
            }),
        });
        assert!(dup_disable_effects.is_empty());

        // Bot chat summary changes must not trigger a FeedSnapshot RPC.
        let _ = engine.step(CatalogSyncInput::ConnectionStateChanged {
            host_id: host_id.clone(),
            state: ClientConnectionState::Online {
                path: RemoteConnectionPath::Lan,
            },
        });

        let mut updated_bot_chat = make_chat("chat-bot-home");
        updated_bot_chat.bot_id = Some(BotId::from("b1"));

        let bot_chat_effects = engine.step(CatalogSyncInput::IncomingEvent {
            host_id: host_id.clone(),
            event: Box::new(RemoteEvent::ChatSummaryChanged {
                summary: Box::new(updated_bot_chat),
            }),
        });
        assert!(bot_chat_effects.is_empty());

        // HostDelta with unchanged domains skips replacing workspaces/providers/chats while finishing sync.
        let cursor = RemoteCatalogCursor {
            workspaces_hash: "ws-h1".to_string(),
            providers_hash: "prov-h1".to_string(),
            bots_hash: "bot-h1".to_string(),
            chats_max_updated_at_ms: 200,
            total_open_chats: 1,
        };

        let delta_effects = engine.step(CatalogSyncInput::IncomingEvent {
            host_id: host_id.clone(),
            event: Box::new(RemoteEvent::HostDelta {
                delta: Box::new(RemoteHostDelta {
                    host_id: host_id.clone(),
                    host_name: "Studio".to_string(),
                    platform: RemoteDevicePlatform::Macos,
                    app_version: "4.0.0".to_string(),
                    protocol_version: 4,
                    lan_addresses: Vec::new(),
                    workspaces: None,
                    providers: None,
                    chats: None,
                    chats_full_replace: false,
                    has_more_chats: false,
                    bots_enabled: None,
                    bots: None,
                    catalog_cursor: cursor.clone(),
                }),
            }),
        });

        assert!(!delta_effects.is_empty());
        assert_eq!(engine.host(&host_id).unwrap().catalog_cursor, Some(cursor));
        assert_eq!(engine.host(&host_id).unwrap().chats.len(), 1);
    }

    #[test]
    fn session_resumed_clears_syncing_and_emits_hosts_changed() {
        let mut engine = HostCatalogSyncEngine::new();
        let host_id = DeviceId::from("host-resume");

        let _ = engine.step(CatalogSyncInput::RegisterHost {
            host_id: host_id.clone(),
        });

        let _ = engine.step(CatalogSyncInput::ConnectionStateChanged {
            host_id: host_id.clone(),
            state: ClientConnectionState::Online {
                path: RemoteConnectionPath::Lan,
            },
        });

        assert!(engine.is_host_syncing(&host_id));

        let resumed_effects = engine.step(CatalogSyncInput::SessionResumed {
            host_id: host_id.clone(),
        });
        assert!(!engine.is_host_syncing(&host_id));
        assert!(resumed_effects.iter().any(|eff| matches!(
            eff,
            CatalogSyncEffect::EmitCatalogChanged {
                hosts_changed: true,
                host_data_changed: false,
                feed_changed: false,
                ..
            }
        )));

        // Duplicate SessionResumed after syncing already cleared emits nothing.
        let duplicate_effects = engine.step(CatalogSyncInput::SessionResumed { host_id });
        assert!(duplicate_effects.is_empty());
    }
}
