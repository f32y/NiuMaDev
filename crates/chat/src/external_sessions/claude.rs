use std::cmp::Reverse;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_agent_backends::session_logs::claude::{
    ClaudeDecodeState, ClaudeLogMode, claude_line_may_match_summary, decode_claude_record,
    extract_claude_title_from_record,
};
use nmd_agent_backends::session_logs::{DecodeDetail, PreviewSink, SummarySink};
use nmd_base::id::ExternalChatId;
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ExternalChatPreview, ExternalChatSource};
use nmd_storage::blob_store::BlobStore;

use super::images::ExternalImageImporter;
use super::jsonl::{
    FileWatermark, JsonlScanPass, ScanControl, TAIL_SCAN_BYTES, contains_bytes,
    for_each_jsonl_line, for_each_jsonl_tail_line, for_each_jsonl_value, parse_jsonl_bytes,
    scan_jsonl_bounded, watermark_from_metadata,
};
use super::paths::{ParsedExternalSummary, file_stem_lossy};
use super::replay::DualChannelHydrator;

const CLAUDE_HEAD_MODEL_BUDGET_BYTES: u64 = 64 * 1024;

/// Lists Claude Code JSONL transcripts directly under `<root>/projects/<bucket>/*.jsonl`,
/// sorted by modification time descending and capped at `max_files`.
pub fn collect_claude_files(root: &Path, max_files: usize) -> Vec<(PathBuf, FileWatermark)> {
    let projects_dir = root.join("projects");

    let Ok(buckets) = fs::read_dir(&projects_dir) else {
        return Vec::new();
    };

    let mut files = Vec::new();

    for bucket_entry in buckets.flatten() {
        let Ok(file_type) = bucket_entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }

        let Ok(entries) = fs::read_dir(bucket_entry.path()) else {
            continue;
        };

        for entry in entries.flatten() {
            let file_name = entry.file_name();

            if !file_name
                .to_str()
                .is_some_and(|name| name.ends_with(".jsonl"))
            {
                continue;
            }

            if let Ok(meta) = entry.metadata()
                && let Some(watermark) = watermark_from_metadata(&meta)
            {
                files.push((entry.path(), watermark));
            }
        }
    }

    files.sort_by_key(|(_, watermark)| Reverse(watermark.mtime_ms));
    files.truncate(max_files);

    files
}

/// Extracts metadata and preview summary from a Claude Code JSONL transcript.
pub fn parse_claude_summary(
    path: &Path,
    watermark: FileWatermark,
) -> Option<ParsedExternalSummary> {
    let external_id = ExternalChatId::from(file_stem_lossy(path));

    if external_id.as_str().is_empty() {
        return None;
    }

    let mut state = ClaudeDecodeState::default();
    let mut sink = SummarySink::default();
    let mut records = Vec::new();

    scan_jsonl_bounded(path, watermark.size_bytes, |line, bytes_read, pass| {
        let (need_meta, need_model, count_messages) = match pass {
            JsonlScanPass::Full => (
                sink.meta.cwd.is_none()
                    || sink.meta.created_at_ms.is_none()
                    || sink.meta.git_branch.is_none(),
                true,
                true,
            ),
            JsonlScanPass::Head => (
                sink.meta.cwd.is_none()
                    || sink.meta.created_at_ms.is_none()
                    || sink.meta.git_branch.is_none(),
                sink.meta.model.is_none(),
                false,
            ),
            JsonlScanPass::Tail => (true, true, false),
        };

        if claude_line_may_match_summary(line, need_meta, need_model)
            && let Some(record) = parse_jsonl_bytes(line)
        {
            records.clear();

            decode_claude_record(
                &record,
                ClaudeLogMode::MainSession,
                DecodeDetail::SummaryOnly,
                &mut state,
                &mut records,
            );

            sink.apply(&records, count_messages);
        }

        if pass == JsonlScanPass::Head
            && sink.meta.cwd.is_some()
            && sink.meta.first_user_text.is_some()
            && sink.meta.created_at_ms.is_some()
            && (sink.meta.model.is_some() || bytes_read >= CLAUDE_HEAD_MODEL_BUDGET_BYTES)
        {
            ScanControl::StopPass
        } else {
            ScanControl::Continue
        }
    });

    let title = sink
        .meta
        .custom_title
        .clone()
        .or_else(|| sink.meta.ai_title.clone())
        .or_else(|| sink.meta.first_user_title())
        .unwrap_or_else(|| "Claude Code Session".to_string());

    let preview_snippet = sink.meta.preview_snippet();
    let message_count = sink.message_count();
    let fallback_ts = watermark.mtime_ms;

    Some(ParsedExternalSummary {
        source: ExternalChatSource::Claude,
        provider_type: ProviderType::Claude,
        external_chat_id: external_id,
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
        skipped: !sink.saw_any_message,
    })
}

/// Reads bounded preview messages from a Claude Code JSONL transcript.
pub fn preview_claude_file(
    path: &Path,
    external_chat_id: &ExternalChatId,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    let mut state = ClaudeDecodeState::default();
    let mut sink = PreviewSink::new(max_messages);
    let mut records = Vec::new();

    for_each_jsonl_line(path, None, |line, _| {
        if !claude_line_may_match_summary(line, sink.meta.cwd.is_none(), false) {
            return true;
        }
        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        records.clear();

        decode_claude_record(
            &record,
            ClaudeLogMode::MainSession,
            DecodeDetail::SummaryOnly,
            &mut state,
            &mut records,
        );

        sink.apply(&records)
    })
    .ok()?;

    if sink.primary.stopped_early()
        && sink.meta.custom_title.is_none()
        && sink.meta.ai_title.is_none()
    {
        let _ = for_each_jsonl_tail_line(path, TAIL_SCAN_BYTES, |line| {
            if (contains_bytes(line, b"\"custom-title\"") || contains_bytes(line, b"\"ai-title\""))
                && let Some(record) = parse_jsonl_bytes(line)
            {
                let (custom, ai) = extract_claude_title_from_record(&record);

                if let Some(title) = custom {
                    sink.meta.custom_title = Some(title);
                }
                if let Some(title) = ai {
                    sink.meta.ai_title = Some(title);
                }
            }

            true
        });
    }

    let cwd = sink.meta.cwd.clone();

    let title = sink
        .meta
        .custom_title
        .clone()
        .or_else(|| sink.meta.ai_title.clone())
        .or_else(|| sink.meta.first_user_title())
        .unwrap_or_else(|| "Claude Code Session".to_string());

    Some(sink.into_collector().into_preview(
        ExternalChatSource::Claude,
        external_chat_id,
        title,
        cwd,
    ))
}

/// Reconstructs transcript items (user/assistant messages, thoughts, tool calls, and images)
/// from a Claude Code JSONL file.
pub fn hydrate_claude_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    let mut state = ClaudeDecodeState::default();
    let mut hydrator = DualChannelHydrator::new("claude");
    let mut image_importer = ExternalImageImporter::new(blobs);
    let mut records = Vec::new();

    let _ = for_each_jsonl_value(path, |record| {
        records.clear();

        decode_claude_record(
            &record,
            ClaudeLogMode::MainSession,
            DecodeDetail::Full,
            &mut state,
            &mut records,
        );

        hydrator.apply_records(records.drain(..), &mut image_importer);

        true
    });

    hydrator.into_items()
}
