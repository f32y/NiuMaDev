//! SQLite persistence for `bot_automations` schedules and `bot_automation_runs` history.

use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId, ChatId};
use nmd_protocol::bot::{
    BotAutomationPatch, BotAutomationPrecheck, BotAutomationPrecheckResult, BotAutomationRecord,
    BotAutomationRunPatch, BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationSchedule,
    BotAutomationTargetMode, BotAutomationTriggerType,
};
use rusqlite::{OptionalExtension, Result as SqliteResult, Row, params};

use super::clamp_usize_limit;
use crate::database::query_helpers::{RowCursor, parse_json_logged};
use crate::database::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;

const BOT_AUTOMATION_SELECT_COLUMNS: &str = "id, bot_id, name, prompt, schedule_json, timezone,
  target_mode_json, precheck_json, enabled, once, missed_run_grace_ms, next_run_at_ms,
  last_run_at_ms, created_at_ms, updated_at_ms";

const BOT_AUTOMATION_RUN_SELECT_COLUMNS: &str = "id, automation_id, bot_id, trigger_type, status,
  scheduled_for_ms, started_at_ms, finished_at_ms, chat_id, precheck_json, summary_text,
  error_text, created_at_ms";

fn map_bot_automation_row(row: &Row<'_>) -> SqliteResult<BotAutomationRecord> {
    let mut c = RowCursor::new(row);
    let id: BotAutomationId = c.id()?;
    let bot_id: BotId = c.id()?;
    let name = c.text()?;
    let prompt = c.text()?;
    let schedule_raw = c.text()?;
    let timezone = c.opt_non_empty_text()?;
    let target_mode_raw = c.text()?;
    let precheck: Option<BotAutomationPrecheck> = c.opt_json("bot_automations.precheck_json")?;
    let enabled = c.bool_nonzero()?;
    let once = c.bool_nonzero()?;
    let missed_run_grace_ms = c.u64_ms()?;
    let next_run_at_ms = c.opt_u64_ms()?;
    let last_run_at_ms = c.opt_u64_ms()?;
    let created_at_ms = c.u64_ms()?;
    let updated_at_ms = c.u64_ms()?;

    let schedule =
        parse_json_logged::<BotAutomationSchedule>(&schedule_raw, "bot_automations.schedule_json")
            .unwrap_or_else(|| BotAutomationSchedule::Cron {
                expression: String::new(),
            });

    let target_mode = parse_json_logged::<BotAutomationTargetMode>(
        &target_mode_raw,
        "bot_automations.target_mode_json",
    )
    .unwrap_or(BotAutomationTargetMode::NewChat);

    Ok(BotAutomationRecord {
        id,
        bot_id,
        name,
        prompt,
        schedule,
        timezone,
        target_mode,
        precheck,
        enabled,
        once,
        missed_run_grace_ms,
        next_run_at_ms,
        last_run_at_ms,
        created_at_ms,
        updated_at_ms,
    })
}

fn map_bot_automation_run_row(row: &Row<'_>) -> SqliteResult<BotAutomationRunRecord> {
    let mut c = RowCursor::new(row);
    let id: BotAutomationRunId = c.id()?;
    let automation_id: BotAutomationId = c.id()?;
    let bot_id: BotId = c.id()?;
    let trigger_type_raw = c.text()?;
    let status_raw = c.text()?;
    let scheduled_for_ms = c.u64_ms()?;
    let started_at_ms = c.opt_u64_ms()?;
    let finished_at_ms = c.opt_u64_ms()?;
    let chat_id: Option<ChatId> = c.opt_id()?;

    let precheck: Option<BotAutomationPrecheckResult> =
        c.opt_json("bot_automation_runs.precheck_json")?;
    let summary_text = c.opt_text()?;
    let error_text = c.opt_text()?;
    let created_at_ms = c.u64_ms()?;

    Ok(BotAutomationRunRecord {
        id,
        automation_id,
        bot_id,
        trigger_type: BotAutomationTriggerType::parse(&trigger_type_raw),
        status: BotAutomationRunStatus::parse(&status_raw),
        scheduled_for_ms,
        started_at_ms,
        finished_at_ms,
        chat_id,
        precheck,
        summary_text,
        error_text,
        created_at_ms,
    })
}

impl DbRead<'_> {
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
            params![automation_id.as_str(), clamp_usize_limit(limit)],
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
        let limit_i64 = clamp_usize_limit(limit);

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
}

impl DbWrite<'_> {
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
            clamp_usize_limit(keep_limit),
        ])?;

        Ok(deleted)
    }
}
