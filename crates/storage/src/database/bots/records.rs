//! SQLite persistence for `bots` records and atomic creation with their `bot_home` workspace.

use nmd_base::id::{BotId, ChatId, ProviderId, WorkspaceId};
use nmd_protocol::bot::{BotRecord, BotRecordPatch};
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};
use serde_json::{Value, json};

use crate::database::query_helpers::{RowCursor, parse_json_logged};
use crate::database::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;
use crate::records::WorkspaceConfig;

const BOT_SELECT_COLUMNS: &str = "id, name, slug, workspace_id, provider_id,
  model_override, thought_level_override, permission_mode, avatar_emoji, avatar_color,
  home_chat_id, first_run, paused, sort_order, config_json, created_at_ms, updated_at_ms";

fn map_bot_row(row: &Row<'_>) -> SqliteResult<BotRecord> {
    let mut c = RowCursor::new(row);
    let id: BotId = c.id()?;
    let name = c.text()?;
    let slug = c.text()?;
    let workspace_id: WorkspaceId = c.id()?;
    let provider_id: ProviderId = c.id()?;
    let model_override = c.opt_non_empty_text()?;
    let thought_level_override = c.opt_non_empty_text()?;
    let permission_mode = c.opt_non_empty_text()?;
    let avatar_emoji = c.opt_non_empty_text()?;
    let avatar_color = c.opt_non_empty_text()?;
    let home_chat_id: Option<ChatId> = c.opt_id()?;
    let first_run = c.bool_nonzero()?;
    let paused = c.bool_nonzero()?;
    let sort_order: i64 = c.next()?;
    let config_raw = c.text()?;
    let created_at_ms = c.u64_ms()?;
    let updated_at_ms = c.u64_ms()?;

    let config =
        parse_json_logged::<Value>(&config_raw, "bots.config_json").unwrap_or_else(|| json!({}));

    Ok(BotRecord {
        id,
        name,
        slug,
        workspace_id,
        provider_id,
        model_override,
        thought_level_override,
        permission_mode,
        avatar_emoji,
        avatar_color,
        home_chat_id,
        first_run,
        paused,
        sort_order,
        config,
        created_at_ms,
        updated_at_ms,
    })
}

impl DbRead<'_> {
    pub fn list_bots(&self) -> Result<Vec<BotRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_SELECT_COLUMNS}
             FROM bots
             ORDER BY sort_order ASC, created_at_ms ASC"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;
        let rows = statement.query_map([], map_bot_row)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn get_bot(&self, bot_id: &BotId) -> Result<Option<BotRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_SELECT_COLUMNS}
             FROM bots
             WHERE id = ?1"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;
        statement
            .query_row([bot_id.as_str()], map_bot_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn get_bot_by_slug(&self, slug: &str) -> Result<Option<BotRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_SELECT_COLUMNS}
             FROM bots
             WHERE slug = ?1"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;
        statement
            .query_row([slug], map_bot_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn get_bot_by_workspace_id(
        &self,
        workspace_id: &WorkspaceId,
    ) -> Result<Option<BotRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_SELECT_COLUMNS}
             FROM bots
             WHERE workspace_id = ?1"
        );
        let mut statement = self.raw().prepare_cached(&sql)?;
        statement
            .query_row([workspace_id.as_str()], map_bot_row)
            .optional()
            .map_err(StorageError::from)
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
            tx.insert_bot(bot)?;
            Ok(())
        })
    }

    fn insert_bot(&mut self, bot: &BotRecord) -> Result<(), StorageError> {
        let config_json = serde_json::to_string(&bot.config)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO bots (
               id, name, slug, workspace_id, provider_id, model_override, thought_level_override,
               permission_mode, avatar_emoji, avatar_color, home_chat_id, first_run, paused,
               sort_order, config_json, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        )?;

        statement.execute(params![
            bot.id.as_str(),
            bot.name,
            bot.slug,
            bot.workspace_id.as_str(),
            bot.provider_id.as_str(),
            bot.model_override.as_deref(),
            bot.thought_level_override.as_deref(),
            bot.permission_mode.as_deref(),
            bot.avatar_emoji.as_deref(),
            bot.avatar_color.as_deref(),
            bot.home_chat_id.as_deref(),
            i64::from(bot.first_run),
            i64::from(bot.paused),
            bot.sort_order,
            config_json,
            u64_to_i64(bot.created_at_ms),
            u64_to_i64(bot.updated_at_ms),
        ])?;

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

            if let Some(name) = patch.name {
                bot.name = name;
            }
            if let Some(provider_id) = patch.provider_id {
                bot.provider_id = provider_id;
            }

            patch.model_override.apply_to(&mut bot.model_override);
            patch
                .thought_level_override
                .apply_to(&mut bot.thought_level_override);
            patch.permission_mode.apply_to(&mut bot.permission_mode);
            patch.avatar_emoji.apply_to(&mut bot.avatar_emoji);
            patch.avatar_color.apply_to(&mut bot.avatar_color);
            patch.home_chat_id.apply_to(&mut bot.home_chat_id);

            if let Some(first_run) = patch.first_run {
                bot.first_run = first_run;
            }
            if let Some(paused) = patch.paused {
                bot.paused = paused;
            }
            if let Some(sort_order) = patch.sort_order {
                bot.sort_order = sort_order;
            }
            if let Some(config) = patch.config {
                bot.config = config;
            }

            bot.updated_at_ms = updated_at_ms;
            let config_json = serde_json::to_string(&bot.config)?;

            let mut statement = tx.raw().prepare_cached(
                "UPDATE bots
                 SET name = ?1,
                     provider_id = ?2,
                     model_override = ?3,
                     thought_level_override = ?4,
                     permission_mode = ?5,
                     avatar_emoji = ?6,
                     avatar_color = ?7,
                     home_chat_id = ?8,
                     first_run = ?9,
                     paused = ?10,
                     sort_order = ?11,
                     config_json = ?12,
                     updated_at_ms = ?13
                 WHERE id = ?14",
            )?;

            statement.execute(params![
                bot.name,
                bot.provider_id.as_str(),
                bot.model_override.as_deref(),
                bot.thought_level_override.as_deref(),
                bot.permission_mode.as_deref(),
                bot.avatar_emoji.as_deref(),
                bot.avatar_color.as_deref(),
                bot.home_chat_id.as_deref(),
                i64::from(bot.first_run),
                i64::from(bot.paused),
                bot.sort_order,
                config_json,
                u64_to_i64(bot.updated_at_ms),
                bot.id.as_str(),
            ])?;

            if name_changed {
                let mut ws_stmt = tx.raw().prepare_cached(
                    "UPDATE workspaces SET name = ?1, updated_at_ms = ?2 WHERE id = ?3",
                )?;

                ws_stmt.execute(params![
                    bot.name,
                    u64_to_i64(updated_at_ms),
                    bot.workspace_id.as_str(),
                ])?;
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
