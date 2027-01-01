//! Remote RPC handlers for Bot catalog listing, Home chat resolution, work items, and automations.

use nmd_base::FieldUpdate;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId, BotItemId, ProviderId};
use nmd_bot::home::managed_agents_md;
use nmd_bot::{
    BotError, BotItemRef, CreateBotAutomationRequest, CreateBotChatRequest, CreateBotInput,
    UpdateBotAutomationRequest, UpdateBotItemRequest,
};
use nmd_protocol::bot::{
    BotActorType, BotAutomationSchedule, BotAutomationTargetMode, BotItemStatus, BotSessionMode,
    BotUpdate,
};
use nmd_remote_core::protocol::{
    RemoteBotAutomationRunSummary, RemoteBotAutomationSummary, RemoteBotDetailPayload,
    RemoteBotFileKind, RemoteBotFilesPayload, RemoteBotItemSummary, RemoteBotSummary, RemoteError,
    RemoteErrorCode,
};
use serde_json::Value;

use crate::host_service::RemoteHostService;
use crate::host_service::rpc::{ok_response, to_json_value};

pub(super) struct BotCreateRequest {
    pub(super) name: String,
    pub(super) provider_id: ProviderId,
    pub(super) description: Option<String>,
    pub(super) avatar_emoji: Option<String>,
    pub(super) avatar_color: Option<String>,
}

pub(super) struct BotUpdateRequest {
    pub(super) bot_id: BotId,
    pub(super) name: Option<String>,
    pub(super) paused: Option<bool>,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) avatar_emoji: Option<String>,
    pub(super) avatar_color: Option<String>,
}

pub(super) struct BotAutomationUpsertRequest {
    pub(super) automation_id: Option<BotAutomationId>,
    pub(super) bot_id: BotId,
    pub(super) name: String,
    pub(super) prompt: String,
    pub(super) schedule: BotAutomationSchedule,
    pub(super) timezone: Option<String>,
    pub(super) target_mode: Option<BotAutomationTargetMode>,
    pub(super) enabled: Option<bool>,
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

        let items: Vec<RemoteBotItemSummary> = svc
            .items_snapshot()
            .items
            .iter()
            .filter(|item| item.bot_id == bot_id)
            .map(RemoteBotItemSummary::from)
            .collect();

        let auto_snap = svc.automations_snapshot();

        let automations: Vec<RemoteBotAutomationSummary> = auto_snap
            .automations
            .iter()
            .filter(|auto| auto.bot_id == bot_id)
            .map(RemoteBotAutomationSummary::from)
            .collect();

        let recent_runs: Vec<RemoteBotAutomationRunSummary> = auto_snap
            .recent_runs
            .iter()
            .filter(|run| run.bot_id == bot_id)
            .map(RemoteBotAutomationRunSummary::from)
            .collect();

        to_json_value(RemoteBotDetailPayload {
            bot,
            items,
            automations,
            recent_runs,
        })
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
                model_override: None,
                thought_level_override: None,
                permission_mode: None,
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
            avatar_emoji: req
                .avatar_emoji
                .map_or(FieldUpdate::Unchanged, FieldUpdate::Set),
            avatar_color: req
                .avatar_color
                .map_or(FieldUpdate::Unchanged, FieldUpdate::Set),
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

    pub(super) async fn rpc_bot_read_files(&self, bot_id: BotId) -> Result<Value, RemoteError> {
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

        to_json_value(RemoteBotFilesPayload {
            bot_id,
            soul_md: files.soul,
            memory_md: files.memory,
            agents_md: managed_agents_md(&bot_name),
        })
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

        match file {
            RemoteBotFileKind::Soul => {
                svc.save_soul(bot_id, content).await.map_err(bot_err)?;
            }
            RemoteBotFileKind::Memory => {
                let _ = svc
                    .save_owner_memory(bot_id, content)
                    .await
                    .map_err(bot_err)?;
            }
        }

        ok_response()
    }

    pub(super) async fn rpc_bot_automation_upsert(
        &self,
        req: BotAutomationUpsertRequest,
    ) -> Result<Value, RemoteError> {
        let svc = self.bot_service().ok_or_else(|| {
            RemoteError::new(RemoteErrorCode::Unavailable, "Bots feature is disabled")
        })?;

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
                precheck: FieldUpdate::Unchanged,
                pipeline: FieldUpdate::Unchanged,
                enabled: req.enabled,
                missed_run_grace_ms: None,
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
                precheck: None,
                pipeline: None,
                enabled: req.enabled.unwrap_or(true),
                missed_run_grace_ms: None,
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
}
