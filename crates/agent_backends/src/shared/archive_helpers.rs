//! Shared bounded JSONL session archive scanning, previewing, image importing, and transcript replay.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::{env, fs, mem};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nmd_agent_core::agent_client::{InlineImageSource, TranscriptEvent};
use nmd_agent_core::harness::{
    HarnessConfigOps, HarnessDescriptor, ParsedExternalSummary, resolve_provider_home_dir_with_env,
};
use nmd_agent_core::jsonl::{
    FileWatermark, JsonlScanPass, ScanControl, for_each_jsonl_line, for_each_jsonl_value,
    parse_jsonl_bytes, read_file_watermark, scan_jsonl_bounded,
};
use nmd_agent_core::transcript_reducer::TranscriptReducer;
use nmd_agent_core::view_publisher::ViewPublisherConfig;
use nmd_base::format::collapse_whitespace_truncated;
use nmd_base::id::{ChatId, ExternalChatId, ProviderId, TranscriptItemId};
use nmd_base::path::{is_windows_drive_path, parse_file_uri_to_local_path};
use nmd_platform::path::{normalize_path_for_compare, resolve_home_dir};
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, NoticeType, ToolCallStatus, TranscriptItem, ViewSlots,
};
use nmd_protocol::provider::HarnessType;
use nmd_protocol::workspace::ExternalChatPreview;
use nmd_storage::blob_store::{
    BlobStore, MAX_IMAGE_BLOB_BYTES, is_supported_image_media_type, normalize_image_media_type,
    sniff_image_media_type,
};
use nmd_storage::provider::ProviderConfig;
use serde_json::Value;

use crate::session_logs::{
    DecodeDetail, LogChannel, LogRecord, LogRecordEventOptions, PreviewSink, SessionMetaAcc,
    SummarySink, log_record_to_transcript_events,
};

const HEAD_MODEL_BUDGET_BYTES: u64 = 64 * 1024;
const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;
const MAX_IMPORTED_IMAGES_PER_SESSION: usize = 64;

const REPLAY_EVENT_OPTIONS: LogRecordEventOptions = LogRecordEventOptions {
    initial_tool_status: ToolCallStatus::Completed,
    max_tool_output_chars: Some(MAX_TOOL_OUTPUT_CHARS),
    include_notices: true,
};

/// Disk root directory discovered from default locations or provider config overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedScanRoot {
    pub(crate) path: PathBuf,
    pub(crate) provider_ids: Vec<ProviderId>,
}

/// Source codec hooks shared by the bounded summary scan, preview, and full hydration helpers.
pub(crate) trait ExternalSessionSource {
    type State: Default;

    const SOURCE: HarnessType;

    const HEAD_NEEDS_CWD: bool = false;

    const HEAD_NEEDS_ID: bool = false;

    fn read_path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        Cow::Borrowed(path)
    }

    fn prefilter_line(
        &self,
        line: &[u8],
        meta: &SessionMetaAcc,
        pass: Option<JsonlScanPass>,
    ) -> bool;

    fn decode(
        &self,
        record: &Value,
        detail: DecodeDetail,
        state: &mut Self::State,
        out: &mut Vec<LogRecord>,
    );
}

/// Converts a `file://` URI into a local filesystem path, handling Windows drive letters.
pub(crate) fn file_uri_to_local_path(uri: &str) -> Option<String> {
    let decoded = parse_file_uri_to_local_path(uri)?;

    if cfg!(windows) && is_windows_drive_path(&decoded) {
        return Some(decoded.replace('/', "\\"));
    }

    Some(decoded)
}

/// Collapses whitespace and truncates `raw` to a bounded single-line display string.
pub(crate) fn single_line_truncate(raw: &str, max_chars: usize) -> String {
    collapse_whitespace_truncated(raw, max_chars)
}

/// Returns the filename stem of `path` as a fallback identifier.
pub(crate) fn file_stem_lossy(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Pushes a scan root into `roots`, deduplicating by normalized path and accumulating provider IDs.
pub(crate) fn push_scan_root(
    map: &mut HashMap<String, usize>,
    roots: &mut Vec<ResolvedScanRoot>,
    path: PathBuf,
    provider_id: Option<&ProviderId>,
) {
    let key = normalize_path_for_compare(&path.to_string_lossy());

    if key.is_empty() {
        return;
    }
    if let Some(&existing_idx) = map.get(&key) {
        if let Some(pid) = provider_id
            && !roots[existing_idx].provider_ids.contains(pid)
        {
            roots[existing_idx].provider_ids.push(pid.clone());
        }

        return;
    }

    let mut provider_ids = Vec::new();

    if let Some(pid) = provider_id {
        provider_ids.push(pid.clone());
    }

    map.insert(key, roots.len());
    roots.push(ResolvedScanRoot { path, provider_ids });
}

fn resolve_default_home_dir(
    descriptor: &HarnessDescriptor,
    config_ops: &dyn HarnessConfigOps,
) -> Option<PathBuf> {
    let dot_dir = config_ops.default_dot_dir()?;

    if let Some(spec) = descriptor.ui.dir_field
        && let Ok(dir) = env::var(spec.env_var)
    {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }

    resolve_home_dir().map(|home| home.join(dot_dir))
}

/// Resolves deduplicated home-based scan roots for all configured providers of `descriptor.ty`
/// plus the host default directory.
pub(crate) fn resolve_provider_scan_roots(
    descriptor: &HarnessDescriptor,
    config_ops: &dyn HarnessConfigOps,
    providers: &[ProviderConfig],
    custom_override: Option<&[PathBuf]>,
) -> Vec<ResolvedScanRoot> {
    if let Some(custom) = custom_override {
        let provider_ids: Vec<ProviderId> = providers
            .iter()
            .filter(|provider| provider.ty() == descriptor.ty)
            .map(|provider| provider.id.clone())
            .collect();

        return custom
            .iter()
            .cloned()
            .map(|path| ResolvedScanRoot {
                path,
                provider_ids: provider_ids.clone(),
            })
            .collect();
    }

    let default_dir = resolve_default_home_dir(descriptor, config_ops);
    let mut map = HashMap::new();
    let mut roots = Vec::new();

    for provider in providers {
        if provider.ty() == descriptor.ty
            && let Some(root) = resolve_provider_home_dir_with_env(
                descriptor,
                config_ops,
                provider,
                &[],
                default_dir.as_deref(),
            )
        {
            push_scan_root(&mut map, &mut roots, root, Some(&provider.id));
        }
    }

    if let Some(dir) = default_dir {
        push_scan_root(&mut map, &mut roots, dir, None);
    }

    roots
}

/// Sorts discovered session files by modification time descending and caps the list.
pub(crate) fn sort_and_truncate_files(
    mut files: Vec<(PathBuf, FileWatermark)>,
    max_files: usize,
) -> Vec<(PathBuf, FileWatermark)> {
    files.sort_by_key(|(_, watermark)| Reverse(watermark.mtime_ms));
    files.truncate(max_files);
    files
}

/// Runs the shared bounded JSONL summary scan for any [`ExternalSessionSource`].
pub(crate) fn scan_external_summary<S: ExternalSessionSource>(
    source: &S,
    path: &Path,
    watermark: FileWatermark,
    resolve: impl FnOnce(&SummarySink) -> Option<(ExternalChatId, String, Option<String>)>,
) -> Option<ParsedExternalSummary> {
    let read_path = source.read_path(path);

    let read_size = if read_path.as_ref() == path {
        watermark.size_bytes
    } else {
        read_file_watermark(&read_path).map_or(watermark.size_bytes, |meta| meta.size_bytes)
    };

    let mut state = S::State::default();
    let mut sink = SummarySink::default();
    let mut records = Vec::new();

    scan_jsonl_bounded(&read_path, read_size, |line, bytes_read, pass| {
        if source.prefilter_line(line, &sink.meta, Some(pass))
            && let Some(record) = parse_jsonl_bytes(line)
        {
            records.clear();
            source.decode(&record, DecodeDetail::SummaryOnly, &mut state, &mut records);

            if !sink.apply(&records, pass == JsonlScanPass::Full) {
                return if pass == JsonlScanPass::Tail {
                    ScanControl::StopPass
                } else {
                    ScanControl::Abort
                };
            }
        }

        if pass == JsonlScanPass::Head
            && sink.meta.first_user_text.is_some()
            && sink.meta.created_at_ms.is_some()
            && (!S::HEAD_NEEDS_CWD || sink.meta.cwd.is_some())
            && (!S::HEAD_NEEDS_ID || sink.meta.external_id.is_some())
            && (sink.meta.model.is_some() || bytes_read >= HEAD_MODEL_BUDGET_BYTES)
        {
            ScanControl::StopPass
        } else {
            ScanControl::Continue
        }
    });

    let (external_chat_id, title, cwd) = resolve(&sink)?;
    let preview_snippet = sink.meta.preview_snippet();
    let message_count = sink.message_count();
    let fallback_ts = watermark.mtime_ms;

    Some(ParsedExternalSummary {
        source: S::SOURCE,
        provider_type: S::SOURCE,
        external_chat_id,
        file_path: path.to_string_lossy().to_string(),
        watermark,
        cwd,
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

/// Runs the shared bounded preview scan for any [`ExternalSessionSource`].
pub(crate) fn preview_external_file<S: ExternalSessionSource>(
    source: &S,
    path: &Path,
    external_chat_id: &ExternalChatId,
    max_messages: usize,
    finish: impl FnOnce(&mut PreviewSink) -> (String, Option<String>),
) -> Option<ExternalChatPreview> {
    let read_path = source.read_path(path);
    let mut state = S::State::default();
    let mut sink = PreviewSink::new(max_messages);
    let mut records = Vec::new();

    for_each_jsonl_line(&read_path, None, |line, _| {
        if !source.prefilter_line(line, &sink.meta, None) {
            return true;
        }
        let Some(record) = parse_jsonl_bytes(line) else {
            return true;
        };

        records.clear();
        source.decode(&record, DecodeDetail::SummaryOnly, &mut state, &mut records);

        sink.apply(&records)
    })
    .ok()?;

    let (title, cwd) = finish(&mut sink);
    Some(
        sink.into_collector()
            .into_preview(S::SOURCE, external_chat_id, title, cwd),
    )
}

/// Runs the shared full transcript hydration pass for any [`ExternalSessionSource`].
///
/// Always reads `path` directly (never the lightweight `source.read_path(path)` shortcut used for
/// summary and preview scans) so full tool outputs and fields are preserved on import.
pub(crate) fn hydrate_external_file<S: ExternalSessionSource>(
    source: &S,
    path: &Path,
    blobs: &BlobStore,
) -> Vec<TranscriptItem> {
    let mut state = S::State::default();
    let mut hydrator = DualChannelHydrator::new(S::SOURCE.as_str());
    let mut image_importer = ExternalImageImporter::new(blobs);
    let mut records = Vec::new();

    let _ = for_each_jsonl_value(path, |record| {
        records.clear();
        source.decode(&record, DecodeDetail::Full, &mut state, &mut records);
        hydrator.apply_records(records.drain(..), &mut image_importer);
        true
    });

    hydrator.into_items()
}

/// Bounded image importer backed by `BlobStore`.
pub(crate) struct ExternalImageImporter<'a> {
    blobs: &'a BlobStore,
    imported_count: usize,
}

impl<'a> ExternalImageImporter<'a> {
    pub(crate) fn new(blobs: &'a BlobStore) -> Self {
        Self {
            blobs,
            imported_count: 0,
        }
    }

    pub(crate) fn import_source(&mut self, source: &InlineImageSource) -> Option<BlobRef> {
        match source {
            InlineImageSource::Base64 {
                media_type,
                base64_data,
            } => self.import_base64(base64_data, media_type.as_deref()),
            InlineImageSource::LocalFile { path } => self.import_local_path_or_uri(path),
        }
    }

    fn import_base64(
        &mut self,
        encoded: &str,
        declared_media_type: Option<&str>,
    ) -> Option<BlobRef> {
        if self.imported_count >= MAX_IMPORTED_IMAGES_PER_SESSION {
            return None;
        }

        let compact: String = encoded.chars().filter(|ch| !ch.is_whitespace()).collect();

        if compact.is_empty() || compact.len() > MAX_IMAGE_BLOB_BYTES * 2 {
            return None;
        }

        let bytes = STANDARD.decode(compact.as_bytes()).ok()?;
        self.store_bytes(&bytes, declared_media_type)
    }

    fn import_data_url(&mut self, raw: &str) -> Option<BlobRef> {
        let rest = raw.trim().strip_prefix("data:")?;
        let (meta, payload) = rest.split_once(',')?;

        if !meta.to_ascii_lowercase().contains(";base64") {
            return None;
        }

        let declared = meta.split(';').next().map(str::trim);
        self.import_base64(payload, declared)
    }

    fn import_local_path_or_uri(&mut self, raw: &str) -> Option<BlobRef> {
        if self.imported_count >= MAX_IMPORTED_IMAGES_PER_SESSION {
            return None;
        }

        let trimmed = raw.trim();

        if trimmed.starts_with("data:") {
            return self.import_data_url(trimmed);
        }

        let local_path = if trimmed.starts_with("file://") {
            file_uri_to_local_path(trimmed)?
        } else {
            trimmed.to_string()
        };

        let path = Path::new(&local_path);

        if !path.is_absolute() {
            return None;
        }

        let meta = fs::metadata(path).ok()?;

        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_BLOB_BYTES as u64 {
            return None;
        }

        let bytes = fs::read(path).ok()?;
        self.store_bytes(&bytes, None)
    }

    fn store_bytes(&mut self, bytes: &[u8], declared_media_type: Option<&str>) -> Option<BlobRef> {
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_BLOB_BYTES {
            return None;
        }

        let media_type = sniff_image_media_type(bytes)
            .map(str::to_string)
            .or_else(|| {
                declared_media_type
                    .map(normalize_image_media_type)
                    .filter(|mt| is_supported_image_media_type(mt))
            })?;
        let blob_ref = self.blobs.put(bytes, &media_type).ok()?;
        self.imported_count += 1;

        Some(blob_ref)
    }
}

struct ExternalReplayHydrator {
    source_prefix: &'static str,
    seq: u64,
    reducer: TranscriptReducer,
}

impl ExternalReplayHydrator {
    fn new(source_prefix: &'static str) -> Self {
        Self {
            source_prefix,
            seq: 0,
            reducer: TranscriptReducer::new_for_chat(
                ChatId::from(format!("external-replay-{source_prefix}")),
                ViewSlots::default(),
                ViewPublisherConfig::default(),
            ),
        }
    }

    fn is_empty(&self) -> bool {
        self.reducer.items().is_empty()
    }

    fn next_id(&mut self, kind: &str) -> TranscriptItemId {
        self.seq += 1;
        TranscriptItemId::from(format!("imp-{}-{kind}-{}", self.source_prefix, self.seq))
    }

    fn apply_record(
        &mut self,
        mut record: LogRecord,
        image_importer: &mut ExternalImageImporter<'_>,
    ) {
        let mut pending_async_questions = None;
        let mut pending_notice_type = None;
        let mut record_ts = 0_u64;

        match &mut record {
            LogRecord::AssistantMessage {
                async_questions,
                timestamp_ms,
                ..
            } => {
                pending_async_questions = async_questions.take();
                record_ts = timestamp_ms.unwrap_or(0);
            }
            LogRecord::ToolCall { call_id, .. } if call_id.is_empty() => {
                *call_id = self.next_id("tool").as_str().to_string();
            }
            LogRecord::Notice { notice_type, .. } if *notice_type != NoticeType::General => {
                pending_notice_type = Some(*notice_type);
            }
            _ => {}
        }

        let items_before = self.reducer.items().len();
        let mut events = Vec::new();
        log_record_to_transcript_events(record, REPLAY_EVENT_OPTIONS, &mut events);

        for (event, timestamp_ms) in events {
            let ts = timestamp_ms.unwrap_or(0);

            match event {
                TranscriptEvent::UserMessage {
                    text,
                    images,
                    async_question_replies,
                    created_at_ms,
                } => {
                    let stored = import_images(&images, image_importer);

                    if text.is_empty() && stored.is_empty() {
                        continue;
                    }

                    self.reducer.apply_event(
                        TranscriptEvent::UserMessage {
                            text,
                            images: Vec::new(),
                            async_question_replies,
                            created_at_ms,
                        },
                        stored,
                        ts,
                    );
                }
                TranscriptEvent::AssistantImage(source) => {
                    if let Some(blob) = image_importer.import_source(&source) {
                        self.reducer.apply_event(
                            TranscriptEvent::AssistantImage(source),
                            vec![blob],
                            ts,
                        );
                    }
                }
                TranscriptEvent::ToolCallUpdated(mut update) => {
                    if update.tool_call_id.as_str().is_empty()
                        || !self.reducer.has_tool_call(&update.tool_call_id)
                    {
                        continue;
                    }

                    let images = mem::take(&mut update.images);
                    let stored = import_images(&images, image_importer);
                    self.reducer
                        .apply_event(TranscriptEvent::ToolCallUpdated(update), stored, ts);
                }
                other => {
                    self.reducer.apply_event(other, Vec::new(), ts);
                }
            }
        }

        if let Some(mut aq) = pending_async_questions {
            if self.reducer.items().len() > items_before
                && let Some(last_seq) = self.reducer.items().len().checked_sub(1)
                && let Some(TranscriptItem::AssistantMessage(existing)) =
                    self.reducer.items().get(last_seq).cloned()
            {
                let mut updated = existing;

                if aq.message_id.is_empty() {
                    aq.message_id = updated.id.as_str().to_string();
                }

                updated.async_questions = Some(aq);
                self.reducer
                    .publisher_mut()
                    .replace_item(last_seq, TranscriptItem::AssistantMessage(updated));
            } else {
                let turn = self.reducer.turn_counter().max(1);
                let id = self.next_id("asst");

                if aq.message_id.is_empty() {
                    aq.message_id = id.as_str().to_string();
                }

                self.reducer
                    .push_item(TranscriptItem::AssistantMessage(Box::new(
                        AssistantMessageItem {
                            id,
                            turn,
                            text: String::new(),
                            images: None,
                            async_questions: Some(aq),
                            streaming: false,
                            created_at_ms: record_ts,
                        },
                    )));
            }
        }

        if let Some(notice_type) = pending_notice_type
            && self.reducer.items().len() > items_before
            && let Some(last_seq) = self.reducer.items().len().checked_sub(1)
            && let Some(TranscriptItem::Notice(existing)) =
                self.reducer.items().get(last_seq).cloned()
        {
            let mut updated = existing;
            updated.notice_type = notice_type;
            self.reducer
                .publisher_mut()
                .replace_item(last_seq, TranscriptItem::Notice(updated));
        }

        self.reducer.finish_streaming_blocks();
    }

    fn into_items(self) -> Vec<TranscriptItem> {
        self.reducer.into_items()
    }
}

/// Routes decoded `LogRecord`s into primary and legacy hydrator tracks, selecting primary when
/// non-empty so logs that mirror legacy event formats do not duplicate transcript items.
pub(crate) struct DualChannelHydrator {
    primary: ExternalReplayHydrator,
    legacy: ExternalReplayHydrator,
}

impl DualChannelHydrator {
    pub(crate) fn new(source_prefix: &'static str) -> Self {
        Self {
            primary: ExternalReplayHydrator::new(source_prefix),
            legacy: ExternalReplayHydrator::new(source_prefix),
        }
    }

    pub(crate) fn apply_records(
        &mut self,
        records: impl IntoIterator<Item = LogRecord>,
        image_importer: &mut ExternalImageImporter<'_>,
    ) {
        for record in records {
            let channel = match &record {
                LogRecord::UserMessage { channel, .. }
                | LogRecord::AssistantMessage { channel, .. }
                | LogRecord::Thought { channel, .. }
                | LogRecord::ToolCall { channel, .. } => *channel,
                LogRecord::ToolResult(_) | LogRecord::Notice { .. } => LogChannel::Primary,
                LogRecord::Timestamp(_) | LogRecord::Meta(_) => continue,
            };

            match channel {
                LogChannel::Primary => self.primary.apply_record(record, image_importer),
                LogChannel::Legacy => self.legacy.apply_record(record, image_importer),
            }
        }
    }

    pub(crate) fn into_items(self) -> Vec<TranscriptItem> {
        if !self.primary.is_empty() {
            self.primary.into_items()
        } else {
            self.legacy.into_items()
        }
    }
}

fn import_images(
    images: &[InlineImageSource],
    image_importer: &mut ExternalImageImporter<'_>,
) -> Vec<BlobRef> {
    images
        .iter()
        .filter_map(|source| image_importer.import_source(source))
        .collect()
}
