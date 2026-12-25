use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_agent_backends::session_logs::codex::{codex_line_may_match_summary, decode_codex_record};
use nmd_agent_backends::session_logs::{DecodeDetail, PreviewSink, SummarySink};
use nmd_base::id::ExternalChatId;
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ExternalChatPreview, ExternalChatSource};
use nmd_storage::blob_store::BlobStore;
use serde_json::Value;

use super::images::ExternalImageImporter;
use super::jsonl::{
    FileWatermark, JsonlScanPass, ScanControl, for_each_jsonl_line, for_each_jsonl_value,
    parse_jsonl_bytes, scan_jsonl_bounded, watermark_from_metadata,
};
use super::paths::{ParsedExternalSummary, file_stem_lossy, single_line_truncate};
use super::replay::DualChannelHydrator;

const MAX_SCAN_DEPTH: usize = 4;
const MAX_SESSION_INDEX_LINES: usize = 10_000;
const CODEX_HEAD_MODEL_BUDGET_BYTES: u64 = 64 * 1024;

/// Loads thread titles indexed in `<codex_home>/session_index.jsonl`.
pub fn load_codex_session_index(root: &Path) -> HashMap<String, String> {
    let index_path = root.join("session_index.jsonl");
    let mut titles = HashMap::new();
    let mut seen = 0usize;

    let _ = for_each_jsonl_value(&index_path, |record| {
        seen += 1;

        if seen > MAX_SESSION_INDEX_LINES {
            return false;
        }

        let id = record
            .get("id")
            .or_else(|| record.get("session_id"))
            .or_else(|| record.get("thread_id"))
            .and_then(Value::as_str);

        let title = record
            .get("thread_name")
            .or_else(|| record.get("title"))
            .and_then(Value::as_str);

        if let (Some(id), Some(title)) = (id, title) {
            let clean = single_line_truncate(title, 120);
            if !id.trim().is_empty() && !clean.is_empty() {
                titles.insert(id.trim().to_string(), clean);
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

    files.sort_by_key(|(_, watermark)| Reverse(watermark.mtime_ms));
    files.truncate(max_files);

    files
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

        let file_name = entry.file_name();

        let Some(name) = file_name.to_str() else {
            continue;
        };

        if name.starts_with("rollout-")
            && name.ends_with(".jsonl")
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
    let mut sink = SummarySink::default();
    let mut records = Vec::new();

    scan_jsonl_bounded(path, watermark.size_bytes, |line, bytes_read, pass| {
        if !codex_line_may_match_summary(line) {
            return ScanControl::Continue;
        }

        if let Some(record) = parse_jsonl_bytes(line) {
            records.clear();
            decode_codex_record(&record, DecodeDetail::SummaryOnly, &mut records);

            if !sink.apply(&records, pass == JsonlScanPass::Full) {
                return if pass == JsonlScanPass::Tail {
                    ScanControl::StopPass
                } else {
                    ScanControl::Abort
                };
            }
        }

        if pass == JsonlScanPass::Head
            && sink.meta.external_id.is_some()
            && sink.meta.cwd.is_some()
            && sink.meta.first_user_text.is_some()
            && sink.meta.created_at_ms.is_some()
            && (sink.meta.model.is_some() || bytes_read >= CODEX_HEAD_MODEL_BUDGET_BYTES)
        {
            ScanControl::StopPass
        } else {
            ScanControl::Continue
        }
    });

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

    let preview_snippet = sink.meta.preview_snippet();
    let message_count = sink.message_count();
    let fallback_ts = watermark.mtime_ms;

    Some(ParsedExternalSummary {
        source: ExternalChatSource::Codex,
        provider_type: ProviderType::Codex,
        external_chat_id: ExternalChatId::from(resolved_id),
        file_path: path.to_string_lossy().to_string(),
        watermark,
        cwd: sink.meta.cwd,
        title,
        preview_snippet,
        model: sink.meta.model,
        git_branch: sink.meta.git_branch,
        message_count,
        created_at_ms: sink.meta.created_at_ms.unwrap_or(fallback_ts),
        updated_at_ms: sink.meta.updated_at_ms.unwrap_or(fallback_ts),
        skipped: sink.meta.excluded || !sink.saw_any_message,
    })
}

/// Reads bounded preview messages from a Codex rollout JSONL file.
pub fn preview_codex_file(
    path: &Path,
    external_chat_id: &ExternalChatId,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    let mut sink = PreviewSink::new(max_messages);
    let mut records = Vec::new();

    for_each_jsonl_line(path, None, |line, _| {
        if !codex_line_may_match_summary(line) {
            return true;
        }
        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        records.clear();
        decode_codex_record(&record, DecodeDetail::SummaryOnly, &mut records);

        sink.apply(&records)
    })
    .ok()?;

    let cwd = sink.meta.cwd.clone();
    let meta_title = sink.meta.meta_title.clone();
    let preview = sink.into_collector();

    let title = meta_title
        .or_else(|| {
            preview
                .first_user_message()
                .map(|text| single_line_truncate(text, 120))
        })
        .unwrap_or_else(|| "Codex Session".to_string());

    Some(preview.into_preview(ExternalChatSource::Codex, external_chat_id, title, cwd))
}

/// Reconstructs transcript items from a Codex rollout JSONL file.
pub fn hydrate_codex_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    let mut hydrator = DualChannelHydrator::new("codex");
    let mut image_importer = ExternalImageImporter::new(blobs);
    let mut records = Vec::new();

    let _ = for_each_jsonl_value(path, |record| {
        records.clear();
        decode_codex_record(&record, DecodeDetail::Full, &mut records);
        hydrator.apply_records(records.drain(..), &mut image_importer);
        true
    });

    hydrator.into_items()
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
