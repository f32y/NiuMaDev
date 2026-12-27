//! External session archive scanning, preview, and hydration for Codex (`rollout-*.jsonl`).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use nmd_agent_core::harness::{
    HarnessArchiveSpec, HarnessSessionArchive, ParsedExternalSummary, PreparedArchiveRoot,
};
use nmd_agent_core::json_serde as js;
use nmd_agent_core::jsonl::{
    FileWatermark, JsonlScanPass, for_each_jsonl_value, watermark_from_metadata,
};
use nmd_base::format::collapse_whitespace_truncated;
use nmd_base::id::{ExternalChatId, ProviderId};
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::provider::HarnessType;
use nmd_protocol::workspace::{ExternalChatCandidate, ExternalChatPreview};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::provider::ProviderConfig;
use serde::Deserialize;
use serde_json::Value;

use crate::codex::config::{CodexConfigOps, decode_codex_async_question_replies};
use crate::codex::descriptor::CODEX_DESCRIPTOR;
use crate::codex::session_log::{codex_line_may_match_summary, decode_codex_record};
use crate::shared::archive_helpers::{
    ExternalSessionSource, file_stem_lossy, hydrate_external_file, preview_external_file,
    resolve_provider_scan_roots, scan_external_summary, sort_and_truncate_files,
};
use crate::shared::session_log::{DecodeDetail, LogRecord, SessionMetaAcc};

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

    const SOURCE: HarnessType = HarnessType::Codex;

    const HEAD_NEEDS_CWD: bool = true;

    const HEAD_NEEDS_ID: bool = true;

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

pub(crate) struct CodexArchive;

struct CodexPreparedRoot {
    provider_ids: Vec<ProviderId>,
    files: Vec<(PathBuf, FileWatermark)>,
    index_titles: HashMap<String, String>,
}

impl PreparedArchiveRoot for CodexPreparedRoot {
    fn provider_ids(&self) -> &[ProviderId] {
        &self.provider_ids
    }

    fn files(&self) -> &[(PathBuf, FileWatermark)] {
        &self.files
    }

    fn enrich_cached(&self, _path: &Path, summary: &mut ParsedExternalSummary) -> bool {
        if let Some(indexed) = self.index_titles.get(summary.external_chat_id.as_str())
            && summary.title != *indexed
        {
            summary.title = indexed.clone();
            return true;
        }

        false
    }

    fn parse_summary_blocking(
        &self,
        path: &Path,
        watermark: FileWatermark,
    ) -> Option<ParsedExternalSummary> {
        parse_codex_summary(path, watermark, &self.index_titles)
    }
}

impl HarnessSessionArchive for CodexArchive {
    fn archive_spec(&self) -> HarnessArchiveSpec {
        HarnessArchiveSpec {
            source: HarnessType::Codex,
            display_name: "Codex",
            supports_disk_scan: true,
            supports_remote_list: false,
            requires_cwd_match: false,
        }
    }

    fn discover_roots_blocking(
        &self,
        providers: &[ProviderConfig],
        overrides: Option<&[PathBuf]>,
        max_files: usize,
    ) -> Vec<Box<dyn PreparedArchiveRoot>> {
        let roots =
            resolve_provider_scan_roots(&CODEX_DESCRIPTOR, &CodexConfigOps, providers, overrides);

        roots
            .into_iter()
            .map(|root| {
                let index_titles = load_codex_session_index(&root.path);
                let files = collect_codex_files(&root.path, max_files);

                Box::new(CodexPreparedRoot {
                    provider_ids: root.provider_ids,
                    files,
                    index_titles,
                }) as Box<dyn PreparedArchiveRoot>
            })
            .collect()
    }

    fn preview_file_blocking(
        &self,
        candidate: &ExternalChatCandidate,
        max_messages: usize,
    ) -> Option<ExternalChatPreview> {
        let path_str = candidate.file_path.as_deref()?;
        preview_codex_file(
            Path::new(path_str),
            &candidate.external_chat_id,
            max_messages,
        )
    }

    fn hydrate_file_blocking(
        &self,
        candidate: &ExternalChatCandidate,
        blobs: &BlobStore,
    ) -> Vec<TranscriptItem> {
        let Some(path_str) = candidate.file_path.as_deref() else {
            return Vec::new();
        };

        hydrate_codex_file(Path::new(path_str), blobs)
    }
}

pub(crate) fn load_codex_session_index(root: &Path) -> HashMap<String, String> {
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
            let clean = collapse_whitespace_truncated(&raw_title, 120);
            if !clean.is_empty() {
                titles.insert(id, clean);
            }
        }

        true
    });

    titles
}

pub(crate) fn collect_codex_files(root: &Path, max_files: usize) -> Vec<(PathBuf, FileWatermark)> {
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

pub(crate) fn parse_codex_summary(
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

pub(crate) fn preview_codex_file(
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
                    .map(|text| collapse_whitespace_truncated(text, 120))
            })
            .unwrap_or_else(|| "Codex Session".to_string());

        (title, sink.meta.cwd.clone())
    })
}

pub(crate) fn hydrate_codex_file(path: &Path, blobs: &BlobStore) -> Vec<TranscriptItem> {
    let mut items = hydrate_external_file(&CodexSource, path, blobs);

    for item in &mut items {
        if let TranscriptItem::UserMessage(user) = item
            && user.async_question_replies.is_none()
            && user.attachments.is_empty()
            && user.references.as_ref().is_none_or(|refs| refs.is_empty())
        {
            user.async_question_replies = decode_codex_async_question_replies(&user.text);
        }
    }

    items
}

fn derive_codex_id_from_filename(path: &Path) -> String {
    let stem = file_stem_lossy(path);

    if let Some(stripped) = stem.strip_prefix("rollout-") {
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
