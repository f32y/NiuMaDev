use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nmd_agent_backends::session_logs::antigravity::{
    AgDecodeState, AgLogMode, ag_line_may_match_summary, decode_antigravity_record,
};
use nmd_agent_backends::session_logs::{DecodeDetail, PreviewSink, SummarySink};
use nmd_base::id::ExternalChatId;
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ExternalChatPreview, ExternalChatSource};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::external_db::read_antigravity_summaries_db;
use serde_json::Value;

use super::images::ExternalImageImporter;
use super::jsonl::{
    FileWatermark, JsonlScanPass, ScanControl, for_each_jsonl_line, for_each_jsonl_value,
    parse_jsonl_bytes, read_file_watermark, scan_jsonl_bounded, watermark_from_metadata,
};
use super::paths::{
    ParsedExternalSummary, file_uri_to_local_path, normalize_path_for_compare, parse_rfc3339_ms,
    parse_timestamp_ms, single_line_truncate,
};
use super::replay::DualChannelHydrator;

const MAX_HISTORY_INDEX_LINES: usize = 5_000;
const HISTORY_MATCH_WINDOW_MS: u64 = 2_000;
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

#[derive(Default)]
struct AntigravityConvMeta {
    meta_cwd: Option<String>,
    cache_metadata_cwd: Option<String>,
    project_cwd: Option<String>,
    title: Option<String>,
    internal: bool,
}

/// Multi-source CWD and title lookup indices loaded once per Antigravity CLI/Desktop root directory.
#[derive(Default)]
pub struct AntigravityCwdIndex {
    by_id: HashMap<String, AntigravityConvMeta>,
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
        self.by_id.get(conv_id).is_some_and(|meta| meta.internal)
    }

    pub fn resolve_title(&self, conv_id: &str) -> Option<&str> {
        self.by_id
            .get(conv_id)
            .and_then(|meta| meta.title.as_deref())
    }

    /// Resolves CWD for an Antigravity conversation using four fallback levels.
    pub fn resolve_cwd(
        &self,
        conv_id: &str,
        first_prompt: Option<&str>,
        created_at_ms: Option<u64>,
    ) -> Option<String> {
        if let Some(meta) = self.by_id.get(conv_id)
            && let Some(cwd) = meta
                .meta_cwd
                .as_ref()
                .or(meta.cache_metadata_cwd.as_ref())
                .or(meta.project_cwd.as_ref())
        {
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

        if let Some((_, first_cwd)) = entries.first() {
            let first_norm = normalize_path_for_compare(first_cwd);

            if entries
                .iter()
                .skip(1)
                .all(|(_, cwd)| normalize_path_for_compare(cwd) == first_norm)
            {
                return Some(first_cwd.clone());
            }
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
                self.by_id.entry(stem.to_string()).or_default().meta_cwd =
                    Some(cwd.trim().to_string());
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
            let meta = self.by_id.entry(conv_id.clone()).or_default();

            if is_internal {
                meta.internal = true;
            }

            if let Some(title) = summary
                .get("Title")
                .or_else(|| summary.get("title"))
                .and_then(Value::as_str)
            {
                let clean = single_line_truncate(title, 120);
                if !clean.is_empty() {
                    meta.title = Some(clean);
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
                meta.cache_metadata_cwd = Some(local_path);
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
                        self.by_id
                            .entry(trimmed_id.to_string())
                            .or_default()
                            .project_cwd = Some(trimmed_cwd.to_string());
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
                    self.by_id.entry(key.clone()).or_default().project_cwd = Some(path.clone());
                }
            }
        }
    }

    fn load_conversation_summaries_db(&mut self, root: &Path) {
        let db_path = root.join("conversation_summaries.db");
        let rows = read_antigravity_summaries_db(
            &db_path,
            Duration::from_millis(AG_SUMMARY_DB_BUSY_TIMEOUT_MS),
        );

        for row in rows {
            let conv_id = row.conversation_id;
            let raw_title = row.title;
            let raw_preview = row.preview;
            let step_count = row.step_count;
            let last_modified = row.last_modified_time;
            let workspace_uris = row.workspace_uris;
            let parent_id = row.parent_conversation_id;
            let nesting_depth = row.nesting_depth;

            if conv_id.trim().is_empty() {
                continue;
            }

            let is_internal = nesting_depth > 0 || !parent_id.trim().is_empty();

            if is_internal {
                self.by_id.entry(conv_id).or_default().internal = true;
                continue;
            }

            let clean_title = single_line_truncate(&raw_title, 120);
            let clean_preview = single_line_truncate(&raw_preview, 180);
            let resolved_cwd = parse_workspace_uris_json(&workspace_uris);

            if !clean_title.is_empty() || resolved_cwd.is_some() {
                let meta = self.by_id.entry(conv_id.clone()).or_default();

                if !clean_title.is_empty() && meta.title.is_none() {
                    meta.title = Some(clean_title.clone());
                }

                if let Some(cwd) = resolved_cwd.as_ref()
                    && meta.cache_metadata_cwd.is_none()
                {
                    meta.cache_metadata_cwd = Some(cwd.clone());
                }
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
            provider_type: ProviderType::Antigravity,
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
            provider_type: ProviderType::Antigravity,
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
    let mut state = AgDecodeState::default();
    let mut sink = SummarySink::default();
    let mut records = Vec::new();

    scan_jsonl_bounded(&read_path, read_size, |line, bytes_read, pass| {
        let need_model = pass != JsonlScanPass::Head || sink.meta.model.is_none();

        if ag_line_may_match_summary(line, need_model)
            && let Some(record) = parse_jsonl_bytes(line)
        {
            records.clear();

            decode_antigravity_record(
                &record,
                AgLogMode::MainSession,
                DecodeDetail::SummaryOnly,
                &mut state,
                &mut records,
            );

            sink.apply(&records, pass == JsonlScanPass::Full);
        }

        if pass == JsonlScanPass::Head
            && sink.meta.first_user_text.is_some()
            && sink.meta.created_at_ms.is_some()
            && (sink.meta.model.is_some() || bytes_read >= AG_HEAD_MODEL_BUDGET_BYTES)
        {
            ScanControl::StopPass
        } else {
            ScanControl::Continue
        }
    });

    let cwd = cwd_index.resolve_cwd(
        &conv_id,
        sink.meta.first_user_text.as_deref(),
        sink.meta.created_at_ms,
    );

    let title = cwd_index
        .resolve_title(&conv_id)
        .map(str::to_string)
        .or_else(|| sink.meta.first_user_title())
        .unwrap_or_else(|| "Antigravity Session".to_string());

    let preview_snippet = sink.meta.preview_snippet();
    let message_count = sink.message_count();
    let fallback_ts = watermark.mtime_ms;

    Some(ParsedExternalSummary {
        source: ExternalChatSource::Antigravity,
        provider_type: ProviderType::Antigravity,
        external_chat_id: ExternalChatId::from(conv_id),
        file_path: path.to_string_lossy().to_string(),
        watermark,
        cwd,
        title,
        preview_snippet,
        model: sink.meta.model,
        git_branch: None,
        message_count,
        created_at_ms: sink.meta.created_at_ms.unwrap_or(fallback_ts),
        updated_at_ms: sink.meta.updated_at_ms.unwrap_or(fallback_ts),
        skipped: !sink.saw_any_message,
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
    let mut state = AgDecodeState::default();
    let mut sink = PreviewSink::new(max_messages);
    let mut records = Vec::new();

    for_each_jsonl_line(&read_path, None, |line, _| {
        if !ag_line_may_match_summary(line, false) {
            return true;
        }
        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        records.clear();

        decode_antigravity_record(
            &record,
            AgLogMode::MainSession,
            DecodeDetail::SummaryOnly,
            &mut state,
            &mut records,
        );

        sink.apply(&records)
    })
    .ok()?;

    let conv_id = extract_antigravity_conv_id(path).unwrap_or_else(|| external_chat_id.to_string());

    let cwd = cwd_index.resolve_cwd(
        &conv_id,
        sink.meta.first_user_text.as_deref(),
        sink.meta.created_at_ms,
    );

    let title = sink
        .meta
        .first_user_title()
        .unwrap_or_else(|| "Antigravity Session".to_string());

    Some(sink.into_collector().into_preview(
        ExternalChatSource::Antigravity,
        external_chat_id,
        title,
        cwd,
    ))
}

/// Reconstructs transcript items (user/assistant messages, thoughts, tool calls, and media)
/// from an Antigravity JSONL transcript.
pub fn hydrate_antigravity_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    let mut state = AgDecodeState::default();
    let mut hydrator = DualChannelHydrator::new("ag");
    let mut image_importer = ExternalImageImporter::new(blobs);
    let mut records = Vec::new();

    let _ = for_each_jsonl_value(path, |record| {
        records.clear();

        decode_antigravity_record(
            &record,
            AgLogMode::MainSession,
            DecodeDetail::Full,
            &mut state,
            &mut records,
        );

        hydrator.apply_records(records.drain(..), &mut image_importer);

        true
    });

    hydrator.into_items()
}

fn normalize_prompt_key(raw: &str) -> String {
    single_line_truncate(raw, 240).to_lowercase()
}
