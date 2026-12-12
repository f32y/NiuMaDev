use std::collections::{HashMap, HashSet};
use std::path::Path;

use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::id::{ChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_protocol::provider::ProviderKind;
use nmd_protocol::workspace::ChatLifecycle;
use parking_lot::Mutex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{
    Connection, InterruptHandle, OpenFlags, OptionalExtension, params, params_from_iter,
};
use serde::{Deserialize, Serialize};

use super::{SqliteDatabase, i64_to_u64, now_ms, u64_to_i64};
use crate::error::StorageError;
use crate::migrations::SEARCH_INDEX_BACKFILL_STATE_KEY;
use crate::records::{
    ConversationSearchHit, EarlierChatFindSummary, GlobalSearchQuery, GlobalSearchResponse,
    GlobalSearchScope, HighlightedText, SearchBackfillProgress, SearchMatchSource,
    WorkspaceSearchHit,
};
use crate::search_extract::{
    DEFAULT_SNIPPET_MAX_CHARS, SEARCH_TIER_PRIMARY, build_preview_snippet,
    extract_highlighted_snippet, extract_searchable_doc, extract_searchable_doc_from_json,
    highlight_text, text_matches_all_terms, tokenize_query_terms,
};

const MAX_CONTENT_CANDIDATE_ROWS: i64 = 500;
const DEFAULT_RESULT_LIMIT: usize = 50;
const BACKFILL_BATCH_MAX_TEXT_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchBackfillState {
    done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_rowid: Option<i64>,
}

struct ChatMetaRow {
    chat_id: ChatId,
    workspace_id: WorkspaceId,
    workspace_name: String,
    provider_id: Option<ProviderId>,
    provider_kind: ProviderKind,
    cwd: String,
    effective_title: String,
    lifecycle: ChatLifecycle,
    updated_at_ms: u64,
}

struct ContentHitCandidate {
    seq: i64,
    item_id: TranscriptItemId,
    turn: u32,
    tier: u8,
    search_text: String,
    match_count: usize,
}

struct BackfillItemRow {
    rowid: i64,
    chat_id: String,
    seq: i64,
    item_id: String,
    turn: i64,
    kind: String,
    payload_json: String,
    created_at_ms: i64,
}

/// Opens a dedicated SQLite read-only connection suitable for running background search queries
/// concurrently with foreground writes when WAL mode is active.
pub fn open_readonly_search_connection(db_path: &Path) -> Result<Connection, StorageError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)?;

    conn.pragma_update(None, "busy_timeout", 3000)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.pragma_update(None, "query_only", "ON")?;
    conn.set_prepared_statement_cache_capacity(32);

    Ok(conn)
}

/// Dedicated WAL read-only SQLite reader for background global search with lock-free interruption.
pub struct SearchReader {
    conn: Mutex<Connection>,
    interrupt_handle: InterruptHandle,
}

impl SearchReader {
    pub fn open(db_path: &Path) -> Result<Self, StorageError> {
        let conn = open_readonly_search_connection(db_path)?;
        let interrupt_handle = conn.get_interrupt_handle();

        Ok(Self {
            conn: Mutex::new(conn),
            interrupt_handle,
        })
    }

    /// Cooperatively cancels any currently executing query on this search connection.
    pub fn interrupt(&self) {
        self.interrupt_handle.interrupt();
    }

    /// Executes a global search query against the read-only WAL connection.
    pub fn search(&self, query: &GlobalSearchQuery) -> Result<GlobalSearchResponse, StorageError> {
        let conn = self.conn.lock();

        execute_global_search(&conn, query)
    }

    /// Counts matches in unloaded earlier transcript rows (`seq < before_seq`) for a single chat.
    pub fn find_earlier_in_chat(
        &self,
        chat_id: &ChatId,
        before_seq: i64,
        query: &str,
        case_sensitive: bool,
    ) -> Result<EarlierChatFindSummary, StorageError> {
        let conn = self.conn.lock();

        execute_earlier_chat_find(&conn, chat_id, before_seq, query, case_sensitive)
    }
}

pub(super) fn upsert_search_doc_for_item(
    conn: &Connection,
    chat_id: &ChatId,
    seq: usize,
    item: &TranscriptItem,
) -> Result<(), StorageError> {
    let Some(doc) = extract_searchable_doc(item) else {
        conn.prepare_cached("DELETE FROM transcript_search_docs WHERE chat_id = ?1 AND seq = ?2")?
            .execute(params![chat_id.as_str(), seq as i64])?;

        return Ok(());
    };

    let mut stmt = conn.prepare_cached(
        "INSERT INTO transcript_search_docs (
           chat_id, seq, item_id, turn, kind, tier, search_text, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(chat_id, seq) DO UPDATE SET
           item_id = excluded.item_id,
           turn = excluded.turn,
           kind = excluded.kind,
           tier = excluded.tier,
           search_text = excluded.search_text,
           created_at_ms = excluded.created_at_ms
         WHERE transcript_search_docs.search_text != excluded.search_text
            OR transcript_search_docs.item_id != excluded.item_id
            OR transcript_search_docs.tier != excluded.tier",
    )?;

    stmt.execute(params![
        chat_id.as_str(),
        seq as i64,
        item.id().as_str(),
        i64::from(item.turn()),
        item.kind_str(),
        i64::from(doc.tier),
        doc.text,
        u64_to_i64(item.created_at_ms()),
    ])?;

    Ok(())
}

pub(super) fn delete_search_docs_for_chat(
    conn: &Connection,
    chat_id: &ChatId,
) -> Result<(), StorageError> {
    conn.prepare_cached("DELETE FROM transcript_search_docs WHERE chat_id = ?1")?
        .execute([chat_id.as_str()])?;

    Ok(())
}

pub(super) fn delete_search_docs_from_seq(
    conn: &Connection,
    chat_id: &ChatId,
    from_seq: i64,
) -> Result<(), StorageError> {
    conn.prepare_cached("DELETE FROM transcript_search_docs WHERE chat_id = ?1 AND seq >= ?2")?
        .execute(params![chat_id.as_str(), from_seq])?;

    Ok(())
}

pub(super) fn delete_search_docs_for_workspace(
    conn: &Connection,
    workspace_id: &WorkspaceId,
) -> Result<(), StorageError> {
    conn.prepare_cached(
        "DELETE FROM transcript_search_docs
         WHERE chat_id IN (SELECT chat_id FROM chats WHERE workspace_id = ?1)",
    )?
    .execute([workspace_id.as_str()])?;

    Ok(())
}

pub(super) fn delete_search_docs_for_temporary_workspaces(
    conn: &Connection,
) -> Result<(), StorageError> {
    conn.prepare_cached(
        "DELETE FROM transcript_search_docs
         WHERE chat_id IN (
           SELECT chat_id FROM chats
           WHERE workspace_id IN (SELECT id FROM workspaces WHERE temporary = 1)
         )",
    )?
    .execute([])?;

    Ok(())
}

pub(super) fn delete_all_search_docs(conn: &Connection) -> Result<(), StorageError> {
    conn.prepare_cached("DELETE FROM transcript_search_docs")?
        .execute([])?;

    Ok(())
}

pub(super) fn copy_search_docs_prefix(
    conn: &Connection,
    source_chat_id: &ChatId,
    target_chat_id: &ChatId,
    max_seq_inclusive: i64,
) -> Result<(), StorageError> {
    if max_seq_inclusive < 0 {
        return Ok(());
    }

    conn.prepare_cached(
        "INSERT OR REPLACE INTO transcript_search_docs (
           chat_id, seq, item_id, turn, kind, tier, search_text, created_at_ms
         )
         SELECT ?1, seq, item_id, turn, kind, tier, search_text, created_at_ms
         FROM transcript_search_docs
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

fn read_backfill_state(conn: &Connection) -> Result<SearchBackfillState, StorageError> {
    let raw: Option<String> = conn
        .prepare_cached("SELECT value_json FROM app_state WHERE key = ?1")?
        .query_row([SEARCH_INDEX_BACKFILL_STATE_KEY], |row| row.get(0))
        .optional()?;

    let Some(raw) = raw else {
        return Ok(SearchBackfillState {
            done: true,
            before_rowid: None,
        });
    };

    let trimmed = raw.trim();

    if trimmed == "true" {
        return Ok(SearchBackfillState {
            done: true,
            before_rowid: None,
        });
    }

    if trimmed == "false" {
        return Ok(SearchBackfillState {
            done: false,
            before_rowid: None,
        });
    }

    Ok(
        serde_json::from_str::<SearchBackfillState>(trimmed).unwrap_or(SearchBackfillState {
            done: true,
            before_rowid: None,
        }),
    )
}

fn write_backfill_state(
    conn: &Connection,
    state: &SearchBackfillState,
) -> Result<(), StorageError> {
    let encoded = serde_json::to_string(state)?;
    let updated_at = u64_to_i64(now_ms());

    conn.prepare_cached(
        "INSERT INTO app_state (key, value_json, updated_at_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at_ms = excluded.updated_at_ms",
    )?
    .execute(params![
        SEARCH_INDEX_BACKFILL_STATE_KEY,
        encoded,
        updated_at
    ])?;

    Ok(())
}

/// Executes a global search across conversations (titles + transcript content) and workspaces
/// using any SQLite connection (read-write or WAL read-only).
pub fn execute_global_search(
    conn: &Connection,
    query: &GlobalSearchQuery,
) -> Result<GlobalSearchResponse, StorageError> {
    let limit = if query.limit == 0 {
        DEFAULT_RESULT_LIMIT
    } else {
        query.limit
    };

    let terms = tokenize_query_terms(&query.raw_query);
    let indexing_in_progress = !read_backfill_state(conn)?.done;

    let conversations = if matches!(
        query.scope,
        GlobalSearchScope::Conversations | GlobalSearchScope::All
    ) {
        search_conversations(conn, query, &terms, limit)?
    } else {
        Vec::new()
    };

    let workspaces = if matches!(
        query.scope,
        GlobalSearchScope::Workspaces | GlobalSearchScope::All
    ) {
        search_workspaces(conn, &terms, limit)?
    } else {
        Vec::new()
    };

    Ok(GlobalSearchResponse {
        conversations,
        workspaces,
        indexing_in_progress,
    })
}

fn search_workspaces(
    conn: &Connection,
    terms: &[String],
    limit: usize,
) -> Result<Vec<WorkspaceSearchHit>, StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, name, root_path
         FROM workspaces
         ORDER BY sort_order ASC, created_at_ms ASC",
    )?;

    let mut rows = stmt.query([])?;
    let mut hits = Vec::new();

    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let name: String = row.get(1)?;
        let root_path: String = row.get(2)?;

        if !terms.is_empty() {
            let combined = format!("{name} {root_path}");

            if !text_matches_all_terms(&combined, terms) {
                continue;
            }
        }

        hits.push(WorkspaceSearchHit {
            workspace_id: WorkspaceId::from(id),
            name: highlight_text(&name, terms),
            root_path: highlight_text(&root_path, terms),
        });

        if hits.len() >= limit {
            break;
        }
    }

    Ok(hits)
}

fn search_conversations(
    conn: &Connection,
    query: &GlobalSearchQuery,
    terms: &[String],
    limit: usize,
) -> Result<Vec<ConversationSearchHit>, StorageError> {
    let chats = load_candidate_chats(conn, query)?;

    if chats.is_empty() {
        return Ok(Vec::new());
    }

    if terms.is_empty() {
        let mut recent: Vec<ConversationSearchHit> = chats
            .into_iter()
            .take(limit)
            .map(|chat| ConversationSearchHit {
                chat_id: chat.chat_id,
                workspace_id: chat.workspace_id,
                workspace_name: chat.workspace_name,
                provider_id: chat.provider_id,
                provider_kind: chat.provider_kind,
                lifecycle: chat.lifecycle,
                title: HighlightedText::plain(chat.effective_title),
                snippet: None,
                matched_item_id: None,
                matched_seq: None,
                matched_turn: None,
                match_source: SearchMatchSource::Recent,
                content_match_count: 0,
                updated_at_ms: chat.updated_at_ms,
            })
            .collect();

        populate_fallback_previews(conn, &mut recent)?;

        return Ok(recent);
    }

    let chat_index: HashMap<&str, usize> = chats
        .iter()
        .enumerate()
        .map(|(idx, chat)| (chat.chat_id.as_str(), idx))
        .collect();

    // 1. Metadata / title matches across all eligible chats.
    let mut title_ranks: HashMap<usize, u8> = HashMap::new();

    let joined_query_lower = terms.join(" ");

    for (idx, chat) in chats.iter().enumerate() {
        let title_lower = chat.effective_title.to_lowercase();

        let title_all = !chat.effective_title.is_empty()
            && terms.iter().all(|term| title_lower.contains(term.as_str()));

        if title_all {
            let is_exact_or_prefix =
                title_lower == joined_query_lower || title_lower.starts_with(&joined_query_lower);

            title_ranks.insert(idx, if is_exact_or_prefix { 3 } else { 2 });
        } else {
            let combined = format!(
                "{} {} {}",
                chat.effective_title, chat.workspace_name, chat.cwd
            );

            if text_matches_all_terms(&combined, terms) {
                title_ranks.insert(idx, 1);
            }
        }
    }

    // 2. Full-text content matches across transcript_search_docs.
    let content_hits = if query.titles_only {
        HashMap::new()
    } else {
        query_content_hits(conn, query, terms, &chat_index)?
    };

    // 3. Merge and score deduplicated conversation hits.
    let mut matched_indices: HashSet<usize> =
        HashSet::with_capacity(title_ranks.len() + content_hits.len());

    matched_indices.extend(title_ranks.keys().copied());
    matched_indices.extend(content_hits.keys().copied());

    let mut scored: Vec<(u8, u64, usize)> = Vec::with_capacity(matched_indices.len());

    for idx in matched_indices {
        let title_rank = title_ranks.get(&idx).copied().unwrap_or(0);
        let content_tier = content_hits.get(&idx).map(|hit| hit.tier);

        let priority = match (title_rank, content_tier) {
            (3, Some(_)) => 6,
            (2, Some(_)) => 5,
            (3, None) => 4,
            (2, None) => 3,
            (1, Some(SEARCH_TIER_PRIMARY)) => 3,
            (_, Some(SEARCH_TIER_PRIMARY)) => 2,
            (1, _) => 1,
            (_, Some(_)) => 0,
            _ => 0,
        };

        scored.push((priority, chats[idx].updated_at_ms, idx));
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| chats[a.2].chat_id.as_str().cmp(chats[b.2].chat_id.as_str()))
    });

    scored.truncate(limit);

    let mut results = Vec::with_capacity(scored.len());

    for (_, _, idx) in scored {
        let chat = &chats[idx];
        let has_title = title_ranks.contains_key(&idx);
        let content = content_hits.get(&idx);

        let match_source = match (has_title, content.is_some()) {
            (true, true) => SearchMatchSource::Both,
            (true, false) => SearchMatchSource::Title,
            (false, true) => SearchMatchSource::Content,
            (false, false) => SearchMatchSource::Recent,
        };

        let (snippet, matched_item_id, matched_seq, matched_turn, content_match_count) =
            if let Some(hit) = content {
                (
                    Some(extract_highlighted_snippet(
                        &hit.search_text,
                        terms,
                        DEFAULT_SNIPPET_MAX_CHARS,
                    )),
                    Some(hit.item_id.clone()),
                    Some(hit.seq),
                    Some(hit.turn),
                    hit.match_count,
                )
            } else {
                (None, None, None, None, 0)
            };

        results.push(ConversationSearchHit {
            chat_id: chat.chat_id.clone(),
            workspace_id: chat.workspace_id.clone(),
            workspace_name: chat.workspace_name.clone(),
            provider_id: chat.provider_id.clone(),
            provider_kind: chat.provider_kind,
            lifecycle: chat.lifecycle,
            title: highlight_text(&chat.effective_title, terms),
            snippet,
            matched_item_id,
            matched_seq,
            matched_turn,
            match_source,
            content_match_count,
            updated_at_ms: chat.updated_at_ms,
        });
    }

    populate_fallback_previews(conn, &mut results)?;

    Ok(results)
}

fn load_candidate_chats(
    conn: &Connection,
    query: &GlobalSearchQuery,
) -> Result<Vec<ChatMetaRow>, StorageError> {
    let mut clauses = vec!["c.chat_kind = 'main'".to_string()];
    let mut values: Vec<SqlValue> = Vec::new();

    append_chat_filter_clauses(query, &mut clauses, &mut values);

    let sql = format!(
        "SELECT c.chat_id, c.workspace_id, w.name, c.provider_id, c.provider_kind,
                c.cwd, c.title, c.custom_title, c.lifecycle, c.updated_at_ms
         FROM chats c
         JOIN workspaces w ON w.id = c.workspace_id
         WHERE {}
         ORDER BY c.updated_at_ms DESC",
        clauses.join(" AND ")
    );

    let mut stmt = conn.prepare(&sql)?;

    let rows = stmt.query_map(params_from_iter(values), |row| {
        let chat_id: String = row.get(0)?;
        let workspace_id: String = row.get(1)?;
        let workspace_name: String = row.get(2)?;
        let provider_id: Option<String> = row.get(3)?;
        let provider_kind_raw: String = row.get(4)?;
        let cwd: String = row.get(5)?;
        let title: String = row.get(6)?;
        let custom_title: Option<String> = row.get(7)?;
        let lifecycle_raw: String = row.get(8)?;
        let updated_at_ms: i64 = row.get(9)?;

        let effective_title = custom_title
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| title.trim())
            .to_string();

        Ok(ChatMetaRow {
            chat_id: ChatId::from(chat_id),
            workspace_id: WorkspaceId::from(workspace_id),
            workspace_name,
            provider_id: provider_id.filter(|v| !v.is_empty()).map(ProviderId::from),
            provider_kind: ProviderKind::parse(&provider_kind_raw).unwrap_or(ProviderKind::Acp),
            cwd,
            effective_title,
            lifecycle: ChatLifecycle::parse(&lifecycle_raw),
            updated_at_ms: i64_to_u64(updated_at_ms),
        })
    })?;

    rows.collect::<Result<Vec<_>, _>>()
        .map_err(StorageError::from)
}

fn append_chat_filter_clauses(
    query: &GlobalSearchQuery,
    clauses: &mut Vec<String>,
    values: &mut Vec<SqlValue>,
) {
    if let Some(workspace_id) = &query.workspace_id {
        clauses.push("c.workspace_id = ?".to_string());
        values.push(SqlValue::Text(workspace_id.as_str().to_string()));
    }

    if let Some(provider_id) = &query.provider_id {
        clauses.push("c.provider_id = ?".to_string());
        values.push(SqlValue::Text(provider_id.as_str().to_string()));
    }

    let mut allowed_lifecycles = vec!["'open'"];

    if query.include_closed {
        allowed_lifecycles.push("'closed'");
    }

    if query.include_archived {
        allowed_lifecycles.push("'archived'");
    }

    clauses.push(format!(
        "c.lifecycle IN ({})",
        allowed_lifecycles.join(", ")
    ));
}

fn query_content_hits(
    conn: &Connection,
    query: &GlobalSearchQuery,
    terms: &[String],
    chat_index: &HashMap<&str, usize>,
) -> Result<HashMap<usize, ContentHitCandidate>, StorageError> {
    let trigram_terms: Vec<&str> = terms
        .iter()
        .map(String::as_str)
        .filter(|term| term.chars().count() >= 3)
        .collect();

    let mut clauses = vec!["c.chat_kind = 'main'".to_string()];
    let mut values: Vec<SqlValue> = Vec::new();

    if !query.include_tool_outputs {
        clauses.push("d.tier = 0".to_string());
    }

    append_chat_filter_clauses(query, &mut clauses, &mut values);

    let sql = if !trigram_terms.is_empty() {
        let fts_expr = build_fts5_trigram_query(&trigram_terms);

        clauses.insert(0, "transcript_search_fts MATCH ?".to_string());
        values.insert(0, SqlValue::Text(fts_expr));

        // Add lightweight SQL pre-filters for any short (<3 char) terms alongside FTS5.
        for term in terms {
            if term.chars().count() < 3 {
                clauses.push("instr(lower(d.search_text), ?) > 0".to_string());
                values.push(SqlValue::Text(term.clone()));
            }
        }

        values.push(SqlValue::Integer(MAX_CONTENT_CANDIDATE_ROWS));

        format!(
            "SELECT d.chat_id, d.seq, d.item_id, d.turn, d.tier, d.search_text
             FROM transcript_search_fts
             JOIN transcript_search_docs d ON d.doc_id = transcript_search_fts.rowid
             JOIN chats c ON c.chat_id = d.chat_id
             WHERE {}
             ORDER BY d.tier ASC, c.updated_at_ms DESC, d.seq DESC
             LIMIT ?",
            clauses.join(" AND ")
        )
    } else {
        // Short-query fallback (all terms are 1-2 Unicode chars, e.g. "修复", "测试", "ui").
        for term in terms {
            clauses.push("instr(lower(d.search_text), ?) > 0".to_string());
            values.push(SqlValue::Text(term.clone()));
        }

        values.push(SqlValue::Integer(MAX_CONTENT_CANDIDATE_ROWS));

        format!(
            "SELECT d.chat_id, d.seq, d.item_id, d.turn, d.tier, d.search_text
             FROM transcript_search_docs d
             JOIN chats c ON c.chat_id = d.chat_id
             WHERE {}
             ORDER BY d.tier ASC, c.updated_at_ms DESC, d.seq DESC
             LIMIT ?",
            clauses.join(" AND ")
        )
    };

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut best_by_chat: HashMap<usize, ContentHitCandidate> = HashMap::new();

    while let Some(row) = rows.next()? {
        let chat_id_raw: String = row.get(0)?;

        let Some(&chat_idx) = chat_index.get(chat_id_raw.as_str()) else {
            continue;
        };

        let seq: i64 = row.get(1)?;
        let item_id: String = row.get(2)?;
        let turn: i64 = row.get(3)?;
        let tier: i64 = row.get(4)?;
        let search_text: String = row.get(5)?;

        // Confirm exact Unicode case-insensitive match for all terms in Rust.
        if !text_matches_all_terms(&search_text, terms) {
            continue;
        }

        let tier_u8 = tier.clamp(0, 1) as u8;

        match best_by_chat.get_mut(&chat_idx) {
            Some(existing) => {
                existing.match_count += 1;

                if tier_u8 < existing.tier || (tier_u8 == existing.tier && seq > existing.seq) {
                    existing.seq = seq;
                    existing.item_id = TranscriptItemId::from(item_id);
                    existing.turn = turn.max(0) as u32;
                    existing.tier = tier_u8;
                    existing.search_text = search_text;
                }
            }
            None => {
                best_by_chat.insert(
                    chat_idx,
                    ContentHitCandidate {
                        seq,
                        item_id: TranscriptItemId::from(item_id),
                        turn: turn.max(0) as u32,
                        tier: tier_u8,
                        search_text,
                        match_count: 1,
                    },
                );
            }
        }
    }

    Ok(best_by_chat)
}

fn populate_fallback_previews(
    conn: &Connection,
    hits: &mut [ConversationSearchHit],
) -> Result<(), StorageError> {
    let mut stmt = conn.prepare_cached(
        "SELECT search_text
         FROM transcript_search_docs
         WHERE chat_id = ?1 AND tier = 0
         ORDER BY seq DESC
         LIMIT 1",
    )?;

    for hit in hits {
        if hit.snippet.is_some() {
            continue;
        }

        let preview_raw: Option<String> = stmt
            .query_row([hit.chat_id.as_str()], |row| row.get(0))
            .optional()?;

        if let Some(raw) = preview_raw {
            let text = build_preview_snippet(&raw, DEFAULT_SNIPPET_MAX_CHARS);

            if !text.is_empty() {
                hit.snippet = Some(HighlightedText::plain(text));
            }
        }
    }

    Ok(())
}

fn build_fts5_trigram_query(trigram_terms: &[&str]) -> String {
    trigram_terms
        .iter()
        .map(|term| {
            let escaped = term.replace('"', "\"\"");

            format!("\"{escaped}\"")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Scans unloaded earlier primary-tier search docs (`seq < before_seq`) for a single conversation
/// and reports both the total match count and the latest matching `seq` to load up to.
pub fn execute_earlier_chat_find(
    conn: &Connection,
    chat_id: &ChatId,
    before_seq: i64,
    query: &str,
    case_sensitive: bool,
) -> Result<EarlierChatFindSummary, StorageError> {
    if query.is_empty() || before_seq <= 0 {
        return Ok(EarlierChatFindSummary::default());
    }

    let needle_lower = (!case_sensitive).then(|| query.to_lowercase());

    // SQLite's built-in `lower()` only folds ASCII, so pre-filter in SQL whenever the query
    // contains ASCII and/or caseless scripts (e.g. CJK), skipping non-matching rows in C.
    let can_sql_lower_prefilter = !case_sensitive
        && query.chars().all(|ch| {
            ch.is_ascii()
                || (ch.to_lowercase().next() == Some(ch) && ch.to_uppercase().next() == Some(ch))
        });

    let mut match_count = 0usize;
    let mut latest_matching_seq: Option<i64> = None;

    if case_sensitive {
        let mut stmt = conn.prepare_cached(
            "SELECT seq, search_text
             FROM transcript_search_docs
             WHERE chat_id = ?1 AND tier = 0 AND seq < ?2 AND instr(search_text, ?3) > 0
             ORDER BY seq DESC",
        )?;

        let mut rows = stmt.query(params![chat_id.as_str(), before_seq, query])?;

        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let text: String = row.get(1)?;
            let hits = count_exact_occurrences(&text, query);

            if hits > 0 {
                match_count += hits;

                if latest_matching_seq.is_none() {
                    latest_matching_seq = Some(seq);
                }
            }
        }
    } else if can_sql_lower_prefilter {
        let lower_query = needle_lower.as_deref().unwrap_or("");

        let mut stmt = conn.prepare_cached(
            "SELECT seq, search_text
             FROM transcript_search_docs
             WHERE chat_id = ?1 AND tier = 0 AND seq < ?2 AND instr(lower(search_text), ?3) > 0
             ORDER BY seq DESC",
        )?;

        let mut rows = stmt.query(params![chat_id.as_str(), before_seq, lower_query])?;

        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let text: String = row.get(1)?;
            let lowered = text.to_lowercase();
            let hits = count_exact_occurrences(&lowered, lower_query);

            if hits > 0 {
                match_count += hits;

                if latest_matching_seq.is_none() {
                    latest_matching_seq = Some(seq);
                }
            }
        }
    } else {
        let lower_query = needle_lower.as_deref().unwrap_or("");

        let mut stmt = conn.prepare_cached(
            "SELECT seq, search_text
             FROM transcript_search_docs
             WHERE chat_id = ?1 AND tier = 0 AND seq < ?2
             ORDER BY seq DESC",
        )?;

        let mut rows = stmt.query(params![chat_id.as_str(), before_seq])?;

        while let Some(row) = rows.next()? {
            let seq: i64 = row.get(0)?;
            let text: String = row.get(1)?;
            let lowered = text.to_lowercase();
            let hits = count_exact_occurrences(&lowered, lower_query);

            if hits > 0 {
                match_count += hits;

                if latest_matching_seq.is_none() {
                    latest_matching_seq = Some(seq);
                }
            }
        }
    }

    Ok(EarlierChatFindSummary {
        match_count,
        latest_matching_seq,
    })
}

fn count_exact_occurrences(haystack: &str, needle: &str) -> usize {
    if haystack.is_empty() || needle.is_empty() {
        return 0;
    }

    let mut count = 0usize;
    let mut pos = 0usize;

    while pos < haystack.len() {
        let Some(rel) = haystack[pos..].find(needle) else {
            break;
        };

        count += 1;

        let start = pos + rel;
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);

        pos = (start + needle.len()).max(start + step);
    }

    count
}

impl SqliteDatabase {
    pub fn global_search(
        &self,
        query: &GlobalSearchQuery,
    ) -> Result<GlobalSearchResponse, StorageError> {
        execute_global_search(&self.conn, query)
    }

    pub fn find_earlier_in_chat(
        &self,
        chat_id: &ChatId,
        before_seq: i64,
        query: &str,
        case_sensitive: bool,
    ) -> Result<EarlierChatFindSummary, StorageError> {
        execute_earlier_chat_find(&self.conn, chat_id, before_seq, query, case_sensitive)
    }

    pub fn is_search_index_backfill_pending(&self) -> Result<bool, StorageError> {
        Ok(!read_backfill_state(&self.conn)?.done)
    }

    /// Indexes up to `batch_size` historical `transcript_items` rows (newest rowids first)
    /// into `transcript_search_docs` / `transcript_search_fts` without blocking app startup.
    pub fn backfill_search_index_batch(
        &self,
        batch_size: usize,
    ) -> Result<SearchBackfillProgress, StorageError> {
        let state = read_backfill_state(&self.conn)?;

        if state.done {
            return Ok(SearchBackfillProgress {
                indexed_docs: 0,
                remaining_items: 0,
                done: true,
            });
        }

        let safe_batch = batch_size.max(1) as i64;

        self.savepoint(|| {
            let rows: Vec<BackfillItemRow> = {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT rowid, chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
                     FROM transcript_items
                     WHERE (?1 IS NULL OR rowid < ?1)
                     ORDER BY rowid DESC
                     LIMIT ?2",
                )?;

                let mapped = stmt.query_map(params![state.before_rowid, safe_batch], |row| {
                    Ok(BackfillItemRow {
                        rowid: row.get(0)?,
                        chat_id: row.get(1)?,
                        seq: row.get(2)?,
                        item_id: row.get(3)?,
                        turn: row.get(4)?,
                        kind: row.get(5)?,
                        payload_json: row.get(6)?,
                        created_at_ms: row.get(7)?,
                    })
                })?;

                mapped.collect::<Result<Vec<_>, _>>()?
            };

            if rows.is_empty() {
                write_backfill_state(
                    &self.conn,
                    &SearchBackfillState {
                        done: true,
                        before_rowid: None,
                    },
                )?;

                return Ok(SearchBackfillProgress {
                    indexed_docs: 0,
                    remaining_items: 0,
                    done: true,
                });
            }

            let mut insert_stmt = self.conn.prepare_cached(
                "INSERT OR IGNORE INTO transcript_search_docs (
                   chat_id, seq, item_id, turn, kind, tier, search_text, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;

            let mut indexed_docs = 0usize;
            let mut indexed_bytes = 0usize;
            let mut processed_rows = 0usize;
            let mut min_rowid = i64::MAX;

            for item in &rows {
                min_rowid = min_rowid.min(item.rowid);
                processed_rows += 1;

                if let Some(doc) = extract_searchable_doc_from_json(&item.payload_json) {
                    indexed_bytes += doc.text.len();

                    let changes = insert_stmt.execute(params![
                        item.chat_id,
                        item.seq,
                        item.item_id,
                        item.turn,
                        item.kind,
                        i64::from(doc.tier),
                        doc.text,
                        item.created_at_ms,
                    ])?;

                    indexed_docs += changes;
                }

                if indexed_bytes >= BACKFILL_BATCH_MAX_TEXT_BYTES {
                    break;
                }
            }

            let reached_end = processed_rows == rows.len() && (rows.len() as i64) < safe_batch;

            let remaining_items = if reached_end {
                0
            } else {
                let count: i64 = self
                    .conn
                    .prepare_cached("SELECT COUNT(*) FROM transcript_items WHERE rowid < ?1")?
                    .query_row([min_rowid], |row| row.get(0))?;

                count.max(0) as usize
            };

            let done = reached_end || remaining_items == 0;

            write_backfill_state(
                &self.conn,
                &SearchBackfillState {
                    done,
                    before_rowid: (!done).then_some(min_rowid),
                },
            )?;

            Ok(SearchBackfillProgress {
                indexed_docs,
                remaining_items,
                done,
            })
        })
    }

    /// Rebuilds the entire `transcript_search_docs` table and FTS5 index from `transcript_items`.
    pub fn rebuild_search_index(&self) -> Result<usize, StorageError> {
        self.savepoint(|| {
            delete_all_search_docs(&self.conn)?;

            let mut select_stmt = self.conn.prepare_cached(
                "SELECT chat_id, seq, item_id, turn, kind, payload_json, created_at_ms
                 FROM transcript_items
                 ORDER BY rowid ASC",
            )?;

            let mut insert_stmt = self.conn.prepare_cached(
                "INSERT OR REPLACE INTO transcript_search_docs (
                   chat_id, seq, item_id, turn, kind, tier, search_text, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;

            let mut rows = select_stmt.query([])?;
            let mut indexed = 0usize;

            while let Some(row) = rows.next()? {
                let chat_id: String = row.get(0)?;
                let seq: i64 = row.get(1)?;
                let item_id: String = row.get(2)?;
                let turn: i64 = row.get(3)?;
                let kind: String = row.get(4)?;
                let payload_json: String = row.get(5)?;
                let created_at_ms: i64 = row.get(6)?;

                if let Some(doc) = extract_searchable_doc_from_json(&payload_json) {
                    insert_stmt.execute(params![
                        chat_id,
                        seq,
                        item_id,
                        turn,
                        kind,
                        i64::from(doc.tier),
                        doc.text,
                        created_at_ms,
                    ])?;

                    indexed += 1;
                }
            }

            write_backfill_state(
                &self.conn,
                &SearchBackfillState {
                    done: true,
                    before_rowid: None,
                },
            )?;

            Ok(indexed)
        })
    }

    /// Runs SQLite FTS5's built-in integrity check on `transcript_search_fts`.
    pub fn verify_search_index_integrity(&self) -> Result<(), StorageError> {
        self.conn.execute(
            "INSERT INTO transcript_search_fts(transcript_search_fts) VALUES('integrity-check')",
            [],
        )?;

        Ok(())
    }
}
