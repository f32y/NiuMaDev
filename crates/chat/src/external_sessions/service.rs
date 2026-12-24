use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use gpui_tokio::spawn_blocking;
use nmd_base::FieldPatch;
use nmd_base::id::{ChatId, ExternalChatId, ProviderId};
use nmd_protocol::chat::{ChatBackendMeta, ExternalImportMeta, TranscriptItem};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{
    ChatLifecycle, ChatType, ExternalChatCandidate, ExternalChatImportOutcome, ExternalChatPreview,
    ExternalChatSource, ExternalChatSyncState,
};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{
    ChatListFilter, ChatRecord, ChatRecordPatch, ExternalChatCacheRecord, WorkspaceConfig,
};
use nmd_storage::{Database, DbRead, DbWrite, StorageError};
use uuid::Uuid;

use crate::agent_client::ListedExternalChat;
use crate::error::ChatError;
use crate::external_sessions::antigravity::{
    AntigravityCwdIndex, collect_antigravity_db_only_summaries, collect_antigravity_files,
    extract_antigravity_conv_id, hydrate_antigravity_file, parse_antigravity_summary,
    preview_antigravity_file,
};
use crate::external_sessions::claude::{
    collect_claude_files, hydrate_claude_file, parse_claude_summary, preview_claude_file,
};
use crate::external_sessions::codex::{
    collect_codex_files, hydrate_codex_file, load_codex_session_index, parse_codex_summary,
    preview_codex_file,
};
use crate::external_sessions::jsonl::{FileWatermark, read_file_watermark};
use crate::external_sessions::paths::{
    ExternalScanRootsOverride, ParsedExternalSummary, is_path_in_workspace,
    resolve_antigravity_scan_roots, resolve_claude_scan_roots, resolve_codex_scan_roots,
    single_line_truncate,
};
use crate::external_sessions::sync::inspect_chat_external_sync;
use crate::time::now_ms;

pub const DEFAULT_MAX_FILES_PER_SOURCE: usize = 200;
pub const DEFAULT_PREVIEW_MAX_MESSAGES: usize = 40;
pub const MAX_PREVIEW_MESSAGES: usize = 200;

/// Remote session discovered via an agent driver's `list_chats` RPC.
#[derive(Clone, Debug)]
pub struct DiscoveredRemoteChat {
    pub provider_id: ProviderId,
    pub provider_type: ProviderType,
    pub chat: ListedExternalChat,
}

/// Snapshot of SQLite tables needed for a lock-free external session scan.
#[derive(Default)]
pub struct ExternalScanDbSnapshot {
    cache_by_path: HashMap<String, ExternalChatCacheRecord>,
    existing_index: HashMap<(ProviderType, ExternalChatId), ChatRecord>,
    tombstones: HashSet<(ProviderType, ExternalChatId)>,
}

/// Cache mutations produced by a lock-free disk scan, ready to commit under a brief DB transaction.
#[derive(Default)]
pub struct ExternalScanCacheUpdates {
    pub upserts: Vec<ExternalChatCacheRecord>,
    pub stale_paths: Vec<String>,
}

/// Loads cached external summaries, existing imported chats, and deletion tombstones from SQLite.
pub fn load_external_scan_db_snapshot(db: DbRead<'_>) -> ExternalScanDbSnapshot {
    let cache_by_path = db
        .list_external_chat_cache(None)
        .unwrap_or_default()
        .into_iter()
        .map(|entry| (entry.file_path.clone(), entry))
        .collect();

    let existing_index = build_existing_chat_index(db);
    let tombstones = db.list_deleted_tombstones().unwrap_or_default();

    ExternalScanDbSnapshot {
        cache_by_path,
        existing_index,
        tombstones,
    }
}

/// Commits external summary cache insertions and stale path prunes back to SQLite.
pub fn commit_external_scan_cache_updates(
    db: &mut DbWrite<'_>,
    updates: &ExternalScanCacheUpdates,
) {
    if !updates.upserts.is_empty() {
        let _ = db.upsert_external_chat_cache(&updates.upserts);
    }

    if !updates.stale_paths.is_empty() {
        let _ = db.delete_external_chat_cache(&updates.stale_paths);
    }
}

struct DiscoveredClaudeRoot {
    provider_ids: Vec<ProviderId>,
    files: Vec<(PathBuf, FileWatermark)>,
}

struct DiscoveredCodexRoot {
    provider_ids: Vec<ProviderId>,
    index_titles: HashMap<String, String>,
    files: Vec<(PathBuf, FileWatermark)>,
}

struct DiscoveredAntigravityRoot {
    provider_ids: Vec<ProviderId>,
    cwd_index: AntigravityCwdIndex,
    files: Vec<(PathBuf, FileWatermark)>,
    db_only_summaries: Vec<ParsedExternalSummary>,
}

enum ParseJob {
    Claude {
        path: PathBuf,
        watermark: FileWatermark,
        provider_ids: Vec<ProviderId>,
    },
    Codex {
        path: PathBuf,
        watermark: FileWatermark,
        provider_ids: Vec<ProviderId>,
        root_idx: usize,
    },
    Antigravity {
        path: PathBuf,
        watermark: FileWatermark,
        provider_ids: Vec<ProviderId>,
        root_idx: usize,
    },
}

impl ParseJob {
    fn size_bytes(&self) -> u64 {
        match self {
            Self::Claude { watermark, .. }
            | Self::Codex { watermark, .. }
            | Self::Antigravity { watermark, .. } => watermark.size_bytes,
        }
    }
}

fn scan_worker_count(job_count: usize) -> usize {
    let cores = thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(4);

    cores.clamp(2, 8).min(job_count)
}

/// Executes lock-free, multi-threaded local external session discovery and summary parsing.
///
/// Stage 1 enumerates Claude, Codex, and Antigravity directories and sidecar indices concurrently.
/// Stage 2 parses cache-miss JSONL files in parallel with dynamic work-stealing (largest first).
pub fn run_parallel_external_disk_scan(
    snapshot: &ExternalScanDbSnapshot,
    workspace: &WorkspaceConfig,
    providers: &[ProviderConfig],
    roots_override: Option<&ExternalScanRootsOverride>,
    max_files_per_source: usize,
) -> (Vec<ExternalChatCandidate>, ExternalScanCacheUpdates) {
    let scan_now = now_ms();

    // Stage 1: discover all three sources and load their metadata indices in parallel.
    let (claude_roots, codex_roots, ag_roots) = thread::scope(|scope| {
        let claude_handle = scope.spawn(|| {
            resolve_claude_scan_roots(providers, roots_override)
                .into_iter()
                .map(|root| {
                    let files = collect_claude_files(&root.path, max_files_per_source);

                    DiscoveredClaudeRoot {
                        provider_ids: root.provider_ids,
                        files,
                    }
                })
                .collect::<Vec<_>>()
        });

        let codex_handle = scope.spawn(|| {
            resolve_codex_scan_roots(providers, roots_override)
                .into_iter()
                .map(|root| {
                    let index_titles = load_codex_session_index(&root.path);
                    let files = collect_codex_files(&root.path, max_files_per_source);

                    DiscoveredCodexRoot {
                        provider_ids: root.provider_ids,
                        index_titles,
                        files,
                    }
                })
                .collect::<Vec<_>>()
        });

        let ag_handle = scope.spawn(|| {
            resolve_antigravity_scan_roots(providers, roots_override)
                .into_iter()
                .map(|root| {
                    let cwd_index = AntigravityCwdIndex::load(&root.path);
                    let files = collect_antigravity_files(&root.path, max_files_per_source);

                    let covered_ids: HashSet<String> = files
                        .iter()
                        .filter_map(|(path, _)| extract_antigravity_conv_id(path))
                        .collect();

                    let db_only_summaries = collect_antigravity_db_only_summaries(
                        &root.path,
                        &cwd_index,
                        &covered_ids,
                        max_files_per_source,
                    );

                    DiscoveredAntigravityRoot {
                        provider_ids: root.provider_ids,
                        cwd_index,
                        files,
                        db_only_summaries,
                    }
                })
                .collect::<Vec<_>>()
        });

        let claude = claude_handle.join().unwrap_or_default();
        let codex = codex_handle.join().unwrap_or_default();
        let ag = ag_handle.join().unwrap_or_default();

        (claude, codex, ag)
    });

    let mut parsed_entries: Vec<(ParsedExternalSummary, Vec<ProviderId>)> = Vec::new();
    let mut cache_upserts: Vec<ExternalChatCacheRecord> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut parse_jobs: Vec<ParseJob> = Vec::new();

    for root in claude_roots {
        for (path, watermark) in root.files {
            let path_str = path.to_string_lossy().to_string();

            seen_paths.insert(path_str.clone());

            if let Some(summary) =
                lookup_cached_summary(&snapshot.cache_by_path, &path_str, watermark)
            {
                if !summary.skipped {
                    parsed_entries.push((summary, root.provider_ids.clone()));
                }
            } else {
                parse_jobs.push(ParseJob::Claude {
                    path,
                    watermark,
                    provider_ids: root.provider_ids.clone(),
                });
            }
        }
    }

    for (root_idx, root) in codex_roots.iter().enumerate() {
        for (path, watermark) in &root.files {
            let path_str = path.to_string_lossy().to_string();

            seen_paths.insert(path_str.clone());

            if let Some(mut summary) =
                lookup_cached_summary(&snapshot.cache_by_path, &path_str, *watermark)
            {
                if let Some(indexed) = root.index_titles.get(summary.external_chat_id.as_str())
                    && summary.title != *indexed
                {
                    summary.title = indexed.clone();

                    cache_upserts.push(summary_to_cache_record(&summary, scan_now));
                }

                if !summary.skipped {
                    parsed_entries.push((summary, root.provider_ids.clone()));
                }
            } else {
                parse_jobs.push(ParseJob::Codex {
                    path: path.clone(),
                    watermark: *watermark,
                    provider_ids: root.provider_ids.clone(),
                    root_idx,
                });
            }
        }
    }

    for (root_idx, root) in ag_roots.iter().enumerate() {
        for (path, watermark) in &root.files {
            let path_str = path.to_string_lossy().to_string();

            seen_paths.insert(path_str.clone());

            if let Some(mut summary) =
                lookup_cached_summary(&snapshot.cache_by_path, &path_str, *watermark)
            {
                if summary.cwd.is_none()
                    && let Some(conv_id) = extract_antigravity_conv_id(path)
                    && let Some(enriched) = root.cwd_index.resolve_cwd(
                        &conv_id,
                        summary.preview_snippet.as_deref(),
                        Some(summary.created_at_ms),
                    )
                {
                    summary.cwd = Some(enriched);

                    cache_upserts.push(summary_to_cache_record(&summary, scan_now));
                }

                if !summary.skipped {
                    parsed_entries.push((summary, root.provider_ids.clone()));
                }
            } else {
                parse_jobs.push(ParseJob::Antigravity {
                    path: path.clone(),
                    watermark: *watermark,
                    provider_ids: root.provider_ids.clone(),
                    root_idx,
                });
            }
        }

        for summary in &root.db_only_summaries {
            parsed_entries.push((summary.clone(), root.provider_ids.clone()));
        }
    }

    // Stage 2: parse all cache-miss files concurrently using LPT work-stealing across CPU threads.
    if !parse_jobs.is_empty() {
        parse_jobs.sort_by_key(|job| Reverse(job.size_bytes()));

        let worker_count = scan_worker_count(parse_jobs.len());
        let next_idx = AtomicUsize::new(0);
        let jobs_ref = parse_jobs.as_slice();
        let codex_ref = codex_roots.as_slice();
        let ag_ref = ag_roots.as_slice();

        let worker_results: Vec<Vec<(ParsedExternalSummary, Vec<ProviderId>)>> =
            if worker_count <= 1 {
                let mut local = Vec::with_capacity(jobs_ref.len());

                for job in jobs_ref {
                    if let Some(parsed) = execute_parse_job(job, codex_ref, ag_ref) {
                        local.push(parsed);
                    }
                }

                vec![local]
            } else {
                thread::scope(|scope| {
                    let mut handles = Vec::with_capacity(worker_count);

                    for _ in 0..worker_count {
                        handles.push(scope.spawn(|| {
                            let mut local = Vec::new();

                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);

                                if idx >= jobs_ref.len() {
                                    break;
                                }

                                if let Some(parsed) =
                                    execute_parse_job(&jobs_ref[idx], codex_ref, ag_ref)
                                {
                                    local.push(parsed);
                                }
                            }

                            local
                        }));
                    }

                    handles
                        .into_iter()
                        .map(|handle| handle.join().unwrap_or_default())
                        .collect()
                })
            };

        for batch in worker_results {
            for (summary, provider_ids) in batch {
                cache_upserts.push(summary_to_cache_record(&summary, scan_now));

                if !summary.skipped {
                    parsed_entries.push((summary, provider_ids));
                }
            }
        }
    }

    // Identify cache rows whose backing file disappeared from disk (skip when scanning overrides).
    let stale_paths = if roots_override.is_none() {
        snapshot
            .cache_by_path
            .keys()
            .filter(|path| !seen_paths.contains(*path) && !Path::new(path).exists())
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    // Deduplicate by (provider_kind, external_chat_id).
    let mut by_key: HashMap<(ProviderType, ExternalChatId), ExternalChatCandidate> = HashMap::new();

    for (summary, matched_providers) in parsed_entries {
        let key = (summary.provider_type, summary.external_chat_id.clone());
        let cwd_matches = is_path_in_workspace(summary.cwd.as_deref(), workspace);
        let existing = snapshot.existing_index.get(&key);
        let was_deleted = snapshot.tombstones.contains(&key);

        let has_external_update = existing.and_then(|record| {
            let sync = inspect_chat_external_sync(record, scan_now);

            (sync.status == ExternalChatSyncState::Modified).then_some(true)
        });

        let candidate = ExternalChatCandidate {
            source: summary.source,
            provider_type: summary.provider_type,
            backend_id: summary.provider_type.as_str().to_string(),
            external_chat_id: summary.external_chat_id,
            title: summary.title,
            cwd: summary.cwd,
            cwd_matches_workspace: cwd_matches,
            created_at_ms: summary.created_at_ms,
            updated_at_ms: summary.updated_at_ms,
            message_count: (summary.message_count > 0).then_some(summary.message_count),
            preview_snippet: summary.preview_snippet,
            model: summary.model,
            git_branch: summary.git_branch,
            file_path: (!summary.file_path.is_empty()).then_some(summary.file_path),
            file_size_bytes: (summary.watermark.size_bytes > 0)
                .then_some(summary.watermark.size_bytes),
            matched_provider_ids: (!matched_providers.is_empty()).then_some(matched_providers),
            already_imported: existing.is_some(),
            existing_chat_id: existing.map(|rec| rec.chat_id.clone()),
            existing_lifecycle: existing.map(|rec| rec.lifecycle),
            was_deleted,
            has_external_update,
        };

        by_key
            .entry(key)
            .and_modify(|prev| merge_candidate_in_place(prev, candidate.clone()))
            .or_insert(candidate);
    }

    let mut out: Vec<ExternalChatCandidate> = by_key.into_values().collect();

    sort_candidates(&mut out);

    (
        out,
        ExternalScanCacheUpdates {
            upserts: cache_upserts,
            stale_paths,
        },
    )
}

fn execute_parse_job(
    job: &ParseJob,
    codex_roots: &[DiscoveredCodexRoot],
    ag_roots: &[DiscoveredAntigravityRoot],
) -> Option<(ParsedExternalSummary, Vec<ProviderId>)> {
    match job {
        ParseJob::Claude {
            path,
            watermark,
            provider_ids,
        } => parse_claude_summary(path, *watermark).map(|summary| (summary, provider_ids.clone())),
        ParseJob::Codex {
            path,
            watermark,
            provider_ids,
            root_idx,
        } => parse_codex_summary(path, *watermark, &codex_roots[*root_idx].index_titles)
            .map(|summary| (summary, provider_ids.clone())),
        ParseJob::Antigravity {
            path,
            watermark,
            provider_ids,
            root_idx,
        } => parse_antigravity_summary(path, *watermark, &ag_roots[*root_idx].cwd_index)
            .map(|summary| (summary, provider_ids.clone())),
    }
}

/// Scans Claude Code, Codex, and Antigravity local session stores across all configured provider
/// directories, using `external_chat_cache` to skip unchanged files.
pub async fn scan_external_chats_on_disk(
    db: &Database,
    workspace: &WorkspaceConfig,
    providers: &[ProviderConfig],
    roots_override: Option<&ExternalScanRootsOverride>,
    max_files_per_source: usize,
) -> Vec<ExternalChatCandidate> {
    let snapshot = db
        .read(|db| Ok(load_external_scan_db_snapshot(db)))
        .await
        .unwrap_or_default();

    let workspace = workspace.clone();
    let providers = providers.to_vec();
    let roots_override = roots_override.cloned();

    let (candidates, updates) = spawn_blocking(move || {
        run_parallel_external_disk_scan(
            &snapshot,
            &workspace,
            &providers,
            roots_override.as_ref(),
            max_files_per_source,
        )
    })
    .await
    .unwrap_or_default();

    if !updates.upserts.is_empty() || !updates.stale_paths.is_empty() {
        let _ = db
            .write(move |db| {
                commit_external_scan_cache_updates(db, &updates);

                Ok(())
            })
            .await;
    }

    candidates
}

/// Merges protocol-discovered remote sessions (ACP / DSH) into an existing candidate list.
pub fn merge_remote_external_chats(
    mut existing: Vec<ExternalChatCandidate>,
    remote: Vec<DiscoveredRemoteChat>,
    db: DbRead<'_>,
    workspace: &WorkspaceConfig,
) -> Vec<ExternalChatCandidate> {
    let existing_index = build_existing_chat_index(db);
    let tombstones = db.list_deleted_tombstones().unwrap_or_default();
    let fallback_now = now_ms();

    let mut by_key: HashMap<(ProviderType, ExternalChatId), ExternalChatCandidate> = existing
        .drain(..)
        .map(|cand| ((cand.provider_type, cand.external_chat_id.clone()), cand))
        .collect();

    for discovered in remote {
        let key = (
            discovered.provider_type,
            discovered.chat.external_chat_id.clone(),
        );

        let cwd = discovered.chat.cwd.filter(|c| !c.trim().is_empty());
        let cwd_matches = is_path_in_workspace(cwd.as_deref(), workspace);
        let existing_rec = existing_index.get(&key);
        let was_deleted = tombstones.contains(&key);

        let source = match discovered.provider_type {
            ProviderType::Antigravity => ExternalChatSource::Antigravity,
            ProviderType::Claude => ExternalChatSource::Claude,
            ProviderType::Codex => ExternalChatSource::Codex,
            ProviderType::Dsh | ProviderType::Acp => ExternalChatSource::Acp,
        };

        let updated_at_ms = discovered.chat.updated_at_ms.unwrap_or(fallback_now);

        let title = discovered
            .chat
            .title
            .as_deref()
            .map(|t| single_line_truncate(t, 120))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| format!("{} Session", discovered.provider_type.as_str()));

        let candidate = ExternalChatCandidate {
            source,
            provider_type: discovered.provider_type,
            backend_id: discovered.provider_type.as_str().to_string(),
            external_chat_id: discovered.chat.external_chat_id,
            title,
            cwd,
            cwd_matches_workspace: cwd_matches,
            created_at_ms: updated_at_ms,
            updated_at_ms,
            message_count: None,
            preview_snippet: None,
            model: None,
            git_branch: None,
            file_path: None,
            file_size_bytes: None,
            matched_provider_ids: Some(vec![discovered.provider_id]),
            already_imported: existing_rec.is_some(),
            existing_chat_id: existing_rec.map(|rec| rec.chat_id.clone()),
            existing_lifecycle: existing_rec.map(|rec| rec.lifecycle),
            was_deleted,
            has_external_update: None,
        };

        by_key
            .entry(key)
            .and_modify(|prev| merge_candidate_in_place(prev, candidate.clone()))
            .or_insert(candidate);
    }

    let mut out: Vec<ExternalChatCandidate> = by_key.into_values().collect();

    sort_candidates(&mut out);

    out
}

/// Reads bounded preview messages from a local external session file.
pub fn preview_external_chat_file(
    source: ExternalChatSource,
    external_chat_id: &ExternalChatId,
    file_path: &Path,
    max_messages: usize,
) -> Option<ExternalChatPreview> {
    let limit = max_messages.clamp(1, MAX_PREVIEW_MESSAGES);

    match source {
        ExternalChatSource::Claude => preview_claude_file(file_path, external_chat_id, limit),
        ExternalChatSource::Codex => preview_codex_file(file_path, external_chat_id, limit),
        ExternalChatSource::Antigravity => {
            let root = file_path
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .and_then(Path::parent)
                .and_then(Path::parent);

            let cwd_index = root.map(AntigravityCwdIndex::load).unwrap_or_default();

            preview_antigravity_file(file_path, external_chat_id, &cwd_index, limit)
        }
        ExternalChatSource::Acp => None,
    }
}

/// Reconstructs transcript items from a local external session file.
pub fn hydrate_external_chat_file(
    source: ExternalChatSource,
    file_path: &Path,
    blobs: &BlobStore,
) -> Vec<TranscriptItem> {
    match source {
        ExternalChatSource::Claude => hydrate_claude_file(file_path, blobs),
        ExternalChatSource::Codex => hydrate_codex_file(file_path, blobs),
        ExternalChatSource::Antigravity => hydrate_antigravity_file(file_path, blobs),
        ExternalChatSource::Acp => Vec::new(),
    }
}

/// Disk and blob-store artifacts prepared off the SQLite writer thread before committing an import.
#[derive(Default)]
pub struct PreparedExternalChatImport {
    pub items: Vec<TranscriptItem>,
    pub disk_watermark: Option<FileWatermark>,
}

/// Performs pure disk and `BlobStore` hydration for an external chat import without touching SQLite.
pub fn prepare_external_chat_import(
    blobs: &BlobStore,
    candidate: &ExternalChatCandidate,
    should_hydrate: bool,
) -> PreparedExternalChatImport {
    let Some(file_path) = candidate.file_path.as_deref() else {
        return PreparedExternalChatImport::default();
    };

    let path = Path::new(file_path);

    let items = if should_hydrate {
        hydrate_external_chat_file(candidate.source, path, blobs)
    } else {
        Vec::new()
    };

    let disk_watermark = read_file_watermark(path);

    PreparedExternalChatImport {
        items,
        disk_watermark,
    }
}

/// Commits a prepared external chat import inside a SQLite write transaction.
///
/// No filesystem or `BlobStore` I/O occurs inside this function.
pub fn commit_prepared_external_chat(
    tx: &mut DbWrite<'_>,
    workspace: &WorkspaceConfig,
    provider: &ProviderConfig,
    candidate: &ExternalChatCandidate,
    prepared: PreparedExternalChatImport,
) -> Result<(ChatRecord, ExternalChatImportOutcome), StorageError> {
    let import_now = now_ms();

    let _ = tx.clear_deleted_tombstone(candidate.provider_type, &candidate.external_chat_id);

    if let Some(mut existing) = tx
        .read()
        .find_chat_by_external_id(candidate.provider_type, &candidate.external_chat_id)?
    {
        let prev_lifecycle = existing.lifecycle;

        let mut imported_item_count = 0usize;

        if candidate.has_external_update == Some(true)
            && let Some(file_path) = candidate.file_path.as_deref()
        {
            imported_item_count = prepared.items.len();

            if !prepared.items.is_empty() {
                tx.replace_transcript(&existing.chat_id, &prepared.items)?;
            }

            if let Some(disk) = prepared.disk_watermark {
                let meta =
                    existing
                        .backend_meta
                        .external_import
                        .get_or_insert(ExternalImportMeta {
                            source: candidate.source,
                            imported_at_ms: import_now,
                            source_cwd: candidate.cwd.clone(),
                            file_path: Some(file_path.to_string()),
                            synced_mtime_ms: Some(disk.mtime_ms),
                            synced_size_bytes: Some(disk.size_bytes),
                            dismissed_mtime_ms: None,
                            dismissed_size_bytes: None,
                            last_local_write_at_ms: None,
                        });

                meta.file_path = Some(file_path.to_string());
                meta.synced_mtime_ms = Some(disk.mtime_ms);
                meta.synced_size_bytes = Some(disk.size_bytes);
                meta.dismissed_mtime_ms = None;
                meta.dismissed_size_bytes = None;
            }
        }

        let next_lifecycle = match prev_lifecycle {
            ChatLifecycle::Open => ChatLifecycle::Open,
            ChatLifecycle::Closed | ChatLifecycle::Archived => ChatLifecycle::Closed,
        };

        existing.lifecycle = next_lifecycle;

        if next_lifecycle != ChatLifecycle::Open {
            existing.hibernated = false;
        }

        existing.archived_at_ms = None;

        if existing.provider_id.is_none() {
            existing.provider_id = Some(provider.id.clone());
        }

        existing.updated_at_ms = existing.updated_at_ms.max(candidate.updated_at_ms);

        existing.last_activity_at_ms = Some(
            existing
                .last_activity_at_ms
                .map_or(existing.updated_at_ms, |prev| {
                    prev.max(candidate.updated_at_ms)
                }),
        );

        tx.update_chat(
            &existing.chat_id,
            &ChatRecordPatch {
                provider_id: FieldPatch::from_option(existing.provider_id.clone()),
                lifecycle: Some(next_lifecycle),
                hibernated: (next_lifecycle != ChatLifecycle::Open).then_some(false),
                archived_at_ms: FieldPatch::Clear,
                backend_meta: Some(existing.backend_meta.clone()),
                updated_at_ms: Some(existing.updated_at_ms),
                last_activity_at_ms: FieldPatch::from_option(existing.last_activity_at_ms),
                ..ChatRecordPatch::default()
            },
        )?;

        let outcome = ExternalChatImportOutcome {
            chat_id: existing.chat_id.clone(),
            already_existed: true,
            restored_from_lifecycle: (prev_lifecycle == ChatLifecycle::Archived)
                .then_some(prev_lifecycle),
            imported_item_count,
        };

        return Ok((existing, outcome));
    }

    let items = prepared.items;
    let preferred_chat_id = ChatId::from(candidate.external_chat_id.as_str().to_string());

    let chat_id = if tx.read().get_chat(&preferred_chat_id)?.is_none() {
        preferred_chat_id
    } else {
        ChatId::from(Uuid::new_v4().to_string())
    };

    let disk_watermark = prepared.disk_watermark;

    let title = {
        let trimmed = single_line_truncate(&candidate.title, 120);

        if !trimmed.is_empty() {
            trimmed
        } else {
            items
                .iter()
                .find_map(|item| match item {
                    TranscriptItem::UserMessage(user) if !user.text.trim().is_empty() => {
                        Some(single_line_truncate(&user.text, 120))
                    }
                    _ => None,
                })
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Imported Session".to_string())
        }
    };

    let first_item_ts = items
        .first()
        .map(TranscriptItem::created_at_ms)
        .filter(|&ts| ts > 0);

    let last_item_ts = items
        .last()
        .map(TranscriptItem::created_at_ms)
        .filter(|&ts| ts > 0);

    let created_at_ms = if candidate.created_at_ms > 0 {
        candidate.created_at_ms
    } else {
        first_item_ts.unwrap_or(import_now)
    };

    let updated_at_ms = if candidate.updated_at_ms > 0 {
        candidate.updated_at_ms
    } else {
        last_item_ts.unwrap_or(created_at_ms)
    };

    let backend_meta = ChatBackendMeta {
        external_import: Some(ExternalImportMeta {
            source: candidate.source,
            imported_at_ms: import_now,
            source_cwd: candidate.cwd.clone(),
            file_path: candidate.file_path.clone(),
            synced_mtime_ms: disk_watermark.map(|w| w.mtime_ms),
            synced_size_bytes: disk_watermark.map(|w| w.size_bytes),
            dismissed_mtime_ms: None,
            dismissed_size_bytes: None,
            last_local_write_at_ms: None,
        }),
        ..ChatBackendMeta::default()
    };

    let record = ChatRecord {
        chat_id: chat_id.clone(),
        workspace_id: workspace.id.clone(),
        provider_id: Some(provider.id.clone()),
        provider_type: provider.ty(),
        external_chat_id: candidate.external_chat_id.clone(),
        cwd: workspace.root_path.clone(),
        title,
        custom_title: None,
        lifecycle: ChatLifecycle::Closed,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: candidate.model.clone(),
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta,
        created_at_ms,
        updated_at_ms,
        last_activity_at_ms: Some(updated_at_ms),
        archived_at_ms: None,
    };

    tx.upsert_chat(&record)?;

    if !items.is_empty() {
        tx.replace_transcript(&chat_id, &items)?;
    }

    let outcome = ExternalChatImportOutcome {
        chat_id,
        already_existed: false,
        restored_from_lifecycle: None,
        imported_item_count: items.len(),
    };

    Ok((record, outcome))
}

/// Performs lazy SQLite import into history (`ChatLifecycle::Closed`) without spawning any
/// agent subprocess or automatically opening a tab.
///
/// Disk hydration and `BlobStore` writes execute on a blocking worker before the brief SQLite
/// write transaction commits the imported records.
pub async fn import_external_chat(
    db: &Database,
    blobs: Arc<BlobStore>,
    workspace: WorkspaceConfig,
    provider: ProviderConfig,
    candidate: ExternalChatCandidate,
) -> Result<(ChatRecord, ExternalChatImportOutcome), ChatError> {
    if candidate.provider_type != provider.ty() {
        return Err(ChatError::invalid_request(format!(
            "Provider kind {} does not match session kind {}",
            provider.ty().as_str(),
            candidate.provider_type.as_str()
        )));
    }

    let ty = candidate.provider_type;
    let ext_id = candidate.external_chat_id.clone();

    let exists = db
        .read(move |db| Ok(db.find_chat_by_external_id(ty, &ext_id)?.is_some()))
        .await?;

    let should_hydrate = !exists || candidate.has_external_update == Some(true);

    let prepared = if candidate.file_path.is_some() {
        let candidate_for_io = candidate.clone();

        spawn_blocking(move || {
            prepare_external_chat_import(&blobs, &candidate_for_io, should_hydrate)
        })
        .await
        .map_err(|err| {
            ChatError::invalid_request(format!("External import worker failed: {err}"))
        })?
    } else {
        PreparedExternalChatImport::default()
    };

    let result = db
        .write(move |db| {
            db.transaction(|tx| {
                commit_prepared_external_chat(tx, &workspace, &provider, &candidate, prepared)
            })
        })
        .await?;

    Ok(result)
}

fn build_existing_chat_index(
    db: DbRead<'_>,
) -> HashMap<(ProviderType, ExternalChatId), ChatRecord> {
    let chats = db
        .list_chats(&ChatListFilter {
            workspace_id: None,
            include_archived: true,
            chat_type: None,
            parent_chat_id: None,
            ..ChatListFilter::default()
        })
        .unwrap_or_default();

    let mut index: HashMap<(ProviderType, ExternalChatId), ChatRecord> = HashMap::new();

    for record in chats {
        if record.external_chat_id.as_str().starts_with("local-") {
            continue;
        }

        let key = (record.provider_type, record.external_chat_id.clone());

        index
            .entry(key)
            .and_modify(|current| {
                if chat_record_priority(&record) > chat_record_priority(current) {
                    *current = record.clone();
                }
            })
            .or_insert(record);
    }

    index
}

fn chat_record_priority(record: &ChatRecord) -> (u8, u8, u64) {
    let kind_rank = if record.chat_type == ChatType::Main {
        1
    } else {
        0
    };

    let lifecycle_rank = match record.lifecycle {
        ChatLifecycle::Open => 2,
        ChatLifecycle::Closed => 1,
        ChatLifecycle::Archived => 0,
    };

    (kind_rank, lifecycle_rank, record.updated_at_ms)
}

fn lookup_cached_summary(
    cache: &HashMap<String, ExternalChatCacheRecord>,
    file_path: &str,
    watermark: FileWatermark,
) -> Option<ParsedExternalSummary> {
    let rec = cache.get(file_path)?;

    if rec.mtime_ms != watermark.mtime_ms as i64 || rec.size_bytes != watermark.size_bytes {
        return None;
    }

    Some(ParsedExternalSummary {
        source: rec.source,
        provider_type: rec.provider_type,
        external_chat_id: rec.external_chat_id.clone(),
        file_path: rec.file_path.clone(),
        watermark,
        cwd: rec.cwd.clone(),
        title: rec.title.clone(),
        preview_snippet: rec.preview_snippet.clone(),
        model: None,
        git_branch: None,
        message_count: rec.message_count,
        created_at_ms: rec.created_at_ms,
        updated_at_ms: rec.updated_at_ms,
        skipped: rec.skipped,
    })
}

fn summary_to_cache_record(
    summary: &ParsedExternalSummary,
    cached_at_ms: u64,
) -> ExternalChatCacheRecord {
    ExternalChatCacheRecord {
        file_path: summary.file_path.clone(),
        source: summary.source,
        provider_type: summary.provider_type,
        external_chat_id: summary.external_chat_id.clone(),
        mtime_ms: summary.watermark.mtime_ms as i64,
        size_bytes: summary.watermark.size_bytes,
        cwd: summary.cwd.clone(),
        title: summary.title.clone(),
        preview_snippet: summary.preview_snippet.clone(),
        message_count: summary.message_count,
        created_at_ms: summary.created_at_ms,
        updated_at_ms: summary.updated_at_ms,
        skipped: summary.skipped,
        cached_at_ms,
    }
}

fn merge_candidate_in_place(prev: &mut ExternalChatCandidate, next: ExternalChatCandidate) {
    if let Some(next_ids) = next.matched_provider_ids {
        let ids = prev.matched_provider_ids.get_or_insert_with(Vec::new);

        for id in next_ids {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }

    if (prev.title.is_empty() || prev.title == "Antigravity Session")
        && !next.title.is_empty()
        && next.title != "Antigravity Session"
    {
        prev.title = next.title;
    }

    if prev.cwd.is_none() && next.cwd.is_some() {
        prev.cwd = next.cwd;
    }

    prev.cwd_matches_workspace |= next.cwd_matches_workspace;

    if next.updated_at_ms > prev.updated_at_ms {
        prev.updated_at_ms = next.updated_at_ms;
    }

    if prev.file_path.is_none() && next.file_path.is_some() {
        prev.file_path = next.file_path;
        prev.file_size_bytes = next.file_size_bytes;
        prev.message_count = next.message_count;
        prev.preview_snippet = next.preview_snippet;
    }

    if prev.model.is_none() {
        prev.model = next.model;
    }

    if prev.git_branch.is_none() {
        prev.git_branch = next.git_branch;
    }
}

fn sort_candidates(candidates: &mut [ExternalChatCandidate]) {
    candidates.sort_by(|a, b| {
        b.cwd_matches_workspace
            .cmp(&a.cwd_matches_workspace)
            .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
            .then_with(|| a.title.cmp(&b.title))
    });
}

/// Resolves the best directory to pass when resuming an imported chat with its native CLI.
pub fn resolve_resume_cwd(record: &ChatRecord) -> String {
    if let Some(source_cwd) = record
        .backend_meta
        .external_import
        .as_ref()
        .and_then(|meta| meta.source_cwd.as_deref())
    {
        let trimmed = source_cwd.trim();

        if !trimmed.is_empty() && PathBuf::from(trimmed).is_dir() {
            return trimmed.to_string();
        }
    }

    record.cwd.clone()
}
