use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_agent_backends::session_logs::codex::{codex_line_may_match_summary, decode_codex_record};
use nmd_agent_backends::session_logs::{DecodeDetail, LogRecord, SessionMetaAcc};
use nmd_agent_core::json_serde as js;
use nmd_base::id::ExternalChatId;
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::workspace::{ExternalChatPreview, ExternalChatSource};
use nmd_storage::blob_store::BlobStore;
use serde::Deserialize;
use serde_json::Value;

use super::jsonl::{FileWatermark, JsonlScanPass, for_each_jsonl_value, watermark_from_metadata};
use super::paths::{ParsedExternalSummary, file_stem_lossy, single_line_truncate};
use super::service::{
    ExternalSessionSource, hydrate_external_file, preview_external_file, scan_external_summary,
    sort_and_truncate_files,
};

const MAX_SCAN_DEPTH: usize = 4;
const MAX_SESSION_INDEX_LINES: usize = 10_000;

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexSessionIndexEntryDto {
    #[serde(
        alias = "session_id",
        alias = "thread_id",
        deserialize_with = "js::non_empty_trimmed"
    )]
    id: Option<String>,
    #[serde(alias = "thread_name", deserialize_with = "js::non_empty_trimmed")]
    title: Option<String>,
}

struct CodexSource;

impl ExternalSessionSource for CodexSource {
    type State = ();

    const SOURCE: ExternalChatSource = ExternalChatSource::Codex;

    fn prefilter_line(
        &self,
        line: &[u8],
        _meta: &SessionMetaAcc,
        _pass: Option<JsonlScanPass>,
    ) -> bool {
        codex_line_may_match_summary(line)
    }

    fn decode(
        &self,
        record: &Value,
        detail: DecodeDetail,
        _state: &mut Self::State,
        out: &mut Vec<LogRecord>,
    ) {
        decode_codex_record(record, detail, out);
    }
}

/// Loads thread titles indexed in `<codex_home>/session_index.jsonl`.
pub fn load_codex_session_index(root: &Path) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    let mut seen = 0usize;

    let _ = for_each_jsonl_value(&root.join("session_index.jsonl"), |record| {
        seen += 1;

        if seen > MAX_SESSION_INDEX_LINES {
            return false;
        }

        if let Some(entry) = js::parse_value_ref::<CodexSessionIndexEntryDto>(&record)
            && let Some(id) = entry.id
            && let Some(raw_title) = entry.title
        {
            let clean = single_line_truncate(&raw_title, 120);
            if !clean.is_empty() {
                titles.insert(id, clean);
            }
        }

        true
    });

    titles
}

/// Lists Codex `rollout-*.jsonl` files under `<root>/sessions` and `<root>/archived_sessions`,
/// sorted by modification time descending and capped at `max_files`.
pub fn collect_codex_files(root: &Path, max_files: usize) -> Vec<(PathBuf, FileWatermark)> {
    let mut files = Vec::new();

    for sub in ["sessions", "archived_sessions"] {
        let dir = root.join(sub);
        if dir.is_dir() {
            collect_rollout_recursive(&dir, 0, &mut files);
        }
    }

    sort_and_truncate_files(files, max_files)
}

fn collect_rollout_recursive(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, FileWatermark)>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_rollout_recursive(&entry.path(), depth + 1, out);
            continue;
        }

        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            && let Ok(meta) = entry.metadata()
            && let Some(watermark) = watermark_from_metadata(&meta)
        {
            out.push((entry.path(), watermark));
        }
    }
}

/// Extracts summary metadata from a Codex `rollout-*.jsonl` session file.
pub fn parse_codex_summary(
    path: &Path,
    watermark: FileWatermark,
    index_titles: &HashMap<String, String>,
) -> Option<ParsedExternalSummary> {
    scan_external_summary(&CodexSource, path, watermark, |sink| {
        let resolved_id = sink
            .meta
            .external_id
            .clone()
            .unwrap_or_else(|| derive_codex_id_from_filename(path));

        if resolved_id.is_empty() {
            return None;
        }

        let title = index_titles
            .get(&resolved_id)
            .cloned()
            .or_else(|| sink.meta.meta_title.clone())
            .or_else(|| sink.meta.first_user_title())
            .unwrap_or_else(|| "Codex Session".to_string());

        Some((
            ExternalChatId::from(resolved_id),
            title,
            sink.meta.cwd.clone(),
        ))
    })
}

/// Reads bounded preview messages from a Codex rollout JSONL file.
pub fn preview_codex_file(
    path: &Path,
    external_chat_id: &ExternalChatId,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    preview_external_file(&CodexSource, path, external_chat_id, max_messages, |sink| {
        let active = if sink.primary.total_messages() > 0 {
            &sink.primary
        } else {
            &sink.legacy
        };

        let title = sink
            .meta
            .meta_title
            .clone()
            .or_else(|| {
                active
                    .first_user_message()
                    .map(|text| single_line_truncate(text, 120))
            })
            .unwrap_or_else(|| "Codex Session".to_string());

        (title, sink.meta.cwd.clone())
    })
}

/// Reconstructs transcript items from a Codex rollout JSONL file.
pub fn hydrate_codex_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    hydrate_external_file(&CodexSource, path, blobs)
}

fn derive_codex_id_from_filename(path: &Path) -> String {
    let stem = file_stem_lossy(path);

    if let Some(stripped) = stem.strip_prefix("rollout-") {
        // Filenames look like rollout-2026-01-02T03-04-05-<uuid>; keep the UUID suffix when present.
        if stripped.len() > 36 {
            let candidate = &stripped[stripped.len() - 36..];
            if candidate.chars().filter(|&ch| ch == '-').count() == 4 {
                return candidate.to_string();
            }
        }

        return stripped.to_string();
    }

    stem
}
