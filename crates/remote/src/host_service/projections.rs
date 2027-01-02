//! Read-model projections building remote host hello, summaries, feed snapshots, and cached chat views.

use std::collections::HashMap;
use std::mem;
use std::path::Path;

use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_chat::provider_ops::{
    apply_provider_model_curation_with_ops, build_prestart_config_options_with_ops,
};
use nmd_protocol::chat::{
    ArtifactStatus, ChatConfigOption, ChatDelta, ChatPhase, ChatSnapshot, PlanStepStatus,
    ViewCursor, ViewOp, ViewSlotDelta, ViewSlots, classify_chat_feed_bucket,
    derive_view_slots_activity, question_prompt_title,
};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_remote_core::protocol::{
    REMOTE_CAP_DUPLEX_V1, REMOTE_CAP_FS_V1, REMOTE_CAP_GIT_V1, REMOTE_CAP_MUTUAL_V1,
    REMOTE_CAP_MUX_V1, REMOTE_CAP_WORKBENCH_V1, REMOTE_PROTOCOL_MAJOR, RemoteBotSummary,
    RemoteChatSummary, RemoteError, RemoteErrorCode, RemoteFeedBlocker, RemoteFeedEntry,
    RemoteHostHello, RemoteHostInfo, RemoteProviderSummary, RemoteWorkspaceSummary,
};
use nmd_storage::records::{ChatListFilter, ChatRecord};

use crate::host_service::RemoteHostService;
use crate::host_service::config::current_platform;
use crate::host_service::rpc::chat_err;
use crate::lan_wt::advertised_cert_hashes;

impl RemoteHostService {
    pub(super) async fn build_host_hello(&self, mutual_accepted: bool) -> RemoteHostHello {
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
        }
    }

    pub(super) async fn build_host_info(&self) -> RemoteHostInfo {
        let cfg = self.load_stored_config().await;
        let bound = self.inner.transport.lock().bound_lan_addr;

        let (workspaces, providers, chats) = tokio::join!(
            self.list_remote_workspaces(),
            self.list_remote_providers(),
            self.list_remote_chats(),
        );

        let provider_quotas = self.inner.runtime.get_provider_quotas();
        let (bots_enabled, bots) = self.list_remote_bots();

        RemoteHostInfo {
            host_id: self.host_id(),
            host_name: cfg.device_name.clone(),
            platform: current_platform(),
            app_version: self.inner.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: self.resolve_advertised_lan_addresses(&cfg, bound).await,
            workspaces,
            providers,
            provider_quotas,
            chats,
            bots_enabled,
            bots,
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
                let models = model_caches.remove(&p.id).unwrap_or_default();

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
                    models,
                }
            })
            .collect()
    }

    pub(super) async fn list_remote_chats(&self) -> Vec<RemoteChatSummary> {
        self.list_remote_chats_filtered(None, false, false).await
    }

    pub(super) async fn list_remote_chats_filtered(
        &self,
        workspace_id: Option<WorkspaceId>,
        include_closed: bool,
        include_archived: bool,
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

        records
            .into_iter()
            .filter(|record| {
                if record.backend_meta.bot_session.is_some() {
                    return false;
                }

                match record.lifecycle {
                    ChatLifecycle::Open => true,
                    ChatLifecycle::Closed => include_closed,
                    ChatLifecycle::Archived => include_archived,
                }
            })
            .map(|record| self.record_to_summary(record))
            .collect()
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
        }
    }

    pub(super) async fn build_feed_snapshot(&self) -> Vec<RemoteFeedEntry> {
        let (ws_list, prov_list, chats) = tokio::join!(
            self.list_remote_workspaces(),
            self.list_remote_providers(),
            self.list_remote_chats(),
        );
        let workspaces: HashMap<WorkspaceId, String> =
            ws_list.into_iter().map(|ws| (ws.id, ws.name)).collect();
        let providers: HashMap<ProviderId, String> =
            prov_list.into_iter().map(|p| (p.id, p.name)).collect();
        let mut entries = Vec::new();

        for chat in chats {
            if chat.lifecycle != ChatLifecycle::Open {
                continue;
            }

            let blocker = self.extract_feed_blocker(&chat.chat_id);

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

            let workspace_name = workspaces
                .get(&chat.workspace_id)
                .cloned()
                .unwrap_or_else(|| "Workspace".to_string());
            let provider_name = providers
                .get(&chat.provider_id)
                .cloned()
                .unwrap_or_else(|| chat.provider_id.as_str().to_string());

            entries.push(RemoteFeedEntry {
                chat,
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
