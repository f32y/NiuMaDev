//! SQLite persistence for Bots, Bot Items (with optimistic locking and timeline events),
//! Bot Automations & Runs, and `MEMORY.md` audit history.

use std::collections::HashMap;

use nmd_base::FieldPatch;
use nmd_base::id::{
    BotAutomationId, BotAutomationRunId, BotId, BotItemId, ChatId, ProviderId, WorkspaceId,
};
use nmd_protocol::bot::{
    BotActorType, BotAutomationPatch, BotAutomationPrecheck, BotAutomationPrecheckResult,
    BotAutomationRecord, BotAutomationRunPatch, BotAutomationRunRecord, BotAutomationRunStatus,
    BotAutomationSchedule, BotAutomationTargetMode, BotAutomationTriggerType, BotItemCreateInput,
    BotItemEventRecord, BotItemEventType, BotItemLink, BotItemQuestion, BotItemRecord,
    BotItemStatus, BotItemUpdateInput, BotMemoryHistoryEntry, BotRecord, BotRecordPatch,
};
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};
use serde_json::{Value, json};
use tracing::warn;

use super::{DbRead, DbWrite, i64_to_u64, parse_validated_array_json, u64_to_i64};
use crate::error::StorageError;
use crate::records::WorkspaceConfig;

/// Maximum number of retained automation run records per automation.
pub const DEFAULT_BOT_AUTOMATION_RUNS_RETENTION: usize = 100;

/// Maximum number of retained `MEMORY.md` history records per bot.
pub const DEFAULT_BOT_MEMORY_HISTORY_RETENTION: usize = 50;

const BOT_SELECT_COLUMNS: &str = "id, name, slug, workspace_id, provider_id,
  model_override, thought_level_override, permission_mode, avatar_emoji, avatar_color,
  home_chat_id, first_run, paused, sort_order, config_json, created_at_ms, updated_at_ms";

const BOT_ITEM_SELECT_COLUMNS: &str = "id, bot_id, number, origin_chat_id, title, description,
  done_means, status, wait_note, question_json, links_json, version, last_activity_ms,
  created_at_ms, updated_at_ms";

const BOT_ITEM_EVENT_SELECT_COLUMNS: &str =
    "id, item_id, event_type, actor_type, payload_json, created_at_ms";

const BOT_AUTOMATION_SELECT_COLUMNS: &str = "id, bot_id, name, prompt, schedule_json, timezone,
  target_mode_json, precheck_json, enabled, once, missed_run_grace_ms, next_run_at_ms,
  last_run_at_ms, created_at_ms, updated_at_ms";

const BOT_AUTOMATION_RUN_SELECT_COLUMNS: &str = "id, automation_id, bot_id, trigger_type, status,
  scheduled_for_ms, started_at_ms, finished_at_ms, chat_id, precheck_json, summary_text,
  error_text, created_at_ms";

const BOT_MEMORY_HISTORY_SELECT_COLUMNS: &str =
    "id, bot_id, author_type, author_chat_id, summary, before_text, after_text, created_at_ms";

fn map_bot_row(row: &Row<'_>) -> SqliteResult<BotRecord> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let slug: String = row.get(2)?;
    let workspace_id: String = row.get(3)?;
    let provider_id: String = row.get(4)?;
    let model_override: Option<String> = row.get(5)?;
    let thought_level_override: Option<String> = row.get(6)?;
    let permission_mode: Option<String> = row.get(7)?;
    let avatar_emoji: Option<String> = row.get(8)?;
    let avatar_color: Option<String> = row.get(9)?;
    let home_chat_id: Option<String> = row.get(10)?;
    let first_run: i64 = row.get(11)?;
    let paused: i64 = row.get(12)?;
    let sort_order: i64 = row.get(13)?;
    let config_json: String = row.get(14)?;
    let created_at_ms: i64 = row.get(15)?;
    let updated_at_ms: i64 = row.get(16)?;

    let config = match serde_json::from_str::<Value>(&config_json) {
        Ok(value) => value,
        Err(error) => {
            warn!(bot_id = %id, %error, "ignoring corrupted bots.config_json");

            json!({})
        }
    };

    Ok(BotRecord {
        id: BotId::from(id),
        name,
        slug,
        workspace_id: WorkspaceId::from(workspace_id),
        provider_id: ProviderId::from(provider_id),
        model_override: model_override.filter(|value| !value.is_empty()),
        thought_level_override: thought_level_override.filter(|value| !value.is_empty()),
        permission_mode: permission_mode.filter(|value| !value.is_empty()),
        avatar_emoji: avatar_emoji.filter(|value| !value.is_empty()),
        avatar_color: avatar_color.filter(|value| !value.is_empty()),
        home_chat_id: home_chat_id
            .filter(|value| !value.is_empty())
            .map(ChatId::from),
        first_run: first_run != 0,
        paused: paused != 0,
        sort_order,
        config,
        created_at_ms: i64_to_u64(created_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

fn map_bot_item_row(row: &Row<'_>) -> SqliteResult<BotItemRecord> {
    let id: String = row.get(0)?;
    let bot_id: String = row.get(1)?;
    let number: i64 = row.get(2)?;
    let origin_chat_id: Option<String> = row.get(3)?;
    let title: String = row.get(4)?;
    let description: String = row.get(5)?;
    let done_means: String = row.get(6)?;
    let status_raw: String = row.get(7)?;
    let wait_note: Option<String> = row.get(8)?;
    let question_json: Option<String> = row.get(9)?;
    let links_json: Option<String> = row.get(10)?;
    let version: i64 = row.get(11)?;
    let last_activity_ms: i64 = row.get(12)?;
    let created_at_ms: i64 = row.get(13)?;
    let updated_at_ms: i64 = row.get(14)?;

    let question =
        question_json.and_then(|raw| match serde_json::from_str::<BotItemQuestion>(&raw) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                warn!(item_id = %id, %error, "ignoring corrupted bot_items.question_json");

                None
            }
        });

    Ok(BotItemRecord {
        id: BotItemId::from(id),
        bot_id: BotId::from(bot_id),
        number: i64_to_u64(number),
        origin_chat_id: origin_chat_id
            .filter(|value| !value.is_empty())
            .map(ChatId::from),
        title,
        description,
        done_means,
        status: BotItemStatus::parse(&status_raw).unwrap_or(BotItemStatus::Planned),
        wait_note: wait_note.filter(|value| !value.is_empty()),
        question,
        links: parse_validated_array_json::<BotItemLink>(
            links_json.as_deref(),
            "bot_items.links_json",
        ),
        version: i64_to_u64(version).max(1),
        last_activity_at_ms: i64_to_u64(last_activity_ms),
        created_at_ms: i64_to_u64(created_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

fn map_bot_item_event_row(row: &Row<'_>) -> SqliteResult<BotItemEventRecord> {
    let id: i64 = row.get(0)?;
    let item_id: String = row.get(1)?;
    let event_type_raw: String = row.get(2)?;
    let actor_type_raw: String = row.get(3)?;
    let payload_json: String = row.get(4)?;
    let created_at_ms: i64 = row.get(5)?;

    let payload = match serde_json::from_str::<Value>(&payload_json) {
        Ok(value) => value,
        Err(error) => {
            warn!(event_id = id, %error, "ignoring corrupted bot_item_events.payload_json");

            json!({})
        }
    };

    Ok(BotItemEventRecord {
        id,
        item_id: BotItemId::from(item_id),
        event_type: BotItemEventType::parse(&event_type_raw),
        actor_type: BotActorType::parse(&actor_type_raw),
        payload,
        created_at_ms: i64_to_u64(created_at_ms),
    })
}

fn map_bot_automation_row(row: &Row<'_>) -> SqliteResult<BotAutomationRecord> {
    let id: String = row.get(0)?;
    let bot_id: String = row.get(1)?;
    let name: String = row.get(2)?;
    let prompt: String = row.get(3)?;
    let schedule_json: String = row.get(4)?;
    let timezone: Option<String> = row.get(5)?;
    let target_mode_json: String = row.get(6)?;
    let precheck_json: Option<String> = row.get(7)?;
    let enabled: i64 = row.get(8)?;
    let once: i64 = row.get(9)?;
    let missed_run_grace_ms: i64 = row.get(10)?;
    let next_run_at_ms: Option<i64> = row.get(11)?;
    let last_run_at_ms: Option<i64> = row.get(12)?;
    let created_at_ms: i64 = row.get(13)?;
    let updated_at_ms: i64 = row.get(14)?;

    let schedule = match serde_json::from_str::<BotAutomationSchedule>(&schedule_json) {
        Ok(value) => value,
        Err(error) => {
            warn!(automation_id = %id, %error, "failed to parse bot_automations.schedule_json");

            BotAutomationSchedule::Cron {
                expression: String::new(),
            }
        }
    };

    let target_mode = match serde_json::from_str::<BotAutomationTargetMode>(&target_mode_json) {
        Ok(value) => value,
        Err(error) => {
            warn!(automation_id = %id, %error, "failed to parse bot_automations.target_mode_json");

            BotAutomationTargetMode::NewChat
        }
    };

    let precheck = precheck_json.and_then(|raw| {
        match serde_json::from_str::<BotAutomationPrecheck>(&raw) {
            Ok(value) => Some(value),
            Err(error) => {
                warn!(automation_id = %id, %error, "ignoring corrupted bot_automations.precheck_json");

                None
            }
        }
    });

    Ok(BotAutomationRecord {
        id: BotAutomationId::from(id),
        bot_id: BotId::from(bot_id),
        name,
        prompt,
        schedule,
        timezone: timezone.filter(|value| !value.is_empty()),
        target_mode,
        precheck,
        enabled: enabled != 0,
        once: once != 0,
        missed_run_grace_ms: i64_to_u64(missed_run_grace_ms),
        next_run_at_ms: next_run_at_ms.map(i64_to_u64),
        last_run_at_ms: last_run_at_ms.map(i64_to_u64),
        created_at_ms: i64_to_u64(created_at_ms),
        updated_at_ms: i64_to_u64(updated_at_ms),
    })
}

fn map_bot_automation_run_row(row: &Row<'_>) -> SqliteResult<BotAutomationRunRecord> {
    let id: String = row.get(0)?;
    let automation_id: String = row.get(1)?;
    let bot_id: String = row.get(2)?;
    let trigger_type_raw: String = row.get(3)?;
    let status_raw: String = row.get(4)?;
    let scheduled_for_ms: i64 = row.get(5)?;
    let started_at_ms: Option<i64> = row.get(6)?;
    let finished_at_ms: Option<i64> = row.get(7)?;
    let chat_id: Option<String> = row.get(8)?;
    let precheck_json: Option<String> = row.get(9)?;
    let summary_text: Option<String> = row.get(10)?;
    let error_text: Option<String> = row.get(11)?;
    let created_at_ms: i64 = row.get(12)?;

    let precheck = precheck_json.and_then(|raw| {
        match serde_json::from_str::<BotAutomationPrecheckResult>(&raw) {
            Ok(value) => Some(value),
            Err(error) => {
                warn!(run_id = %id, %error, "ignoring corrupted bot_automation_runs.precheck_json");

                None
            }
        }
    });

    Ok(BotAutomationRunRecord {
        id: BotAutomationRunId::from(id),
        automation_id: BotAutomationId::from(automation_id),
        bot_id: BotId::from(bot_id),
        trigger_type: BotAutomationTriggerType::parse(&trigger_type_raw),
        status: BotAutomationRunStatus::parse(&status_raw),
        scheduled_for_ms: i64_to_u64(scheduled_for_ms),
        started_at_ms: started_at_ms.map(i64_to_u64),
        finished_at_ms: finished_at_ms.map(i64_to_u64),
        chat_id: chat_id.filter(|value| !value.is_empty()).map(ChatId::from),
        precheck,
        summary_text,
        error_text,
        created_at_ms: i64_to_u64(created_at_ms),
    })
}

fn map_bot_memory_history_row(row: &Row<'_>) -> SqliteResult<BotMemoryHistoryEntry> {
    let id: i64 = row.get(0)?;
    let bot_id: String = row.get(1)?;
    let author_type_raw: String = row.get(2)?;
    let author_chat_id: Option<String> = row.get(3)?;
    let summary: String = row.get(4)?;
    let before_text: String = row.get(5)?;
    let after_text: String = row.get(6)?;
    let created_at_ms: i64 = row.get(7)?;

    Ok(BotMemoryHistoryEntry {
        id,
        bot_id: BotId::from(bot_id),
        author_type: BotActorType::parse(&author_type_raw),
        author_chat_id: author_chat_id
            .filter(|value| !value.is_empty())
            .map(ChatId::from),
        summary,
        before_text,
        after_text,
        created_at_ms: i64_to_u64(created_at_ms),
    })
}

impl DbRead<'_> {
    // -------------------------------------------------------------------------
    // Bots
    // -------------------------------------------------------------------------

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

    // -------------------------------------------------------------------------
    // Bot Items & Events
    // -------------------------------------------------------------------------

    pub fn list_bot_items(
        &self,
        bot_id: Option<&BotId>,
        status: Option<BotItemStatus>,
        limit: Option<usize>,
    ) -> Result<Vec<BotItemRecord>, StorageError> {
        let limit_i64 = limit.map(|value| value.min(i64::MAX as usize) as i64);

        match (bot_id, status) {
            (Some(bot_id), Some(status)) => {
                let sql = format!(
                    "SELECT {BOT_ITEM_SELECT_COLUMNS}
                     FROM bot_items
                     WHERE bot_id = ?1 AND status = ?2
                     ORDER BY updated_at_ms DESC, number DESC
                     LIMIT ?3"
                );

                let mut statement = self.raw().prepare_cached(&sql)?;

                let rows = statement.query_map(
                    params![
                        bot_id.as_str(),
                        status.as_str(),
                        limit_i64.unwrap_or(i64::MAX),
                    ],
                    map_bot_item_row,
                )?;

                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(StorageError::from)
            }
            (Some(bot_id), None) => {
                let sql = format!(
                    "SELECT {BOT_ITEM_SELECT_COLUMNS}
                     FROM bot_items
                     WHERE bot_id = ?1
                     ORDER BY updated_at_ms DESC, number DESC
                     LIMIT ?2"
                );

                let mut statement = self.raw().prepare_cached(&sql)?;

                let rows = statement.query_map(
                    params![bot_id.as_str(), limit_i64.unwrap_or(i64::MAX)],
                    map_bot_item_row,
                )?;

                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(StorageError::from)
            }
            (None, Some(status)) => {
                let sql = format!(
                    "SELECT {BOT_ITEM_SELECT_COLUMNS}
                     FROM bot_items
                     WHERE status = ?1
                     ORDER BY updated_at_ms DESC, number DESC
                     LIMIT ?2"
                );

                let mut statement = self.raw().prepare_cached(&sql)?;

                let rows = statement.query_map(
                    params![status.as_str(), limit_i64.unwrap_or(i64::MAX)],
                    map_bot_item_row,
                )?;

                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(StorageError::from)
            }
            (None, None) => {
                let sql = format!(
                    "SELECT {BOT_ITEM_SELECT_COLUMNS}
                     FROM bot_items
                     ORDER BY updated_at_ms DESC, number DESC
                     LIMIT ?1"
                );

                let mut statement = self.raw().prepare_cached(&sql)?;

                let rows = statement
                    .query_map(params![limit_i64.unwrap_or(i64::MAX)], map_bot_item_row)?;

                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(StorageError::from)
            }
        }
    }

    pub fn get_bot_item(&self, item_id: &BotItemId) -> Result<Option<BotItemRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_ITEM_SELECT_COLUMNS}
             FROM bot_items
             WHERE id = ?1"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row([item_id.as_str()], map_bot_item_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn get_bot_item_by_number(
        &self,
        bot_id: &BotId,
        number: u64,
    ) -> Result<Option<BotItemRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_ITEM_SELECT_COLUMNS}
             FROM bot_items
             WHERE bot_id = ?1 AND number = ?2"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row(
                params![bot_id.as_str(), u64_to_i64(number)],
                map_bot_item_row,
            )
            .optional()
            .map_err(StorageError::from)
    }

    pub fn list_bot_item_events(
        &self,
        item_id: &BotItemId,
        limit: Option<usize>,
    ) -> Result<Vec<BotItemEventRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_ITEM_EVENT_SELECT_COLUMNS}
             FROM bot_item_events
             WHERE item_id = ?1
             ORDER BY id ASC
             LIMIT ?2"
        );

        let limit_i64 = limit
            .map(|value| value.min(i64::MAX as usize) as i64)
            .unwrap_or(i64::MAX);

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows =
            statement.query_map(params![item_id.as_str(), limit_i64], map_bot_item_event_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    /// Returns the count of `needs_you` items grouped by `BotId`.
    pub fn count_bot_needs_you_items(&self) -> Result<HashMap<BotId, u32>, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "SELECT bot_id, COUNT(*)
             FROM bot_items
             WHERE status = 'needs_you'
             GROUP BY bot_id",
        )?;

        let rows = statement.query_map([], |row| {
            let bot_id: String = row.get(0)?;
            let count: i64 = row.get(1)?;

            Ok((
                BotId::from(bot_id),
                u32::try_from(count).unwrap_or(u32::MAX),
            ))
        })?;

        let mut counts = HashMap::new();

        for row in rows {
            let (bot_id, count) = row?;

            counts.insert(bot_id, count);
        }

        Ok(counts)
    }

    // -------------------------------------------------------------------------
    // Bot Automations & Runs
    // -------------------------------------------------------------------------

    pub fn list_bot_automations(
        &self,
        bot_id: Option<&BotId>,
    ) -> Result<Vec<BotAutomationRecord>, StorageError> {
        if let Some(bot_id) = bot_id {
            let sql = format!(
                "SELECT {BOT_AUTOMATION_SELECT_COLUMNS}
                 FROM bot_automations
                 WHERE bot_id = ?1
                 ORDER BY created_at_ms DESC"
            );

            let mut statement = self.raw().prepare_cached(&sql)?;

            let rows = statement.query_map([bot_id.as_str()], map_bot_automation_row)?;

            return rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from);
        }

        let sql = format!(
            "SELECT {BOT_AUTOMATION_SELECT_COLUMNS}
             FROM bot_automations
             ORDER BY created_at_ms DESC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([], map_bot_automation_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn list_due_bot_automations(
        &self,
        now_ms: u64,
    ) -> Result<Vec<BotAutomationRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_AUTOMATION_SELECT_COLUMNS}
             FROM bot_automations
             WHERE enabled = 1 AND next_run_at_ms IS NOT NULL AND next_run_at_ms <= ?1
             ORDER BY next_run_at_ms ASC, created_at_ms ASC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([u64_to_i64(now_ms)], map_bot_automation_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn get_bot_automation(
        &self,
        automation_id: &BotAutomationId,
    ) -> Result<Option<BotAutomationRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_AUTOMATION_SELECT_COLUMNS}
             FROM bot_automations
             WHERE id = ?1"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row([automation_id.as_str()], map_bot_automation_row)
            .optional()
            .map_err(StorageError::from)
    }

    pub fn list_bot_automation_runs(
        &self,
        automation_id: &BotAutomationId,
        limit: usize,
    ) -> Result<Vec<BotAutomationRunRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_AUTOMATION_RUN_SELECT_COLUMNS}
             FROM bot_automation_runs
             WHERE automation_id = ?1
             ORDER BY created_at_ms DESC
             LIMIT ?2"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map(
            params![automation_id.as_str(), limit.min(i64::MAX as usize) as i64],
            map_bot_automation_run_row,
        )?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn list_recent_bot_automation_runs(
        &self,
        bot_id: Option<&BotId>,
        limit: usize,
    ) -> Result<Vec<BotAutomationRunRecord>, StorageError> {
        let limit_i64 = limit.min(i64::MAX as usize) as i64;

        if let Some(bot_id) = bot_id {
            let sql = format!(
                "SELECT {BOT_AUTOMATION_RUN_SELECT_COLUMNS}
                 FROM bot_automation_runs
                 WHERE bot_id = ?1
                 ORDER BY created_at_ms DESC
                 LIMIT ?2"
            );

            let mut statement = self.raw().prepare_cached(&sql)?;

            let rows = statement.query_map(
                params![bot_id.as_str(), limit_i64],
                map_bot_automation_run_row,
            )?;

            return rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(StorageError::from);
        }

        let sql = format!(
            "SELECT {BOT_AUTOMATION_RUN_SELECT_COLUMNS}
             FROM bot_automation_runs
             ORDER BY created_at_ms DESC
             LIMIT ?1"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([limit_i64], map_bot_automation_run_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn list_non_terminal_bot_automation_runs(
        &self,
    ) -> Result<Vec<BotAutomationRunRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_AUTOMATION_RUN_SELECT_COLUMNS}
             FROM bot_automation_runs
             WHERE status IN ('pending', 'prechecking', 'running')
             ORDER BY created_at_ms ASC"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map([], map_bot_automation_run_row)?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn get_bot_automation_run(
        &self,
        run_id: &BotAutomationRunId,
    ) -> Result<Option<BotAutomationRunRecord>, StorageError> {
        let sql = format!(
            "SELECT {BOT_AUTOMATION_RUN_SELECT_COLUMNS}
             FROM bot_automation_runs
             WHERE id = ?1"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row([run_id.as_str()], map_bot_automation_run_row)
            .optional()
            .map_err(StorageError::from)
    }

    // -------------------------------------------------------------------------
    // Bot Memory History
    // -------------------------------------------------------------------------

    pub fn list_bot_memory_history(
        &self,
        bot_id: &BotId,
        limit: usize,
    ) -> Result<Vec<BotMemoryHistoryEntry>, StorageError> {
        let sql = format!(
            "SELECT {BOT_MEMORY_HISTORY_SELECT_COLUMNS}
             FROM bot_memory_history
             WHERE bot_id = ?1
             ORDER BY id DESC
             LIMIT ?2"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        let rows = statement.query_map(
            params![bot_id.as_str(), limit.min(i64::MAX as usize) as i64],
            map_bot_memory_history_row,
        )?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StorageError::from)
    }

    pub fn get_bot_memory_history_entry(
        &self,
        entry_id: i64,
    ) -> Result<Option<BotMemoryHistoryEntry>, StorageError> {
        let sql = format!(
            "SELECT {BOT_MEMORY_HISTORY_SELECT_COLUMNS}
             FROM bot_memory_history
             WHERE id = ?1"
        );

        let mut statement = self.raw().prepare_cached(&sql)?;

        statement
            .query_row([entry_id], map_bot_memory_history_row)
            .optional()
            .map_err(StorageError::from)
    }
}

impl DbWrite<'_> {
    // -------------------------------------------------------------------------
    // Bots
    // -------------------------------------------------------------------------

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

    // -------------------------------------------------------------------------
    // Bot Items & Events
    // -------------------------------------------------------------------------

    pub fn create_bot_item(
        &mut self,
        input: BotItemCreateInput,
    ) -> Result<BotItemRecord, StorageError> {
        let title = input.title.trim().to_string();

        if title.is_empty() {
            return Err(StorageError::InvalidInput(
                "bot item title cannot be empty".to_string(),
            ));
        }

        self.transaction(|tx| {
            let next_number: i64 = {
                let mut statement = tx.raw().prepare_cached(
                    "SELECT COALESCE(MAX(number), 0) + 1 FROM bot_items WHERE bot_id = ?1",
                )?;

                statement.query_row([input.bot_id.as_str()], |row| row.get(0))?
            };

            let question_json = input
                .question
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;

            let links_json = serde_json::to_string(&input.links)?;

            {
                let mut statement = tx.raw().prepare_cached(
                    "INSERT INTO bot_items (
                       id, bot_id, number, origin_chat_id, title, description, done_means,
                       status, wait_note, question_json, links_json, version, last_activity_ms,
                       created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12, ?12, ?12)",
                )?;

                statement.execute(params![
                    input.id.as_str(),
                    input.bot_id.as_str(),
                    next_number,
                    input.origin_chat_id.as_deref(),
                    title,
                    input.description,
                    input.done_means,
                    input.status.as_str(),
                    input.wait_note.as_deref(),
                    question_json.as_deref(),
                    links_json,
                    u64_to_i64(input.now_ms),
                ])?;
            }

            tx.insert_bot_item_event(
                &input.id,
                BotItemEventType::Created,
                input.actor_type,
                &json!({ "title": title, "status": input.status.as_str() }),
                input.now_ms,
            )?;

            if let Some(question) = &input.question {
                tx.insert_bot_item_event(
                    &input.id,
                    BotItemEventType::Asked,
                    input.actor_type,
                    &json!({ "ask": question.ask, "options": question.options }),
                    input.now_ms,
                )?;
            }

            Ok(BotItemRecord {
                id: input.id,
                bot_id: input.bot_id,
                number: i64_to_u64(next_number),
                origin_chat_id: input.origin_chat_id,
                title,
                description: input.description,
                done_means: input.done_means,
                status: input.status,
                wait_note: input.wait_note,
                question: input.question,
                links: input.links,
                version: 1,
                last_activity_at_ms: input.now_ms,
                created_at_ms: input.now_ms,
                updated_at_ms: input.now_ms,
            })
        })
    }

    /// Updates a Bot item inside a savepoint, rejecting stale `expected_version` with
    /// `StorageError::Conflict`, incrementing `version`, and appending audit timeline events.
    pub fn update_bot_item(
        &mut self,
        item_id: &BotItemId,
        input: BotItemUpdateInput,
    ) -> Result<BotItemRecord, StorageError> {
        self.transaction(|tx| {
            let mut item = tx
                .read()
                .get_bot_item(item_id)?
                .ok_or_else(|| StorageError::NotFound(format!("bot item `{item_id}` not found")))?;

            if let Some(expected) = input.expected_version
                && item.version != expected
            {
                return Err(StorageError::Conflict(format!(
                    "bot item #{} version mismatch (expected {}, current {})",
                    item.number, expected, item.version
                )));
            }

            let actor = input.actor_type.unwrap_or(BotActorType::Bot);
            let prev_status = item.status;

            let mut mutated = false;

            if let Some(title) = input.title {
                let trimmed = title.trim().to_string();

                if trimmed.is_empty() {
                    return Err(StorageError::InvalidInput(
                        "bot item title cannot be empty".to_string(),
                    ));
                }

                if trimmed != item.title {
                    item.title = trimmed;
                    mutated = true;
                }
            }

            if let Some(description) = input.description
                && description != item.description
            {
                item.description = description;
                mutated = true;
            }

            if let Some(done_means) = input.done_means
                && done_means != item.done_means
            {
                item.done_means = done_means;
                mutated = true;
            }

            let status_changed = input.status.is_some_and(|next| next != prev_status);

            if let Some(status) = input.status {
                item.status = status;

                if status != prev_status {
                    mutated = true;
                }
            }

            let mut next_wait_note = item.wait_note.clone();

            input.wait_note.apply_to(&mut next_wait_note);

            if next_wait_note != item.wait_note {
                item.wait_note = next_wait_note;
                mutated = true;
            }

            let new_question = match &input.question {
                FieldPatch::Set(question) => Some(question.clone()),
                _ => None,
            };

            let mut next_question = item.question.clone();

            input.question.apply_to(&mut next_question);

            if next_question != item.question {
                item.question = next_question;
                mutated = true;
            }

            let mut added_links = Vec::new();

            for link in input.append_links {
                if !item.links.contains(&link) {
                    item.links.push(link.clone());
                    added_links.push(link);

                    mutated = true;
                }
            }

            let comment_text = input
                .comment
                .map(|raw| raw.trim().to_string())
                .filter(|raw| !raw.is_empty());

            if comment_text.is_some() {
                mutated = true;
            }

            if !mutated {
                return Ok(item);
            }

            item.version = item.version.saturating_add(1);
            item.last_activity_at_ms = input.now_ms;
            item.updated_at_ms = input.now_ms;

            let question_json = item
                .question
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;

            let links_json = serde_json::to_string(&item.links)?;

            {
                let mut statement = tx.raw().prepare_cached(
                    "UPDATE bot_items
                     SET title = ?1,
                         description = ?2,
                         done_means = ?3,
                         status = ?4,
                         wait_note = ?5,
                         question_json = ?6,
                         links_json = ?7,
                         version = ?8,
                         last_activity_ms = ?9,
                         updated_at_ms = ?9
                     WHERE id = ?10",
                )?;

                statement.execute(params![
                    item.title,
                    item.description,
                    item.done_means,
                    item.status.as_str(),
                    item.wait_note.as_deref(),
                    question_json.as_deref(),
                    links_json,
                    u64_to_i64(item.version),
                    u64_to_i64(item.updated_at_ms),
                    item.id.as_str(),
                ])?;
            }

            if status_changed {
                tx.insert_bot_item_event(
                    &item.id,
                    BotItemEventType::StatusChanged,
                    actor,
                    &json!({
                        "from": prev_status.as_str(),
                        "to": item.status.as_str(),
                        "waitNote": item.wait_note,
                    }),
                    input.now_ms,
                )?;
            }

            if let Some(ref comment) = comment_text {
                tx.insert_bot_item_event(
                    &item.id,
                    BotItemEventType::Comment,
                    actor,
                    &json!({ "text": comment }),
                    input.now_ms,
                )?;
            }

            if let Some(ref question) = new_question {
                tx.insert_bot_item_event(
                    &item.id,
                    BotItemEventType::Asked,
                    actor,
                    &json!({ "ask": question.ask, "options": question.options }),
                    input.now_ms,
                )?;
            }

            if !added_links.is_empty() {
                tx.insert_bot_item_event(
                    &item.id,
                    BotItemEventType::Linked,
                    actor,
                    &json!({ "links": added_links }),
                    input.now_ms,
                )?;
            }

            if !status_changed
                && comment_text.is_none()
                && new_question.is_none()
                && added_links.is_empty()
            {
                tx.insert_bot_item_event(
                    &item.id,
                    BotItemEventType::Updated,
                    actor,
                    &json!({ "version": item.version }),
                    input.now_ms,
                )?;
            }

            Ok(item)
        })
    }

    /// Records the owner's answer on a `NeedsYou` item, transitions it back to `Working`,
    /// bumps `version`, and logs an `Answered` timeline event.
    pub fn answer_bot_item_question(
        &mut self,
        item_id: &BotItemId,
        answer_text: &str,
        expected_version: Option<u64>,
        now_ms: u64,
    ) -> Result<BotItemRecord, StorageError> {
        let trimmed = answer_text.trim().to_string();

        if trimmed.is_empty() {
            return Err(StorageError::InvalidInput(
                "answer text cannot be empty".to_string(),
            ));
        }

        self.transaction(|tx| {
            let mut item = tx
                .read()
                .get_bot_item(item_id)?
                .ok_or_else(|| StorageError::NotFound(format!("bot item `{item_id}` not found")))?;

            if let Some(expected) = expected_version
                && item.version != expected
            {
                return Err(StorageError::Conflict(format!(
                    "bot item #{} version mismatch (expected {}, current {})",
                    item.number, expected, item.version
                )));
            }

            let mut question = item.question.take().unwrap_or(BotItemQuestion {
                ask: String::new(),
                options: Vec::new(),
                answered_text: None,
                answered_at_ms: None,
            });

            question.answered_text = Some(trimmed.clone());
            question.answered_at_ms = Some(now_ms);

            let prev_status = item.status;

            item.question = Some(question);
            item.status = BotItemStatus::Working;
            item.version = item.version.saturating_add(1);
            item.last_activity_at_ms = now_ms;
            item.updated_at_ms = now_ms;

            let question_json = item
                .question
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;

            {
                let mut statement = tx.raw().prepare_cached(
                    "UPDATE bot_items
                     SET status = ?1,
                         question_json = ?2,
                         version = ?3,
                         last_activity_ms = ?4,
                         updated_at_ms = ?4
                     WHERE id = ?5",
                )?;

                statement.execute(params![
                    item.status.as_str(),
                    question_json.as_deref(),
                    u64_to_i64(item.version),
                    u64_to_i64(now_ms),
                    item.id.as_str(),
                ])?;
            }

            tx.insert_bot_item_event(
                &item.id,
                BotItemEventType::Answered,
                BotActorType::Owner,
                &json!({
                    "answer": trimmed,
                    "fromStatus": prev_status.as_str(),
                    "toStatus": item.status.as_str(),
                }),
                now_ms,
            )?;

            Ok(item)
        })
    }

    fn insert_bot_item_event(
        &mut self,
        item_id: &BotItemId,
        event_type: BotItemEventType,
        actor_type: BotActorType,
        payload: &Value,
        created_at_ms: u64,
    ) -> Result<i64, StorageError> {
        let payload_json = serde_json::to_string(payload)?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO bot_item_events (item_id, event_type, actor_type, payload_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;

        statement.execute(params![
            item_id.as_str(),
            event_type.as_str(),
            actor_type.as_str(),
            payload_json,
            u64_to_i64(created_at_ms),
        ])?;

        Ok(self.raw().last_insert_rowid())
    }

    // -------------------------------------------------------------------------
    // Bot Automations & Runs
    // -------------------------------------------------------------------------

    pub fn upsert_bot_automation(
        &mut self,
        automation: &BotAutomationRecord,
    ) -> Result<(), StorageError> {
        let schedule_json = serde_json::to_string(&automation.schedule)?;
        let target_mode_json = serde_json::to_string(&automation.target_mode)?;

        let precheck_json = automation
            .precheck
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        let mut statement = self.raw().prepare_cached(
            "INSERT INTO bot_automations (
               id, bot_id, name, prompt, schedule_json, timezone, target_mode_json,
               precheck_json, enabled, once, missed_run_grace_ms, next_run_at_ms,
               last_run_at_ms, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               prompt = excluded.prompt,
               schedule_json = excluded.schedule_json,
               timezone = excluded.timezone,
               target_mode_json = excluded.target_mode_json,
               precheck_json = excluded.precheck_json,
               enabled = excluded.enabled,
               once = excluded.once,
               missed_run_grace_ms = excluded.missed_run_grace_ms,
               next_run_at_ms = excluded.next_run_at_ms,
               last_run_at_ms = excluded.last_run_at_ms,
               updated_at_ms = excluded.updated_at_ms",
        )?;

        statement.execute(params![
            automation.id.as_str(),
            automation.bot_id.as_str(),
            automation.name,
            automation.prompt,
            schedule_json,
            automation.timezone.as_deref(),
            target_mode_json,
            precheck_json.as_deref(),
            i64::from(automation.enabled),
            i64::from(automation.once),
            u64_to_i64(automation.missed_run_grace_ms),
            automation.next_run_at_ms.map(u64_to_i64),
            automation.last_run_at_ms.map(u64_to_i64),
            u64_to_i64(automation.created_at_ms),
            u64_to_i64(automation.updated_at_ms),
        ])?;

        Ok(())
    }

    pub fn update_bot_automation(
        &mut self,
        automation_id: &BotAutomationId,
        patch: BotAutomationPatch,
        updated_at_ms: u64,
    ) -> Result<BotAutomationRecord, StorageError> {
        self.transaction(|tx| {
            let mut record = tx
                .read()
                .get_bot_automation(automation_id)?
                .ok_or_else(|| {
                    StorageError::NotFound(format!("bot automation `{automation_id}` not found"))
                })?;

            if let Some(name) = patch.name {
                record.name = name;
            }

            if let Some(prompt) = patch.prompt {
                record.prompt = prompt;
            }

            if let Some(schedule) = patch.schedule {
                record.schedule = schedule;
            }

            patch.timezone.apply_to(&mut record.timezone);

            if let Some(target_mode) = patch.target_mode {
                record.target_mode = target_mode;
            }

            patch.precheck.apply_to(&mut record.precheck);

            if let Some(enabled) = patch.enabled {
                record.enabled = enabled;
            }

            if let Some(once) = patch.once {
                record.once = once;
            }

            if let Some(missed_run_grace_ms) = patch.missed_run_grace_ms {
                record.missed_run_grace_ms = missed_run_grace_ms;
            }

            patch.next_run_at_ms.apply_to(&mut record.next_run_at_ms);
            patch.last_run_at_ms.apply_to(&mut record.last_run_at_ms);

            record.updated_at_ms = updated_at_ms;

            tx.upsert_bot_automation(&record)?;

            Ok(record)
        })
    }

    pub fn delete_bot_automation(
        &mut self,
        automation_id: &BotAutomationId,
    ) -> Result<bool, StorageError> {
        let mut statement = self
            .raw()
            .prepare_cached("DELETE FROM bot_automations WHERE id = ?1")?;

        let deleted = statement.execute([automation_id.as_str()])?;

        Ok(deleted > 0)
    }

    pub fn create_bot_automation_run(
        &mut self,
        run: &BotAutomationRunRecord,
        retention_limit: usize,
    ) -> Result<(), StorageError> {
        let precheck_json = run
            .precheck
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        self.transaction(|tx| {
            {
                let mut statement = tx.raw().prepare_cached(
                    "INSERT INTO bot_automation_runs (
                       id, automation_id, bot_id, trigger_type, status, scheduled_for_ms,
                       started_at_ms, finished_at_ms, chat_id, precheck_json, summary_text,
                       error_text, created_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )?;

                statement.execute(params![
                    run.id.as_str(),
                    run.automation_id.as_str(),
                    run.bot_id.as_str(),
                    run.trigger_type.as_str(),
                    run.status.as_str(),
                    u64_to_i64(run.scheduled_for_ms),
                    run.started_at_ms.map(u64_to_i64),
                    run.finished_at_ms.map(u64_to_i64),
                    run.chat_id.as_deref(),
                    precheck_json.as_deref(),
                    run.summary_text.as_deref(),
                    run.error_text.as_deref(),
                    u64_to_i64(run.created_at_ms),
                ])?;
            }

            if retention_limit > 0 {
                tx.prune_bot_automation_runs(&run.automation_id, retention_limit)?;
            }

            Ok(())
        })
    }

    pub fn update_bot_automation_run(
        &mut self,
        run_id: &BotAutomationRunId,
        patch: BotAutomationRunPatch,
    ) -> Result<BotAutomationRunRecord, StorageError> {
        self.transaction(|tx| {
            let mut run = tx.read().get_bot_automation_run(run_id)?.ok_or_else(|| {
                StorageError::NotFound(format!("bot automation run `{run_id}` not found"))
            })?;

            if let Some(status) = patch.status {
                run.status = status;
            }

            patch.started_at_ms.apply_to(&mut run.started_at_ms);
            patch.finished_at_ms.apply_to(&mut run.finished_at_ms);
            patch.chat_id.apply_to(&mut run.chat_id);
            patch.precheck.apply_to(&mut run.precheck);
            patch.summary_text.apply_to(&mut run.summary_text);
            patch.error_text.apply_to(&mut run.error_text);

            let precheck_json = run
                .precheck
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;

            let mut statement = tx.raw().prepare_cached(
                "UPDATE bot_automation_runs
                 SET status = ?1,
                     started_at_ms = ?2,
                     finished_at_ms = ?3,
                     chat_id = ?4,
                     precheck_json = ?5,
                     summary_text = ?6,
                     error_text = ?7
                 WHERE id = ?8",
            )?;

            statement.execute(params![
                run.status.as_str(),
                run.started_at_ms.map(u64_to_i64),
                run.finished_at_ms.map(u64_to_i64),
                run.chat_id.as_deref(),
                precheck_json.as_deref(),
                run.summary_text.as_deref(),
                run.error_text.as_deref(),
                run.id.as_str(),
            ])?;

            Ok(run)
        })
    }

    pub fn prune_bot_automation_runs(
        &mut self,
        automation_id: &BotAutomationId,
        keep_limit: usize,
    ) -> Result<usize, StorageError> {
        let mut statement = self.raw().prepare_cached(
            "DELETE FROM bot_automation_runs
             WHERE automation_id = ?1
               AND id NOT IN (
                 SELECT id FROM bot_automation_runs
                 WHERE automation_id = ?1
                 ORDER BY created_at_ms DESC, rowid DESC
                 LIMIT ?2
               )",
        )?;

        let deleted = statement.execute(params![
            automation_id.as_str(),
            keep_limit.min(i64::MAX as usize) as i64,
        ])?;

        Ok(deleted)
    }

    // -------------------------------------------------------------------------
    // Bot Memory History
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn append_bot_memory_history(
        &mut self,
        bot_id: &BotId,
        author_type: BotActorType,
        author_chat_id: Option<&ChatId>,
        summary: &str,
        before_text: &str,
        after_text: &str,
        created_at_ms: u64,
        retention_limit: usize,
    ) -> Result<BotMemoryHistoryEntry, StorageError> {
        self.transaction(|tx| {
            let mut statement = tx.raw().prepare_cached(
                "INSERT INTO bot_memory_history (
                   bot_id, author_type, author_chat_id, summary, before_text, after_text, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;

            statement.execute(params![
                bot_id.as_str(),
                author_type.as_str(),
                author_chat_id.map(ChatId::as_str),
                summary,
                before_text,
                after_text,
                u64_to_i64(created_at_ms),
            ])?;

            let id = tx.raw().last_insert_rowid();

            if retention_limit > 0 {
                let mut prune = tx.raw().prepare_cached(
                    "DELETE FROM bot_memory_history
                     WHERE bot_id = ?1
                       AND id NOT IN (
                         SELECT id FROM bot_memory_history
                         WHERE bot_id = ?1
                         ORDER BY id DESC
                         LIMIT ?2
                       )",
                )?;

                prune.execute(params![
                    bot_id.as_str(),
                    retention_limit.min(i64::MAX as usize) as i64,
                ])?;
            }

            Ok(BotMemoryHistoryEntry {
                id,
                bot_id: bot_id.clone(),
                author_type,
                author_chat_id: author_chat_id.cloned(),
                summary: summary.to_string(),
                before_text: before_text.to_string(),
                after_text: after_text.to_string(),
                created_at_ms,
            })
        })
    }
}
