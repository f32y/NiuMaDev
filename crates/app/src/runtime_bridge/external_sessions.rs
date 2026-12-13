//! External CLI session discovery, preview, batch import, and file-watermark sync operations.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use gpui::{App, AsyncApp};
use gpui_tokio::Tokio;
use nmd_protocol::id::{ChatId, ExternalChatId};
use nmd_protocol::provider::ProviderConfig;
use nmd_protocol::workspace::{
    ExternalChatBatchImportFailure, ExternalChatBatchImportOutcome, ExternalChatCandidate,
    ExternalChatImportOutcome, ExternalChatPreview, ExternalChatSource, ExternalChatSyncStatus,
    WorkspaceConfig,
};
#[cfg(test)]
use nmd_runtime::external_sessions::ExternalScanRootsOverride;
use nmd_runtime::external_sessions::{
    DEFAULT_MAX_FILES_PER_SOURCE, build_local_activity_sync_status,
    commit_external_scan_cache_updates, dismiss_chat_external_sync, import_external_chat_into_db,
    inspect_chat_external_sync, load_external_scan_db_snapshot, merge_remote_external_chats,
    preview_external_chat_file, run_parallel_external_disk_scan,
};
use nmd_storage::records::ChatRecord;

use super::{RuntimeBridge, now_ms, spawn_bg, spawn_tokio_result};

impl RuntimeBridge {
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
        let db = Arc::clone(&self.inner.db);
        let overrides = self.inner.external_scan_roots_override.lock().clone();
        let bridge = self.clone();

        spawn_bg(
            cx,
            move || {
                let scan_now = now_ms();
                let snapshot = load_external_scan_db_snapshot(&db.lock());

                let (mut candidates, cache_updates) = run_parallel_external_disk_scan(
                    &snapshot,
                    &workspace,
                    &providers,
                    overrides.as_ref(),
                    DEFAULT_MAX_FILES_PER_SOURCE,
                );

                for candidate in &mut candidates {
                    if candidate.has_external_update == Some(true)
                        && let Some(existing_id) = candidate.existing_chat_id.as_ref()
                        && bridge.is_chat_starting_or_locally_active(existing_id, scan_now)
                    {
                        candidate.has_external_update = None;
                    }
                }

                commit_external_scan_cache_updates(&db.lock(), &cache_updates);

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
        let runtime = self.runtime();
        let db = Arc::clone(&self.inner.db);

        let tokio_task = Tokio::spawn(cx, async move {
            let Some(runtime) = runtime else {
                return current_candidates;
            };

            let remote = runtime
                .list_remote_external_chats(&providers, workspace.root_path.clone())
                .await;

            merge_remote_external_chats(current_candidates, remote, &db.lock(), &workspace)
        });

        cx.spawn(async move |cx| {
            if let Ok(merged) = tokio_task.await {
                on_result(merged, cx);
            }
        })
        .detach();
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
        spawn_bg(
            cx,
            move || {
                preview_external_chat_file(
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
        let db = Arc::clone(&self.inner.db);
        let blobs = Arc::clone(&self.inner.blobs);

        spawn_bg(
            cx,
            move || {
                import_external_chat_into_db(&db.lock(), &blobs, &workspace, &provider, &candidate)
                    .map_err(|err| err.to_string())
            },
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
        let db = Arc::clone(&self.inner.db);
        let blobs = Arc::clone(&self.inner.blobs);

        spawn_bg(
            cx,
            move || {
                let mut records = Vec::new();
                let mut batch = ExternalChatBatchImportOutcome::default();

                for (provider, candidate) in items {
                    let result = import_external_chat_into_db(
                        &db.lock(),
                        &blobs,
                        &workspace,
                        &provider,
                        &candidate,
                    );

                    match result {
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
                                external_chat_id: candidate.external_chat_id,
                                title: candidate.title,
                                error: err.to_string(),
                            });
                        }
                    }
                }

                (records, batch)
            },
            move |(records, batch), cx| on_result(records, batch, cx),
        );
    }

    /// Returns the number of deleted external session tombstones recorded in SQLite.
    pub fn deleted_tombstone_count(&self) -> u64 {
        self.inner.db.lock().count_deleted_tombstones().unwrap_or(0)
    }

    fn is_chat_starting_or_locally_active(&self, chat_id: &ChatId, check_now: u64) -> bool {
        let starting = self
            .inner
            .chat_start_locks
            .lock()
            .get(chat_id)
            .is_some_and(|lock| lock.try_lock().is_err());

        if starting {
            return true;
        }

        self.runtime()
            .is_some_and(|rt| rt.is_chat_locally_active(chat_id, check_now))
    }

    /// Checks external disk change status for the given chat IDs off the UI thread.
    pub fn check_external_sync_for_chats(
        &self,
        chat_ids: Vec<ChatId>,
        cx: &mut App,
        on_result: impl FnOnce(Vec<ExternalChatSyncStatus>, &mut AsyncApp) + 'static,
    ) {
        let db = Arc::clone(&self.inner.db);
        let bridge = self.clone();

        spawn_bg(
            cx,
            move || {
                let check_now = now_ms();

                let records: Vec<ChatRecord> = {
                    let guard = db.lock();

                    chat_ids
                        .into_iter()
                        .filter_map(|chat_id| guard.get_chat(&chat_id).ok().flatten())
                        .filter(|record| record.backend_meta.external_import.is_some())
                        .collect()
                };

                records
                    .iter()
                    .map(|record| {
                        if bridge.is_chat_starting_or_locally_active(&record.chat_id, check_now) {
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
        let runtime = Arc::clone(&self.inner.runtime);

        let mcp_servers = self
            .inner
            .db
            .lock()
            .list_mcp_servers(&self.inner.cipher)
            .unwrap_or_default();

        spawn_tokio_result(
            cx,
            "Reload task failed",
            async move {
                runtime
                    .reload_external_chat(&chat_id, provider, mcp_servers)
                    .await
                    .map_err(|err| err.to_string())
            },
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
        let db = Arc::clone(&self.inner.db);

        spawn_bg(
            cx,
            move || dismiss_chat_external_sync(&db.lock(), &chat_id).map_err(|err| err.to_string()),
            on_result,
        );
    }
}
