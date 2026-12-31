//! Local Chat Recap index maintenance, incremental historical backfill, and SQL-backed aggregation.

use std::collections::HashMap;
use std::path::Path;

use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_protocol::brand_catalog::resolve_brand;
use nmd_protocol::chat::{ToolCallType, TranscriptItem, effective_chat_title};
use nmd_protocol::chat_recap::{
    CHAT_RECAP_DEFAULT_TOP_SESSIONS_LIMIT, ChatRecapQuery, ChatRecapSnapshot, RecapBackfillStatus,
    RecapBucketPoint, RecapCoreSummary, RecapGranularity, RecapHarnessOption, RecapHarnessRow,
    RecapModelRow, RecapPreviousSummary, RecapSessionRow, RecapToolNameRow, RecapToolTypeRow,
    RecapWorkspaceOption, RecapWorkspaceRow,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use rusqlite::{Connection, Result as SqliteResult, Row, ToSql, params};

use crate::database::query_helpers::{
    BackfillCursor, RowCursor, exec_cached, query_all, query_opt, query_opt_scalar,
    query_row_cached, query_scalar, run_transcript_rowid_backfill,
};
use crate::database::{Database, DbRead, DbWrite, i64_to_u64, now_ms, u64_to_i64};
use crate::error::StorageError;
use crate::migrations::RECAP_STATS_BACKFILL_STATE_KEY;
use crate::recap_extract::{
    ExtractedRecapItemStats, extract_recap_item_stats, extract_recap_item_stats_from_json,
};

/// Upper bound applied to individual turn durations (2 hours) so system-sleep pauses do not
/// distort cumulative or average turn time.
const MAX_COUNTED_TURN_DURATION_MS: u64 = 2 * 60 * 60 * 1_000;

const MAX_TOP_TOOLS: usize = 8;
const MAX_TOP_MODELS: usize = 8;
const MAX_TOP_WORKSPACES: usize = 10;

const RECAP_STATS_COLS: &str = "chat_id, seq, turn, kind, created_at_ms, is_fork_inherited,
  char_count, attachment_count, file_ref_count, tool_name, tool_type, tool_status,
  diff_added_lines, diff_deleted_lines, diff_file_count,
  turn_outcome, turn_duration_ms, subagent_tool_count";

const RECAP_CHAT_JOINS: &str = "
  JOIN chats c ON c.chat_id = s.chat_id
  LEFT JOIN workspaces w ON w.id = c.workspace_id
  LEFT JOIN providers p ON p.id = c.provider_id AND TRIM(c.provider_id) != ''";

const RECAP_SCOPE_FILTERS: &str = "
  AND (?3 != 0 OR COALESCE(w.workspace_type, 'standard') != 'bot_home')
  AND (?4 IS NULL OR c.workspace_id = ?4)
  AND (?5 IS NULL OR (CASE WHEN p.id IS NOT NULL THEN 'provider:' || p.id ELSE 'kind:' || c.provider_kind END) = ?5)";

const RECAP_SCOPED_FROM_WHERE: &str = "
  FROM transcript_item_stats s
  JOIN chats c ON c.chat_id = s.chat_id
  LEFT JOIN workspaces w ON w.id = c.workspace_id
  LEFT JOIN providers p ON p.id = c.provider_id AND TRIM(c.provider_id) != ''
  WHERE s.is_fork_inherited = 0
    AND s.created_at_ms >= ?1 AND s.created_at_ms < ?2
    AND (?3 != 0 OR COALESCE(w.workspace_type, 'standard') != 'bot_home')
    AND (?4 IS NULL OR c.workspace_id = ?4)
    AND (?5 IS NULL OR (CASE WHEN p.id IS NOT NULL THEN 'provider:' || p.id ELSE 'kind:' || c.provider_kind END) = ?5)";

/// Progress returned by a single incremental backfill batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecapBackfillProgress {
    pub indexed_items: usize,
    pub remaining_items: usize,
    pub done: bool,
}

struct BackfillRawRow {
    rowid: i64,
    chat_id: String,
    seq: i64,
    payload_json: String,
    created_at_ms: i64,
}

struct HarnessIdentity {
    provider_type: ProviderType,
    provider_id: Option<ProviderId>,
    filter_key: String,
    name: String,
    icon_key: String,
}

struct RecapScope<'a> {
    conn: &'a Connection,
    start_ms: i64,
    end_ms: i64,
    include_bots: i64,
    workspace_id: Option<&'a str>,
    harness_filter: Option<&'a str>,
}

impl<'a> RecapScope<'a> {
    fn for_window(
        conn: &'a Connection,
        query: &'a ChatRecapQuery,
        start_ms: u64,
        end_ms: u64,
    ) -> Self {
        Self {
            conn,
            start_ms: u64_to_i64(start_ms),
            end_ms: u64_to_i64(end_ms),
            include_bots: i64::from(query.include_bots),
            workspace_id: query.workspace_id.as_deref(),
            harness_filter: query.harness_filter.as_deref(),
        }
    }

    fn query_all<T>(
        &self,
        sql: &str,
        extra: &[&dyn ToSql],
        mapper: impl FnMut(&Row<'_>) -> SqliteResult<T>,
    ) -> Result<Vec<T>, StorageError> {
        let mut bound: Vec<&dyn ToSql> = vec![
            &self.start_ms,
            &self.end_ms,
            &self.include_bots,
            &self.workspace_id,
            &self.harness_filter,
        ];
        bound.extend_from_slice(extra);

        query_all(self.conn, sql, bound.as_slice(), mapper)
    }

    fn query_row<T>(
        &self,
        sql: &str,
        extra: &[&dyn ToSql],
        mapper: impl FnOnce(&Row<'_>) -> SqliteResult<T>,
    ) -> Result<T, StorageError> {
        let mut bound: Vec<&dyn ToSql> = vec![
            &self.start_ms,
            &self.end_ms,
            &self.include_bots,
            &self.workspace_id,
            &self.harness_filter,
        ];
        bound.extend_from_slice(extra);

        query_row_cached(self.conn, sql, bound.as_slice(), mapper)
    }
}

fn default_provider_type_label(provider_type: ProviderType) -> String {
    resolve_brand(provider_type.as_str())
        .map(|brand| brand.display_name.to_string())
        .unwrap_or_else(|| provider_type.as_str().to_ascii_uppercase())
}

fn fallback_workspace_name(name: &str, root_path: &str, cwd: &str) -> String {
    let trimmed = name.trim();

    if !trimmed.is_empty() {
        return trimmed.to_string();
    }

    for candidate in [root_path, cwd] {
        let candidate = candidate.trim();

        if !candidate.is_empty()
            && let Some(base) = Path::new(candidate).file_name().and_then(|s| s.to_str())
            && !base.trim().is_empty()
        {
            return base.trim().to_string();
        }
    }

    "Workspace".to_string()
}

fn read_workspace_display(c: &mut RowCursor<'_, '_>) -> SqliteResult<(String, String)> {
    let (has_ws, ws_name, ws_root, cwd) = (c.bool_nonzero()?, c.text()?, c.text()?, c.text()?);

    Ok(if has_ws {
        (fallback_workspace_name(&ws_name, &ws_root, &cwd), ws_root)
    } else {
        (fallback_workspace_name("", "", &cwd), cwd)
    })
}

fn read_harness_identity(c: &mut RowCursor<'_, '_>) -> SqliteResult<HarnessIdentity> {
    let provider_type = ProviderType::parse_or_fallback(&c.text()?);
    let (prov_id, prov_kind, prov_name, prov_icon) =
        (c.opt_text()?, c.opt_text()?, c.opt_text()?, c.opt_text()?);

    if let Some(pid) = prov_id {
        let ptype = prov_kind
            .as_deref()
            .map_or_else(ProviderType::fallback, ProviderType::parse_or_fallback);

        let name = prov_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| default_provider_type_label(ptype), ToString::to_string);

        let icon_key = prov_icon
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| ptype.as_str().to_string(), ToString::to_string);

        Ok(HarnessIdentity {
            provider_type,
            filter_key: format!("provider:{pid}"),
            provider_id: Some(ProviderId::from(pid)),
            name,
            icon_key,
        })
    } else {
        Ok(HarnessIdentity {
            provider_type,
            provider_id: None,
            filter_key: format!("kind:{}", provider_type.as_str()),
            name: default_provider_type_label(provider_type),
            icon_key: provider_type.as_str().to_string(),
        })
    }
}

fn resolve_item_timestamp(
    conn: &Connection,
    chat_id: &str,
    item_ts: u64,
) -> Result<u64, StorageError> {
    if item_ts > 0 {
        return Ok(item_ts);
    }

    let fallback: Option<i64> = query_opt_scalar(
        conn,
        "SELECT created_at_ms FROM chats WHERE chat_id = ?1 LIMIT 1",
        [chat_id],
    )?;

    Ok(fallback.map_or(0, i64_to_u64))
}

fn resolve_chat_fork_cutoff_seq(
    conn: &Connection,
    chat_id: &str,
) -> Result<(u64, Option<i64>), StorageError> {
    let meta = query_opt(
        conn,
        "SELECT created_at_ms, parent_chat_id, forked_from_turn, forked_from_item_id
         FROM chats WHERE chat_id = ?1 LIMIT 1",
        [chat_id],
        |row| {
            let mut c = RowCursor::new(row);

            Ok((
                c.u64_ms()?,
                c.opt_text()?,
                c.next::<Option<i64>>()?,
                c.opt_text()?,
            ))
        },
    )?;

    let Some((created, parent_chat_id, forked_from_turn, forked_from_item_id)) = meta else {
        return Ok((0, None));
    };

    if parent_chat_id.as_deref().is_none_or(str::is_empty) {
        return Ok((created, None));
    }

    if let Some(item_id) = forked_from_item_id.as_deref().filter(|id| !id.is_empty()) {
        let seq: Option<i64> = query_opt_scalar(
            conn,
            "SELECT seq FROM transcript_items WHERE chat_id = ?1 AND item_id = ?2 LIMIT 1",
            params![chat_id, item_id],
        )?;

        if seq.is_some() {
            return Ok((created, seq));
        }
    }

    let seq = match forked_from_turn {
        Some(turn) => query_opt_scalar::<Option<i64>, _>(
            conn,
            "SELECT MAX(seq) FROM transcript_items WHERE chat_id = ?1 AND turn <= ?2",
            params![chat_id, turn],
        )?
        .flatten(),
        None => None,
    };

    Ok((created, seq))
}

fn execute_upsert_stats(
    conn: &Connection,
    chat_id: &str,
    seq: i64,
    stats: &ExtractedRecapItemStats,
    effective_created_at_ms: u64,
    is_fork_inherited: bool,
) -> Result<(), StorageError> {
    let sql = format!(
        "INSERT INTO transcript_item_stats ({RECAP_STATS_COLS})
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT(chat_id, seq) DO UPDATE SET
           turn = excluded.turn, kind = excluded.kind, created_at_ms = excluded.created_at_ms,
           is_fork_inherited = MAX(transcript_item_stats.is_fork_inherited, excluded.is_fork_inherited),
           char_count = excluded.char_count, attachment_count = excluded.attachment_count,
           file_ref_count = excluded.file_ref_count, tool_name = excluded.tool_name,
           tool_type = excluded.tool_type, tool_status = excluded.tool_status,
           diff_added_lines = excluded.diff_added_lines,
           diff_deleted_lines = excluded.diff_deleted_lines,
           diff_file_count = excluded.diff_file_count, turn_outcome = excluded.turn_outcome,
           turn_duration_ms = excluded.turn_duration_ms,
           subagent_tool_count = excluded.subagent_tool_count"
    );

    exec_cached(
        conn,
        &sql,
        params![
            chat_id,
            seq,
            i64::from(stats.turn),
            stats.kind,
            u64_to_i64(effective_created_at_ms),
            i64::from(is_fork_inherited),
            u64_to_i64(stats.char_count),
            u64_to_i64(stats.attachment_count),
            u64_to_i64(stats.file_ref_count),
            stats.tool_name.as_deref(),
            stats.tool_type,
            stats.tool_status,
            u64_to_i64(stats.diff_added_lines),
            u64_to_i64(stats.diff_deleted_lines),
            u64_to_i64(stats.diff_file_count),
            stats.turn_outcome,
            u64_to_i64(stats.turn_duration_ms),
            u64_to_i64(stats.subagent_tool_count),
        ],
    )?;

    Ok(())
}

pub(super) fn upsert_recap_stats_for_item(
    conn: &Connection,
    chat_id: &ChatId,
    seq: usize,
    item: &TranscriptItem,
) -> Result<(), StorageError> {
    let Some(stats) = extract_recap_item_stats(item) else {
        exec_cached(
            conn,
            "DELETE FROM transcript_item_stats WHERE chat_id = ?1 AND seq = ?2",
            params![chat_id.as_str(), seq as i64],
        )?;
        return Ok(());
    };

    let effective_ts = resolve_item_timestamp(conn, chat_id.as_str(), stats.created_at_ms)?;

    execute_upsert_stats(
        conn,
        chat_id.as_str(),
        seq as i64,
        &stats,
        effective_ts,
        false,
    )
}

pub(super) fn replace_recap_stats_for_chat(
    conn: &Connection,
    chat_id: &ChatId,
    items: &[TranscriptItem],
) -> Result<(), StorageError> {
    exec_cached(
        conn,
        "DELETE FROM transcript_item_stats WHERE chat_id = ?1",
        [chat_id.as_str()],
    )?;

    let (chat_created_ms, fork_cutoff_seq) = resolve_chat_fork_cutoff_seq(conn, chat_id.as_str())?;

    for (seq, raw_item) in items.iter().enumerate() {
        let Some(stats) = extract_recap_item_stats(raw_item) else {
            continue;
        };

        let effective_ts = if stats.created_at_ms > 0 {
            stats.created_at_ms
        } else {
            chat_created_ms
        };

        let is_fork_inherited = fork_cutoff_seq.is_some_and(|cutoff| (seq as i64) <= cutoff);

        execute_upsert_stats(
            conn,
            chat_id.as_str(),
            seq as i64,
            &stats,
            effective_ts,
            is_fork_inherited,
        )?;
    }

    Ok(())
}

pub(super) fn delete_recap_stats_from_seq(
    conn: &Connection,
    chat_id: &ChatId,
    from_seq: i64,
) -> Result<(), StorageError> {
    exec_cached(
        conn,
        "DELETE FROM transcript_item_stats WHERE chat_id = ?1 AND seq >= ?2",
        params![chat_id.as_str(), from_seq],
    )?;
    Ok(())
}

pub(super) fn copy_recap_stats_prefix(
    conn: &Connection,
    source_chat_id: &ChatId,
    target_chat_id: &ChatId,
    max_seq_inclusive: i64,
) -> Result<(), StorageError> {
    if max_seq_inclusive < 0 {
        return Ok(());
    }

    // Mark copied rows as `is_fork_inherited = 1` so forked chats never double-count parent turns.
    let sql = format!(
        "INSERT OR REPLACE INTO transcript_item_stats ({RECAP_STATS_COLS})
         SELECT ?1, seq, turn, kind, created_at_ms, 1,
                char_count, attachment_count, file_ref_count, tool_name, tool_type, tool_status,
                diff_added_lines, diff_deleted_lines, diff_file_count,
                turn_outcome, turn_duration_ms, subagent_tool_count
         FROM transcript_item_stats
         WHERE chat_id = ?2 AND seq <= ?3
         ORDER BY seq ASC"
    );

    exec_cached(
        conn,
        &sql,
        params![
            target_chat_id.as_str(),
            source_chat_id.as_str(),
            max_seq_inclusive,
        ],
    )?;

    Ok(())
}

fn query_summary_raw(scope: &RecapScope<'_>) -> Result<RecapCoreSummary, StorageError> {
    let max_turn_ms = u64_to_i64(MAX_COUNTED_TURN_DURATION_MS);

    let sql = format!(
        "SELECT
           COUNT(*) FILTER (WHERE s.kind = 'user_message'),
           COUNT(*) FILTER (WHERE s.kind = 'tool_call'),
           COALESCE(SUM(s.subagent_tool_count) FILTER (WHERE s.kind = 'subagent'), 0),
           COUNT(DISTINCT s.chat_id) FILTER (
             WHERE s.kind IN ('user_message', 'assistant_message', 'tool_call', 'thought')
           ),
           COUNT(DISTINCT s.chat_id) FILTER (
             WHERE s.kind IN ('user_message', 'assistant_message', 'tool_call', 'thought')
               AND c.created_at_ms >= ?1 AND c.created_at_ms < ?2
           ),
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'user_message'), 0),
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'assistant_message'), 0),
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'thought'), 0),
           COALESCE(SUM(s.attachment_count) FILTER (WHERE s.kind = 'user_message'), 0),
           COALESCE(SUM(s.file_ref_count) FILTER (WHERE s.kind = 'user_message'), 0),
           COALESCE(SUM(s.diff_added_lines) FILTER (WHERE s.kind = 'tool_call'), 0),
           COALESCE(SUM(s.diff_deleted_lines) FILTER (WHERE s.kind = 'tool_call'), 0),
           COALESCE(SUM(s.diff_file_count) FILTER (WHERE s.kind = 'tool_call'), 0),
           COUNT(*) FILTER (WHERE s.kind = 'turn_status' AND s.turn_outcome = 'completed'),
           COUNT(*) FILTER (WHERE s.kind = 'turn_status' AND s.turn_outcome = 'cancelled'),
           COUNT(*) FILTER (WHERE s.kind = 'turn_status' AND s.turn_outcome = 'error'),
           COALESCE(SUM(MIN(s.turn_duration_ms, ?6)) FILTER (
             WHERE s.kind = 'turn_status' AND s.turn_duration_ms > 0
           ), 0),
           COUNT(*) FILTER (WHERE s.kind = 'turn_status' AND s.turn_duration_ms > 0),
           COUNT(*) FILTER (WHERE s.kind = 'tool_call' AND s.tool_status = 'completed'),
           COUNT(*) FILTER (WHERE s.kind = 'tool_call' AND s.tool_status = 'failed'),
           COUNT(*) FILTER (WHERE s.kind = 'tool_call' AND s.tool_status = 'cancelled'),
           COUNT(*) FILTER (WHERE s.kind = 'subagent'),
           COUNT(*) FILTER (WHERE s.kind = 'background_task')
         {RECAP_SCOPED_FROM_WHERE}"
    );

    scope.query_row(&sql, &[&max_turn_ms], |row| {
        let mut c = RowCursor::new(row);

        Ok(RecapCoreSummary {
            prompt_count: c.u64_ms()?,
            tool_call_count: c.u64_ms()?,
            subagent_tool_call_count: c.u64_ms()?,
            active_session_count: c.u64_ms()?,
            new_session_count: c.u64_ms()?,
            input_chars: c.u64_ms()?,
            output_chars: c.u64_ms()?,
            thought_chars: c.u64_ms()?,
            attachment_count: c.u64_ms()?,
            file_ref_count: c.u64_ms()?,
            diff_added_lines: c.u64_ms()?,
            diff_deleted_lines: c.u64_ms()?,
            diff_file_count: c.u64_ms()?,
            turn_completed_count: c.u64_ms()?,
            turn_cancelled_count: c.u64_ms()?,
            turn_error_count: c.u64_ms()?,
            total_turn_duration_ms: c.u64_ms()?,
            timed_turn_count: c.u64_ms()?,
            median_turn_duration_ms: None,
            tool_completed_count: c.u64_ms()?,
            tool_failed_count: c.u64_ms()?,
            tool_cancelled_count: c.u64_ms()?,
            subagent_count: c.u64_ms()?,
            background_task_count: c.u64_ms()?,
        })
    })
}

fn query_harnesses(
    conn: &Connection,
    query: &ChatRecapQuery,
) -> Result<Vec<RecapHarnessRow>, StorageError> {
    // Respects workspace & bot filters, ignoring harness_filter so cards remain comparable.
    let sql = format!(
        "WITH scoped AS (
           SELECT
             CASE WHEN p.id IS NOT NULL THEN 'provider:' || p.id ELSE 'kind:' || c.provider_kind END AS hkey,
             p.id AS prov_id,
             COALESCE(
               json_extract(p.payload_json, '$.options.harnessType'),
               json_extract(p.payload_json, '$.driver'),
               c.provider_kind
             ) AS prov_kind,
             json_extract(p.payload_json, '$.name') AS prov_name,
             json_extract(p.payload_json, '$.icon') AS prov_icon,
             c.provider_kind AS chat_kind, NULLIF(TRIM(COALESCE(c.last_model_id, '')), '') AS model_id,
             s.chat_id, s.kind, s.char_count
           FROM transcript_item_stats s
           {RECAP_CHAT_JOINS}
           WHERE s.is_fork_inherited = 0
             AND s.created_at_ms >= ?1 AND s.created_at_ms < ?2
             AND (?3 != 0 OR COALESCE(w.workspace_type, 'standard') != 'bot_home')
             AND (?4 IS NULL OR c.workspace_id = ?4)
             AND s.kind IN ('user_message', 'assistant_message', 'tool_call', 'thought')
         ),
         top_models AS (
           SELECT hkey, model_id,
                  ROW_NUMBER() OVER (PARTITION BY hkey ORDER BY COUNT(*) DESC, model_id ASC) AS rn
           FROM scoped
           WHERE kind = 'user_message' AND model_id IS NOT NULL
           GROUP BY hkey, model_id
         )
         SELECT
           a.chat_kind, a.prov_id, a.prov_kind, a.prov_name, a.prov_icon,
           COUNT(*) FILTER (WHERE a.kind = 'user_message'),
           COUNT(*) FILTER (WHERE a.kind = 'tool_call'),
           COUNT(DISTINCT a.chat_id),
           COALESCE(SUM(a.char_count) FILTER (WHERE a.kind = 'user_message'), 0),
           COALESCE(SUM(a.char_count) FILTER (WHERE a.kind = 'assistant_message'), 0),
           tm.model_id
         FROM scoped a
         LEFT JOIN top_models tm ON tm.hkey = a.hkey AND tm.rn = 1
         GROUP BY a.hkey"
    );

    let mut rows = query_all(
        conn,
        &sql,
        params![
            u64_to_i64(query.start_ms),
            u64_to_i64(query.end_ms),
            i64::from(query.include_bots),
            query.workspace_id.as_deref(),
        ],
        |row| {
            let mut c = RowCursor::new(row);
            let h = read_harness_identity(&mut c)?;

            Ok(RecapHarnessRow {
                filter_key: h.filter_key,
                provider_id: h.provider_id,
                provider_type: h.provider_type,
                name: h.name,
                icon_key: h.icon_key,
                prompt_count: c.u64_ms()?,
                tool_call_count: c.u64_ms()?,
                session_count: c.u64_ms()?,
                input_chars: c.u64_ms()?,
                output_chars: c.u64_ms()?,
                top_model: c.opt_text()?,
            })
        },
    )?;

    rows.sort_by(|a, b| {
        (b.prompt_count, b.session_count, b.tool_call_count, &a.name).cmp(&(
            a.prompt_count,
            a.session_count,
            a.tool_call_count,
            &b.name,
        ))
    });

    Ok(rows)
}

fn query_available_workspaces(
    conn: &Connection,
    query: &ChatRecapQuery,
) -> Result<Vec<RecapWorkspaceOption>, StorageError> {
    let mut options = if query.end_ms > query.start_ms {
        let sql = format!(
            "SELECT c.workspace_id, w.id IS NOT NULL,
                    COALESCE(json_extract(w.payload_json, '$.name'), ''),
                    COALESCE(w.root_path, ''), MIN(c.cwd), (w.id IS NULL OR w.removed_at_ms IS NOT NULL)
             FROM transcript_item_stats s
             {RECAP_CHAT_JOINS}
             WHERE s.is_fork_inherited = 0
               AND s.created_at_ms >= ?1 AND s.created_at_ms < ?2
               AND (?3 != 0 OR COALESCE(w.workspace_type, 'standard') != 'bot_home')
             GROUP BY c.workspace_id"
        );

        query_all(
            conn,
            &sql,
            params![
                u64_to_i64(query.start_ms),
                u64_to_i64(query.end_ms),
                i64::from(query.include_bots),
            ],
            |row| {
                let mut c = RowCursor::new(row);
                let workspace_id: WorkspaceId = c.id()?;
                let (name, _) = read_workspace_display(&mut c)?;

                Ok(RecapWorkspaceOption {
                    workspace_id,
                    name,
                    removed: c.bool_nonzero()?,
                })
            },
        )?
    } else {
        Vec::new()
    };

    // Ensure currently selected workspace filter remains represented even if empty.
    if let Some(ws_id) = &query.workspace_id
        && !options.iter().any(|opt| &opt.workspace_id == ws_id)
        && let Some((name, root_path, removed)) = query_opt(
            conn,
            "SELECT COALESCE(json_extract(payload_json, '$.name'), ''), root_path,
                    removed_at_ms IS NOT NULL
             FROM workspaces WHERE id = ?1",
            [ws_id.as_str()],
            |row| {
                let mut c = RowCursor::new(row);
                Ok((c.text()?, c.text()?, c.bool_nonzero()?))
            },
        )?
    {
        options.push(RecapWorkspaceOption {
            workspace_id: ws_id.clone(),
            name: fallback_workspace_name(&name, &root_path, ""),
            removed,
        });
    }

    options.sort_by(|a, b| {
        a.removed
            .cmp(&b.removed)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(options)
}

fn query_workspaces(scope: &RecapScope<'_>) -> Result<Vec<RecapWorkspaceRow>, StorageError> {
    let sql = format!(
        "SELECT
           c.workspace_id, w.id IS NOT NULL,
           COALESCE(json_extract(w.payload_json, '$.name'), ''), COALESCE(w.root_path, ''),
           MIN(c.cwd), (w.id IS NULL OR w.removed_at_ms IS NOT NULL),
           COUNT(*) FILTER (WHERE s.kind = 'user_message'),
           COUNT(*) FILTER (WHERE s.kind = 'tool_call'),
           COUNT(DISTINCT s.chat_id),
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'user_message'), 0),
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'assistant_message'), 0),
           COALESCE(SUM(s.diff_added_lines) FILTER (WHERE s.kind = 'tool_call'), 0),
           COALESCE(SUM(s.diff_deleted_lines) FILTER (WHERE s.kind = 'tool_call'), 0)
         {RECAP_SCOPED_FROM_WHERE}
           AND s.kind IN ('user_message', 'assistant_message', 'tool_call')
         GROUP BY c.workspace_id"
    );

    let mut rows = scope.query_all(&sql, &[], |row| {
        let mut c = RowCursor::new(row);
        let workspace_id: WorkspaceId = c.id()?;
        let (name, root_path) = read_workspace_display(&mut c)?;

        Ok(RecapWorkspaceRow {
            workspace_id,
            name,
            root_path,
            removed: c.bool_nonzero()?,
            prompt_count: c.u64_ms()?,
            tool_call_count: c.u64_ms()?,
            session_count: c.u64_ms()?,
            input_chars: c.u64_ms()?,
            output_chars: c.u64_ms()?,
            diff_added_lines: c.u64_ms()?,
            diff_deleted_lines: c.u64_ms()?,
        })
    })?;

    rows.sort_by(|a, b| {
        (b.prompt_count, b.tool_call_count, b.session_count, &a.name).cmp(&(
            a.prompt_count,
            a.tool_call_count,
            a.session_count,
            &b.name,
        ))
    });

    rows.truncate(MAX_TOP_WORKSPACES);

    Ok(rows)
}

fn query_models(scope: &RecapScope<'_>) -> Result<Vec<RecapModelRow>, StorageError> {
    let limit = MAX_TOP_MODELS as i64;

    let sql = format!(
        "SELECT
           TRIM(c.last_model_id) AS model_id,
           COUNT(*) FILTER (WHERE s.kind = 'user_message') AS prompts,
           COUNT(DISTINCT s.chat_id) AS sessions,
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'assistant_message'), 0) AS output_chars
         {RECAP_SCOPED_FROM_WHERE}
           AND s.kind IN ('user_message', 'assistant_message')
           AND TRIM(COALESCE(c.last_model_id, '')) != ''
         GROUP BY model_id
         ORDER BY prompts DESC, sessions DESC, output_chars DESC, model_id ASC
         LIMIT ?6"
    );

    scope.query_all(&sql, &[&limit], |row| {
        let mut c = RowCursor::new(row);

        Ok(RecapModelRow {
            model_id: c.text()?,
            prompt_count: c.u64_ms()?,
            session_count: c.u64_ms()?,
            output_chars: c.u64_ms()?,
        })
    })
}

fn query_top_sessions(
    scope: &RecapScope<'_>,
    top_sessions_limit: usize,
) -> Result<Vec<RecapSessionRow>, StorageError> {
    let limit = if top_sessions_limit == 0 {
        CHAT_RECAP_DEFAULT_TOP_SESSIONS_LIMIT
    } else {
        top_sessions_limit
    } as i64;

    let sql = format!(
        "SELECT
           c.chat_id, c.workspace_id,
           w.id IS NOT NULL, COALESCE(json_extract(w.payload_json, '$.name'), ''),
           COALESCE(w.root_path, ''), c.cwd,
           c.title, c.custom_title, c.lifecycle, c.chat_kind,
           (COALESCE(w.workspace_type, 'standard') = 'bot_home'
             OR json_extract(c.backend_meta_json, '$.botSession') IS NOT NULL),
           c.provider_kind, p.id,
           COALESCE(
             json_extract(p.payload_json, '$.options.harnessType'),
             json_extract(p.payload_json, '$.driver'),
             c.provider_kind
           ),
           json_extract(p.payload_json, '$.name'), json_extract(p.payload_json, '$.icon'),
           NULLIF(TRIM(COALESCE(c.last_model_id, '')), ''),
           COUNT(*) FILTER (WHERE s.kind = 'user_message') AS prompts,
           COUNT(*) FILTER (WHERE s.kind = 'tool_call') AS tools,
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'user_message'), 0) AS input_chars,
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'assistant_message'), 0) AS output_chars,
           COALESCE(SUM(s.diff_added_lines) FILTER (WHERE s.kind = 'tool_call'), 0),
           COALESCE(SUM(s.diff_deleted_lines) FILTER (WHERE s.kind = 'tool_call'), 0),
           MAX(s.created_at_ms) AS last_activity_ms
         {RECAP_SCOPED_FROM_WHERE}
         GROUP BY c.chat_id
         HAVING prompts > 0 OR tools > 0 OR input_chars > 0 OR output_chars > 0
         ORDER BY prompts DESC, tools DESC, last_activity_ms DESC
         LIMIT ?6"
    );

    scope.query_all(&sql, &[&limit], |row| {
        let mut c = RowCursor::new(row);
        let (chat_id, workspace_id): (ChatId, WorkspaceId) = (c.id()?, c.id()?);
        let (workspace_name, _) = read_workspace_display(&mut c)?;
        let (title_raw, custom_title) = (c.text()?, c.opt_text()?);
        let lifecycle = ChatLifecycle::parse(&c.text()?);
        let chat_type = ChatType::parse(c.opt_text()?.as_deref());
        let is_bot = c.bool_nonzero()?;
        let h = read_harness_identity(&mut c)?;

        Ok(RecapSessionRow {
            chat_id,
            workspace_id,
            workspace_name,
            title: effective_chat_title(custom_title.as_deref(), &title_raw)
                .unwrap_or("")
                .to_string(),
            is_bot,
            lifecycle,
            chat_type,
            provider_type: h.provider_type,
            harness_name: h.name,
            harness_icon_key: h.icon_key,
            model_id: c.opt_text()?,
            prompt_count: c.u64_ms()?,
            tool_call_count: c.u64_ms()?,
            input_chars: c.u64_ms()?,
            output_chars: c.u64_ms()?,
            diff_added_lines: c.u64_ms()?,
            diff_deleted_lines: c.u64_ms()?,
            last_activity_ms: c.u64_ms()?,
        })
    })
}

fn query_tool_breakdowns(
    scope: &RecapScope<'_>,
) -> Result<(Vec<RecapToolTypeRow>, Vec<RecapToolNameRow>), StorageError> {
    let sql = format!(
        "SELECT TRIM(COALESCE(s.tool_name, '')), COALESCE(s.tool_type, ''),
                COUNT(*), COUNT(*) FILTER (WHERE s.tool_status = 'failed')
         {RECAP_SCOPED_FROM_WHERE}
           AND s.kind = 'tool_call'
         GROUP BY 1, 2"
    );

    let grouped = scope.query_all(&sql, &[], |row| {
        let mut c = RowCursor::new(row);
        Ok((c.text()?, c.text()?, c.u64_ms()?, c.u64_ms()?))
    })?;

    let mut type_agg: HashMap<ToolCallType, (u64, u64)> = HashMap::new();
    let mut name_agg: HashMap<(String, ToolCallType), (u64, u64)> = HashMap::new();

    for (name, raw_type, calls, failed) in grouped {
        let tool_type = ToolCallType::parse(&raw_type);
        let type_slot = type_agg.entry(tool_type).or_insert((0, 0));
        type_slot.0 = type_slot.0.saturating_add(calls);
        type_slot.1 = type_slot.1.saturating_add(failed);

        if !name.is_empty() {
            let name_slot = name_agg.entry((name, tool_type)).or_insert((0, 0));
            name_slot.0 = name_slot.0.saturating_add(calls);
            name_slot.1 = name_slot.1.saturating_add(failed);
        }
    }

    let mut tool_types: Vec<RecapToolTypeRow> = type_agg
        .into_iter()
        .map(|(tool_type, (call_count, failed_count))| RecapToolTypeRow {
            tool_type,
            call_count,
            failed_count,
        })
        .collect();

    tool_types.sort_by(|a, b| {
        (b.call_count, a.tool_type.as_str()).cmp(&(a.call_count, b.tool_type.as_str()))
    });

    let mut top_tools: Vec<RecapToolNameRow> = name_agg
        .into_iter()
        .map(
            |((tool_name, tool_type), (call_count, failed_count))| RecapToolNameRow {
                tool_name,
                tool_type,
                call_count,
                failed_count,
            },
        )
        .collect();
    top_tools.sort_by(|a, b| (b.call_count, &a.tool_name).cmp(&(a.call_count, &b.tool_name)));
    top_tools.truncate(MAX_TOP_TOOLS);

    Ok((tool_types, top_tools))
}

fn query_median_turn_duration(
    scope: &RecapScope<'_>,
    timed_turn_count: u64,
) -> Result<Option<u64>, StorageError> {
    if timed_turn_count == 0 {
        return Ok(None);
    }

    let max_turn_ms = u64_to_i64(MAX_COUNTED_TURN_DURATION_MS);
    let offset = u64_to_i64((timed_turn_count - 1) / 2);

    let limit = if timed_turn_count % 2 == 1 {
        1i64
    } else {
        2i64
    };

    let sql = format!(
        "SELECT MIN(s.turn_duration_ms, ?6)
         {RECAP_SCOPED_FROM_WHERE}
           AND s.kind = 'turn_status' AND s.turn_duration_ms > 0
         ORDER BY 1 ASC
         LIMIT ?7 OFFSET ?8"
    );

    let vals = scope.query_all(&sql, &[&max_turn_ms, &limit, &offset], |row| {
        Ok(i64_to_u64(row.get(0)?))
    })?;

    Ok(match vals.as_slice() {
        [mid] => Some(*mid),
        [a, b] => Some(a.saturating_add(*b) / 2),
        _ => None,
    })
}

fn query_bucket_points(
    scope: &RecapScope<'_>,
    query: &ChatRecapQuery,
    has_active_sessions: bool,
) -> Result<Vec<RecapBucketPoint>, StorageError> {
    let mut buckets: Vec<RecapBucketPoint> = query
        .buckets
        .iter()
        .map(|b| RecapBucketPoint {
            key: b.key.clone(),
            label: b.label.clone(),
            ..RecapBucketPoint::default()
        })
        .collect();

    if buckets.is_empty() || !has_active_sessions {
        return Ok(buckets);
    }

    let ranges: Vec<[i64; 2]> = query
        .buckets
        .iter()
        .map(|b| [u64_to_i64(b.start_ms), u64_to_i64(b.end_ms)])
        .collect();
    let ranges_json = serde_json::to_string(&ranges)?;

    let sql = format!(
        "SELECT
           CAST(b.key AS INTEGER),
           COUNT(*) FILTER (WHERE s.kind = 'user_message'),
           COUNT(*) FILTER (WHERE s.kind = 'tool_call'),
           COUNT(DISTINCT s.chat_id),
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'user_message'), 0),
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'assistant_message'), 0),
           COALESCE(SUM(s.char_count) FILTER (WHERE s.kind = 'thought'), 0)
         FROM json_each(?6) b
         JOIN transcript_item_stats s
           ON s.is_fork_inherited = 0
          AND s.kind IN ('user_message', 'assistant_message', 'thought', 'tool_call')
          AND s.created_at_ms >= MAX(?1, json_extract(b.value, '$[0]'))
          AND s.created_at_ms < MIN(?2, json_extract(b.value, '$[1]'))
         {RECAP_CHAT_JOINS}
         WHERE 1 = 1
           {RECAP_SCOPE_FILTERS}
         GROUP BY b.key"
    );

    let rows = scope.query_all(&sql, &[&ranges_json], |row| {
        let mut c = RowCursor::new(row);

        Ok((
            c.next::<i64>()?.max(0) as usize,
            [
                c.u64_ms()?,
                c.u64_ms()?,
                c.u64_ms()?,
                c.u64_ms()?,
                c.u64_ms()?,
                c.u64_ms()?,
            ],
        ))
    })?;

    for (idx, [prompts, tools, sessions, input, output, thought]) in rows {
        if let Some(point) = buckets.get_mut(idx) {
            point.prompt_count = prompts;
            point.tool_call_count = tools;
            point.active_session_count = sessions;
            point.input_chars = input;
            point.output_chars = output;
            point.thought_chars = thought;
        }
    }

    Ok(buckets)
}

fn compute_longest_streak(buckets: &[RecapBucketPoint]) -> (u32, u32) {
    let (mut active_days, mut longest, mut current) = (0u32, 0u32, 0u32);

    for bucket in buckets {
        let active = bucket.prompt_count > 0
            || bucket.tool_call_count > 0
            || bucket.active_session_count > 0
            || bucket.total_chars() > 0;

        if active {
            active_days += 1;
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }

    (active_days, longest)
}

impl DbRead<'_> {
    pub fn is_recap_stats_backfill_pending(&self) -> Result<bool, StorageError> {
        Ok(!BackfillCursor::read(self.raw(), RECAP_STATS_BACKFILL_STATE_KEY)?.done)
    }

    pub fn get_recap_backfill_status(&self) -> Result<RecapBackfillStatus, StorageError> {
        let state = BackfillCursor::read(self.raw(), RECAP_STATS_BACKFILL_STATE_KEY)?;

        if state.done {
            return Ok(RecapBackfillStatus {
                done: true,
                indexed_items: 0,
                total_items: 0,
            });
        }

        let total_items: i64 =
            query_scalar(self.raw(), "SELECT COUNT(*) FROM transcript_items", [])?;

        let remaining_items: i64 = match state.before_rowid {
            Some(before_rowid) => query_scalar(
                self.raw(),
                "SELECT COUNT(*) FROM transcript_items WHERE rowid < ?1",
                [before_rowid],
            )?,
            None => total_items,
        };

        let total = i64_to_u64(total_items);
        let remaining = i64_to_u64(remaining_items).min(total);

        Ok(RecapBackfillStatus {
            done: false,
            indexed_items: total.saturating_sub(remaining),
            total_items: total,
        })
    }

    /// Executes a local read-only Chat Recap aggregation across `transcript_item_stats`.
    pub fn query_chat_recap(
        &self,
        query: &ChatRecapQuery,
    ) -> Result<ChatRecapSnapshot, StorageError> {
        let conn = self.raw();
        let backfill = self.get_recap_backfill_status()?;
        let available_workspaces = query_available_workspaces(conn, query)?;

        let previous = if query.prev_end_ms > query.prev_start_ms {
            let prev = query_summary_raw(&RecapScope::for_window(
                conn,
                query,
                query.prev_start_ms,
                query.prev_end_ms,
            ))?;

            RecapPreviousSummary {
                prompt_count: prev.prompt_count,
                tool_call_count: prev.tool_call_count,
                active_session_count: prev.active_session_count,
                input_chars: prev.input_chars,
                output_chars: prev.output_chars,
                diff_added_lines: prev.diff_added_lines,
                diff_deleted_lines: prev.diff_deleted_lines,
            }
        } else {
            RecapPreviousSummary::default()
        };

        let scope = RecapScope::for_window(conn, query, query.start_ms, query.end_ms);

        let (summary, harnesses) = if query.end_ms > query.start_ms {
            let mut summary = query_summary_raw(&scope)?;
            summary.median_turn_duration_ms =
                query_median_turn_duration(&scope, summary.timed_turn_count)?;
            (summary, query_harnesses(conn, query)?)
        } else {
            (RecapCoreSummary::default(), Vec::new())
        };

        let available_harnesses: Vec<RecapHarnessOption> = harnesses
            .iter()
            .map(|row| RecapHarnessOption {
                filter_key: row.filter_key.clone(),
                provider_type: row.provider_type,
                name: row.name.clone(),
                icon_key: row.icon_key.clone(),
            })
            .collect();

        let (tool_types, top_tools) = if summary.tool_call_count > 0 {
            query_tool_breakdowns(&scope)?
        } else {
            (Vec::new(), Vec::new())
        };

        let has_active = summary.active_session_count > 0;
        let buckets = query_bucket_points(&scope, query, has_active)?;

        let (workspaces, models, top_sessions) = if has_active {
            (
                query_workspaces(&scope)?,
                query_models(&scope)?,
                query_top_sessions(&scope, query.top_sessions_limit)?,
            )
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

        let (active_days, longest_streak_days) = match query.granularity {
            RecapGranularity::Day => {
                let active = u32::from(summary.has_activity());
                (active, active)
            }
            RecapGranularity::Week | RecapGranularity::Month => compute_longest_streak(&buckets),
        };

        Ok(ChatRecapSnapshot {
            granularity: query.granularity,
            start_ms: query.start_ms,
            end_ms: query.end_ms,
            summary,
            previous,
            active_days,
            longest_streak_days,
            buckets,
            harnesses,
            available_harnesses,
            available_workspaces,
            tool_types,
            top_tools,
            workspaces,
            models,
            top_sessions,
            backfill,
            generated_at_ms: now_ms(),
        })
    }
}

impl Database {
    /// Executes the SQL-backed Chat Recap aggregation on the WAL reader pool.
    pub async fn query_chat_recap(
        &self,
        query: ChatRecapQuery,
    ) -> Result<ChatRecapSnapshot, StorageError> {
        self.read(move |db| db.query_chat_recap(&query)).await
    }
}

impl DbWrite<'_> {
    /// Indexes up to `batch_size` historical `transcript_items` rows (newest rowids first)
    /// into `transcript_item_stats` without blocking startup.
    pub fn backfill_recap_stats_batch(
        &mut self,
        batch_size: usize,
    ) -> Result<RecapBackfillProgress, StorageError> {
        let outcome = run_transcript_rowid_backfill(
            self,
            RECAP_STATS_BACKFILL_STATE_KEY,
            "SELECT rowid, chat_id, seq, payload_json, created_at_ms
             FROM transcript_items
             WHERE (?1 IS NULL OR rowid < ?1)
             ORDER BY rowid DESC
             LIMIT ?2",
            batch_size,
            |row| {
                let mut c = RowCursor::new(row);

                Ok(BackfillRawRow {
                    rowid: c.next()?,
                    chat_id: c.text()?,
                    seq: c.next()?,
                    payload_json: c.text()?,
                    created_at_ms: c.next()?,
                })
            },
            |conn, rows| {
                let mut chat_meta_cache: HashMap<String, (u64, Option<i64>)> = HashMap::new();
                let mut indexed_items = 0usize;
                let mut min_rowid = i64::MAX;

                for item in rows {
                    min_rowid = min_rowid.min(item.rowid);

                    let Some(stats) = extract_recap_item_stats_from_json(&item.payload_json) else {
                        continue;
                    };

                    let (chat_created_ms, fork_cutoff) = match chat_meta_cache.get(&item.chat_id) {
                        Some(&cached) => cached,
                        None => {
                            let resolved = resolve_chat_fork_cutoff_seq(conn, &item.chat_id)?;
                            chat_meta_cache.insert(item.chat_id.clone(), resolved);
                            resolved
                        }
                    };

                    let effective_ts = if stats.created_at_ms > 0 {
                        stats.created_at_ms
                    } else if item.created_at_ms > 0 {
                        i64_to_u64(item.created_at_ms)
                    } else {
                        chat_created_ms
                    };

                    let is_fork_inherited = fork_cutoff.is_some_and(|cutoff| item.seq <= cutoff);

                    execute_upsert_stats(
                        conn,
                        &item.chat_id,
                        item.seq,
                        &stats,
                        effective_ts,
                        is_fork_inherited,
                    )?;

                    indexed_items += 1;
                }

                Ok((indexed_items, rows.len(), min_rowid))
            },
        )?;

        Ok(RecapBackfillProgress {
            indexed_items: outcome.indexed_count,
            remaining_items: outcome.remaining_items,
            done: outcome.done,
        })
    }
}
