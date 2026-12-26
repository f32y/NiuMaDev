use std::fs;
use std::path::{Path, PathBuf};

use nmd_agent_backends::session_logs::claude::{
    ClaudeDecodeState, ClaudeLogMode, claude_line_may_match_summary, decode_claude_record,
    extract_claude_title_from_record,
};
use nmd_agent_backends::session_logs::{DecodeDetail, LogRecord, SessionMetaAcc};
use nmd_base::id::ExternalChatId;
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::workspace::{ExternalChatPreview, ExternalChatSource};
use nmd_storage::blob_store::BlobStore;
use serde_json::Value;

use super::jsonl::{
    FileWatermark, JsonlScanPass, TAIL_SCAN_BYTES, contains_bytes, for_each_jsonl_tail_line,
    parse_jsonl_bytes, watermark_from_metadata,
};
use super::paths::{ParsedExternalSummary, file_stem_lossy};
use super::service::{
    ExternalSessionSource, hydrate_external_file, preview_external_file, scan_external_summary,
    sort_and_truncate_files,
};

struct ClaudeSource;

impl ExternalSessionSource for ClaudeSource {
    type State = ClaudeDecodeState;

    const SOURCE: ExternalChatSource = ExternalChatSource::Claude;

    fn prefilter_line(
        &self,
        line: &[u8],
        meta: &SessionMetaAcc,
        pass: Option<JsonlScanPass>,
    ) -> bool {
        let missing_meta =
            || meta.cwd.is_none() || meta.created_at_ms.is_none() || meta.git_branch.is_none();

        let (need_meta, need_model) = match pass {
            Some(JsonlScanPass::Full) => (missing_meta(), true),
            Some(JsonlScanPass::Head) => (missing_meta(), meta.model.is_none()),
            Some(JsonlScanPass::Tail) => (true, true),
            None => (meta.cwd.is_none(), false),
        };

        claude_line_may_match_summary(line, need_meta, need_model)
    }

    fn decode(
        &self,
        record: &Value,
        detail: DecodeDetail,
        state: &mut Self::State,
        out: &mut Vec<LogRecord>,
    ) {
        decode_claude_record(record, ClaudeLogMode::MainSession, detail, state, out);
    }
}

fn resolve_claude_title(meta: &SessionMetaAcc) -> String {
    meta.custom_title
        .clone()
        .or_else(|| meta.ai_title.clone())
        .or_else(|| meta.first_user_title())
        .unwrap_or_else(|| "Claude Code Session".to_string())
}

/// Lists Claude Code JSONL transcripts directly under `<root>/projects/<bucket>/*.jsonl`,
/// sorted by modification time descending and capped at `max_files`.
pub fn collect_claude_files(root: &Path, max_files: usize) -> Vec<(PathBuf, FileWatermark)> {
    let Ok(buckets) = fs::read_dir(root.join("projects")) else {
        return Vec::new();
    };

    let mut files = Vec::new();

    for bucket in buckets.flatten() {
        if !bucket.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(bucket.path()) else {
            continue;
        };

        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".jsonl"))
                && let Ok(meta) = entry.metadata()
                && let Some(watermark) = watermark_from_metadata(&meta)
            {
                files.push((entry.path(), watermark));
            }
        }
    }

    sort_and_truncate_files(files, max_files)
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

    scan_external_summary(&ClaudeSource, path, watermark, |sink| {
        Some((
            external_id,
            resolve_claude_title(&sink.meta),
            sink.meta.cwd.clone(),
        ))
    })
}

/// Reads bounded preview messages from a Claude Code JSONL transcript.
pub fn preview_claude_file(
    path: &Path,
    external_chat_id: &ExternalChatId,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    preview_external_file(
        &ClaudeSource,
        path,
        external_chat_id,
        max_messages,
        |sink| {
            if sink.primary.stopped_early()
                && sink.meta.custom_title.is_none()
                && sink.meta.ai_title.is_none()
            {
                let _ = for_each_jsonl_tail_line(path, TAIL_SCAN_BYTES, |line| {
                    if (contains_bytes(line, b"\"custom-title\"")
                        || contains_bytes(line, b"\"ai-title\""))
                        && let Some(record) = parse_jsonl_bytes(line)
                    {
                        let (custom, ai) = extract_claude_title_from_record(&record);

                        if custom.is_some() {
                            sink.meta.custom_title = custom;
                        }
                        if ai.is_some() {
                            sink.meta.ai_title = ai;
                        }
                    }

                    true
                });
            }

            (resolve_claude_title(&sink.meta), sink.meta.cwd.clone())
        },
    )
}

/// Reconstructs transcript items (user/assistant messages, thoughts, tool calls, and images)
/// from a Claude Code JSONL file.
pub fn hydrate_claude_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    hydrate_external_file(&ClaudeSource, path, blobs)
}
