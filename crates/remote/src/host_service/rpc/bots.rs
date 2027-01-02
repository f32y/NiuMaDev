//! Remote RPC handlers for Bot catalog listing, Home chat resolution, work items, and automations.

use std::cmp::Reverse;

use nmd_base::FieldUpdate;
use nmd_base::format::truncate_utf8_bytes;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, ProviderId};
use nmd_bot::home::managed_agents_md;
use nmd_bot::{
    BotError, BotItemRef, CreateBotAutomationRequest, CreateBotChatRequest, CreateBotInput,
    CreateBotItemRequest, UpdateBotAutomationRequest, UpdateBotItemRequest,
};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPipeline, BotAutomationPrecheck, BotAutomationSchedule,
    BotAutomationTargetMode, BotItemStatus, BotSessionMode, BotUpdate,
};
use nmd_remote_core::protocol::{
    RemoteBotAutomationRunSummary, RemoteBotAutomationSummary, RemoteBotDetailPayload,
    RemoteBotFileKind, RemoteBotFilePayload, RemoteBotFilesMetaPayload, RemoteBotItemDetailPayload,
    RemoteBotItemSummary, RemoteBotItemsPage, RemoteBotMemoryHistoryMeta,
    RemoteBotMemoryHistoryPage, RemoteBotRunsPage, RemoteBotSummary, RemoteBotWriteFileResult,
    RemoteError, RemoteErrorCode,
};
use serde_json::Value;

use crate::host_service::RemoteHostService;
use crate::host_service::rpc::{ok_response, to_json_value};

pub(super) struct BotCreateRequest {
    pub(super) name: String,
    pub(super) provider_id: ProviderId,
    pub(super) description: Option<String>,
    pub(super) model_override: Option<String>,
    pub(super) thought_level_override: Option<String>,
    pub(super) permission_mode: Option<String>,
    pub(super) avatar_emoji: Option<String>,
    pub(super) avatar_color: Option<String>,
}

pub(super) struct BotUpdateRequest {
    pub(super) bot_id: BotId,
    pub(super) name: Option<String>,
    pub(super) paused: Option<bool>,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) model_override: Option<String>,
    pub(super) thought_level_override: Option<String>,
    pub(super) permission_mode: Option<String>,
    pub(super) avatar_emoji: Option<String>,
    pub(super) avatar_color: Option<String>,
}

pub(super) struct BotCreateItemRequest {
    pub(super) bot_id: BotId,
    pub(super) title: String,
    pub(super) description: String,
    pub(super) done_means: String,
    pub(super) status: Option<BotItemStatus>,
    pub(super) origin_chat_id: Option<ChatId>,
}

pub(super) struct BotAutomationUpsertRequest {
    pub(super) automation_id: Option<BotAutomationId>,
    pub(super) bot_id: BotId,
    pub(super) name: String,
    pub(super) prompt: String,
    pub(super) schedule: BotAutomationSchedule,
    pub(super) timezone: Option<String>,
    pub(super) target_mode: Option<BotAutomationTargetMode>,
    pub(super) precheck: Option<BotAutomationPrecheck>,
    pub(super) pipeline: Option<BotAutomationPipeline>,
    pub(super) clear_precheck: bool,
    pub(super) clear_pipeline: bool,
    pub(super) enabled: Option<bool>,
    pub(super) missed_run_grace_ms: Option<u64>,
}

fn optional_string_field_update(value: Option<String>) -> FieldUpdate<String> {
    match value {
        None => FieldUpdate::Unchanged,
        Some(raw) if raw.trim().is_empty() => FieldUpdate::Clear,
        Some(raw) => FieldUpdate::Set(raw),
    }
}

fn bot_err(err: BotError) -> RemoteError {
    match err {
        BotError::NotFound(msg) => RemoteError::new(RemoteErrorCode::NotFound, msg),
        BotError::Conflict(msg) => RemoteError::new(RemoteErrorCode::Conflict, msg),
        BotError::InvalidInput(msg) => RemoteError::new(RemoteErrorCode::BadRequest, msg),
        other => RemoteError::new(RemoteErrorCode::Internal, other.to_string()),
    }
}

impl RemoteHostService {
    pub(super) async fn rpc_bot_list(&self) -> Result<Value, RemoteError> {
        let (_, bots) = self.list_remote_bots();
        to_json_value(bots)
    }

    pub(super) async fn rpc_bot_open_home_chat(&self, bot_id: BotId) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let lookup_id = bot_id.clone();

        let bot = self
            .inner
            .runtime
            .db()
            .read(move |db| db.get_bot(&lookup_id))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Bot not found"))?;

        if let Some(home_chat_id) = bot.home_chat_id.as_ref()
            && let Some(summary) = self.build_chat_summary(home_chat_id).await
        {
            return to_json_value(summary);
        }

        let provider = self.resolve_provider_by_id(&bot.provider_id).await?;
        let title = Some(bot.name.clone());

        let record = svc
            .create_bot_chat(CreateBotChatRequest {
                bot,
                provider,
                title,
                set_as_home_chat: true,
                mode: BotSessionMode::Normal,
                is_worker_session: false,
                workspace_id_override: None,
                cwd_override: None,
                model_override: None,
                thought_level_override: None,
                permission_mode: None,
                automation_id: None,
                automation_run_id: None,
            })
            .await
            .map_err(bot_err)?;

        to_json_value(self.record_to_summary(record))
    }

    pub(super) async fn rpc_bot_set_paused(
        &self,
        bot_id: BotId,
        paused: bool,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let summary = svc
            .update_bot(
                bot_id,
                BotUpdate {
                    paused: Some(paused),
                    ..BotUpdate::default()
                },
            )
            .await
            .map_err(bot_err)?;

        to_json_value(RemoteBotSummary::from(&summary))
    }

    pub(super) async fn rpc_bot_get_detail(&self, bot_id: BotId) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let catalog = svc.catalog_snapshot();

        let bot = catalog
            .bots
            .iter()
            .find(|entry| entry.bot.id == bot_id)
            .map(RemoteBotSummary::from)
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Bot not found"))?;

        const L1_ITEMS_LIMIT: usize = 30;
        const L1_RECENT_RUNS_LIMIT: usize = 20;

        let all_items: Vec<_> = svc
            .items_snapshot()
            .items
            .iter()
            .filter(|item| item.bot_id == bot_id)
            .cloned()
            .collect();
        let total_items = all_items.len().min(u32::MAX as usize) as u32;
        let has_more_items = all_items.len() > L1_ITEMS_LIMIT;

        let items: Vec<RemoteBotItemSummary> = all_items
            .iter()
            .take(L1_ITEMS_LIMIT)
            .map(RemoteBotItemSummary::to_l1_summary)
            .collect();

        let auto_snap = svc.automations_snapshot();

        let automations: Vec<RemoteBotAutomationSummary> = auto_snap
            .automations
            .iter()
            .filter(|auto| auto.bot_id == bot_id)
            .map(RemoteBotAutomationSummary::to_l1_summary)
            .collect();

        let matching_runs: Vec<_> = auto_snap
            .recent_runs
            .iter()
            .filter(|run| run.bot_id == bot_id)
            .cloned()
            .collect();
        let total_runs = matching_runs.len().min(u32::MAX as usize) as u32;
        let has_more_runs = matching_runs.len() > L1_RECENT_RUNS_LIMIT;

        let recent_runs: Vec<RemoteBotAutomationRunSummary> = matching_runs
            .iter()
            .take(L1_RECENT_RUNS_LIMIT)
            .map(RemoteBotAutomationRunSummary::to_l1_summary)
            .collect();

        to_json_value(RemoteBotDetailPayload {
            bot,
            items,
            automations,
            recent_runs,
            total_items,
            has_more_items,
            total_runs,
            has_more_runs,
        })
    }

    pub(super) async fn rpc_bot_list_items(
        &self,
        bot_id: BotId,
        status: Option<BotItemStatus>,
        before_updated_at_ms: Option<u64>,
        limit: Option<u32>,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let page_limit = limit.unwrap_or(30).clamp(1, 100) as usize;

        let mut filtered: Vec<_> = svc
            .items_snapshot()
            .items
            .iter()
            .filter(|item| {
                item.bot_id == bot_id
                    && status.is_none_or(|wanted| item.status == wanted)
                    && before_updated_at_ms.is_none_or(|before| item.updated_at_ms < before)
            })
            .cloned()
            .collect();

        filtered.sort_by_key(|item| Reverse(item.updated_at_ms));

        let has_more = filtered.len() > page_limit;
        filtered.truncate(page_limit);
        let next_before_updated_at_ms = has_more
            .then(|| filtered.last().map(|item| item.updated_at_ms))
            .flatten();

        let items = filtered
            .iter()
            .map(RemoteBotItemSummary::to_l1_summary)
            .collect();

        to_json_value(RemoteBotItemsPage {
            items,
            has_more,
            next_before_updated_at_ms,
        })
    }

    pub(super) async fn rpc_bot_list_runs(
        &self,
        bot_id: BotId,
        automation_id: Option<BotAutomationId>,
        before_created_at_ms: Option<u64>,
        limit: Option<u32>,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let page_limit = limit.unwrap_or(20).clamp(1, 100) as usize;

        let mut filtered: Vec<_> = svc
            .automations_snapshot()
            .recent_runs
            .iter()
            .filter(|run| {
                run.bot_id == bot_id
                    && automation_id
                        .as_ref()
                        .is_none_or(|wanted| run.automation_id == *wanted)
                    && before_created_at_ms.is_none_or(|before| run.created_at_ms < before)
            })
            .cloned()
            .collect();

        filtered.sort_by_key(|run| Reverse(run.created_at_ms));

        let has_more = filtered.len() > page_limit;
        filtered.truncate(page_limit);
        let next_before_created_at_ms = has_more
            .then(|| filtered.last().map(|run| run.created_at_ms))
            .flatten();

        let runs = filtered
            .iter()
            .map(RemoteBotAutomationRunSummary::to_l1_summary)
            .collect();

        to_json_value(RemoteBotRunsPage {
            runs,
            has_more,
            next_before_created_at_ms,
        })
    }

    pub(super) async fn rpc_bot_get_automation_detail(
        &self,
        automation_id: BotAutomationId,
    ) -> Result<Value, RemoteError> {
        let _svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let record = self
            .inner
            .runtime
            .db()
            .read(move |db| db.get_bot_automation(&automation_id))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
            .ok_or_else(|| {
                RemoteError::new(RemoteErrorCode::NotFound, "Bot automation not found")
            })?;

        to_json_value(RemoteBotAutomationSummary::from(&record))
    }

    pub(super) async fn rpc_bot_get_run_detail(
        &self,
        run_id: BotAutomationRunId,
    ) -> Result<Value, RemoteError> {
        let _svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let record = self
            .inner
            .runtime
            .db()
            .read(move |db| db.get_bot_automation_run(&run_id))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
            .ok_or_else(|| {
                RemoteError::new(RemoteErrorCode::NotFound, "Bot automation run not found")
            })?;

        to_json_value(RemoteBotAutomationRunSummary::from(&record))
    }

    pub(super) async fn rpc_bot_answer_item(
        &self,
        item_id: BotItemId,
        answer_text: String,
        expected_version: Option<u64>,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let result = svc
            .answer_item(BotItemRef::Id(item_id), answer_text, expected_version)
            .await
            .map_err(bot_err)?;

        to_json_value(RemoteBotItemSummary::from(&result.item))
    }

    pub(super) async fn rpc_bot_update_item_status(
        &self,
        item_id: BotItemId,
        status: BotItemStatus,
        expected_version: Option<u64>,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let updated = svc
            .update_item(UpdateBotItemRequest {
                item_ref: BotItemRef::Id(item_id),
                expected_version,
                title: None,
                description: None,
                done_means: None,
                status: Some(status),
                wait_note: FieldUpdate::Unchanged,
                question: FieldUpdate::Unchanged,
                append_links: Vec::new(),
                comment: None,
                actor_type: BotActorType::Owner,
            })
            .await
            .map_err(bot_err)?;

        to_json_value(RemoteBotItemSummary::from(&updated))
    }

    pub(super) async fn rpc_bot_set_automation_enabled(
        &self,
        automation_id: BotAutomationId,
        enabled: bool,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let updated = svc
            .update_automation(UpdateBotAutomationRequest {
                automation_id,
                name: None,
                prompt: None,
                schedule: None,
                timezone: FieldUpdate::Unchanged,
                target_mode: None,
                precheck: FieldUpdate::Unchanged,
                pipeline: FieldUpdate::Unchanged,
                enabled: Some(enabled),
                missed_run_grace_ms: None,
            })
            .await
            .map_err(bot_err)?;

        to_json_value(RemoteBotAutomationSummary::from(&updated))
    }

    pub(super) async fn rpc_bot_run_automation_now(
        &self,
        automation_id: BotAutomationId,
    ) -> Result<Value, RemoteError> {
        let scheduler = self.bot_scheduler().ok_or_else(|| {
            RemoteError::new(
                RemoteErrorCode::Unavailable,
                "Bot automation scheduler is unavailable",
            )
        })?;

        let run = scheduler.run_now(automation_id).await.map_err(bot_err)?;

        to_json_value(RemoteBotAutomationRunSummary::from(&run))
    }

    pub(super) async fn rpc_bot_cancel_automation_run(
        &self,
        run_id: BotAutomationRunId,
    ) -> Result<Value, RemoteError> {
        let scheduler = self.bot_scheduler().ok_or_else(|| {
            RemoteError::new(
                RemoteErrorCode::Unavailable,
                "Bot automation scheduler is unavailable",
            )
        })?;

        let cancelled = scheduler.cancel_run(run_id).await.map_err(bot_err)?;

        to_json_value(cancelled)
    }

    pub(super) async fn rpc_bot_create(&self, req: BotCreateRequest) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let summary = svc
            .create_bot(CreateBotInput {
                name: req.name,
                description: req.description,
                provider_id: req.provider_id,
                model_override: req.model_override,
                thought_level_override: req.thought_level_override,
                permission_mode: req.permission_mode,
                avatar_emoji: req.avatar_emoji,
                avatar_color: req.avatar_color,
            })
            .await
            .map_err(bot_err)?;

        to_json_value(RemoteBotSummary::from(&summary))
    }

    pub(super) async fn rpc_bot_update(&self, req: BotUpdateRequest) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let patch = BotUpdate {
            name: req.name,
            paused: req.paused,
            provider_id: req.provider_id,
            model_override: optional_string_field_update(req.model_override),
            thought_level_override: optional_string_field_update(req.thought_level_override),
            permission_mode: optional_string_field_update(req.permission_mode),
            avatar_emoji: optional_string_field_update(req.avatar_emoji),
            avatar_color: optional_string_field_update(req.avatar_color),
            ..BotUpdate::default()
        };

        let summary = svc.update_bot(req.bot_id, patch).await.map_err(bot_err)?;

        to_json_value(RemoteBotSummary::from(&summary))
    }

    pub(super) async fn rpc_bot_delete(
        &self,
        bot_id: BotId,
        remove_home_dir: Option<bool>,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let _ = svc
            .delete_bot(bot_id, remove_home_dir.unwrap_or(false))
            .await
            .map_err(bot_err)?;

        ok_response()
    }

    pub(super) async fn rpc_bot_create_item(
        &self,
        req: BotCreateItemRequest,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let created = svc
            .create_item(CreateBotItemRequest {
                bot_id: req.bot_id,
                origin_chat_id: req.origin_chat_id,
                title: req.title,
                description: req.description,
                done_means: req.done_means,
                status: req.status.unwrap_or(BotItemStatus::Planned),
                wait_note: None,
                question: None,
                links: Vec::new(),
                actor_type: BotActorType::Owner,
            })
            .await
            .map_err(bot_err)?;

        to_json_value(RemoteBotItemSummary::from(&created))
    }

    pub(super) async fn rpc_bot_get_item_detail(
        &self,
        item_id: BotItemId,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let detail = svc
            .get_item_detail(BotItemRef::Id(item_id))
            .await
            .map_err(bot_err)?;

        to_json_value(RemoteBotItemDetailPayload {
            item: RemoteBotItemSummary::from(&detail.item),
            events: detail.events,
        })
    }

    pub(super) async fn rpc_bot_get_files_meta(&self, bot_id: BotId) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let bot_name = svc
            .catalog_snapshot()
            .bots
            .iter()
            .find(|entry| entry.bot.id == bot_id)
            .map(|entry| entry.bot.name.clone())
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Bot not found"))?;

        let files = svc.read_home_files(bot_id.clone()).await.map_err(bot_err)?;
        let agents_bytes = managed_agents_md(&bot_name).len() as u64;
        let bid_count = bot_id.clone();

        let history_count = self
            .inner
            .runtime
            .db()
            .read(move |db| db.count_bot_memory_history(&bid_count))
            .await
            .unwrap_or(0);

        let history: Vec<RemoteBotMemoryHistoryMeta> = svc
            .list_memory_history(bot_id.clone(), 25)
            .await
            .unwrap_or_default()
            .iter()
            .map(RemoteBotMemoryHistoryMeta::from)
            .collect();

        to_json_value(RemoteBotFilesMetaPayload {
            bot_id,
            soul_bytes: files.soul.len() as u64,
            memory_bytes: files.memory.len() as u64,
            agents_bytes,
            history_count,
            history,
        })
    }

    pub(super) async fn rpc_bot_read_file(
        &self,
        bot_id: BotId,
        file: RemoteBotFileKind,
        offset_bytes: Option<u64>,
        max_bytes: Option<u32>,
    ) -> Result<Value, RemoteError> {
        const DEFAULT_BOT_FILE_CHUNK_BYTES: usize = 128 * 1024;
        const MAX_BOT_FILE_CHUNK_BYTES: usize = 2 * 1024 * 1024;

        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let bot_name = svc
            .catalog_snapshot()
            .bots
            .iter()
            .find(|entry| entry.bot.id == bot_id)
            .map(|entry| entry.bot.name.clone())
            .ok_or_else(|| RemoteError::new(RemoteErrorCode::NotFound, "Bot not found"))?;

        let full_content = match file {
            RemoteBotFileKind::Soul => {
                svc.read_home_files(bot_id.clone())
                    .await
                    .map_err(bot_err)?
                    .soul
            }
            RemoteBotFileKind::Memory => {
                svc.read_home_files(bot_id.clone())
                    .await
                    .map_err(bot_err)?
                    .memory
            }
            RemoteBotFileKind::Agents => managed_agents_md(&bot_name),
        };

        let byte_length = full_content.len() as u64;
        let offset = offset_bytes.unwrap_or(0) as usize;
        let limit = max_bytes
            .map(|val| (val as usize).clamp(1024, MAX_BOT_FILE_CHUNK_BYTES))
            .unwrap_or(DEFAULT_BOT_FILE_CHUNK_BYTES);

        if offset >= full_content.len() {
            return to_json_value(RemoteBotFilePayload {
                bot_id,
                file,
                content: String::new(),
                byte_length,
                truncated: false,
                offset_bytes: offset as u64,
                next_offset_bytes: None,
            });
        }

        let mut start = offset;

        while start < full_content.len() && !full_content.is_char_boundary(start) {
            start += 1;
        }

        let slice = truncate_utf8_bytes(&full_content[start..], limit);
        let end = start.saturating_add(slice.len());
        let next_offset_bytes = (end < full_content.len()).then_some(end as u64);
        let truncated = next_offset_bytes.is_some();

        to_json_value(RemoteBotFilePayload {
            bot_id,
            file,
            content: slice.to_string(),
            byte_length,
            truncated,
            offset_bytes: start as u64,
            next_offset_bytes,
        })
    }

    pub(super) async fn rpc_bot_list_memory_history(
        &self,
        bot_id: BotId,
        before_id: Option<i64>,
        limit: Option<u32>,
    ) -> Result<Value, RemoteError> {
        let _svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let page_limit = limit.unwrap_or(20).clamp(1, 50) as usize;
        let fetch_limit = page_limit.saturating_add(1);

        let mut raw_entries = self
            .inner
            .runtime
            .db()
            .read(move |db| db.list_bot_memory_history_before(&bot_id, before_id, fetch_limit))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        let has_more = raw_entries.len() > page_limit;
        raw_entries.truncate(page_limit);

        let entries: Vec<RemoteBotMemoryHistoryMeta> = raw_entries
            .iter()
            .map(RemoteBotMemoryHistoryMeta::from)
            .collect();
        let next_before_id = has_more
            .then(|| entries.last().map(|entry| entry.id))
            .flatten();

        to_json_value(RemoteBotMemoryHistoryPage {
            entries,
            has_more,
            next_before_id,
        })
    }

    pub(super) async fn rpc_bot_get_memory_history_detail(
        &self,
        bot_id: BotId,
        history_id: i64,
    ) -> Result<Value, RemoteError> {
        let _svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let entry = self
            .inner
            .runtime
            .db()
            .read(move |db| db.get_bot_memory_history_entry(history_id))
            .await
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?
            .filter(|rec| rec.bot_id == bot_id)
            .ok_or_else(|| {
                RemoteError::new(
                    RemoteErrorCode::NotFound,
                    "Bot memory history entry not found",
                )
            })?;

        to_json_value(entry)
    }

    pub(super) async fn rpc_bot_write_file(
        &self,
        bot_id: BotId,
        file: RemoteBotFileKind,
        content: String,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let history_entry = match file {
            RemoteBotFileKind::Soul => {
                svc.save_soul(bot_id, content).await.map_err(bot_err)?;
                None
            }
            RemoteBotFileKind::Memory => svc
                .save_owner_memory(bot_id, content)
                .await
                .map_err(bot_err)?,
            RemoteBotFileKind::Agents => {
                return Err(RemoteError::new(
                    RemoteErrorCode::BadRequest,
                    "AGENTS.md is managed and read-only",
                ));
            }
        };

        to_json_value(RemoteBotWriteFileResult {
            ok: true,
            history_entry,
        })
    }

    pub(super) async fn rpc_bot_undo_memory_history(
        &self,
        bot_id: BotId,
        history_id: i64,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let restored = svc
            .undo_memory_history(bot_id, history_id)
            .await
            .map_err(bot_err)?;

        to_json_value(restored)
    }

    pub(super) async fn rpc_bot_automation_upsert(
        &self,
        req: BotAutomationUpsertRequest,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let precheck_update = if req.clear_precheck {
            FieldUpdate::Clear
        } else {
            req.precheck
                .clone()
                .map_or(FieldUpdate::Unchanged, FieldUpdate::Set)
        };

        let pipeline_update = if req.clear_pipeline {
            FieldUpdate::Clear
        } else {
            req.pipeline
                .clone()
                .map_or(FieldUpdate::Unchanged, FieldUpdate::Set)
        };

        let record = if let Some(automation_id) = req.automation_id {
            svc.update_automation(UpdateBotAutomationRequest {
                automation_id,
                name: Some(req.name),
                prompt: Some(req.prompt),
                schedule: Some(req.schedule),
                timezone: req
                    .timezone
                    .map_or(FieldUpdate::Unchanged, FieldUpdate::Set),
                target_mode: req.target_mode,
                precheck: precheck_update,
                pipeline: pipeline_update,
                enabled: req.enabled,
                missed_run_grace_ms: req.missed_run_grace_ms,
            })
            .await
            .map_err(bot_err)?
        } else {
            svc.create_automation(CreateBotAutomationRequest {
                bot_id: req.bot_id,
                name: req.name,
                prompt: req.prompt,
                schedule: req.schedule,
                timezone: req.timezone,
                target_mode: req.target_mode.unwrap_or_default(),
                precheck: req.precheck,
                pipeline: req.pipeline,
                enabled: req.enabled.unwrap_or(true),
                missed_run_grace_ms: req.missed_run_grace_ms,
            })
            .await
            .map_err(bot_err)?
        };

        to_json_value(RemoteBotAutomationSummary::from(&record))
    }

    pub(super) async fn rpc_bot_automation_delete(
        &self,
        automation_id: BotAutomationId,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

        let deleted = svc
            .delete_automation(automation_id)
            .await
            .map_err(bot_err)?;

        if !deleted {
            return Err(RemoteError::new(
                RemoteErrorCode::NotFound,
                "Bot automation not found",
            ));
        }

        ok_response()
    }

    pub(super) async fn rpc_bot_dry_run_automation_script(
        &self,
        bot_id: BotId,
        precheck: BotAutomationPrecheck,
        pipeline: Option<BotAutomationPipeline>,
    ) -> Result<Value, RemoteError> {
        let scheduler = self.bot_scheduler().ok_or_else(|| {
            RemoteError::new(
                RemoteErrorCode::Unavailable,
                "Bot automation scheduler is unavailable",
            )
        })?;

        let result = scheduler
            .dry_run_precheck(bot_id, precheck, pipeline)
            .await
            .map_err(bot_err)?;

        to_json_value(result)
    }
}
