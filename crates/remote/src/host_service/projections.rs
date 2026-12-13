//! Read-model projections building remote host hello, summaries, feed snapshots, and cached chat views.

use std::collections::HashMap;

use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTaskStatus, ChatPhase, ChatSnapshot, PlanStepStatus, TranscriptItem,
    ViewCursor, ViewSlots, format_assistant_reply_preview,
};
use nmd_protocol::id::{ChatId, ProviderId, WorkspaceId};
use nmd_protocol::remote::{
    REMOTE_PROTOCOL_MAJOR, RemoteChatSummary, RemoteError, RemoteErrorCode, RemoteFeedBlocker,
    RemoteFeedBucket, RemoteFeedEntry, RemoteHostHello, RemoteHostInfo, RemoteProviderSummary,
    RemoteWorkspaceSummary,
};
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::records::{ChatListFilter, ChatRecord};

use super::RemoteHostService;
use super::config::current_platform;
use super::rpc::runtime_err;
use crate::lan_wt::advertised_cert_hashes;

impl RemoteHostService {
    pub(super) async fn build_host_hello(&self) -> RemoteHostHello {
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
            lan_addresses: self.resolve_advertised_lan_addresses(&cfg, bound),
            lan_wt_cert_hashes,
            lan_wss_urls: cfg.lan_wss_urls.clone(),
            relay: self.decrypt_relay_hint(&cfg),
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

        RemoteHostInfo {
            host_id: self.host_id(),
            host_name: cfg.device_name.clone(),
            platform: current_platform(),
            app_version: self.inner.app_version.clone(),
            protocol_version: REMOTE_PROTOCOL_MAJOR,
            lan_addresses: self.resolve_advertised_lan_addresses(&cfg, bound),
            workspaces,
            providers,
            chats,
        }
    }

    pub(super) async fn list_remote_workspaces(&self) -> Vec<RemoteWorkspaceSummary> {
        let rt = &self.inner.runtime;

        rt.list_workspaces()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|ws| RemoteWorkspaceSummary {
                id: ws.id,
                name: ws.name,
                root_path: ws.root_path,
                default_provider_id: ws.default_provider_id,
                git_branch: None,
                temporary: ws.temporary,
                updated_at_ms: ws.updated_at_ms,
            })
            .collect()
    }

    pub(super) async fn list_remote_providers(&self) -> Vec<RemoteProviderSummary> {
        self.inner
            .runtime
            .list_providers()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                let kind = p.kind();

                RemoteProviderSummary {
                    id: p.id,
                    kind,
                    name: p.name,
                    icon: if p.icon.trim().is_empty() {
                        None
                    } else {
                        Some(p.icon)
                    },
                    accent_color: p.accent_color,
                    enabled: p.enabled,
                }
            })
            .collect()
    }

    pub(super) async fn list_remote_chats(&self) -> Vec<RemoteChatSummary> {
        let records = self
            .inner
            .runtime
            .list_chats(&ChatListFilter {
                include_archived: true,
                ..ChatListFilter::default()
            })
            .await
            .unwrap_or_default();

        records
            .into_iter()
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
            .unwrap_or_else(|| ProviderId::from(record.provider_kind.as_str()));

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

        if let Some(snap) = rt.chat_snapshot(&record.chat_id, Some(10)) {
            phase = snap.slots.phase;
            is_hibernated = !rt.is_chat_live(&record.chat_id) && record.hibernated;
            has_pending_permission = !snap.slots.pending_permissions.is_empty();

            has_pending_question = snap
                .slots
                .pending_questions
                .as_ref()
                .is_some_and(|list| !list.is_empty());

            has_pending_url_elicitation = snap
                .slots
                .pending_url_elicitations
                .as_ref()
                .is_some_and(|list| !list.is_empty());

            has_artifact_review = snap.slots.latest_plan_artifact.as_ref().is_some_and(|art| {
                art.request_feedback && art.status == ArtifactStatus::AwaitingReview
            });

            active_subagent_count = snap
                .slots
                .subagents
                .as_ref()
                .map(|list| list.iter().filter(|s| s.status.is_active()).count() as u32)
                .unwrap_or(0);

            active_bg_task_count = snap
                .slots
                .background_tasks
                .as_ref()
                .map(|list| {
                    list.iter()
                        .filter(|t| {
                            matches!(
                                t.status,
                                BackgroundTaskStatus::Pending
                                    | BackgroundTaskStatus::Running
                                    | BackgroundTaskStatus::Stopping
                            )
                        })
                        .count() as u32
                })
                .unwrap_or(0);

            plan_total = snap.slots.plan.len() as u32;

            plan_completed = snap
                .slots
                .plan
                .iter()
                .filter(|step| step.status == PlanStepStatus::Completed)
                .count() as u32;

            for item in snap.items.iter().rev() {
                if let TranscriptItem::AssistantMessage(msg) = item {
                    latest_preview = format_assistant_reply_preview(&msg.text, 140);

                    break;
                }
            }
        }

        RemoteChatSummary {
            chat_id: record.chat_id,
            workspace_id: record.workspace_id,
            provider_id,
            title: record.title,
            custom_title: record.custom_title,
            lifecycle: record.lifecycle,
            kind: record.chat_kind,
            parent_chat_id: record.parent_chat_id,
            phase,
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

            let bucket = if blocker.is_some() || chat.needs_attention() {
                RemoteFeedBucket::NeedsYou
            } else if chat.is_working() {
                RemoteFeedBucket::Working
            } else if chat.has_unread {
                RemoteFeedBucket::Unread
            } else {
                RemoteFeedBucket::Earlier
            };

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
            let rank = |bucket: RemoteFeedBucket| match bucket {
                RemoteFeedBucket::NeedsYou => 0,
                RemoteFeedBucket::Working => 1,
                RemoteFeedBucket::Unread => 2,
                RemoteFeedBucket::Earlier => 3,
            };

            rank(a.bucket)
                .cmp(&rank(b.bucket))
                .then_with(|| b.chat.updated_at_ms.cmp(&a.chat.updated_at_ms))
        });

        entries
    }

    pub(super) fn extract_feed_blocker(&self, chat_id: &ChatId) -> Option<RemoteFeedBlocker> {
        let slots = self.inner.runtime.chat_slots(chat_id)?;

        if let Some(perm) = slots.pending_permissions.first() {
            return Some(RemoteFeedBlocker::Permission {
                request_id: perm.permission_request_id.clone(),
                tool_name: format!("{:?}", perm.tool_kind).to_ascii_lowercase(),
                title: perm.title.clone(),
                options: perm.options.clone(),
            });
        }

        if let Some(question) = slots
            .pending_questions
            .as_ref()
            .and_then(|list| list.first())
        {
            let title = question
                .questions
                .first()
                .map(|q| q.prompt.clone())
                .or_else(|| question.message.clone())
                .unwrap_or_else(|| "Question".to_string());

            return Some(RemoteFeedBlocker::Question {
                request_id: question.question_request_id.clone(),
                title,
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

        if let Some(snapshot) = rt.chat_snapshot(chat_id, Some(page_size)) {
            return Ok(snapshot);
        }

        let record = rt
            .get_chat(chat_id)
            .await
            .map_err(runtime_err)?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Chat not found"))?;

        let page = rt
            .load_history_tail(chat_id, page_size)
            .await
            .map_err(runtime_err)?;

        let start_index = page.first_seq.unwrap_or(0).max(0) as usize;
        let end_index = start_index + page.items.len();

        Ok(ChatSnapshot {
            chat_id: record.chat_id.clone(),
            cursor: ViewCursor {
                revision: 0,
                start_index,
                end_index,
                total_items: page.total_items,
            },
            items: page.items,
            slots: ViewSlots {
                phase: ChatPhase::Idle,
                title: record.effective_title().to_string(),
                plan: record.plan,
                usage: record.usage,
                ..ViewSlots::default()
            },
        })
    }
}
