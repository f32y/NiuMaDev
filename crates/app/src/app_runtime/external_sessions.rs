//! External CLI session discovery, preview, batch import, and file-watermark sync operations.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use gpui::{App, AsyncApp};
use nmd_base::id::{ChatId, ExternalChatId};
#[cfg(test)]
use nmd_chat::external_sessions::ExternalScanRootsOverride;
use nmd_chat::external_sessions::{
    DEFAULT_MAX_FILES_PER_SOURCE, build_local_activity_sync_status,
    commit_external_scan_cache_updates, dismiss_chat_external_sync, import_external_chat,
    inspect_chat_external_sync, load_external_scan_db_snapshot, merge_remote_external_chats,
    preview_external_chat_file, run_parallel_external_disk_scan,
};
use nmd_protocol::workspace::{
    ExternalChatBatchImportFailure, ExternalChatBatchImportOutcome, ExternalChatCandidate,
    ExternalChatImportOutcome, ExternalChatPreview, ExternalChatSource, ExternalChatSyncStatus,
};
use nmd_storage::provider::ProviderConfig;
use nmd_storage::records::{ChatRecord, WorkspaceConfig};

use super::{AppRuntime, bridge_bg, bridge_tokio, bridge_tokio_err, now_ms};

impl AppRuntime {
    #[cfg(test)]
    pub fn set_external_scan_roots_override(&self, overrides: Option<ExternalScanRootsOverride>) {
        *self.inner.external_scan_roots_override.lock() = overrides;
    }

    /// Scans local Claude Code, Codex, and Antigravity session directories off the UI thread.
    pub fn scan_external_chats_disk(
        &self,
        workspace: WorkspaceConfig,
        providers: Vec<ProviderConfig>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ExternalChatCandidate>, &mut AsyncApp) + 'static,
    ) {
        let db = self.inner.db.clone();
        let harnesses = Arc::clone(self.harnesses());
        #[cfg(test)]
        let overrides = self.inner.external_scan_roots_override.lock().clone();
        #[cfg(not(test))]
        let overrides = None;
        let bridge = self.clone();

        bridge_bg(
            cx,
            async move {
                let scan_now = now_ms();
                let _ = db.flush().await;
                let snapshot = db
                    .read(|db| Ok(load_external_scan_db_snapshot(db)))
                    .await
                    .unwrap_or_default();

                let (mut candidates, cache_updates) = run_parallel_external_disk_scan(
                    &harnesses,
                    &snapshot,
                    &workspace,
                    &providers,
                    overrides.as_ref(),
                    DEFAULT_MAX_FILES_PER_SOURCE,
                );

                let update_chat_ids: Vec<&ChatId> = candidates
                    .iter()
                    .filter(|c| c.has_external_update == Some(true))
                    .filter_map(|c| c.existing_chat_id.as_ref())
                    .collect();

                if !update_chat_ids.is_empty() {
                    let active_ids =
                        bridge.collect_starting_or_locally_active_chats(update_chat_ids, scan_now);

                    for candidate in &mut candidates {
                        if candidate.has_external_update == Some(true)
                            && candidate
                                .existing_chat_id
                                .as_ref()
                                .is_some_and(|id| active_ids.contains(id))
                        {
                            candidate.has_external_update = None;
                        }
                    }
                }

                let _ = db
                    .write(move |db| {
                        commit_external_scan_cache_updates(db, &cache_updates);
                        Ok(())
                    })
                    .await;

                candidates
            },
            on_result,
        );
    }

    /// Queries enabled ACP and DSH providers via `list_chats` and merges results with disk candidates.
    pub fn sync_remote_external_chats(
        &self,
        workspace: WorkspaceConfig,
        providers: Vec<ProviderConfig>,
        current_candidates: Vec<ExternalChatCandidate>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ExternalChatCandidate>, &mut AsyncApp) + 'static,
    ) {
        let runtime = self.chat_runtime();
        let db = self.inner.db.clone();
        let harnesses = Arc::clone(self.harnesses());

        bridge_tokio(
            cx,
            async move {
                let Some(runtime) = runtime else {
                    return current_candidates;
                };

                let remote = runtime
                    .list_remote_external_chats(&providers, workspace.root_path.clone())
                    .await;

                db.read(move |db| {
                    Ok(merge_remote_external_chats(
                        &harnesses,
                        current_candidates,
                        remote,
                        db,
                        &workspace,
                    ))
                })
                .await
                .unwrap_or_default()
            },
            Result::ok,
            move |merged, cx| {
                if let Some(merged) = merged {
                    on_result(merged, cx);
                }
            },
        );
    }

    /// Reads bounded preview messages from an external session file off the UI thread.
    pub fn preview_external_chat(
        &self,
        source: ExternalChatSource,
        external_chat_id: ExternalChatId,
        file_path: String,
        max_messages: usize,
        cx: &mut App,
        on_result: impl FnOnce(Option<ExternalChatPreview>, &mut AsyncApp) + 'static,
    ) {
        let harnesses = Arc::clone(self.harnesses());

        bridge_bg(
            cx,
            async move {
                preview_external_chat_file(
                    &harnesses,
                    source,
                    &external_chat_id,
                    Path::new(&file_path),
                    max_messages,
                )
            },
            on_result,
        );
    }

    /// Lazily imports a single external session into SQLite without starting any harness subprocess.
    pub fn import_external_chat(
        &self,
        workspace: WorkspaceConfig,
        provider: ProviderConfig,
        candidate: ExternalChatCandidate,
        cx: &mut App,
        on_result: impl FnOnce(Result<(ChatRecord, ExternalChatImportOutcome), String>, &mut AsyncApp)
        + 'static,
    ) {
        let db = self.inner.db.clone();
        let blobs = Arc::clone(&self.inner.blobs);
        let harnesses = Arc::clone(self.harnesses());

        bridge_tokio_err(
            cx,
            async move {
                let _ = db.flush().await;
                import_external_chat(harnesses, &db, blobs, workspace, provider, candidate)
                    .await
                    .map_err(|err| err.to_string())
            },
            |err| format!("External chat import failed: {err}"),
            on_result,
        );
    }

    /// Lazily imports a batch of external sessions into SQLite off the UI thread.
    pub fn import_external_chats_batch(
        &self,
        workspace: WorkspaceConfig,
        items: Vec<(ProviderConfig, ExternalChatCandidate)>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ChatRecord>, ExternalChatBatchImportOutcome, &mut AsyncApp) + 'static,
    ) {
        let db = self.inner.db.clone();
        let blobs = Arc::clone(&self.inner.blobs);
        let harnesses = Arc::clone(self.harnesses());

        bridge_tokio(
            cx,
            async move {
                let _ = db.flush().await;
                let mut records = Vec::new();
                let mut batch = ExternalChatBatchImportOutcome::default();

                for (provider, candidate) in items {
                    let external_chat_id = candidate.external_chat_id.clone();
                    let title = candidate.title.clone();

                    match import_external_chat(
                        Arc::clone(&harnesses),
                        &db,
                        Arc::clone(&blobs),
                        workspace.clone(),
                        provider,
                        candidate,
                    )
                    .await
                    {
                        Ok((record, outcome)) => {
                            if outcome.already_existed {
                                if outcome.restored_from_lifecycle.is_some() {
                                    batch.reopened_chat_ids.push(outcome.chat_id);
                                }
                            } else {
                                batch.imported_chat_ids.push(outcome.chat_id);
                            }

                            records.push(record);
                        }
                        Err(err) => {
                            batch.failed.push(ExternalChatBatchImportFailure {
                                external_chat_id,
                                title,
                                error: err.to_string(),
                            });
                        }
                    }
                }

                (records, batch)
            },
            Result::ok,
            move |outcome, cx| {
                if let Some((records, batch)) = outcome {
                    on_result(records, batch, cx);
                }
            },
        );
    }

    /// Returns the number of deleted external session tombstones recorded in SQLite.
    pub async fn deleted_tombstone_count(&self) -> u64 {
        let _ = self.inner.db.flush().await;
        self.inner
            .db
            .read(|db| db.count_deleted_tombstones())
            .await
            .unwrap_or(0)
    }

    fn collect_starting_or_locally_active_chats<'a>(
        &self,
        chat_ids: impl IntoIterator<Item = &'a ChatId>,
        check_now: u64,
    ) -> HashSet<ChatId> {
        let mut active = HashSet::new();
        let mut remaining = Vec::new();

        {
            let locks = self.inner.chat_start_locks.lock();

            for chat_id in chat_ids {
                if locks
                    .get(chat_id)
                    .is_some_and(|lock| lock.try_lock().is_err())
                {
                    active.insert(chat_id.clone());
                } else {
                    remaining.push(chat_id);
                }
            }
        }

        if !remaining.is_empty()
            && let Some(rt) = self.chat_runtime()
        {
            for chat_id in remaining {
                if rt.is_chat_locally_active(chat_id, check_now) {
                    active.insert(chat_id.clone());
                }
            }
        }

        active
    }

    /// Checks external disk change status for the given chat IDs off the UI thread.
    pub fn check_external_sync_for_chats(
        &self,
        chat_ids: Vec<ChatId>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ExternalChatSyncStatus>, &mut AsyncApp) + 'static,
    ) {
        let db = self.inner.db.clone();
        let bridge = self.clone();

        bridge_bg(
            cx,
            async move {
                let check_now = now_ms();

                let records: Vec<ChatRecord> = db
                    .read(move |db| {
                        Ok(chat_ids
                            .into_iter()
                            .filter_map(|chat_id| db.get_chat(&chat_id).ok().flatten())
                            .filter(|record| record.backend_meta.external_import.is_some())
                            .collect())
                    })
                    .await
                    .unwrap_or_default();

                if records.is_empty() {
                    return Vec::new();
                }

                let active_ids = bridge.collect_starting_or_locally_active_chats(
                    records.iter().map(|record| &record.chat_id),
                    check_now,
                );

                records
                    .iter()
                    .map(|record| {
                        if active_ids.contains(&record.chat_id) {
                            build_local_activity_sync_status(record)
                        } else {
                            inspect_chat_external_sync(record, check_now)
                        }
                    })
                    .collect()
            },
            on_result,
        );
    }

    /// Reloads an imported chat from its external JSONL file and updates its sync watermark.
    pub fn reload_external_chat(
        &self,
        chat_id: ChatId,
        provider: Option<ProviderConfig>,
        cx: &mut App,
        on_result: impl FnOnce(Result<(ChatRecord, ExternalChatSyncStatus), String>, &mut AsyncApp)
        + 'static,
    ) {
        let runtime = Arc::clone(&self.inner.chat_runtime);
        let db = self.inner.db.clone();
        let cipher = Arc::clone(&self.inner.cipher);

        bridge_tokio_err(
            cx,
            async move {
                let mcp_servers = db
                    .read(move |db| db.list_mcp_servers(&cipher))
                    .await
                    .unwrap_or_default();

                runtime
                    .reload_external_chat(&chat_id, provider, mcp_servers)
                    .await
                    .map_err(|err| err.to_string())
            },
            |err| format!("Reload task failed: {err}"),
            on_result,
        );
    }

    /// Persists the current disk watermark as dismissed for `chat_id`.
    pub fn dismiss_external_sync(
        &self,
        chat_id: ChatId,
        cx: &mut App,
        on_result: impl FnOnce(Result<Option<ExternalChatSyncStatus>, String>, &mut AsyncApp) + 'static,
    ) {
        let db = self.inner.db.clone();

        bridge_tokio_err(
            cx,
            async move {
                dismiss_chat_external_sync(&db, &chat_id)
                    .await
                    .map_err(|err| err.to_string())
            },
            |err| format!("Dismiss external sync task failed: {err}"),
            on_result,
        );
    }
}
