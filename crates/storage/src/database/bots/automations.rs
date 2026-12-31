//! SQLite persistence for `bot_automations` schedules and `bot_automation_runs` history.

use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId};
use nmd_protocol::bot::{
    BotAutomationRecord, BotAutomationRunRecord, BotAutomationRunStatus, BotAutomationRunUpdate,
    BotAutomationUpdate,
};
use rusqlite::{Result as SqliteResult, Row, params};

use crate::database::bots::{DEFAULT_BOT_AUTOMATION_SKIPPED_RUNS_RETENTION, clamp_usize_limit};
use crate::database::query_helpers::{
    RowCursor, apply_opt, exec_cached, exec_changed, query_all, query_opt,
};
use crate::database::{DbRead, DbWrite, u64_to_i64};
use crate::error::StorageError;

fn map_bot_automation_row(row: &Row<'_>) -> SqliteResult<BotAutomationRecord> {
    let mut c = RowCursor::new(row);
    let mut record: BotAutomationRecord = c.json()?;
    record.bot_id = c.id()?;
    record.created_at_ms = c.u64_ms()?;
    Ok(record)
}

fn map_bot_automation_run_row(row: &Row<'_>) -> SqliteResult<BotAutomationRunRecord> {
    let mut c = RowCursor::new(row);
    let mut run: BotAutomationRunRecord = c.json()?;
    run.chat_id = c.opt_id()?;
    Ok(run)
}

impl DbRead<'_> {
    pub fn list_bot_automations(
        &self,
        bot_id: Option<&BotId>,
    ) -> Result<Vec<BotAutomationRecord>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, bot_id, created_at_ms
             FROM bot_automations
             WHERE (?1 IS NULL OR bot_id = ?1)
             ORDER BY created_at_ms DESC",
            [bot_id.map(BotId::as_str)],
            map_bot_automation_row,
        )
    }

    pub fn list_due_bot_automations(
        &self,
        now_ms: u64,
    ) -> Result<Vec<BotAutomationRecord>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, bot_id, created_at_ms
             FROM bot_automations
             WHERE enabled = 1 AND next_run_at_ms IS NOT NULL AND next_run_at_ms <= ?1
             ORDER BY next_run_at_ms ASC, created_at_ms ASC",
            [u64_to_i64(now_ms)],
            map_bot_automation_row,
        )
    }

    pub fn get_bot_automation(
        &self,
        automation_id: &BotAutomationId,
    ) -> Result<Option<BotAutomationRecord>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, bot_id, created_at_ms FROM bot_automations WHERE id = ?1",
            [automation_id.as_str()],
            map_bot_automation_row,
        )
    }

    pub fn list_bot_automation_runs(
        &self,
        automation_id: &BotAutomationId,
        limit: usize,
    ) -> Result<Vec<BotAutomationRunRecord>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, chat_id
             FROM bot_automation_runs
             WHERE automation_id = ?1
             ORDER BY created_at_ms DESC
             LIMIT ?2",
            params![automation_id.as_str(), clamp_usize_limit(limit)],
            map_bot_automation_run_row,
        )
    }

    pub fn list_recent_bot_automation_runs(
        &self,
        bot_id: Option<&BotId>,
        limit: usize,
    ) -> Result<Vec<BotAutomationRunRecord>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, chat_id
             FROM bot_automation_runs
             WHERE (?1 IS NULL OR bot_id = ?1)
             ORDER BY created_at_ms DESC
             LIMIT ?2",
            params![bot_id.map(BotId::as_str), clamp_usize_limit(limit)],
            map_bot_automation_run_row,
        )
    }

    pub fn list_non_terminal_bot_automation_runs(
        &self,
    ) -> Result<Vec<BotAutomationRunRecord>, StorageError> {
        query_all(
            self.raw(),
            "SELECT payload_json, chat_id
             FROM bot_automation_runs
             WHERE status IN ('pending', 'prechecking', 'running')
             ORDER BY created_at_ms ASC",
            [],
            map_bot_automation_run_row,
        )
    }

    pub fn get_bot_automation_run(
        &self,
        run_id: &BotAutomationRunId,
    ) -> Result<Option<BotAutomationRunRecord>, StorageError> {
        query_opt(
            self.raw(),
            "SELECT payload_json, chat_id FROM bot_automation_runs WHERE id = ?1",
            [run_id.as_str()],
            map_bot_automation_run_row,
        )
    }
}

impl DbWrite<'_> {
    pub fn upsert_bot_automation(
        &mut self,
        automation: &BotAutomationRecord,
    ) -> Result<(), StorageError> {
        let payload_json = serde_json::to_string(automation)?;

        exec_cached(
            self.raw(),
            "INSERT INTO bot_automations (
               id, bot_id, enabled, next_run_at_ms, created_at_ms, payload_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               enabled = excluded.enabled,
               next_run_at_ms = excluded.next_run_at_ms,
               payload_json = excluded.payload_json,
               updated_at_ms = excluded.updated_at_ms",
            params![
                automation.id.as_str(),
                automation.bot_id.as_str(),
                i64::from(automation.enabled),
                automation.next_run_at_ms.map(u64_to_i64),
                u64_to_i64(automation.created_at_ms),
                payload_json,
                u64_to_i64(automation.updated_at_ms),
            ],
        )?;

        Ok(())
    }

    pub fn update_bot_automation(
        &mut self,
        automation_id: &BotAutomationId,
        patch: BotAutomationUpdate,
        updated_at_ms: u64,
    ) -> Result<BotAutomationRecord, StorageError> {
        self.transaction(|tx| {
            let mut record = tx
                .read()
                .get_bot_automation(automation_id)?
                .ok_or_else(|| {
                    StorageError::NotFound(format!("bot automation `{automation_id}` not found"))
                })?;

            apply_opt(&mut record.name, patch.name);
            apply_opt(&mut record.prompt, patch.prompt);
            apply_opt(&mut record.schedule, patch.schedule);
            patch.timezone.apply_to(&mut record.timezone);
            apply_opt(&mut record.target_mode, patch.target_mode);

            patch.precheck.apply_to(&mut record.precheck);
            patch.pipeline.apply_to(&mut record.pipeline);
            apply_opt(&mut record.enabled, patch.enabled);
            apply_opt(&mut record.once, patch.once);
            apply_opt(&mut record.missed_run_grace_ms, patch.missed_run_grace_ms);
            patch.next_run_at_ms.apply_to(&mut record.next_run_at_ms);

            patch.last_run_at_ms.apply_to(&mut record.last_run_at_ms);
            record.updated_at_ms = updated_at_ms;
            let payload_json = serde_json::to_string(&record)?;

            exec_cached(
                tx.raw(),
                "UPDATE bot_automations
                 SET enabled = ?1, next_run_at_ms = ?2, payload_json = ?3, updated_at_ms = ?4
                 WHERE id = ?5",
                params![
                    i64::from(record.enabled),
                    record.next_run_at_ms.map(u64_to_i64),
                    payload_json,
                    u64_to_i64(updated_at_ms),
                    record.id.as_str(),
                ],
            )?;

            Ok(record)
        })
    }

    pub fn delete_bot_automation(
        &mut self,
        automation_id: &BotAutomationId,
    ) -> Result<bool, StorageError> {
        exec_changed(
            self.raw(),
            "DELETE FROM bot_automations WHERE id = ?1",
            [automation_id.as_str()],
        )
    }

    pub fn create_bot_automation_run(
        &mut self,
        run: &BotAutomationRunRecord,
        retention_limit: usize,
    ) -> Result<(), StorageError> {
        let payload_json = serde_json::to_string(run)?;

        self.transaction(|tx| {
            exec_cached(
                tx.raw(),
                "INSERT INTO bot_automation_runs (
                   id, automation_id, bot_id, status, chat_id, created_at_ms, payload_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    run.id.as_str(),
                    run.automation_id.as_str(),
                    run.bot_id.as_str(),
                    run.status.as_str(),
                    run.chat_id.as_deref(),
                    u64_to_i64(run.created_at_ms),
                    payload_json,
                ],
            )?;

            if retention_limit > 0 {
                tx.prune_bot_automation_runs(&run.automation_id, retention_limit)?;
            }

            Ok(())
        })
    }

    pub fn update_bot_automation_run(
        &mut self,
        run_id: &BotAutomationRunId,
        patch: BotAutomationRunUpdate,
    ) -> Result<BotAutomationRunRecord, StorageError> {
        self.transaction(|tx| {
            let mut run = tx.read().get_bot_automation_run(run_id)?.ok_or_else(|| {
                StorageError::NotFound(format!("bot automation run `{run_id}` not found"))
            })?;

            apply_opt(&mut run.status, patch.status);
            patch.started_at_ms.apply_to(&mut run.started_at_ms);
            patch.finished_at_ms.apply_to(&mut run.finished_at_ms);
            patch.chat_id.apply_to(&mut run.chat_id);
            patch.precheck.apply_to(&mut run.precheck);
            apply_opt(&mut run.item_runs, patch.item_runs);
            apply_opt(&mut run.script_errors, patch.script_errors);
            patch.summary_text.apply_to(&mut run.summary_text);
            patch.error_text.apply_to(&mut run.error_text);

            let payload_json = serde_json::to_string(&run)?;

            exec_cached(
                tx.raw(),
                "UPDATE bot_automation_runs
                 SET status = ?1, chat_id = ?2, payload_json = ?3
                 WHERE id = ?4",
                params![
                    run.status.as_str(),
                    run.chat_id.as_deref(),
                    payload_json,
                    run.id.as_str(),
                ],
            )?;

            if matches!(
                patch.status,
                Some(
                    BotAutomationRunStatus::SkippedPrecheck
                        | BotAutomationRunStatus::SkippedUnavailable
                )
            ) {
                tx.prune_skipped_bot_automation_runs(
                    &run.automation_id,
                    DEFAULT_BOT_AUTOMATION_SKIPPED_RUNS_RETENTION,
                )?;
            }

            Ok(run)
        })
    }

    pub fn prune_bot_automation_runs(
        &mut self,
        automation_id: &BotAutomationId,
        keep_limit: usize,
    ) -> Result<usize, StorageError> {
        let skipped_limit = keep_limit.min(DEFAULT_BOT_AUTOMATION_SKIPPED_RUNS_RETENTION);
        self.prune_bot_automation_runs_tiered(automation_id, keep_limit, skipped_limit)
    }

    /// Retains up to `keep_substantive_limit` non-skipped runs and up to `keep_skipped_limit`
    /// skipped runs (`skipped_precheck`, `skipped_unavailable`) independently per automation so
    /// high-frequency no-op polling cycles cannot evict real execution history.
    pub fn prune_bot_automation_runs_tiered(
        &mut self,
        automation_id: &BotAutomationId,
        keep_substantive_limit: usize,
        keep_skipped_limit: usize,
    ) -> Result<usize, StorageError> {
        let deleted_substantive = exec_cached(
            self.raw(),
            "DELETE FROM bot_automation_runs
             WHERE automation_id = ?1
               AND status NOT IN ('skipped_precheck', 'skipped_unavailable')
               AND id NOT IN (
                 SELECT id FROM bot_automation_runs
                 WHERE automation_id = ?1
                   AND status NOT IN ('skipped_precheck', 'skipped_unavailable')
                 ORDER BY created_at_ms DESC, rowid DESC
                 LIMIT ?2
               )",
            params![
                automation_id.as_str(),
                clamp_usize_limit(keep_substantive_limit)
            ],
        )?;

        let deleted_skipped =
            self.prune_skipped_bot_automation_runs(automation_id, keep_skipped_limit)?;

        Ok(deleted_substantive + deleted_skipped)
    }

    fn prune_skipped_bot_automation_runs(
        &mut self,
        automation_id: &BotAutomationId,
        keep_skipped_limit: usize,
    ) -> Result<usize, StorageError> {
        exec_cached(
            self.raw(),
            "DELETE FROM bot_automation_runs
             WHERE automation_id = ?1
               AND status IN ('skipped_precheck', 'skipped_unavailable')
               AND id NOT IN (
                 SELECT id FROM bot_automation_runs
                 WHERE automation_id = ?1
                   AND status IN ('skipped_precheck', 'skipped_unavailable')
                 ORDER BY created_at_ms DESC, rowid DESC
                 LIMIT ?2
               )",
            params![
                automation_id.as_str(),
                clamp_usize_limit(keep_skipped_limit)
            ],
        )
    }
}
