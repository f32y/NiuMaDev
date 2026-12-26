use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nmd_agent_backends::session_logs::antigravity::{
    AgDecodeState, AgLogMode, ag_line_may_match_summary, decode_antigravity_record,
};
use nmd_agent_backends::session_logs::{DecodeDetail, LogRecord, SessionMetaAcc};
use nmd_agent_core::json_serde as js;
use nmd_base::id::ExternalChatId;
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ExternalChatPreview, ExternalChatSource};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::external_db::read_antigravity_summaries_db;
use serde::Deserialize;
use serde_json::Value;

use super::jsonl::{
    FileWatermark, JsonlScanPass, for_each_jsonl_value, read_file_watermark,
    watermark_from_metadata,
};
use super::paths::{
    ParsedExternalSummary, file_uri_to_local_path, normalize_path_for_compare, parse_rfc3339_ms,
    single_line_truncate,
};
use super::service::{
    ExternalSessionSource, hydrate_external_file, preview_external_file, scan_external_summary,
    sort_and_truncate_files,
};

const MAX_HISTORY_INDEX_LINES: usize = 5_000;
const HISTORY_MATCH_WINDOW_MS: u64 = 2_000;
const AG_SUMMARY_DB_BUSY_TIMEOUT_MS: u64 = 200;

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgConversationMetaFileDto {
    #[serde(alias = "workspaceRoot", deserialize_with = "js::non_empty_trimmed")]
    cwd: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgMetadataSummaryDto {
    #[serde(rename = "Internal", deserialize_with = "js::lenient_bool")]
    internal: bool,
    #[serde(
        rename = "Title",
        alias = "title",
        deserialize_with = "js::non_empty_trimmed"
    )]
    title: Option<String>,
    #[serde(
        rename = "WorkspaceURIs",
        alias = "workspaceUris",
        deserialize_with = "js::lossy_vec"
    )]
    workspace_uris: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgMetadataEntryDto {
    #[serde(deserialize_with = "js::lenient_bool")]
    is_internal: bool,
    #[serde(deserialize_with = "js::default_on_error")]
    summary: Option<AgMetadataSummaryDto>,
    #[serde(flatten)]
    flat: AgMetadataSummaryDto,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AgMetadataCacheFileDto {
    Wrapped {
        conversations: HashMap<String, Value>,
    },
    Flat(HashMap<String, Value>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AgProjectEntryDto {
    Path(String),
    Object {
        #[serde(
            default,
            alias = "rootPath",
            alias = "uri",
            deserialize_with = "js::non_empty_trimmed"
        )]
        path: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AgLastConversationEntryDto {
    ConvId(String),
    Object {
        #[serde(
            default,
            rename = "ProjectID",
            alias = "projectId",
            deserialize_with = "js::non_empty_trimmed"
        )]
        project_id: Option<String>,
    },
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AgHistoryEntryDto {
    #[serde(
        alias = "prompt",
        alias = "text",
        alias = "input",
        deserialize_with = "js::non_empty_trimmed"
    )]
    display: Option<String>,
    #[serde(alias = "workspace", deserialize_with = "js::non_empty_trimmed")]
    cwd: Option<String>,
    #[serde(alias = "timestampMs", deserialize_with = "js::lenient_timestamp_ms")]
    timestamp: Option<u64>,
}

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

        let entries = self
            .history_by_prompt
            .get(&first_prompt.map(normalize_prompt_key)?)?;

        if let Some(ts) = created_at_ms {
            let best = entries
                .iter()
                .filter_map(|(entry_ts, cwd)| {
                    let diff = (*entry_ts)?.abs_diff(ts);
                    (diff <= HISTORY_MATCH_WINDOW_MS).then_some((diff, cwd.as_str()))
                })
                .min_by_key(|(diff, _)| *diff);

            if let Some((_, cwd)) = best {
                return Some(cwd.to_string());
            }
        }

        let (_, first_cwd) = entries.first()?;
        let first_norm = normalize_path_for_compare(first_cwd);

        entries
            .iter()
            .skip(1)
            .all(|(_, cwd)| normalize_path_for_compare(cwd) == first_norm)
            .then(|| first_cwd.clone())
    }

    fn load_conversation_meta_files(&mut self, root: &Path) {
        let Ok(entries) = fs::read_dir(root.join("conversations")) else {
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();

            if path.extension().and_then(|ext| ext.to_str()) == Some("meta")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && let Ok(raw) = fs::read_to_string(&path)
                && let Ok(parsed) = serde_json::from_str::<AgConversationMetaFileDto>(&raw)
                && let Some(cwd) = parsed.cwd
            {
                self.by_id.entry(stem.to_string()).or_default().meta_cwd = Some(cwd);
            }
        }
    }

    fn load_conversation_metadata_cache(&mut self, root: &Path) {
        let Ok(raw) = fs::read_to_string(root.join("cache").join("conversation_metadata.json"))
        else {
            return;
        };
        let Ok(file) = serde_json::from_str::<AgMetadataCacheFileDto>(&raw) else {
            return;
        };

        let map = match file {
            AgMetadataCacheFileDto::Wrapped { conversations }
            | AgMetadataCacheFileDto::Flat(conversations) => conversations,
        };

        for (conv_id, raw_entry) in map {
            let Some(entry) = js::parse_value_ref::<AgMetadataEntryDto>(&raw_entry) else {
                continue;
            };

            let summary = entry.summary.as_ref().unwrap_or(&entry.flat);
            let meta = self.by_id.entry(conv_id).or_default();

            if entry.is_internal || summary.internal {
                meta.internal = true;
            }

            if let Some(title) = summary.title.as_deref() {
                let clean = single_line_truncate(title, 120);
                if !clean.is_empty() {
                    meta.title = Some(clean);
                }
            }

            if let Some(local_path) = summary
                .workspace_uris
                .iter()
                .find_map(|uri| file_uri_to_local_path(uri))
            {
                meta.cache_metadata_cwd = Some(local_path);
            }
        }
    }

    fn load_projects_cache(&mut self, root: &Path) {
        let cache_dir = root.join("cache");

        let Ok(last_convs_raw) = fs::read_to_string(cache_dir.join("last_conversations.json"))
        else {
            return;
        };
        let Ok(last_convs) = serde_json::from_str::<HashMap<String, Value>>(&last_convs_raw) else {
            return;
        };

        let mut project_path_by_id: HashMap<String, String> = HashMap::new();

        if let Ok(projects_raw) = fs::read_to_string(cache_dir.join("projects.json"))
            && let Ok(projects) = serde_json::from_str::<HashMap<String, Value>>(&projects_raw)
        {
            for (proj_id, raw_entry) in projects {
                let raw = match js::parse_value_ref::<AgProjectEntryDto>(&raw_entry) {
                    Some(AgProjectEntryDto::Path(raw)) => Some(raw),
                    Some(AgProjectEntryDto::Object { path }) => path,
                    None => None,
                };

                if let Some(path) = raw
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|s| {
                        if s.starts_with("file://") {
                            file_uri_to_local_path(s)
                        } else {
                            Some(s.to_string())
                        }
                    })
                {
                    project_path_by_id.insert(proj_id, path);
                }
            }
        }

        for (key, raw_entry) in last_convs {
            match js::parse_value_ref::<AgLastConversationEntryDto>(&raw_entry) {
                // Real CLI format maps `{ "<workspace_cwd>": "<conv_id>" }`.
                Some(AgLastConversationEntryDto::ConvId(conv_id)) => {
                    let (cwd, id) = (key.trim(), conv_id.trim());
                    if !cwd.is_empty() && !id.is_empty() {
                        self.by_id.entry(id.to_string()).or_default().project_cwd =
                            Some(cwd.to_string());
                    }
                }
                Some(AgLastConversationEntryDto::Object {
                    project_id: Some(proj_id),
                }) => {
                    if let Some(path) = project_path_by_id.get(&proj_id) {
                        self.by_id.entry(key).or_default().project_cwd = Some(path.clone());
                    }
                }
                _ => {}
            }
        }
    }

    fn load_conversation_summaries_db(&mut self, root: &Path) {
        let rows = read_antigravity_summaries_db(
            &root.join("conversation_summaries.db"),
            Duration::from_millis(AG_SUMMARY_DB_BUSY_TIMEOUT_MS),
        );

        for row in rows {
            if row.conversation_id.trim().is_empty() {
                continue;
            }
            if row.nesting_depth > 0 || !row.parent_conversation_id.trim().is_empty() {
                self.by_id.entry(row.conversation_id).or_default().internal = true;
                continue;
            }

            let clean_title = single_line_truncate(&row.title, 120);
            let clean_preview = single_line_truncate(&row.preview, 180);
            let resolved_cwd = parse_workspace_uris_json(&row.workspace_uris);

            if !clean_title.is_empty() || resolved_cwd.is_some() {
                let meta = self.by_id.entry(row.conversation_id.clone()).or_default();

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
                single_line_truncate(&row.preview, 120)
            } else {
                "Antigravity Session".to_string()
            };

            self.db_summaries.push(AntigravityDbSummary {
                conversation_id: row.conversation_id,
                title,
                preview_snippet: (!clean_preview.is_empty()).then_some(clean_preview),
                cwd: resolved_cwd,
                updated_at_ms: parse_rfc3339_ms(row.last_modified_time.trim()).unwrap_or(0),
                step_count: row.step_count.max(0) as u64,
            });
        }
    }

    fn load_history_index(&mut self, root: &Path) {
        let mut count = 0usize;

        let _ = for_each_jsonl_value(&root.join("history.jsonl"), |record| {
            count += 1;

            if count > MAX_HISTORY_INDEX_LINES {
                return false;
            }

            if let Some(entry) = js::parse_value_ref::<AgHistoryEntryDto>(&record)
                && let Some(prompt) = entry.display
                && let Some(cwd) = entry.cwd
            {
                let key = normalize_prompt_key(&prompt);

                if !key.is_empty() {
                    self.history_by_prompt
                        .entry(key)
                        .or_default()
                        .push((entry.timestamp, cwd));
                }
            }

            true
        });
    }
}

struct AntigravitySource;

impl ExternalSessionSource for AntigravitySource {
    type State = AgDecodeState;

    const SOURCE: ExternalChatSource = ExternalChatSource::Antigravity;

    fn read_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        let compact = resolve_ag_compact_read_path(path);

        if compact == path {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(compact)
        }
    }

    fn prefilter_line(
        &self,
        line: &[u8],
        meta: &SessionMetaAcc,
        pass: Option<JsonlScanPass>,
    ) -> bool {
        let need_model = match pass {
            Some(JsonlScanPass::Head) => meta.model.is_none(),
            Some(_) => true,
            None => false,
        };

        ag_line_may_match_summary(line, need_model)
    }

    fn decode(
        &self,
        record: &Value,
        detail: DecodeDetail,
        state: &mut Self::State,
        out: &mut Vec<LogRecord>,
    ) {
        decode_antigravity_record(record, AgLogMode::MainSession, detail, state, out);
    }
}

/// Lists Antigravity conversation transcript files under `<root>/brain/<convId>/.system_generated/logs/`,
/// preferring `transcript_full.jsonl` over `transcript.jsonl`.
pub fn collect_antigravity_files(root: &Path, max_files: usize) -> Vec<(PathBuf, FileWatermark)> {
    let Ok(entries) = fs::read_dir(root.join("brain")) else {
        return Vec::new();
    };

    let mut files = Vec::new();

    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }

        let logs_dir = entry.path().join(".system_generated").join("logs");

        for name in ["transcript_full.jsonl", "transcript.jsonl"] {
            let candidate = logs_dir.join(name);
            if let Some(watermark) = read_file_watermark(&candidate) {
                files.push((candidate, watermark));
                break;
            }
        }
    }

    sort_and_truncate_files(files, max_files)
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

    let Ok(entries) = fs::read_dir(root.join("conversations")) else {
        return Vec::new();
    };

    let mut conv_watermarks: HashMap<String, FileWatermark> = HashMap::new();

    for entry in entries.flatten() {
        let file_name = entry.file_name();

        let Some(conv_id) = file_name.to_str().and_then(|name| {
            name.strip_suffix(".pb")
                .or_else(|| name.strip_suffix(".db"))
        }) else {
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

    let mut summaries: Vec<ParsedExternalSummary> = cwd_index
        .db_summaries
        .iter()
        .filter(|entry| !covered_ids.contains(&entry.conversation_id))
        .filter_map(|entry| {
            let &watermark = conv_watermarks.get(&entry.conversation_id)?;

            let updated_at_ms = if entry.updated_at_ms > 0 {
                entry.updated_at_ms
            } else {
                watermark.mtime_ms
            };

            Some(ParsedExternalSummary {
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
            })
        })
        .collect();

    summaries.sort_by_key(|summary| Reverse(summary.updated_at_ms));
    summaries.truncate(max_files);

    summaries
}

fn parse_workspace_uris_json(raw: &str) -> Option<String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    serde_json::from_str::<Vec<Value>>(trimmed)
        .ok()?
        .iter()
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
    let name = path.ancestors().nth(3)?.file_name()?.to_str()?.trim();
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

    scan_external_summary(&AntigravitySource, path, watermark, |sink| {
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

        Some((ExternalChatId::from(conv_id), title, cwd))
    })
}

/// Reads bounded preview messages from an Antigravity JSONL transcript.
pub fn preview_antigravity_file(
    path: &Path,
    external_chat_id: &ExternalChatId,
    cwd_index: &AntigravityCwdIndex,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    preview_external_file(
        &AntigravitySource,
        path,
        external_chat_id,
        max_messages,
        |sink| {
            let conv_id =
                extract_antigravity_conv_id(path).unwrap_or_else(|| external_chat_id.to_string());

            let cwd = cwd_index.resolve_cwd(
                &conv_id,
                sink.meta.first_user_text.as_deref(),
                sink.meta.created_at_ms,
            );

            let title = sink
                .meta
                .first_user_title()
                .unwrap_or_else(|| "Antigravity Session".to_string());

            (title, cwd)
        },
    )
}

/// Reconstructs transcript items (user/assistant messages, thoughts, tool calls, and media)
/// from an Antigravity JSONL transcript.
pub fn hydrate_antigravity_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    hydrate_external_file(&AntigravitySource, path, blobs)
}

fn normalize_prompt_key(raw: &str) -> String {
    single_line_truncate(raw, 240).to_lowercase()
}
