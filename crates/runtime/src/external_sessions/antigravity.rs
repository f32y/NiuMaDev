use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, ThoughtItem, ToolCallItem, ToolCallStatus, TranscriptItem,
    UserMessageItem,
};
use nmd_protocol::id::{ExternalChatId, ToolCallId, TranscriptItemId};
use nmd_protocol::provider::ProviderKind;
use nmd_protocol::workspace::{
    ExternalChatPreview, ExternalChatPreviewMessage, ExternalChatPreviewRole, ExternalChatSource,
};
use nmd_storage::blob_store::BlobStore;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use super::images::ExternalImageImporter;
use super::jsonl::{
    FAST_FULL_SCAN_MAX_BYTES, FileWatermark, HEAD_SCAN_MAX_BYTES, TAIL_SCAN_BYTES, contains_bytes,
    for_each_jsonl_line, for_each_jsonl_tail_line, for_each_jsonl_value, parse_jsonl_bytes,
    read_file_watermark, watermark_from_metadata,
};
use super::paths::{
    ParsedExternalSummary, extract_tool_input_text, extract_tool_locations, file_uri_to_local_path,
    infer_tool_kind_and_title, normalize_path_for_compare, parse_rfc3339_ms, parse_timestamp_ms,
    single_line_truncate, truncate_chars,
};

const MAX_HISTORY_INDEX_LINES: usize = 5_000;
const HISTORY_MATCH_WINDOW_MS: u64 = 2_000;
const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;
const MAX_PREVIEW_MESSAGE_CHARS: usize = 4_000;
const AG_HEAD_MODEL_BUDGET_BYTES: u64 = 64 * 1024;
const AG_SUMMARY_DB_BUSY_TIMEOUT_MS: u64 = 200;

/// Metadata row read from Desktop Antigravity's `conversation_summaries.db`.
#[derive(Clone, Debug)]
struct AntigravityDbSummary {
    conversation_id: String,
    title: String,
    preview_snippet: Option<String>,
    cwd: Option<String>,
    updated_at_ms: u64,
    step_count: u64,
}

/// Multi-source CWD and title lookup indices loaded once per Antigravity CLI/Desktop root directory.
#[derive(Default)]
pub struct AntigravityCwdIndex {
    meta_cwd_by_id: HashMap<String, String>,
    cache_metadata_cwd_by_id: HashMap<String, String>,
    project_cwd_by_id: HashMap<String, String>,
    title_by_id: HashMap<String, String>,
    internal_ids: HashSet<String>,
    history_by_prompt: HashMap<String, Vec<(Option<u64>, String)>>,
    db_summaries: Vec<AntigravityDbSummary>,
}

impl AntigravityCwdIndex {
    pub fn load(root: &Path) -> Self {
        let mut index = Self::default();

        index.load_conversation_meta_files(root);
        index.load_conversation_metadata_cache(root);
        index.load_conversation_summaries_db(root);
        index.load_projects_cache(root);
        index.load_history_index(root);

        index
    }

    pub fn is_internal(&self, conv_id: &str) -> bool {
        self.internal_ids.contains(conv_id)
    }

    pub fn resolve_title(&self, conv_id: &str) -> Option<&str> {
        self.title_by_id.get(conv_id).map(String::as_str)
    }

    /// Resolves CWD for an Antigravity conversation using four fallback levels.
    pub fn resolve_cwd(
        &self,
        conv_id: &str,
        first_prompt: Option<&str>,
        created_at_ms: Option<u64>,
    ) -> Option<String> {
        if let Some(cwd) = self.meta_cwd_by_id.get(conv_id) {
            return Some(cwd.clone());
        }

        if let Some(cwd) = self.cache_metadata_cwd_by_id.get(conv_id) {
            return Some(cwd.clone());
        }

        if let Some(cwd) = self.project_cwd_by_id.get(conv_id) {
            return Some(cwd.clone());
        }

        let prompt_key = first_prompt.map(normalize_prompt_key)?;

        let entries = self.history_by_prompt.get(&prompt_key)?;

        if let Some(ts) = created_at_ms {
            let mut best: Option<(u64, &str)> = None;

            for (entry_ts, cwd) in entries {
                if let Some(h_ts) = entry_ts {
                    let diff = h_ts.abs_diff(ts);

                    if diff <= HISTORY_MATCH_WINDOW_MS
                        && best.is_none_or(|(best_diff, _)| diff < best_diff)
                    {
                        best = Some((diff, cwd.as_str()));
                    }
                }
            }

            if let Some((_, cwd)) = best {
                return Some(cwd.to_string());
            }
        }

        let unique_cwds: HashSet<String> = entries
            .iter()
            .map(|(_, cwd)| normalize_path_for_compare(cwd))
            .collect();

        if unique_cwds.len() == 1 {
            return entries.first().map(|(_, cwd)| cwd.clone());
        }

        None
    }

    fn load_conversation_meta_files(&mut self, root: &Path) {
        let dir = root.join("conversations");

        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();

            if path.extension().and_then(|ext| ext.to_str()) != Some("meta") {
                continue;
            }

            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };

            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };

            if let Ok(parsed) = serde_json::from_str::<Value>(&raw)
                && let Some(cwd) = parsed
                    .get("cwd")
                    .or_else(|| parsed.get("workspaceRoot"))
                    .and_then(Value::as_str)
                && !cwd.trim().is_empty()
            {
                self.meta_cwd_by_id
                    .insert(stem.to_string(), cwd.trim().to_string());
            }
        }
    }

    fn load_conversation_metadata_cache(&mut self, root: &Path) {
        let path = root.join("cache").join("conversation_metadata.json");

        let Ok(raw) = fs::read_to_string(path) else {
            return;
        };

        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            return;
        };

        let Some(map) = parsed
            .get("conversations")
            .and_then(Value::as_object)
            .or_else(|| parsed.as_object())
        else {
            return;
        };

        for (conv_id, entry) in map {
            let summary = entry.get("summary").unwrap_or(entry);

            let is_internal = entry.get("is_internal").and_then(Value::as_bool) == Some(true)
                || summary.get("Internal").and_then(Value::as_bool) == Some(true);

            if is_internal {
                self.internal_ids.insert(conv_id.clone());
            }

            if let Some(title) = summary
                .get("Title")
                .or_else(|| summary.get("title"))
                .and_then(Value::as_str)
            {
                let clean = single_line_truncate(title, 120);

                if !clean.is_empty() {
                    self.title_by_id.insert(conv_id.clone(), clean);
                }
            }

            let uris = summary
                .get("WorkspaceURIs")
                .or_else(|| summary.get("workspaceUris"))
                .and_then(Value::as_array);

            if let Some(uris) = uris
                && let Some(local_path) = uris
                    .iter()
                    .filter_map(Value::as_str)
                    .find_map(file_uri_to_local_path)
            {
                self.cache_metadata_cwd_by_id
                    .insert(conv_id.clone(), local_path);
            }
        }
    }

    fn load_projects_cache(&mut self, root: &Path) {
        let cache_dir = root.join("cache");
        let last_convs_raw = fs::read_to_string(cache_dir.join("last_conversations.json")).ok();

        let Some(last_convs_raw) = last_convs_raw else {
            return;
        };

        let Ok(last_convs_val) = serde_json::from_str::<Value>(&last_convs_raw) else {
            return;
        };

        let mut project_path_by_id: HashMap<String, String> = HashMap::new();

        if let Ok(projects_raw) = fs::read_to_string(cache_dir.join("projects.json"))
            && let Ok(projects_val) = serde_json::from_str::<Value>(&projects_raw)
            && let Some(obj) = projects_val.as_object()
        {
            for (proj_id, entry) in obj {
                let candidate = entry
                    .get("path")
                    .or_else(|| entry.get("rootPath"))
                    .or_else(|| entry.get("uri"))
                    .and_then(Value::as_str)
                    .or_else(|| entry.as_str());

                if let Some(raw) = candidate {
                    let resolved = if raw.starts_with("file://") {
                        file_uri_to_local_path(raw)
                    } else {
                        Some(raw.trim().to_string())
                    };

                    if let Some(path) = resolved.filter(|p| !p.is_empty()) {
                        project_path_by_id.insert(proj_id.clone(), path);
                    }
                }
            }
        }

        if let Some(obj) = last_convs_val.as_object() {
            for (key, entry) in obj {
                // Real CLI format maps `{ "<workspace_cwd>": "<conv_id>" }`.
                if let Some(conv_id) = entry.as_str() {
                    let trimmed_cwd = key.trim();
                    let trimmed_id = conv_id.trim();

                    if !trimmed_cwd.is_empty() && !trimmed_id.is_empty() {
                        self.project_cwd_by_id
                            .insert(trimmed_id.to_string(), trimmed_cwd.to_string());
                    }

                    continue;
                }

                let proj_id = entry
                    .get("ProjectID")
                    .or_else(|| entry.get("projectId"))
                    .and_then(Value::as_str);

                if let Some(proj_id) = proj_id
                    && let Some(path) = project_path_by_id.get(proj_id)
                {
                    self.project_cwd_by_id.insert(key.clone(), path.clone());
                }
            }
        }
    }

    fn load_conversation_summaries_db(&mut self, root: &Path) {
        let db_path = root.join("conversation_summaries.db");

        if !db_path.is_file() {
            return;
        }

        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;

        let Ok(conn) = Connection::open_with_flags(&db_path, flags) else {
            return;
        };

        let _ = conn.busy_timeout(Duration::from_millis(AG_SUMMARY_DB_BUSY_TIMEOUT_MS));

        let Ok(mut stmt) = conn.prepare(
            "SELECT conversation_id, title, preview, step_count, last_modified_time, \
             workspace_uris, parent_conversation_id, nesting_depth \
             FROM conversation_summaries",
        ) else {
            return;
        };

        let Ok(rows) = stmt.query_map([], |row| {
            let conv_id: String = row.get(0)?;
            let title: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
            let preview: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            let step_count: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
            let last_modified: String = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            let workspace_uris: String = row.get::<_, Option<String>>(5)?.unwrap_or_default();
            let parent_id: String = row.get::<_, Option<String>>(6)?.unwrap_or_default();
            let nesting_depth: i64 = row.get::<_, Option<i64>>(7)?.unwrap_or(0);

            Ok((
                conv_id,
                title,
                preview,
                step_count,
                last_modified,
                workspace_uris,
                parent_id,
                nesting_depth,
            ))
        }) else {
            return;
        };

        for row in rows.flatten() {
            let (
                conv_id,
                raw_title,
                raw_preview,
                step_count,
                last_modified,
                workspace_uris,
                parent_id,
                nesting_depth,
            ) = row;

            if conv_id.trim().is_empty() {
                continue;
            }

            let is_internal = nesting_depth > 0 || !parent_id.trim().is_empty();

            if is_internal {
                self.internal_ids.insert(conv_id);

                continue;
            }

            let clean_title = single_line_truncate(&raw_title, 120);
            let clean_preview = single_line_truncate(&raw_preview, 180);

            if !clean_title.is_empty() {
                self.title_by_id
                    .entry(conv_id.clone())
                    .or_insert_with(|| clean_title.clone());
            }

            let resolved_cwd = parse_workspace_uris_json(&workspace_uris);

            if let Some(cwd) = resolved_cwd.as_ref() {
                self.cache_metadata_cwd_by_id
                    .entry(conv_id.clone())
                    .or_insert_with(|| cwd.clone());
            }

            let title = if !clean_title.is_empty() {
                clean_title
            } else if !clean_preview.is_empty() {
                single_line_truncate(&raw_preview, 120)
            } else {
                "Antigravity Session".to_string()
            };

            let updated_at_ms = parse_rfc3339_ms(last_modified.trim()).unwrap_or(0);

            self.db_summaries.push(AntigravityDbSummary {
                conversation_id: conv_id,
                title,
                preview_snippet: (!clean_preview.is_empty()).then_some(clean_preview),
                cwd: resolved_cwd,
                updated_at_ms,
                step_count: step_count.max(0) as u64,
            });
        }
    }

    fn load_history_index(&mut self, root: &Path) {
        let history_path = root.join("history.jsonl");

        let mut count = 0usize;

        let _ = for_each_jsonl_value(&history_path, |record| {
            count += 1;

            if count > MAX_HISTORY_INDEX_LINES {
                return false;
            }

            let prompt = record
                .get("display")
                .or_else(|| record.get("prompt"))
                .or_else(|| record.get("text"))
                .or_else(|| record.get("input"))
                .and_then(Value::as_str);

            let cwd = record
                .get("cwd")
                .or_else(|| record.get("workspace"))
                .and_then(Value::as_str);

            let ts = record
                .get("timestamp")
                .or_else(|| record.get("timestampMs"))
                .and_then(parse_timestamp_ms);

            if let (Some(prompt), Some(cwd)) = (prompt, cwd) {
                let key = normalize_prompt_key(prompt);
                let trimmed_cwd = cwd.trim();

                if !key.is_empty() && !trimmed_cwd.is_empty() {
                    self.history_by_prompt
                        .entry(key)
                        .or_default()
                        .push((ts, trimmed_cwd.to_string()));
                }
            }

            true
        });
    }
}

/// Lists Antigravity conversation transcript files under `<root>/brain/<convId>/.system_generated/logs/`,
/// preferring `transcript_full.jsonl` over `transcript.jsonl`.
pub fn collect_antigravity_files(root: &Path, max_files: usize) -> Vec<(PathBuf, FileWatermark)> {
    let brain_dir = root.join("brain");

    let Ok(entries) = fs::read_dir(&brain_dir) else {
        return Vec::new();
    };

    let mut files = Vec::new();

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        if !file_type.is_dir() {
            continue;
        }

        let logs_dir = entry.path().join(".system_generated").join("logs");
        let full_path = logs_dir.join("transcript_full.jsonl");

        if let Some(watermark) = read_file_watermark(&full_path) {
            files.push((full_path, watermark));

            continue;
        }

        let compact_path = logs_dir.join("transcript.jsonl");

        if let Some(watermark) = read_file_watermark(&compact_path) {
            files.push((compact_path, watermark));
        }
    }

    files.sort_by_key(|(_, watermark)| Reverse(watermark.mtime_ms));
    files.truncate(max_files);

    files
}

/// Collects Desktop Antigravity conversations recorded in `conversation_summaries.db` that have a
/// backing `conversations/<id>.pb` or `.db` file on disk but no JSONL transcript under `brain/`.
pub fn collect_antigravity_db_only_summaries(
    root: &Path,
    cwd_index: &AntigravityCwdIndex,
    covered_ids: &HashSet<String>,
    max_files: usize,
) -> Vec<ParsedExternalSummary> {
    if cwd_index.db_summaries.is_empty() {
        return Vec::new();
    }

    let conv_dir = root.join("conversations");

    let Ok(entries) = fs::read_dir(&conv_dir) else {
        return Vec::new();
    };

    let mut conv_watermarks: HashMap<String, FileWatermark> = HashMap::new();

    for entry in entries.flatten() {
        let file_name = entry.file_name();

        let Some(name) = file_name.to_str() else {
            continue;
        };

        let stem = name
            .strip_suffix(".pb")
            .or_else(|| name.strip_suffix(".db"));

        let Some(conv_id) = stem else {
            continue;
        };

        if let Ok(meta) = entry.metadata()
            && let Some(wm) = watermark_from_metadata(&meta)
        {
            conv_watermarks
                .entry(conv_id.to_string())
                .and_modify(|prev| {
                    if wm.mtime_ms > prev.mtime_ms {
                        *prev = wm;
                    }
                })
                .or_insert(wm);
        }
    }

    let mut summaries = Vec::new();

    for entry in &cwd_index.db_summaries {
        if covered_ids.contains(&entry.conversation_id) {
            continue;
        }

        let Some(&watermark) = conv_watermarks.get(&entry.conversation_id) else {
            continue;
        };

        let updated_at_ms = if entry.updated_at_ms > 0 {
            entry.updated_at_ms
        } else {
            watermark.mtime_ms
        };

        summaries.push(ParsedExternalSummary {
            source: ExternalChatSource::Antigravity,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from(entry.conversation_id.clone()),
            file_path: String::new(),
            watermark,
            cwd: entry.cwd.clone(),
            title: entry.title.clone(),
            preview_snippet: entry.preview_snippet.clone(),
            model: None,
            git_branch: None,
            message_count: entry.step_count,
            created_at_ms: updated_at_ms,
            updated_at_ms,
            skipped: false,
        });
    }

    summaries.sort_by_key(|summary| Reverse(summary.updated_at_ms));
    summaries.truncate(max_files);

    summaries
}

fn parse_workspace_uris_json(raw: &str) -> Option<String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    let parsed = serde_json::from_str::<Value>(trimmed).ok()?;
    let uris = parsed.as_array()?;

    uris.iter()
        .filter_map(Value::as_str)
        .find_map(file_uri_to_local_path)
}

/// Returns the sibling compact `transcript.jsonl` if `path` points to `transcript_full.jsonl`
/// and the compact version exists, so summary/preview reads avoid multi-megabyte tool payloads.
fn resolve_ag_compact_read_path(path: &Path) -> PathBuf {
    if path.file_name().and_then(|n| n.to_str()) == Some("transcript_full.jsonl")
        && let Some(parent) = path.parent()
    {
        let compact = parent.join("transcript.jsonl");

        if compact.is_file() {
            return compact;
        }
    }

    path.to_path_buf()
}

fn ag_line_may_match_summary(line: &[u8], need_model: bool) -> bool {
    // Skip tool output (`GENERIC`), system, and checkpoint records before touching serde_json.
    if contains_bytes(line, b"\"type\":\"GENERIC\"")
        || contains_bytes(line, b"\"type\": \"GENERIC\"")
        || contains_bytes(line, b"\"source\":\"SYSTEM\"")
        || contains_bytes(line, b"\"source\": \"SYSTEM\"")
        || contains_bytes(line, b"\"type\":\"CHECKPOINT\"")
    {
        return false;
    }

    if need_model && contains_bytes(line, b"\"model\"") {
        return true;
    }

    // Pure tool-response lines without text fields never produce user/assistant preview messages.
    if (contains_bytes(line, b"\"functionResponse\"") || contains_bytes(line, b"\"toolResults\""))
        && !contains_bytes(line, b"\"text\"")
        && !contains_bytes(line, b"\"message\"")
    {
        return false;
    }

    contains_bytes(line, b"\"USER")
        || contains_bytes(line, b"\"user\"")
        || contains_bytes(line, b"\"MODEL\"")
        || contains_bytes(line, b"\"ASSISTANT\"")
        || contains_bytes(line, b"\"model\"")
        || contains_bytes(line, b"\"assistant\"")
}

#[derive(Default)]
struct AgSummaryAcc {
    first_user_prompt: Option<String>,
    model: Option<String>,
    message_count: u64,
    saw_any_message: bool,
    created_at_ms: Option<u64>,
    updated_at_ms: Option<u64>,
}

fn apply_ag_summary_record(acc: &mut AgSummaryAcc, record: &Value, count_messages: bool) {
    if let Some(ts) = extract_ag_timestamp_ms(record) {
        acc.created_at_ms = Some(acc.created_at_ms.map_or(ts, |prev| prev.min(ts)));
        acc.updated_at_ms = Some(acc.updated_at_ms.map_or(ts, |prev| prev.max(ts)));
    }

    if let Some(raw_model) = extract_ag_model(record) {
        acc.model = Some(raw_model);
    }

    if let Some(user_text) = extract_ag_user_request(record) {
        acc.saw_any_message = true;

        if count_messages {
            acc.message_count += 1;
        }

        if acc.first_user_prompt.is_none() {
            acc.first_user_prompt = Some(user_text);
        }
    } else if extract_ag_assistant_text(record).is_some() {
        acc.saw_any_message = true;

        if count_messages {
            acc.message_count += 1;
        }
    }
}

/// Extracts the conversation ID directory name from `<root>/brain/<convId>/.system_generated/logs/...`.
pub fn extract_antigravity_conv_id(path: &Path) -> Option<String> {
    let logs_dir = path.parent()?;
    let sys_dir = logs_dir.parent()?;
    let conv_dir = sys_dir.parent()?;
    let name = conv_dir.file_name()?.to_str()?.trim();

    (!name.is_empty()).then(|| name.to_string())
}

/// Extracts summary metadata from an Antigravity JSONL transcript.
pub fn parse_antigravity_summary(
    path: &Path,
    watermark: FileWatermark,
    cwd_index: &AntigravityCwdIndex,
) -> Option<ParsedExternalSummary> {
    let conv_id = extract_antigravity_conv_id(path)?;

    if cwd_index.is_internal(&conv_id) {
        return Some(ParsedExternalSummary {
            source: ExternalChatSource::Antigravity,
            provider_kind: ProviderKind::Antigravity,
            external_chat_id: ExternalChatId::from(conv_id),
            file_path: path.to_string_lossy().to_string(),
            watermark,
            cwd: None,
            title: "Antigravity Session".to_string(),
            preview_snippet: None,
            model: None,
            git_branch: None,
            message_count: 0,
            created_at_ms: watermark.mtime_ms,
            updated_at_ms: watermark.mtime_ms,
            skipped: true,
        });
    }

    let read_path = resolve_ag_compact_read_path(path);

    let read_size =
        read_file_watermark(&read_path).map_or(watermark.size_bytes, |meta| meta.size_bytes);

    let mut acc = AgSummaryAcc::default();

    if read_size <= FAST_FULL_SCAN_MAX_BYTES {
        let _ = for_each_jsonl_line(&read_path, None, |line, _| {
            if !ag_line_may_match_summary(line, true) {
                return true;
            }

            if let Some(record) = parse_jsonl_bytes(line) {
                apply_ag_summary_record(&mut acc, &record, true);
            }

            true
        });
    } else {
        let _ = for_each_jsonl_line(&read_path, Some(HEAD_SCAN_MAX_BYTES), |line, bytes_read| {
            if ag_line_may_match_summary(line, acc.model.is_none())
                && let Some(record) = parse_jsonl_bytes(line)
            {
                apply_ag_summary_record(&mut acc, &record, false);
            }

            let have_head = acc.first_user_prompt.is_some()
                && acc.created_at_ms.is_some()
                && (acc.model.is_some() || bytes_read >= AG_HEAD_MODEL_BUDGET_BYTES);

            !have_head
        });

        let _ = for_each_jsonl_tail_line(&read_path, TAIL_SCAN_BYTES, |line| {
            if ag_line_may_match_summary(line, true)
                && let Some(record) = parse_jsonl_bytes(line)
            {
                apply_ag_summary_record(&mut acc, &record, false);
            }

            true
        });
    }

    let cwd = cwd_index.resolve_cwd(
        &conv_id,
        acc.first_user_prompt.as_deref(),
        acc.created_at_ms,
    );

    let title = cwd_index
        .resolve_title(&conv_id)
        .map(str::to_string)
        .or_else(|| {
            acc.first_user_prompt
                .as_deref()
                .map(|text| single_line_truncate(text, 120))
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_else(|| "Antigravity Session".to_string());

    let preview_snippet = acc
        .first_user_prompt
        .as_deref()
        .map(|text| single_line_truncate(text, 180))
        .filter(|text| !text.is_empty());

    let fallback_ts = watermark.mtime_ms;

    Some(ParsedExternalSummary {
        source: ExternalChatSource::Antigravity,
        provider_kind: ProviderKind::Antigravity,
        external_chat_id: ExternalChatId::from(conv_id),
        file_path: path.to_string_lossy().to_string(),
        watermark,
        cwd,
        title,
        preview_snippet,
        model: acc.model,
        git_branch: None,
        message_count: acc.message_count,
        created_at_ms: acc.created_at_ms.unwrap_or(fallback_ts),
        updated_at_ms: acc.updated_at_ms.unwrap_or(fallback_ts),
        skipped: !acc.saw_any_message,
    })
}

/// Reads bounded preview messages from an Antigravity JSONL transcript.
pub fn preview_antigravity_file(
    path: &Path,
    external_chat_id: &ExternalChatId,
    cwd_index: &AntigravityCwdIndex,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    let read_path = resolve_ag_compact_read_path(path);

    let mut first_user_prompt: Option<String> = None;
    let mut created_at_ms: Option<u64> = None;
    let mut messages = Vec::new();
    let mut total_messages: u64 = 0;
    let mut stopped_early = false;

    for_each_jsonl_line(&read_path, None, |line, _| {
        if !ag_line_may_match_summary(line, false) {
            return true;
        }

        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        let ts = extract_ag_timestamp_ms(&record);

        if let Some(ts) = ts {
            created_at_ms = Some(created_at_ms.map_or(ts, |prev| prev.min(ts)));
        }

        if let Some(user_text) = extract_ag_user_request(&record) {
            total_messages += 1;

            if first_user_prompt.is_none() {
                first_user_prompt = Some(user_text.clone());
            }

            if messages.len() < max_messages {
                messages.push(ExternalChatPreviewMessage {
                    role: ExternalChatPreviewRole::User,
                    text: truncate_chars(&user_text, MAX_PREVIEW_MESSAGE_CHARS),
                    timestamp_ms: ts,
                });
            } else {
                stopped_early = true;

                return false;
            }
        } else if let Some(asst_text) = extract_ag_assistant_text(&record) {
            total_messages += 1;

            if messages.len() < max_messages {
                messages.push(ExternalChatPreviewMessage {
                    role: ExternalChatPreviewRole::Assistant,
                    text: truncate_chars(&asst_text, MAX_PREVIEW_MESSAGE_CHARS),
                    timestamp_ms: ts,
                });
            } else {
                stopped_early = true;

                return false;
            }
        }

        true
    })
    .ok()?;

    let conv_id = extract_antigravity_conv_id(path).unwrap_or_else(|| external_chat_id.to_string());
    let cwd = cwd_index.resolve_cwd(&conv_id, first_user_prompt.as_deref(), created_at_ms);

    let title = first_user_prompt
        .as_deref()
        .map(|text| single_line_truncate(text, 120))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "Antigravity Session".to_string());

    Some(ExternalChatPreview {
        source: ExternalChatSource::Antigravity,
        external_chat_id: external_chat_id.clone(),
        title,
        cwd,
        message_count: if stopped_early { 0 } else { total_messages },
        truncated: stopped_early || total_messages > messages.len() as u64,
        messages,
    })
}

/// Reconstructs transcript items (user/assistant messages, thoughts, tool calls, and media)
/// from an Antigravity JSONL transcript.
pub fn hydrate_antigravity_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    let mut items: Vec<TranscriptItem> = Vec::new();
    let mut tool_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut image_importer = ExternalImageImporter::new(blobs);
    let mut current_turn: u32 = 0;
    let mut seq: u64 = 0;

    let mut next_id = |prefix: &str| {
        seq += 1;

        TranscriptItemId::from(format!("imp-ag-{prefix}-{seq}"))
    };

    let _ = for_each_jsonl_value(path, |record| {
        let created_at_ms = extract_ag_timestamp_ms(&record).unwrap_or(0);

        if let Some(user_text) = extract_ag_user_request(&record) {
            current_turn = current_turn.saturating_add(1);

            let attachments = import_ag_media_images(&record, &mut image_importer);

            items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: next_id("user"),
                turn: current_turn,
                text: user_text,
                attachments,
                references: None,
                created_at_ms,
            })));

            return true;
        }

        let turn = current_turn.max(1);

        if let Some(thought_text) = extract_ag_thought_text(&record) {
            items.push(TranscriptItem::Thought(Box::new(ThoughtItem {
                id: next_id("thought"),
                turn,
                text: thought_text,
                streaming: false,
                created_at_ms,
            })));
        }

        for call in extract_ag_tool_calls(&record) {
            let (tool_kind, title) = infer_tool_kind_and_title(&call.name, call.args.as_ref());
            let input_text = extract_tool_input_text(&call.name, call.args.as_ref());
            let locations = extract_tool_locations(call.args.as_ref());
            let item_idx = items.len();
            let item_id = next_id("tool");

            let tool_call_id = if call.id.is_empty() {
                ToolCallId::from(item_id.as_str().to_string())
            } else {
                ToolCallId::from(call.id.clone())
            };

            items.push(TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: item_id,
                turn,
                tool_call_id,
                name: call.name,
                title,
                tool_kind,
                status: ToolCallStatus::Completed,
                locations,
                diffs: None,
                images: None,
                html_render: None,
                input_text,
                output_text: None,
                exit_code: None,
                created_at_ms,
            })));

            if !call.id.is_empty() {
                tool_index_by_id.insert(call.id, item_idx);
            }
        }

        for result in extract_ag_tool_results(&record) {
            if let Some(&idx) = tool_index_by_id.get(&result.call_id)
                && let Some(TranscriptItem::ToolCall(tool)) = items.get_mut(idx)
            {
                if result.is_error {
                    tool.status = ToolCallStatus::Failed;
                }

                if !result.output.is_empty() {
                    tool.output_text = Some(truncate_chars(&result.output, MAX_TOOL_OUTPUT_CHARS));
                }
            }
        }

        if let Some(asst_text) = extract_ag_assistant_text(&record) {
            items.push(TranscriptItem::AssistantMessage(Box::new(
                AssistantMessageItem {
                    id: next_id("asst"),
                    turn,
                    text: asst_text,
                    images: None,
                    streaming: false,
                    created_at_ms,
                },
            )));
        }

        true
    });

    items
}

struct AgToolCall {
    id: String,
    name: String,
    args: Option<Value>,
}

struct AgToolResult {
    call_id: String,
    output: String,
    is_error: bool,
}

fn extract_ag_timestamp_ms(record: &Value) -> Option<u64> {
    record
        .get("timestamp")
        .or_else(|| record.get("createdAt"))
        .or_else(|| record.get("created_at"))
        .and_then(parse_timestamp_ms)
}

fn extract_ag_model(record: &Value) -> Option<String> {
    let raw = record
        .get("model")
        .or_else(|| record.get("metadata").and_then(|m| m.get("model")))
        .and_then(Value::as_str)?;

    let trimmed = raw.trim();

    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn ag_role_is_user(record: &Value) -> bool {
    let role = record
        .get("source")
        .or_else(|| record.get("role"))
        .or_else(|| record.get("author"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    matches!(role, "USER_EXPLICIT" | "USER" | "user")
}

fn ag_role_is_model(record: &Value) -> bool {
    let role = record
        .get("source")
        .or_else(|| record.get("role"))
        .or_else(|| record.get("author"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    matches!(role, "MODEL" | "ASSISTANT" | "model" | "assistant")
}

fn extract_ag_user_request(record: &Value) -> Option<String> {
    if !ag_role_is_user(record) {
        return None;
    }

    let step_type = record
        .get("type")
        .or_else(|| record.get("stepType"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    if !step_type.is_empty() && !matches!(step_type, "USER_INPUT" | "REQUEST" | "user_input") {
        return None;
    }

    let raw_text = collect_ag_text_fields(record);

    if raw_text.is_empty() {
        return None;
    }

    if let Some(extracted) = extract_xml_tag_inner(&raw_text, "USER_REQUEST") {
        let trimmed = extracted.trim();

        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }

    let trimmed = raw_text.trim();

    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn extract_ag_assistant_text(record: &Value) -> Option<String> {
    if !ag_role_is_model(record) {
        return None;
    }

    let step_type = record
        .get("type")
        .or_else(|| record.get("stepType"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    if !step_type.is_empty()
        && !matches!(
            step_type,
            "PLANNER_RESPONSE" | "RESPONSE" | "MODEL_RESPONSE" | "assistant"
        )
    {
        return None;
    }

    let text = collect_ag_text_fields(record);
    let trimmed = text.trim();

    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn extract_ag_thought_text(record: &Value) -> Option<String> {
    if !ag_role_is_model(record) {
        return None;
    }

    if let Some(thought) = record
        .get("thought")
        .or_else(|| record.get("thinking"))
        .and_then(Value::as_str)
        && !thought.trim().is_empty()
    {
        return Some(thought.trim().to_string());
    }

    let parts = record
        .get("parts")
        .or_else(|| record.get("content").and_then(|c| c.get("parts")))
        .and_then(Value::as_array)?;

    let mut out = Vec::new();

    for part in parts {
        if part.get("thought").and_then(Value::as_bool) == Some(true)
            && let Some(text) = part.get("text").and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            out.push(text.trim().to_string());
        }
    }

    (!out.is_empty()).then(|| out.join("\n\n"))
}

fn extract_ag_tool_calls(record: &Value) -> Vec<AgToolCall> {
    let mut calls = Vec::new();

    if let Some(arr) = record
        .get("tool_calls")
        .or_else(|| record.get("toolCalls"))
        .and_then(Value::as_array)
    {
        for call in arr {
            if let Some(name) = call.get("name").and_then(Value::as_str) {
                calls.push(AgToolCall {
                    id: call
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name: name.to_string(),
                    args: call.get("args").or_else(|| call.get("arguments")).cloned(),
                });
            }
        }
    }

    if let Some(parts) = record
        .get("parts")
        .or_else(|| record.get("content").and_then(|c| c.get("parts")))
        .and_then(Value::as_array)
    {
        for part in parts {
            if let Some(fc) = part.get("functionCall")
                && let Some(name) = fc.get("name").and_then(Value::as_str)
            {
                calls.push(AgToolCall {
                    id: fc
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name: name.to_string(),
                    args: fc.get("args").cloned(),
                });
            }
        }
    }

    calls
}

fn extract_ag_tool_results(record: &Value) -> Vec<AgToolResult> {
    let mut results = Vec::new();

    if let Some(arr) = record.get("toolResults").and_then(Value::as_array) {
        for entry in arr {
            let call_id = entry
                .get("id")
                .or_else(|| entry.get("toolCallId"))
                .and_then(Value::as_str)
                .unwrap_or_default();

            if !call_id.is_empty() {
                let output = entry
                    .get("output")
                    .or_else(|| entry.get("response"))
                    .map(value_to_preview_string)
                    .unwrap_or_default();

                let is_error = entry
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                results.push(AgToolResult {
                    call_id: call_id.to_string(),
                    output,
                    is_error,
                });
            }
        }
    }

    if let Some(parts) = record
        .get("parts")
        .or_else(|| record.get("content").and_then(|c| c.get("parts")))
        .and_then(Value::as_array)
    {
        for part in parts {
            if let Some(fr) = part.get("functionResponse") {
                let call_id = fr.get("id").and_then(Value::as_str).unwrap_or_default();

                if !call_id.is_empty() {
                    let output = fr
                        .get("response")
                        .map(value_to_preview_string)
                        .unwrap_or_default();

                    let is_error = fr.get("response").and_then(|r| r.get("error")).is_some();

                    results.push(AgToolResult {
                        call_id: call_id.to_string(),
                        output,
                        is_error,
                    });
                }
            }
        }
    }

    results
}

fn value_to_preview_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(map) => {
            if let Some(output) = map.get("output").and_then(Value::as_str) {
                return output.to_string();
            }

            if let Some(error) = map.get("error").and_then(Value::as_str) {
                return error.to_string();
            }

            value.to_string()
        }
        other => other.to_string(),
    }
}

fn collect_ag_text_fields(record: &Value) -> String {
    if let Some(text) = record
        .get("text")
        .or_else(|| record.get("response"))
        .or_else(|| record.get("message"))
        .and_then(Value::as_str)
    {
        return text.to_string();
    }

    if let Some(content) = record.get("content") {
        if let Some(text) = content.as_str() {
            return text.to_string();
        }

        if let Some(parts) = content.get("parts").and_then(Value::as_array) {
            return join_non_thought_parts(parts);
        }
    }

    if let Some(parts) = record.get("parts").and_then(Value::as_array) {
        return join_non_thought_parts(parts);
    }

    String::new()
}

fn join_non_thought_parts(parts: &[Value]) -> String {
    let mut out = Vec::new();

    for part in parts {
        if part.get("thought").and_then(Value::as_bool) == Some(true) {
            continue;
        }

        if let Some(text) = part.get("text").and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            out.push(text.to_string());
        }
    }

    out.join("\n\n")
}

fn import_ag_media_images(
    record: &Value,
    importer: &mut ExternalImageImporter<'_>,
) -> Vec<BlobRef> {
    let mut blobs = Vec::new();

    if let Some(media_arr) = record.get("media").and_then(Value::as_array) {
        for entry in media_arr {
            if let Some(data) = entry.get("data").and_then(Value::as_str) {
                let mime = entry
                    .get("mimeType")
                    .or_else(|| entry.get("mediaType"))
                    .and_then(Value::as_str);

                if let Some(blob) = importer.import_base64(data, mime) {
                    blobs.push(blob);
                }
            } else if let Some(uri) = entry
                .get("uri")
                .or_else(|| entry.get("path"))
                .and_then(Value::as_str)
                && let Some(blob) = importer.import_local_path_or_uri(uri)
            {
                blobs.push(blob);
            }
        }
    }

    blobs
}

fn extract_xml_tag_inner<'a>(input: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = input.find(&open)? + open.len();
    let end = input[start..].find(&close)? + start;

    Some(&input[start..end])
}

fn normalize_prompt_key(raw: &str) -> String {
    single_line_truncate(raw, 240).to_lowercase()
}
