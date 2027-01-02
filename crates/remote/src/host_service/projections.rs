//! Read-model projections building remote host hello, summaries, incremental deltas, and cached chat views.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::mem;
use std::path::Path;

use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat::provider_ops::{
    apply_provider_model_curation_with_ops, build_prestart_config_options_with_ops,
};
use nmd_protocol::chat::{
    ArtifactStatus, ChatConfigOption, ChatDelta, ChatPhase, ChatSnapshot, PlanStepStatus,
    ViewCursor, ViewOp, ViewSlotDelta, ViewSlots, derive_view_slots_activity,
    question_prompt_title,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_remote_core::protocol::{
    REMOTE_CAP_DUPLEX_V1, REMOTE_CAP_FS_V1, REMOTE_CAP_GIT_V1, REMOTE_CAP_MUTUAL_V1,
    REMOTE_CAP_MUX_V1, REMOTE_CAP_WORKBENCH_V1, REMOTE_PROTOCOL_MAJOR, RemoteBotSummary,
    RemoteCatalogCursor, RemoteChatSummary, RemoteError, RemoteErrorCode, RemoteEvent,
    RemoteFeedBlocker, RemoteHostDelta, RemoteHostHello, RemoteHostInfo,
    RemoteProviderModelsPayload, RemoteProviderSummary, RemoteWorkspaceSummary,
};
use nmd_storage::records::{ChatListFilter, ChatRecord};
use nmd_storage::utils::sha256_hex;
use serde::Serialize;

use crate::host_service::RemoteHostService;
use crate::host_service::compaction::compact_chat_snapshot;
use crate::host_service::config::current_platform;
use crate::host_service::rpc::chat_err;
use crate::lan_wt::advertised_cert_hashes;

const INITIAL_HOST_INFO_CHATS_LIMIT: usize = 50;

fn hash_json_digest<T: Serialize + ?Sized>(value: &T) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    let full = sha256_hex(&bytes);
    full[..16.min(full.len())].to_string()
}

fn select_initial_chats(
    all_open: Vec<RemoteChatSummary>,
    limit: usize,
) -> (Vec<RemoteChatSummary>, bool) {
    if all_open.len() <= limit {
        return (all_open, false);
    }

    let mut priority = Vec::new();
    let mut rest = Vec::new();

    for chat in all_open {
        if chat.pinned || chat.is_working() || chat.needs_attention() {
            priority.push(chat);
        } else {
            rest.push(chat);
        }
    }

    let remaining = limit.saturating_sub(priority.len());
    let has_more = rest.len() > remaining;
    priority.extend(rest.into_iter().take(remaining));
    priority.sort_by_key(|chat| Reverse(chat.updated_at_ms));

    (priority, has_more)
}

fn compute_catalog_cursor(
    workspaces: &[RemoteWorkspaceSummary],
    providers: &[RemoteProviderSummary],
    bots_enabled: bool,
    bots: &[RemoteBotSummary],
    all_open_chats: &[RemoteChatSummary],
) -> RemoteCatalogCursor {
    let chats_max_updated_at_ms = all_open_chats
        .iter()
        .map(|chat| chat.updated_at_ms)
        .max()
        .unwrap_or(0);

    RemoteCatalogCursor {
        workspaces_hash: hash_json_digest(workspaces),
        providers_hash: hash_json_digest(providers),
        bots_hash: hash_json_digest(&(bots_enabled, bots)),
        chats_max_updated_at_ms,
        total_open_chats: all_open_chats.len().min(u32::MAX as usize) as u32,
    }
}

impl RemoteHostService {
    pub(super) async fn build_host_hello(
        &self,
        mutual_accepted: bool,
        session_id: Option<String>,
        resumed: bool,
    ) -> RemoteHostHello {
        let cfg = self.load_stored_config().await;

        let (bound, lan_wt_active) = {
            let transport = self.inner.transport.lock();
            (
                transport.bound_lan_addr,
                transport.bound_lan_wt_addr.is_some(),
            )
        };

        let lan_wt_cert_hashes = if lan_wt_active {
            advertised_cert_hashes(cfg.wt_cert_current.as_ref(), cfg.wt_cert_next.as_ref())
        } else {
            Vec::new()
        };

        RemoteHostHello {
            host_id: self.host_id(),
            host_name: cfg.device_name.clone(),
            platform: current_platform(),
            app_version: self.inner.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: self.resolve_advertised_lan_addresses(&cfg, bound).await,
            lan_wt_cert_hashes,
            lan_wss_urls: cfg.lan_wss_urls.clone(),
            relay: self.decrypt_relay_hint(&cfg),
            capabilities: vec![
                REMOTE_CAP_MUX_V1.to_string(),
                REMOTE_CAP_MUTUAL_V1.to_string(),
                REMOTE_CAP_FS_V1.to_string(),
                REMOTE_CAP_GIT_V1.to_string(),
                REMOTE_CAP_WORKBENCH_V1.to_string(),
                REMOTE_CAP_DUPLEX_V1.to_string(),
            ],
            mutual_accepted,
            session_id,
            resumed,
        }
    }

    pub(super) async fn build_host_info(&self) -> RemoteHostInfo {
        let cfg = self.load_stored_config().await;
        let bound = self.inner.transport.lock().bound_lan_addr;

        let (workspaces, providers, all_chats) = tokio::join!(
            self.list_remote_workspaces(),
            self.list_remote_providers(),
            self.list_remote_chats(),
        );

        let (bots_enabled, bots) = self.list_remote_bots();

        let catalog_cursor =
            compute_catalog_cursor(&workspaces, &providers, bots_enabled, &bots, &all_chats);

        let (chats, has_more_chats) =
            select_initial_chats(all_chats, INITIAL_HOST_INFO_CHATS_LIMIT);

        RemoteHostInfo {
            host_id: self.host_id(),
            host_name: cfg.device_name.clone(),
            platform: current_platform(),
            app_version: self.inner.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: self.resolve_advertised_lan_addresses(&cfg, bound).await,
            workspaces,
            providers,
            chats,
            has_more_chats,
            bots_enabled,
            bots,
            catalog_cursor: Some(catalog_cursor),
        }
    }

    pub(super) async fn build_host_ready_or_delta(
        &self,
        client_cursor: Option<&RemoteCatalogCursor>,
    ) -> RemoteEvent {
        let Some(prev) = client_cursor else {
            return RemoteEvent::HostReady {
                info: Box::new(self.build_host_info().await),
            };
        };

        let cfg = self.load_stored_config().await;
        let bound = self.inner.transport.lock().bound_lan_addr;

        let (workspaces, providers, all_chats) = tokio::join!(
            self.list_remote_workspaces(),
            self.list_remote_providers(),
            self.list_remote_chats(),
        );

        let (bots_enabled, bots) = self.list_remote_bots();

        let current_cursor =
            compute_catalog_cursor(&workspaces, &providers, bots_enabled, &bots, &all_chats);

        let out_workspaces =
            (current_cursor.workspaces_hash != prev.workspaces_hash).then_some(workspaces);
        let out_providers =
            (current_cursor.providers_hash != prev.providers_hash).then_some(providers);

        let bots_changed = current_cursor.bots_hash != prev.bots_hash;
        let out_bots_enabled = bots_changed.then_some(bots_enabled);
        let out_bots = bots_changed.then_some(bots);

        let (out_chats, chats_full_replace, has_more_chats) = if current_cursor.total_open_chats
            != prev.total_open_chats
        {
            let (selected, more) = select_initial_chats(all_chats, INITIAL_HOST_INFO_CHATS_LIMIT);
            (Some(selected), true, more)
        } else if current_cursor.chats_max_updated_at_ms > prev.chats_max_updated_at_ms {
            let updated: Vec<RemoteChatSummary> = all_chats
                .into_iter()
                .filter(|chat| chat.updated_at_ms > prev.chats_max_updated_at_ms)
                .collect();
            let more = current_cursor.total_open_chats as usize > INITIAL_HOST_INFO_CHATS_LIMIT;
            (Some(updated), false, more)
        } else {
            let more = current_cursor.total_open_chats as usize > INITIAL_HOST_INFO_CHATS_LIMIT;
            (None, false, more)
        };

        RemoteEvent::HostDelta {
            delta: Box::new(RemoteHostDelta {
                host_id: self.host_id(),
                host_name: cfg.device_name.clone(),
                platform: current_platform(),
                app_version: self.inner.app_version.clone(),
                protocol_version: REMOTE_PROTOCOL_MAJOR,
                lan_addresses: self.resolve_advertised_lan_addresses(&cfg, bound).await,
                workspaces: out_workspaces,
                providers: out_providers,
                chats: out_chats,
                chats_full_replace,
                has_more_chats,
                bots_enabled: out_bots_enabled,
                bots: out_bots,
                catalog_cursor: current_cursor,
            }),
        }
    }

    pub(super) fn list_remote_bots(&self) -> (bool, Vec<RemoteBotSummary>) {
        let Some(svc) = self.bot_service() else {
            return (false, Vec::new());
        };

        let bots = svc
            .catalog_snapshot()
            .bots
            .iter()
            .map(RemoteBotSummary::from)
            .collect();

        (true, bots)
    }

    pub(super) async fn list_remote_workspaces(&self) -> Vec<RemoteWorkspaceSummary> {
        let rt = &self.inner.runtime;
        let workspaces = rt.list_workspaces().await.unwrap_or_default();
        let mut summaries = Vec::with_capacity(workspaces.len());

        for ws in workspaces {
            let branch_info = rt.git_branch().get_branch(Path::new(&ws.root_path)).await;
            let git_branch = branch_info.branch.or(branch_info.commit_short);

            summaries.push(RemoteWorkspaceSummary {
                id: ws.id,
                name: ws.name,
                root_path: ws.root_path,
                default_provider_id: ws.default_provider_id,
                git_branch,
                changed_files_count: None,
                temporary: ws.temporary,
                pinned: ws.pinned,
                updated_at_ms: ws.updated_at_ms,
            });
        }

        summaries
    }

    pub(super) async fn list_remote_providers(&self) -> Vec<RemoteProviderSummary> {
        let mut model_caches = self
            .inner
            .runtime
            .db()
            .read(|db| db.list_provider_model_caches())
            .await
            .unwrap_or_default();

        self.inner
            .runtime
            .list_providers()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                let ty = p.ty();
                let model_count = model_caches
                    .remove(&p.id)
                    .map_or(0, |list| list.len().min(u32::MAX as usize) as u32);

                RemoteProviderSummary {
                    id: p.id,
                    provider_type: ty,
                    name: p.name,
                    icon: if p.icon.trim().is_empty() {
                        None
                    } else {
                        Some(p.icon)
                    },
                    accent_color: p.accent_color,
                    enabled: p.enabled,
                    model_count,
                }
            })
            .collect()
    }

    pub(super) async fn get_remote_provider_models(
        &self,
        provider_id: Option<ProviderId>,
    ) -> RemoteProviderModelsPayload {
        let mut all_caches = self
            .inner
            .runtime
            .db()
            .read(|db| db.list_provider_model_caches())
            .await
            .unwrap_or_default();

        let models = if let Some(pid) = provider_id {
            let mut single = BTreeMap::new();
            let list = all_caches.remove(&pid).unwrap_or_default();
            single.insert(pid, list);
            single
        } else {
            all_caches.into_iter().collect()
        };

        RemoteProviderModelsPayload { models }
    }

    pub(super) async fn list_remote_chats(&self) -> Vec<RemoteChatSummary> {
        self.list_remote_chats_filtered(None, false, false, None, None)
            .await
    }

    pub(super) async fn list_remote_chats_filtered(
        &self,
        workspace_id: Option<WorkspaceId>,
        include_closed: bool,
        include_archived: bool,
        before_updated_at_ms: Option<u64>,
        limit: Option<u32>,
    ) -> Vec<RemoteChatSummary> {
        let records = self
            .inner
            .runtime
            .list_chats(&ChatListFilter {
                workspace_id,
                include_archived: include_closed || include_archived,
                chat_type: Some(ChatType::Main),
                ..ChatListFilter::default()
            })
            .await
            .unwrap_or_default();

        let mut chats: Vec<RemoteChatSummary> = records
            .into_iter()
            .filter(|record| {
                if record.backend_meta.bot_session.is_some() {
                    return false;
                }

                if let Some(before) = before_updated_at_ms
                    && record.updated_at_ms >= before
                {
                    return false;
                }

                match record.lifecycle {
                    ChatLifecycle::Open => true,
                    ChatLifecycle::Closed => include_closed,
                    ChatLifecycle::Archived => include_archived,
                }
            })
            .map(|record| self.record_to_summary(record))
            .collect();

        if let Some(max_items) = limit {
            chats.truncate(max_items as usize);
        }

        chats
    }

    pub(super) async fn build_chat_summary(&self, chat_id: &ChatId) -> Option<RemoteChatSummary> {
        let record = self.inner.runtime.get_chat(chat_id).await.ok().flatten()?;
        Some(self.record_to_summary(record))
    }

    pub(super) fn record_to_summary(&self, record: ChatRecord) -> RemoteChatSummary {
        let rt = &self.inner.runtime;
        let has_unread = self.inner.unread_chats.lock().contains(&record.chat_id);
        let provider_id = record
            .provider_id
            .clone()
            .unwrap_or_else(|| ProviderId::from(record.provider_type.as_str()));

        let mut phase = if record.hibernated {
            ChatPhase::Idle
        } else {
            ChatPhase::Ready
        };

        let mut is_hibernated = record.hibernated;
        let mut has_pending_permission = false;
        let mut has_pending_question = false;
        let mut has_pending_url_elicitation = false;
        let mut has_artifact_review = false;
        let mut active_subagent_count = 0u32;
        let mut active_bg_task_count = 0u32;
        let mut plan_completed = 0u32;
        let mut plan_total = record.plan.len() as u32;
        let mut latest_preview = None;

        for step in &record.plan {
            if step.status == PlanStepStatus::Completed {
                plan_completed += 1;
            }
        }

        if let Some(active) = rt.get_active_chat(&record.chat_id) {
            let status = active.status_snapshot();
            let derived = derive_view_slots_activity(&status.slots);

            phase = status.phase;
            is_hibernated = !status.is_live && record.hibernated;
            has_pending_permission = derived.has_pending_permission;
            has_pending_question = derived.has_pending_question;
            has_pending_url_elicitation = derived.has_pending_url_elicitation;
            has_artifact_review = derived.plan_artifact_awaiting_review;
            active_subagent_count = derived.active_subagent_count as u32;
            active_bg_task_count = derived.active_background_task_count as u32;
            plan_total = derived.plan_total as u32;
            plan_completed = derived.plan_completed as u32;

            latest_preview = status
                .latest_assistant_preview
                .as_deref()
                .map(str::to_owned);
        }

        let blocker = self.extract_feed_blocker(&record.chat_id);

        RemoteChatSummary {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            provider_id,
            title: record.title,
            custom_title: record.custom_title,
            lifecycle: record.lifecycle,
            chat_type: record.chat_type,
            parent_chat_id: record.parent_chat_id,
            bot_id: record
                .backend_meta
                .bot_session
                .as_ref()
                .map(|meta| meta.bot_id.clone()),
            phase,
            pinned: record.pinned,
            is_hibernated,
            has_pending_permission,
            has_pending_question,
            has_pending_url_elicitation,
            has_artifact_review,
            has_unread,
            active_subagent_count,
            active_bg_task_count,
            latest_preview,
            plan_completed,
            plan_total,
            changed_files_count: 0,
            created_at_ms: record.created_at_ms,
            updated_at_ms: record.updated_at_ms,
            last_activity_at_ms: record.last_activity_at_ms,
            blocker,
        }
    }

    pub(super) fn extract_feed_blocker(&self, chat_id: &ChatId) -> Option<RemoteFeedBlocker> {
        let slots = self.inner.runtime.chat_slots(chat_id)?;

        if let Some(perm) = slots.pending_permissions.first() {
            return Some(RemoteFeedBlocker::Permission {
                request_id: perm.permission_request_id.clone(),
                tool_name: perm.tool_type.as_str().to_string(),
                title: perm.title.clone(),
                options: perm.options.clone(),
            });
        }
        if let Some(question) = slots.first_blocking_question() {
            return Some(RemoteFeedBlocker::Question {
                request_id: question.question_request_id.clone(),
                title: question_prompt_title(question),
            });
        }
        if let Some(url_prompt) = slots
            .pending_url_elicitations
            .as_ref()
            .and_then(|list| list.first())
        {
            return Some(RemoteFeedBlocker::UrlElicitation {
                request_id: url_prompt.elicitation_request_id.clone(),
                display_host: url_prompt.display_host.clone(),
                message: url_prompt.message.clone(),
            });
        }
        if let Some(art) = slots.latest_plan_artifact.as_ref()
            && art.request_feedback
            && art.status == ArtifactStatus::AwaitingReview
        {
            return Some(RemoteFeedBlocker::ArtifactReview {
                artifact_id: art.artifact_id.clone(),
                title: art.title.clone(),
            });
        }

        None
    }

    pub(super) async fn build_cached_chat_snapshot(
        &self,
        chat_id: &ChatId,
        page_size: usize,
    ) -> Result<ChatSnapshot, RemoteError> {
        let rt = &self.inner.runtime;

        if let Some(mut snapshot) = rt.chat_snapshot(chat_id, Some(page_size)).await {
            self.enrich_snapshot_config_options(chat_id, &mut snapshot)
                .await;
            compact_chat_snapshot(&mut snapshot);
            return Ok(snapshot);
        }

        let record = rt
            .get_chat(chat_id)
            .await
            .map_err(chat_err)?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

        let page = rt
            .load_history_tail(chat_id, page_size)
            .await
            .map_err(chat_err)?;

        if let Some(mut snapshot) = rt.chat_snapshot(chat_id, Some(page_size)).await {
            self.enrich_snapshot_config_options(chat_id, &mut snapshot)
                .await;
            compact_chat_snapshot(&mut snapshot);
            return Ok(snapshot);
        }

        let start_index = page.cursor_start_index();
        let end_index = start_index.saturating_add(page.items.len());

        let mut snapshot = ChatSnapshot {
            chat_id: record.chat_id.clone(),
            cursor: ViewCursor {
                revision: 0,
                start_index,
                end_index,
                total_items: page.total_items.max(end_index),
            },
            items: page.items,
            slots: ViewSlots {
                phase: ChatPhase::Idle,
                title: record.effective_title().to_string(),
                plan: record.plan,
                usage: record.usage,
                ..ViewSlots::default()
            },
        };
        self.enrich_snapshot_config_options(chat_id, &mut snapshot)
            .await;
        compact_chat_snapshot(&mut snapshot);

        Ok(snapshot)
    }

    pub(super) async fn curate_chat_config_options(
        &self,
        chat_id: &ChatId,
        options: Vec<ChatConfigOption>,
    ) -> Vec<ChatConfigOption> {
        let rt = &self.inner.runtime;

        let Ok(Some(record)) = rt.get_chat(chat_id).await else {
            return options;
        };
        let Ok(provider) = self.resolve_chat_provider(&record).await else {
            return options;
        };
        let Some(harness) = rt.harnesses().get(provider.ty()) else {
            return options;
        };

        let config_ops = harness.config_ops();
        let pid = provider.id.clone();

        let discovered = rt
            .db()
            .read(move |db| db.get_provider_model_cache(&pid))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();

        if !options.is_empty() {
            apply_provider_model_curation_with_ops(options, &provider, &discovered, config_ops)
        } else {
            build_prestart_config_options_with_ops(
                &provider,
                &discovered,
                None,
                record.last_mode_id.as_deref(),
                record.last_model_id.as_deref(),
                record.last_thought_level.as_deref(),
                config_ops,
            )
        }
    }

    pub(super) async fn enrich_snapshot_config_options(
        &self,
        chat_id: &ChatId,
        snapshot: &mut ChatSnapshot,
    ) {
        let raw = mem::take(&mut snapshot.slots.config_options);
        snapshot.slots.config_options = self.curate_chat_config_options(chat_id, raw).await;
    }

    pub(super) async fn enrich_chat_delta_config_options(&self, patch: &mut ChatDelta) {
        let chat_id = patch.chat_id.clone();

        for op in &mut patch.ops {
            if let ViewOp::ReplaceSlot {
                slot: ViewSlotDelta::ConfigOptions(options),
            } = op
            {
                let raw = mem::take(options);
                *options = self.curate_chat_config_options(&chat_id, raw).await;
            }
        }
    }
}
