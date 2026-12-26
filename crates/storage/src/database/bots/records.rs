//! SQLite persistence for `bots` records and atomic creation with their `bot_home` workspace.

use nmd_base::id::{BotId, ChatId, WorkspaceId};
use nmd_protocol::bot::{BotRecord, BotRecordPatch};
use rusqlite::{Result as SqliteResult, Row, params};

use crate::database::query_helpers::{RowCursor, apply_opt, exec_cached, query_all, query_opt};
use crate::database::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;
use crate::records::WorkspaceConfig;

fn map_bot_row(row: &Row<'_>) -> SqliteResult<BotRecord> {
    let mut c = RowCursor::new(row);
    let mut bot: BotRecord = c.json()?;
    bot.home_chat_id = c.opt_id()?;
    Ok(bot)
}

impl DbRead<'_> {
    pub fn list_bots(&self) -> Result<Vec<BotRecord>, StorageError> {
        let mut bots = query_all(
            self.raw(),
            "SELECT payload_json, home_chat_id FROM bots",
            [],
            map_bot_row,
        )?;
        bots.sort_by_key(|bot| (bot.sort_order, bot.created_at_ms));

        Ok(bots)
    }

    pub fn get_bot(&self, bot_id: &BotId) -> Result<Option<BotRecord>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, home_chat_id FROM bots WHERE id = ?1",
            [bot_id.as_str()],
            map_bot_row,
        )
    }

    pub fn get_bot_by_slug(&self, slug: &str) -> Result<Option<BotRecord>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, home_chat_id FROM bots WHERE slug = ?1",
            [slug],
            map_bot_row,
        )
    }

    pub fn get_bot_by_workspace_id(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<BotRecord>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, home_chat_id FROM bots WHERE workspace_id = ?1",
            [workspace_id.as_str()],
            map_bot_row,
        )
    }
}

impl DbWrite<'_> {
    /// Atomically creates a Bot's `WorkspaceType::BotHome` workspace and its `bots` row.
    pub fn create_bot_with_home_workspace(
        &mut self,
        home_workspace: &WorkspaceConfig,
        bot: &BotRecord,
    ) -> Result<(), StorageError> {
        if !home_workspace.workspace_type.is_bot_home() {
            return Err(StorageError::InvalidInput(
                "bot home workspace must have workspace_type = bot_home".to_string(),
            ));
        }
        if home_workspace.id != bot.workspace_id {
            return Err(StorageError::InvalidInput(
                "bot.workspace_id must match home_workspace.id".to_string(),
            ));
        }

        self.transaction(|tx| {
            tx.upsert_workspace(home_workspace, None)?;
            tx.insert_bot(bot)
        })
    }

    fn insert_bot(&mut self, bot: &BotRecord) -> Result<(), StorageError> {
        let payload_json = serde_json::to_string(bot)?;

        exec_cached(
            self.raw(),
            "INSERT INTO bots (
               id, slug, workspace_id, provider_id, home_chat_id, payload_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                bot.id.as_str(),
                bot.slug,
                bot.workspace_id.as_str(),
                bot.provider_id.as_str(),
                bot.home_chat_id.as_deref(),
                payload_json,
                u64_to_i64(bot.updated_at_ms),
            ],
        )?;

        Ok(())
    }

    pub fn update_bot(
        &mut self,
        bot_id: &BotId,
        patch: BotRecordPatch,
        updated_at_ms: u64,
    ) -> Result<BotRecord, StorageError> {
        self.transaction(|tx| {
            let mut bot = tx
                .read()
                .get_bot(bot_id)?
                .ok_or_else(|| StorageError::NotFound(format!("bot `{bot_id}` not found")))?;

            let name_changed = patch
                .name
                .as_ref()
                .is_some_and(|next_name| next_name != &bot.name);

            apply_opt(&mut bot.name, patch.name);
            apply_opt(&mut bot.provider_id, patch.provider_id);
            patch.model_override.apply_to(&mut bot.model_override);
            patch
                .thought_level_override
                .apply_to(&mut bot.thought_level_override);

            patch.permission_mode.apply_to(&mut bot.permission_mode);
            patch.avatar_emoji.apply_to(&mut bot.avatar_emoji);
            patch.avatar_color.apply_to(&mut bot.avatar_color);
            patch.home_chat_id.apply_to(&mut bot.home_chat_id);

            apply_opt(&mut bot.first_run, patch.first_run);
            apply_opt(&mut bot.paused, patch.paused);
            apply_opt(&mut bot.sort_order, patch.sort_order);
            apply_opt(&mut bot.config, patch.config);

            bot.updated_at_ms = updated_at_ms;
            let payload_json = serde_json::to_string(&bot)?;

            exec_cached(
                tx.raw(),
                "UPDATE bots
                 SET provider_id = ?1,
                     home_chat_id = ?2,
                     payload_json = ?3,
                     updated_at_ms = ?4
                 WHERE id = ?5",
                params![
                    bot.provider_id.as_str(),
                    bot.home_chat_id.as_deref(),
                    payload_json,
                    u64_to_i64(bot.updated_at_ms),
                    bot.id.as_str(),
                ],
            )?;

            if name_changed {
                tx.rename_workspace(&bot.workspace_id, &bot.name, updated_at_ms)?;
            }

            Ok(bot)
        })
    }

    /// Deletes a bot together with its `bot_home` workspace (cascading items, automations, runs,
    /// chats, and memory history) and returns all removed chat IDs.
    pub fn delete_bot(&mut self, bot_id: &BotId) -> Result<Vec<ChatId>, StorageError> {
        let Some(bot) = self.read().get_bot(bot_id)? else {
            return Ok(Vec::new());
        };
        self.delete_workspace(&bot.workspace_id)
    }
}
