//! Local Chat Recap index maintenance, incremental historical backfill, and read-only aggregation.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use nmd_protocol::chat::{ToolCallStatus, ToolCallType, TranscriptItem, TurnOutcome};
use nmd_protocol::chat_recap::{
    CHAT_RECAP_DEFAULT_TOP_SESSIONS_LIMIT, ChatRecapQuery, ChatRecapSnapshot, RecapBackfillStatus,
    RecapBucketPoint, RecapBucketRange, RecapCoreSummary, RecapGranularity, RecapHarnessOption,
    RecapHarnessRow, RecapModelRow, RecapPreviousSummary, RecapSessionRow, RecapToolNameRow,
    RecapToolTypeRow, RecapWorkspaceOption, RecapWorkspaceRow,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{DbRead, DbWrite, i64_to_u64, now_ms, u64_to_i64};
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

/// Progress returned by a single incremental backfill batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecapBackfillProgress {
    pub indexed_items: usize,
    pub remaining_items: usize,
    pub done: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecapBackfillState {
    done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_rowid: Option<i64>,
}

struct BackfillRawRow {
    rowid: i64,
    chat_id: String,
    seq: i64,
    payload_json: String,
    created_at_ms: i64,
}

struct ProviderLookup {
    name: String,
    icon_key: String,
}

struct WorkspaceLookup {
    name: String,
    root_path: String,
    workspace_type: WorkspaceType,
    removed: bool,
}

struct ChatLookup {
    workspace_id: WorkspaceId,
    workspace_name: String,
    workspace_root: String,
    workspace_type: WorkspaceType,
    workspace_removed: bool,
    provider_id: Option<ProviderId>,
    provider_type: ProviderType,
    harness_filter_key: String,
    harness_name: String,
    harness_icon_key: String,
    effective_title: String,
    lifecycle: ChatLifecycle,
    chat_type: ChatType,
    last_model_id: Option<String>,
    created_at_ms: u64,
}

struct StatRow {
    chat_id: String,
    kind: String,
    created_at_ms: u64,
    char_count: u64,
    attachment_count: u64,
    file_ref_count: u64,
    tool_name: Option<String>,
    tool_type: Option<String>,
    tool_status: Option<String>,
    diff_added_lines: u64,
    diff_deleted_lines: u64,
    diff_file_count: u64,
    turn_outcome: Option<String>,
    turn_duration_ms: u64,
    subagent_tool_count: u64,
}

struct HarnessAgg {
    filter_key: String,
    provider_id: Option<ProviderId>,
    provider_type: ProviderType,
    name: String,
    icon_key: String,
    prompt_count: u64,
    tool_call_count: u64,
    sessions: HashSet<String>,
    input_chars: u64,
    output_chars: u64,
    model_prompts: HashMap<String, u64>,
}

struct WorkspaceAgg {
    workspace_id: WorkspaceId,
    name: String,
    root_path: String,
    removed: bool,
    prompt_count: u64,
    tool_call_count: u64,
    sessions: HashSet<String>,
    input_chars: u64,
    output_chars: u64,
    diff_added_lines: u64,
    diff_deleted_lines: u64,
}

#[derive(Default)]
struct ModelAgg {
    model_id: String,
    prompt_count: u64,
    sessions: HashSet<String>,
    output_chars: u64,
}

#[derive(Default)]
struct SessionAgg {
    prompt_count: u64,
    tool_call_count: u64,
    input_chars: u64,
    output_chars: u64,
    diff_added_lines: u64,
    diff_deleted_lines: u64,
    last_activity_ms: u64,
}

fn default_provider_type_label(provider_type: ProviderType) -> &'static str {
    match provider_type {
        ProviderType::Antigravity => "Antigravity",
        ProviderType::Claude => "Claude Code",
        ProviderType::Codex => "Codex",
        ProviderType::Dsh => "DeepSeek Harness",
        ProviderType::Acp => "ACP",
    }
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

fn resolve_item_timestamp(
    conn: &Connection,
    chat_id: &str,
    item_ts: u64,
) -> Result<u64, StorageError> {
    if item_ts > 0 {
        return Ok(item_ts);
    }

    let fallback: Option<i64> = conn
        .prepare_cached("SELECT created_at_ms FROM chats WHERE chat_id = ?1 LIMIT 1")?
        .query_row([chat_id], |row| row.get(0))
        .optional()?;

    Ok(fallback.map_or(0, i64_to_u64))
}

struct ChatForkMetaRow {
    created_at_ms: i64,
    parent_chat_id: Option<String>,
    forked_from_turn: Option<i64>,
    forked_from_item_id: Option<String>,
}

fn resolve_chat_fork_cutoff_seq(
    conn: &Connection,
    chat_id: &str,
) -> Result<(u64, Option<i64>), StorageError> {
    let meta: Option<ChatForkMetaRow> = conn
        .prepare_cached(
            "SELECT created_at_ms, parent_chat_id, forked_from_turn, forked_from_item_id
             FROM chats
             WHERE chat_id = ?1
             LIMIT 1",
        )?
        .query_row([chat_id], |row| {
            Ok(ChatForkMetaRow {
                created_at_ms: row.get(0)?,
                parent_chat_id: row.get(1)?,
                forked_from_turn: row.get(2)?,
                forked_from_item_id: row.get(3)?,
            })
        })
        .optional()?;

    let Some(ChatForkMetaRow {
        created_at_ms,
        parent_chat_id,
        forked_from_turn,
        forked_from_item_id,
    }) = meta
    else {
        return Ok((0, None));
    };

    let created = i64_to_u64(created_at_ms);

    if parent_chat_id.as_deref().is_none_or(str::is_empty) {
        return Ok((created, None));
    }

    if let Some(item_id) = forked_from_item_id.as_deref().filter(|id| !id.is_empty()) {
        let seq: Option<i64> = conn
            .prepare_cached(
                "SELECT seq FROM transcript_items
                 WHERE chat_id = ?1 AND item_id = ?2
                 LIMIT 1",
            )?
            .query_row(params![chat_id, item_id], |row| row.get(0))
            .optional()?;

        if seq.is_some() {
            return Ok((created, seq));
        }
    }

    if let Some(turn) = forked_from_turn {
        let seq: Option<i64> = conn
            .prepare_cached(
                "SELECT MAX(seq) FROM transcript_items
                 WHERE chat_id = ?1 AND turn <= ?2",
            )?
            .query_row(params![chat_id, turn], |row| row.get(0))
            .optional()?
            .flatten();

        return Ok((created, seq));
    }

    Ok((created, None))
}

fn execute_upsert_stats(
    conn: &Connection,
    chat_id: &str,
    seq: i64,
    stats: &ExtractedRecapItemStats,
    effective_created_at_ms: u64,
    is_fork_inherited: bool,
) -> Result<(), StorageError> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO transcript_item_stats (
           chat_id, seq, turn, kind, created_at_ms, is_fork_inherited,
           char_count, attachment_count, file_ref_count,
           tool_name, tool_type, tool_status,
           diff_added_lines, diff_deleted_lines, diff_file_count,
           turn_outcome, turn_duration_ms, subagent_tool_count
         ) VALUES (
           ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18
         )
         ON CONFLICT(chat_id, seq) DO UPDATE SET
           turn = excluded.turn,
           kind = excluded.kind,
           created_at_ms = excluded.created_at_ms,
           is_fork_inherited = CASE
             WHEN excluded.is_fork_inherited = 1 THEN 1
             ELSE transcript_item_stats.is_fork_inherited
           END,
           char_count = excluded.char_count,
           attachment_count = excluded.attachment_count,
           file_ref_count = excluded.file_ref_count,
           tool_name = excluded.tool_name,
           tool_type = excluded.tool_type,
           tool_status = excluded.tool_status,
           diff_added_lines = excluded.diff_added_lines,
           diff_deleted_lines = excluded.diff_deleted_lines,
           diff_file_count = excluded.diff_file_count,
           turn_outcome = excluded.turn_outcome,
           turn_duration_ms = excluded.turn_duration_ms,
           subagent_tool_count = excluded.subagent_tool_count",
    )?;

    stmt.execute(params![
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
    ])?;

    Ok(())
}

pub(super) fn upsert_recap_stats_for_item(
    conn: &Connection,
    chat_id: &ChatId,
    seq: usize,
    item: &TranscriptItem,
) -> Result<(), StorageError> {
    let Some(stats) = extract_recap_item_stats(item) else {
        conn.prepare_cached("DELETE FROM transcript_item_stats WHERE chat_id = ?1 AND seq = ?2")?
            .execute(params![chat_id.as_str(), seq as i64])?;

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
    conn.prepare_cached("DELETE FROM transcript_item_stats WHERE chat_id = ?1")?
        .execute([chat_id.as_str()])?;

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
    conn.prepare_cached("DELETE FROM transcript_item_stats WHERE chat_id = ?1 AND seq >= ?2")?
        .execute(params![chat_id.as_str(), from_seq])?;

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
    conn.prepare_cached(
        "INSERT OR REPLACE INTO transcript_item_stats (
           chat_id, seq, turn, kind, created_at_ms, is_fork_inherited,
           char_count, attachment_count, file_ref_count,
           tool_name, tool_type, tool_status,
           diff_added_lines, diff_deleted_lines, diff_file_count,
           turn_outcome, turn_duration_ms, subagent_tool_count
         )
         SELECT
           ?1, seq, turn, kind, created_at_ms, 1,
           char_count, attachment_count, file_ref_count,
           tool_name, tool_type, tool_status,
           diff_added_lines, diff_deleted_lines, diff_file_count,
           turn_outcome, turn_duration_ms, subagent_tool_count
         FROM transcript_item_stats
         WHERE chat_id = ?2 AND seq <= ?3
         ORDER BY seq ASC",
    )?
    .execute(params![
        target_chat_id.as_str(),
        source_chat_id.as_str(),
        max_seq_inclusive,
    ])?;

    Ok(())
}

fn read_backfill_state(conn: &Connection) -> Result<RecapBackfillState, StorageError> {
    let raw: Option<String> = conn
        .prepare_cached("SELECT value_json FROM app_state WHERE key = ?1")?
        .query_row([RECAP_STATS_BACKFILL_STATE_KEY], |row| row.get(0))
        .optional()?;

    let Some(raw) = raw else {
        return Ok(RecapBackfillState {
            done: true,
            before_rowid: None,
        });
    };

    let trimmed = raw.trim();

    if trimmed == "true" {
        return Ok(RecapBackfillState {
            done: true,
            before_rowid: None,
        });
    }

    if trimmed == "false" {
        return Ok(RecapBackfillState {
            done: false,
            before_rowid: None,
        });
    }

    Ok(
        serde_json::from_str::<RecapBackfillState>(trimmed).unwrap_or(RecapBackfillState {
            done: true,
            before_rowid: None,
        }),
    )
}

fn write_backfill_state(conn: &Connection, state: &RecapBackfillState) -> Result<(), StorageError> {
    let encoded = serde_json::to_string(state)?;
    let updated_at = u64_to_i64(now_ms());

    conn.prepare_cached(
        "INSERT INTO app_state (key, value_json, updated_at_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at_ms = excluded.updated_at_ms",
    )?
    .execute(params![RECAP_STATS_BACKFILL_STATE_KEY, encoded, updated_at])?;

    Ok(())
}

fn load_providers_map(conn: &Connection) -> Result<HashMap<String, ProviderLookup>, StorageError> {
    let mut stmt = conn.prepare_cached("SELECT id, kind, name, icon FROM providers")?;
    let mut rows = stmt.query([])?;
    let mut map = HashMap::new();

    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let name: String = row.get(2)?;
        let icon: String = row.get(3)?;
        let provider_type = ProviderType::parse(&kind).unwrap_or(ProviderType::Acp);

        let display_name = if name.trim().is_empty() {
            default_provider_type_label(provider_type).to_string()
        } else {
            name.trim().to_string()
        };

        let icon_key = if icon.trim().is_empty() {
            provider_type.as_str().to_string()
        } else {
            icon.trim().to_string()
        };

        map.insert(
            id,
            ProviderLookup {
                name: display_name,
                icon_key,
            },
        );
    }

    Ok(map)
}

fn load_workspaces_map(
    conn: &Connection,
) -> Result<HashMap<String, WorkspaceLookup>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, name, root_path, workspace_type, removed_at_ms FROM workspaces",
    )?;

    let mut rows = stmt.query([])?;
    let mut map = HashMap::new();

    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let name: String = row.get(1)?;
        let root_path: String = row.get(2)?;
        let ws_type_raw: Option<String> = row.get(3)?;
        let removed_at_ms: Option<i64> = row.get(4)?;

        map.insert(
            id,
            WorkspaceLookup {
                name,
                root_path,
                workspace_type: WorkspaceType::parse(ws_type_raw.as_deref()),
                removed: removed_at_ms.is_some(),
            },
        );
    }

    Ok(map)
}

fn load_chats_map(
    conn: &Connection,
    providers: &HashMap<String, ProviderLookup>,
    workspaces: &HashMap<String, WorkspaceLookup>,
) -> Result<HashMap<String, ChatLookup>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT chat_id, workspace_id, provider_id, provider_kind, cwd,
                title, custom_title, lifecycle, chat_kind, last_model_id, created_at_ms
         FROM chats",
    )?;

    let mut rows = stmt.query([])?;
    let mut map = HashMap::new();

    while let Some(row) = rows.next()? {
        let chat_id: String = row.get(0)?;
        let workspace_id_raw: String = row.get(1)?;
        let provider_id_raw: Option<String> = row.get(2)?;
        let provider_kind_raw: String = row.get(3)?;
        let cwd: String = row.get(4)?;
        let title: String = row.get(5)?;
        let custom_title: Option<String> = row.get(6)?;
        let lifecycle_raw: String = row.get(7)?;
        let chat_kind_raw: Option<String> = row.get(8)?;
        let last_model_id: Option<String> = row.get(9)?;
        let created_at_ms: i64 = row.get(10)?;

        let provider_type = ProviderType::parse(&provider_kind_raw).unwrap_or(ProviderType::Acp);
        let provider_id = provider_id_raw.filter(|id| !id.trim().is_empty());

        let (harness_filter_key, harness_name, harness_icon_key, resolved_provider_id) =
            if let Some(pid) = provider_id.as_deref()
                && let Some(prov) = providers.get(pid)
            {
                (
                    format!("provider:{pid}"),
                    prov.name.clone(),
                    prov.icon_key.clone(),
                    Some(ProviderId::from(pid.to_string())),
                )
            } else {
                (
                    format!("kind:{}", provider_type.as_str()),
                    default_provider_type_label(provider_type).to_string(),
                    provider_type.as_str().to_string(),
                    None,
                )
            };

        let (workspace_name, workspace_root, workspace_type, workspace_removed) =
            if let Some(ws) = workspaces.get(&workspace_id_raw) {
                (
                    fallback_workspace_name(&ws.name, &ws.root_path, &cwd),
                    ws.root_path.clone(),
                    ws.workspace_type,
                    ws.removed,
                )
            } else {
                (
                    fallback_workspace_name("", "", &cwd),
                    cwd.clone(),
                    WorkspaceType::Standard,
                    true,
                )
            };

        let effective_title = custom_title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| title.trim())
            .to_string();

        let normalized_model = last_model_id
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(ToString::to_string);

        map.insert(
            chat_id,
            ChatLookup {
                workspace_id: WorkspaceId::from(workspace_id_raw),
                workspace_name,
                workspace_root,
                workspace_type,
                workspace_removed,
                provider_id: resolved_provider_id,
                provider_type,
                harness_filter_key,
                harness_name,
                harness_icon_key,
                effective_title,
                lifecycle: ChatLifecycle::parse(&lifecycle_raw),
                chat_type: ChatType::parse(chat_kind_raw.as_deref()),
                last_model_id: normalized_model,
                created_at_ms: i64_to_u64(created_at_ms),
            },
        );
    }

    Ok(map)
}

fn load_stat_rows_in_range(
    conn: &Connection,
    start_ms: u64,
    end_ms: u64,
) -> Result<Vec<StatRow>, StorageError> {
    if end_ms <= start_ms {
        return Ok(Vec::new());
    }

    let mut stmt = conn.prepare_cached(
        "SELECT chat_id, kind, created_at_ms, char_count, attachment_count, file_ref_count,
                tool_name, tool_type, tool_status,
                diff_added_lines, diff_deleted_lines, diff_file_count,
                turn_outcome, turn_duration_ms, subagent_tool_count
         FROM transcript_item_stats
         WHERE is_fork_inherited = 0
           AND created_at_ms >= ?1
           AND created_at_ms < ?2",
    )?;

    let mapped = stmt.query_map(params![u64_to_i64(start_ms), u64_to_i64(end_ms)], |row| {
        Ok(StatRow {
            chat_id: row.get(0)?,
            kind: row.get(1)?,
            created_at_ms: i64_to_u64(row.get(2)?),
            char_count: i64_to_u64(row.get(3)?),
            attachment_count: i64_to_u64(row.get(4)?),
            file_ref_count: i64_to_u64(row.get(5)?),
            tool_name: row.get(6)?,
            tool_type: row.get(7)?,
            tool_status: row.get(8)?,
            diff_added_lines: i64_to_u64(row.get(9)?),
            diff_deleted_lines: i64_to_u64(row.get(10)?),
            diff_file_count: i64_to_u64(row.get(11)?),
            turn_outcome: row.get(12)?,
            turn_duration_ms: i64_to_u64(row.get(13)?),
            subagent_tool_count: i64_to_u64(row.get(14)?),
        })
    })?;

    mapped
        .collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn find_bucket_index(buckets: &[RecapBucketRange], ts: u64) -> Option<usize> {
    if buckets.is_empty() {
        return None;
    }

    let idx = buckets.partition_point(|bucket| bucket.end_ms <= ts);

    buckets
        .get(idx)
        .filter(|bucket| ts >= bucket.start_ms && ts < bucket.end_ms)
        .map(|_| idx)
}

fn compute_median(values: &mut [u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }

    values.sort_unstable();

    let mid = values.len() / 2;

    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1].saturating_add(values[mid])) / 2)
    }
}

fn compute_longest_streak(buckets: &[RecapBucketPoint]) -> (u32, u32) {
    let mut active_days = 0u32;
    let mut longest = 0u32;
    let mut current = 0u32;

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

fn query_previous_summary(
    conn: &Connection,
    query: &ChatRecapQuery,
    chats: &HashMap<String, ChatLookup>,
) -> Result<RecapPreviousSummary, StorageError> {
    if query.prev_end_ms <= query.prev_start_ms {
        return Ok(RecapPreviousSummary::default());
    }

    let mut stmt = conn.prepare_cached(
        "SELECT chat_id, kind, char_count, diff_added_lines, diff_deleted_lines
         FROM transcript_item_stats
         WHERE is_fork_inherited = 0
           AND created_at_ms >= ?1
           AND created_at_ms < ?2",
    )?;

    let mut rows = stmt.query(params![
        u64_to_i64(query.prev_start_ms),
        u64_to_i64(query.prev_end_ms)
    ])?;

    let mut prev = RecapPreviousSummary::default();
    let mut active_sessions: HashSet<String> = HashSet::new();

    while let Some(row) = rows.next()? {
        let chat_id: String = row.get(0)?;

        let Some(chat) = chats.get(&chat_id) else {
            continue;
        };

        if !query.include_bots && chat.workspace_type.is_bot_home() {
            continue;
        }

        if let Some(ws_filter) = &query.workspace_id
            && &chat.workspace_id != ws_filter
        {
            continue;
        }

        if let Some(harness_filter) = query.harness_filter.as_deref()
            && chat.harness_filter_key != harness_filter
        {
            continue;
        }

        let kind: String = row.get(1)?;
        let char_count = i64_to_u64(row.get(2)?);
        let diff_added = i64_to_u64(row.get(3)?);
        let diff_deleted = i64_to_u64(row.get(4)?);

        match kind.as_str() {
            "user_message" => {
                prev.prompt_count = prev.prompt_count.saturating_add(1);
                prev.input_chars = prev.input_chars.saturating_add(char_count);

                active_sessions.insert(chat_id);
            }
            "assistant_message" => {
                prev.output_chars = prev.output_chars.saturating_add(char_count);

                active_sessions.insert(chat_id);
            }
            "tool_call" => {
                prev.tool_call_count = prev.tool_call_count.saturating_add(1);
                prev.diff_added_lines = prev.diff_added_lines.saturating_add(diff_added);
                prev.diff_deleted_lines = prev.diff_deleted_lines.saturating_add(diff_deleted);

                active_sessions.insert(chat_id);
            }
            "thought" => {
                active_sessions.insert(chat_id);
            }
            _ => {}
        }
    }

    prev.active_session_count = active_sessions.len() as u64;

    Ok(prev)
}

impl DbRead<'_> {
    pub fn is_recap_stats_backfill_pending(&self) -> Result<bool, StorageError> {
        Ok(!read_backfill_state(self.raw())?.done)
    }

    pub fn get_recap_backfill_status(&self) -> Result<RecapBackfillStatus, StorageError> {
        let state = read_backfill_state(self.raw())?;

        if state.done {
            return Ok(RecapBackfillStatus {
                done: true,
                indexed_items: 0,
                total_items: 0,
            });
        }

        let total_items: i64 = self
            .raw()
            .prepare_cached("SELECT COUNT(*) FROM transcript_items")?
            .query_row([], |row| row.get(0))?;

        let remaining_items: i64 = match state.before_rowid {
            Some(before_rowid) => self
                .raw()
                .prepare_cached("SELECT COUNT(*) FROM transcript_items WHERE rowid < ?1")?
                .query_row([before_rowid], |row| row.get(0))?,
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
        let providers = load_providers_map(conn)?;
        let workspaces_meta = load_workspaces_map(conn)?;
        let chats = load_chats_map(conn, &providers, &workspaces_meta)?;
        let stat_rows = load_stat_rows_in_range(conn, query.start_ms, query.end_ms)?;
        let previous = query_previous_summary(conn, query, &chats)?;

        let mut summary = RecapCoreSummary::default();
        let mut active_session_ids: HashSet<&str> = HashSet::new();
        let mut turn_durations: Vec<u64> = Vec::new();

        let mut buckets: Vec<RecapBucketPoint> = query
            .buckets
            .iter()
            .map(|b| RecapBucketPoint {
                key: b.key.clone(),
                label: b.label.clone(),
                ..RecapBucketPoint::default()
            })
            .collect();

        let mut bucket_sessions: Vec<HashSet<&str>> =
            (0..buckets.len()).map(|_| HashSet::new()).collect();

        // Harness breakdown respects workspace & bot filters, ignoring harness_filter so cards
        // remain comparable and selectable.
        let mut harness_agg: HashMap<String, HarnessAgg> = HashMap::new();
        let mut workspace_options_map: HashMap<WorkspaceId, RecapWorkspaceOption> = HashMap::new();
        let mut workspace_agg: HashMap<WorkspaceId, WorkspaceAgg> = HashMap::new();
        let mut tool_type_agg: HashMap<ToolCallType, (u64, u64)> = HashMap::new();
        let mut tool_name_agg: HashMap<(String, ToolCallType), (u64, u64)> = HashMap::new();
        let mut model_agg: HashMap<String, ModelAgg> = HashMap::new();
        let mut session_agg: HashMap<&str, SessionAgg> = HashMap::new();

        for row in &stat_rows {
            let Some(chat) = chats.get(&row.chat_id) else {
                continue;
            };

            if !query.include_bots && chat.workspace_type.is_bot_home() {
                continue;
            }

            // Collect workspace filter choices across the full period regardless of workspace filter.
            workspace_options_map
                .entry(chat.workspace_id.clone())
                .or_insert_with(|| RecapWorkspaceOption {
                    workspace_id: chat.workspace_id.clone(),
                    name: chat.workspace_name.clone(),
                    removed: chat.workspace_removed,
                });

            let matches_workspace = query
                .workspace_id
                .as_ref()
                .is_none_or(|ws_id| &chat.workspace_id == ws_id);

            if !matches_workspace {
                continue;
            }

            // Aggregate per-harness breakdown (unfiltered by harness_filter).
            let h_entry = harness_agg
                .entry(chat.harness_filter_key.clone())
                .or_insert_with(|| HarnessAgg {
                    filter_key: chat.harness_filter_key.clone(),
                    provider_id: chat.provider_id.clone(),
                    provider_type: chat.provider_type,
                    name: chat.harness_name.clone(),
                    icon_key: chat.harness_icon_key.clone(),
                    prompt_count: 0,
                    tool_call_count: 0,
                    sessions: HashSet::new(),
                    input_chars: 0,
                    output_chars: 0,
                    model_prompts: HashMap::new(),
                });

            match row.kind.as_str() {
                "user_message" => {
                    h_entry.prompt_count = h_entry.prompt_count.saturating_add(1);
                    h_entry.input_chars = h_entry.input_chars.saturating_add(row.char_count);

                    h_entry.sessions.insert(row.chat_id.clone());

                    if let Some(model) = &chat.last_model_id {
                        *h_entry.model_prompts.entry(model.clone()).or_insert(0) += 1;
                    }
                }
                "assistant_message" => {
                    h_entry.output_chars = h_entry.output_chars.saturating_add(row.char_count);

                    h_entry.sessions.insert(row.chat_id.clone());
                }
                "tool_call" => {
                    h_entry.tool_call_count = h_entry.tool_call_count.saturating_add(1);

                    h_entry.sessions.insert(row.chat_id.clone());
                }
                "thought" => {
                    h_entry.sessions.insert(row.chat_id.clone());
                }
                _ => {}
            }

            let matches_harness = query
                .harness_filter
                .as_deref()
                .is_none_or(|filter| chat.harness_filter_key == filter);

            if !matches_harness {
                continue;
            }

            let bucket_idx = find_bucket_index(&query.buckets, row.created_at_ms);

            let ws_entry = workspace_agg
                .entry(chat.workspace_id.clone())
                .or_insert_with(|| WorkspaceAgg {
                    workspace_id: chat.workspace_id.clone(),
                    name: chat.workspace_name.clone(),
                    root_path: chat.workspace_root.clone(),
                    removed: chat.workspace_removed,
                    prompt_count: 0,
                    tool_call_count: 0,
                    sessions: HashSet::new(),
                    input_chars: 0,
                    output_chars: 0,
                    diff_added_lines: 0,
                    diff_deleted_lines: 0,
                });

            let sess_entry = session_agg.entry(row.chat_id.as_str()).or_default();

            if row.created_at_ms > sess_entry.last_activity_ms {
                sess_entry.last_activity_ms = row.created_at_ms;
            }

            match row.kind.as_str() {
                "user_message" => {
                    summary.prompt_count = summary.prompt_count.saturating_add(1);
                    summary.input_chars = summary.input_chars.saturating_add(row.char_count);

                    summary.attachment_count = summary
                        .attachment_count
                        .saturating_add(row.attachment_count);

                    summary.file_ref_count =
                        summary.file_ref_count.saturating_add(row.file_ref_count);

                    active_session_ids.insert(row.chat_id.as_str());

                    ws_entry.prompt_count = ws_entry.prompt_count.saturating_add(1);
                    ws_entry.input_chars = ws_entry.input_chars.saturating_add(row.char_count);

                    ws_entry.sessions.insert(row.chat_id.clone());

                    sess_entry.prompt_count = sess_entry.prompt_count.saturating_add(1);
                    sess_entry.input_chars = sess_entry.input_chars.saturating_add(row.char_count);

                    if let Some(model_id) = &chat.last_model_id {
                        let m = model_agg
                            .entry(model_id.clone())
                            .or_insert_with(|| ModelAgg {
                                model_id: model_id.clone(),
                                ..ModelAgg::default()
                            });

                        m.prompt_count = m.prompt_count.saturating_add(1);

                        m.sessions.insert(row.chat_id.clone());
                    }

                    if let Some(idx) = bucket_idx {
                        buckets[idx].prompt_count = buckets[idx].prompt_count.saturating_add(1);

                        buckets[idx].input_chars =
                            buckets[idx].input_chars.saturating_add(row.char_count);

                        bucket_sessions[idx].insert(row.chat_id.as_str());
                    }
                }
                "assistant_message" => {
                    summary.output_chars = summary.output_chars.saturating_add(row.char_count);

                    active_session_ids.insert(row.chat_id.as_str());

                    ws_entry.output_chars = ws_entry.output_chars.saturating_add(row.char_count);

                    ws_entry.sessions.insert(row.chat_id.clone());

                    sess_entry.output_chars =
                        sess_entry.output_chars.saturating_add(row.char_count);

                    if let Some(model_id) = &chat.last_model_id {
                        let m = model_agg
                            .entry(model_id.clone())
                            .or_insert_with(|| ModelAgg {
                                model_id: model_id.clone(),
                                ..ModelAgg::default()
                            });

                        m.output_chars = m.output_chars.saturating_add(row.char_count);

                        m.sessions.insert(row.chat_id.clone());
                    }

                    if let Some(idx) = bucket_idx {
                        buckets[idx].output_chars =
                            buckets[idx].output_chars.saturating_add(row.char_count);

                        bucket_sessions[idx].insert(row.chat_id.as_str());
                    }
                }
                "thought" => {
                    summary.thought_chars = summary.thought_chars.saturating_add(row.char_count);

                    active_session_ids.insert(row.chat_id.as_str());

                    if let Some(idx) = bucket_idx {
                        buckets[idx].thought_chars =
                            buckets[idx].thought_chars.saturating_add(row.char_count);

                        bucket_sessions[idx].insert(row.chat_id.as_str());
                    }
                }
                "tool_call" => {
                    summary.tool_call_count = summary.tool_call_count.saturating_add(1);

                    summary.diff_added_lines = summary
                        .diff_added_lines
                        .saturating_add(row.diff_added_lines);

                    summary.diff_deleted_lines = summary
                        .diff_deleted_lines
                        .saturating_add(row.diff_deleted_lines);

                    summary.diff_file_count =
                        summary.diff_file_count.saturating_add(row.diff_file_count);

                    active_session_ids.insert(row.chat_id.as_str());

                    let status = row
                        .tool_status
                        .as_deref()
                        .map(ToolCallStatus::parse)
                        .unwrap_or(ToolCallStatus::Pending);

                    let is_failed = matches!(status, ToolCallStatus::Failed);

                    match status {
                        ToolCallStatus::Completed => {
                            summary.tool_completed_count =
                                summary.tool_completed_count.saturating_add(1);
                        }
                        ToolCallStatus::Failed => {
                            summary.tool_failed_count = summary.tool_failed_count.saturating_add(1);
                        }
                        ToolCallStatus::Cancelled => {
                            summary.tool_cancelled_count =
                                summary.tool_cancelled_count.saturating_add(1);
                        }
                        ToolCallStatus::Pending | ToolCallStatus::InProgress => {}
                    }

                    let tool_type = row
                        .tool_type
                        .as_deref()
                        .map(ToolCallType::parse)
                        .unwrap_or(ToolCallType::Other);

                    let type_slot = tool_type_agg.entry(tool_type).or_insert((0, 0));

                    type_slot.0 = type_slot.0.saturating_add(1);

                    if is_failed {
                        type_slot.1 = type_slot.1.saturating_add(1);
                    }

                    if let Some(name) = row
                        .tool_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                    {
                        let name_slot = tool_name_agg
                            .entry((name.to_string(), tool_type))
                            .or_insert((0, 0));

                        name_slot.0 = name_slot.0.saturating_add(1);

                        if is_failed {
                            name_slot.1 = name_slot.1.saturating_add(1);
                        }
                    }

                    ws_entry.tool_call_count = ws_entry.tool_call_count.saturating_add(1);

                    ws_entry.diff_added_lines = ws_entry
                        .diff_added_lines
                        .saturating_add(row.diff_added_lines);

                    ws_entry.diff_deleted_lines = ws_entry
                        .diff_deleted_lines
                        .saturating_add(row.diff_deleted_lines);

                    ws_entry.sessions.insert(row.chat_id.clone());

                    sess_entry.tool_call_count = sess_entry.tool_call_count.saturating_add(1);

                    sess_entry.diff_added_lines = sess_entry
                        .diff_added_lines
                        .saturating_add(row.diff_added_lines);

                    sess_entry.diff_deleted_lines = sess_entry
                        .diff_deleted_lines
                        .saturating_add(row.diff_deleted_lines);

                    if let Some(idx) = bucket_idx {
                        buckets[idx].tool_call_count =
                            buckets[idx].tool_call_count.saturating_add(1);

                        bucket_sessions[idx].insert(row.chat_id.as_str());
                    }
                }
                "turn_status" => {
                    match row.turn_outcome.as_deref().and_then(TurnOutcome::parse) {
                        Some(TurnOutcome::Completed) => {
                            summary.turn_completed_count =
                                summary.turn_completed_count.saturating_add(1);
                        }
                        Some(TurnOutcome::Cancelled) => {
                            summary.turn_cancelled_count =
                                summary.turn_cancelled_count.saturating_add(1);
                        }
                        Some(TurnOutcome::Error) => {
                            summary.turn_error_count = summary.turn_error_count.saturating_add(1);
                        }
                        None => {}
                    }

                    if row.turn_duration_ms > 0 {
                        let clamped = row.turn_duration_ms.min(MAX_COUNTED_TURN_DURATION_MS);

                        summary.total_turn_duration_ms =
                            summary.total_turn_duration_ms.saturating_add(clamped);

                        summary.timed_turn_count = summary.timed_turn_count.saturating_add(1);

                        turn_durations.push(clamped);
                    }
                }
                "subagent" => {
                    summary.subagent_count = summary.subagent_count.saturating_add(1);

                    summary.subagent_tool_call_count = summary
                        .subagent_tool_call_count
                        .saturating_add(row.subagent_tool_count);
                }
                "background_task" => {
                    summary.background_task_count = summary.background_task_count.saturating_add(1);
                }
                _ => {}
            }
        }

        for (bucket, sess_set) in buckets.iter_mut().zip(bucket_sessions) {
            bucket.active_session_count = sess_set.len() as u64;
        }

        summary.active_session_count = active_session_ids.len() as u64;

        // New sessions are active sessions in this period whose `chats.created_at_ms` also falls
        // within `[start_ms, end_ms)`, keeping `new_session_count <= active_session_count` and
        // excluding unused empty tabs.
        summary.new_session_count = active_session_ids
            .iter()
            .filter(|&&chat_id| {
                chats.get(chat_id).is_some_and(|chat| {
                    chat.created_at_ms >= query.start_ms && chat.created_at_ms < query.end_ms
                })
            })
            .count() as u64;

        summary.median_turn_duration_ms = compute_median(&mut turn_durations);

        let (active_days, longest_streak_days) = match query.granularity {
            RecapGranularity::Day => {
                let active = u32::from(summary.has_activity());

                (active, active)
            }
            RecapGranularity::Week | RecapGranularity::Month => compute_longest_streak(&buckets),
        };

        // Rank harnesses by prompt count, then session count, then tool call count.
        let mut harnesses: Vec<RecapHarnessRow> = harness_agg
            .into_values()
            .filter(|agg| {
                agg.prompt_count > 0
                    || agg.tool_call_count > 0
                    || agg.output_chars > 0
                    || !agg.sessions.is_empty()
            })
            .map(|agg| {
                let top_model = agg
                    .model_prompts
                    .into_iter()
                    .max_by(|(ma, ca), (mb, cb)| ca.cmp(cb).then_with(|| mb.cmp(ma)))
                    .map(|(model, _)| model);

                RecapHarnessRow {
                    filter_key: agg.filter_key,
                    provider_id: agg.provider_id,
                    provider_type: agg.provider_type,
                    name: agg.name,
                    icon_key: agg.icon_key,
                    prompt_count: agg.prompt_count,
                    tool_call_count: agg.tool_call_count,
                    session_count: agg.sessions.len() as u64,
                    input_chars: agg.input_chars,
                    output_chars: agg.output_chars,
                    top_model,
                }
            })
            .collect();

        harnesses.sort_by(|a, b| {
            b.prompt_count
                .cmp(&a.prompt_count)
                .then_with(|| b.session_count.cmp(&a.session_count))
                .then_with(|| b.tool_call_count.cmp(&a.tool_call_count))
                .then_with(|| a.name.cmp(&b.name))
        });

        let available_harnesses: Vec<RecapHarnessOption> = harnesses
            .iter()
            .map(|row| RecapHarnessOption {
                filter_key: row.filter_key.clone(),
                provider_type: row.provider_type,
                name: row.name.clone(),
                icon_key: row.icon_key.clone(),
            })
            .collect();

        // Ensure currently selected workspace filter remains represented even if empty.
        if let Some(ws_id) = &query.workspace_id
            && !workspace_options_map.contains_key(ws_id)
            && let Some(ws) = workspaces_meta.get(ws_id.as_str())
        {
            workspace_options_map.insert(
                ws_id.clone(),
                RecapWorkspaceOption {
                    workspace_id: ws_id.clone(),
                    name: fallback_workspace_name(&ws.name, &ws.root_path, ""),
                    removed: ws.removed,
                },
            );
        }

        let mut available_workspaces: Vec<RecapWorkspaceOption> =
            workspace_options_map.into_values().collect();

        available_workspaces.sort_by(|a, b| {
            a.removed
                .cmp(&b.removed)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        let mut tool_types: Vec<RecapToolTypeRow> = tool_type_agg
            .into_iter()
            .map(|(tool_type, (call_count, failed_count))| RecapToolTypeRow {
                tool_type,
                call_count,
                failed_count,
            })
            .collect();

        tool_types.sort_by(|a, b| {
            b.call_count
                .cmp(&a.call_count)
                .then_with(|| a.tool_type.as_str().cmp(b.tool_type.as_str()))
        });

        let mut top_tools: Vec<RecapToolNameRow> = tool_name_agg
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

        top_tools.sort_by(|a, b| {
            b.call_count
                .cmp(&a.call_count)
                .then_with(|| a.tool_name.cmp(&b.tool_name))
        });

        top_tools.truncate(MAX_TOP_TOOLS);

        let mut workspaces: Vec<RecapWorkspaceRow> = workspace_agg
            .into_values()
            .filter(|agg| {
                agg.prompt_count > 0 || agg.tool_call_count > 0 || !agg.sessions.is_empty()
            })
            .map(|agg| RecapWorkspaceRow {
                workspace_id: agg.workspace_id,
                name: agg.name,
                root_path: agg.root_path,
                removed: agg.removed,
                prompt_count: agg.prompt_count,
                tool_call_count: agg.tool_call_count,
                session_count: agg.sessions.len() as u64,
                input_chars: agg.input_chars,
                output_chars: agg.output_chars,
                diff_added_lines: agg.diff_added_lines,
                diff_deleted_lines: agg.diff_deleted_lines,
            })
            .collect();

        workspaces.sort_by(|a, b| {
            b.prompt_count
                .cmp(&a.prompt_count)
                .then_with(|| b.tool_call_count.cmp(&a.tool_call_count))
                .then_with(|| b.session_count.cmp(&a.session_count))
                .then_with(|| a.name.cmp(&b.name))
        });

        workspaces.truncate(MAX_TOP_WORKSPACES);

        let mut models: Vec<RecapModelRow> = model_agg
            .into_values()
            .map(|agg| RecapModelRow {
                model_id: agg.model_id,
                prompt_count: agg.prompt_count,
                session_count: agg.sessions.len() as u64,
                output_chars: agg.output_chars,
            })
            .collect();

        models.sort_by(|a, b| {
            b.prompt_count
                .cmp(&a.prompt_count)
                .then_with(|| b.session_count.cmp(&a.session_count))
                .then_with(|| b.output_chars.cmp(&a.output_chars))
                .then_with(|| a.model_id.cmp(&b.model_id))
        });

        models.truncate(MAX_TOP_MODELS);

        let top_limit = if query.top_sessions_limit == 0 {
            CHAT_RECAP_DEFAULT_TOP_SESSIONS_LIMIT
        } else {
            query.top_sessions_limit
        };

        let mut top_sessions: Vec<RecapSessionRow> = session_agg
            .into_iter()
            .filter_map(|(chat_id, agg)| {
                if agg.prompt_count == 0
                    && agg.tool_call_count == 0
                    && agg.input_chars == 0
                    && agg.output_chars == 0
                {
                    return None;
                }

                let chat = chats.get(chat_id)?;

                Some(RecapSessionRow {
                    chat_id: ChatId::from(chat_id.to_string()),
                    workspace_id: chat.workspace_id.clone(),
                    workspace_name: chat.workspace_name.clone(),
                    title: chat.effective_title.clone(),
                    lifecycle: chat.lifecycle,
                    chat_type: chat.chat_type,
                    provider_type: chat.provider_type,
                    harness_name: chat.harness_name.clone(),
                    harness_icon_key: chat.harness_icon_key.clone(),
                    model_id: chat.last_model_id.clone(),
                    prompt_count: agg.prompt_count,
                    tool_call_count: agg.tool_call_count,
                    input_chars: agg.input_chars,
                    output_chars: agg.output_chars,
                    diff_added_lines: agg.diff_added_lines,
                    diff_deleted_lines: agg.diff_deleted_lines,
                    last_activity_ms: agg.last_activity_ms,
                })
            })
            .collect();

        top_sessions.sort_by(|a, b| {
            b.prompt_count
                .cmp(&a.prompt_count)
                .then_with(|| b.tool_call_count.cmp(&a.tool_call_count))
                .then_with(|| b.last_activity_ms.cmp(&a.last_activity_ms))
        });

        top_sessions.truncate(top_limit);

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

impl DbWrite<'_> {
    /// Indexes up to `batch_size` historical `transcript_items` rows (newest rowids first)
    /// into `transcript_item_stats` without blocking startup.
    pub fn backfill_recap_stats_batch(
        &mut self,
        batch_size: usize,
    ) -> Result<RecapBackfillProgress, StorageError> {
        let state = read_backfill_state(self.raw())?;

        if state.done {
            return Ok(RecapBackfillProgress {
                indexed_items: 0,
                remaining_items: 0,
                done: true,
            });
        }

        let safe_batch = batch_size.max(1) as i64;

        self.transaction(|tx| {
            let rows: Vec<BackfillRawRow> = {
                let mut stmt = tx.raw().prepare_cached(
                    "SELECT rowid, chat_id, seq, payload_json, created_at_ms
                     FROM transcript_items
                     WHERE (?1 IS NULL OR rowid < ?1)
                     ORDER BY rowid DESC
                     LIMIT ?2",
                )?;

                let mapped = stmt.query_map(params![state.before_rowid, safe_batch], |row| {
                    Ok(BackfillRawRow {
                        rowid: row.get(0)?,
                        chat_id: row.get(1)?,
                        seq: row.get(2)?,
                        payload_json: row.get(3)?,
                        created_at_ms: row.get(4)?,
                    })
                })?;

                mapped.collect::<Result<Vec<_>, _>>()?
            };

            if rows.is_empty() {
                write_backfill_state(
                    tx.raw(),
                    &RecapBackfillState {
                        done: true,
                        before_rowid: None,
                    },
                )?;

                return Ok(RecapBackfillProgress {
                    indexed_items: 0,
                    remaining_items: 0,
                    done: true,
                });
            }

            let mut chat_meta_cache: HashMap<String, (u64, Option<i64>)> = HashMap::new();
            let mut indexed_items = 0usize;
            let mut min_rowid = i64::MAX;

            for item in &rows {
                min_rowid = min_rowid.min(item.rowid);

                let Some(stats) = extract_recap_item_stats_from_json(&item.payload_json) else {
                    continue;
                };

                let (chat_created_ms, fork_cutoff) = match chat_meta_cache.get(&item.chat_id) {
                    Some(&cached) => cached,
                    None => {
                        let resolved = resolve_chat_fork_cutoff_seq(tx.raw(), &item.chat_id)?;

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
                    tx.raw(),
                    &item.chat_id,
                    item.seq,
                    &stats,
                    effective_ts,
                    is_fork_inherited,
                )?;

                indexed_items += 1;
            }

            let reached_end = (rows.len() as i64) < safe_batch;

            let remaining_items = if reached_end {
                0
            } else {
                let count: i64 = tx
                    .raw()
                    .prepare_cached("SELECT COUNT(*) FROM transcript_items WHERE rowid < ?1")?
                    .query_row([min_rowid], |row| row.get(0))?;

                count.max(0) as usize
            };

            let done = reached_end || remaining_items == 0;

            write_backfill_state(
                tx.raw(),
                &RecapBackfillState {
                    done,
                    before_rowid: (!done).then_some(min_rowid),
                },
            )?;

            Ok(RecapBackfillProgress {
                indexed_items,
                remaining_items,
                done,
            })
        })
    }
}
