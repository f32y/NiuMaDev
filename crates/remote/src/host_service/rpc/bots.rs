//! Remote RPC handlers for Bot catalog listing, Home chat resolution/creation, and pause toggles.

use nmd_base::id::BotId;
use nmd_bot::CreateBotChatRequest;
use nmd_protocol::bot::{BotSessionMode, BotUpdate};
use nmd_remote_core::protocol::{RemoteBotSummary, RemoteError, RemoteErrorCode};
use serde_json::Value;

use crate::host_service::RemoteHostService;
use crate::host_service::rpc::to_json_value;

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
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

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
            .map_err(|err| RemoteError::new(RemoteErrorCode::Internal, err.to_string()))?;

        to_json_value(RemoteBotSummary::from(&summary))
    }
}
