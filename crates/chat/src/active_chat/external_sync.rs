//! External session file watermark tracking, local-write suppression, and delayed sync follow-ups.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use nmd_base::id::ChatId;
use nmd_platform::blocking::spawn_blocking;
use tokio::runtime::Handle as TokioHandle;
use tokio::time::sleep;

use super::ActiveChat;
use crate::external_sessions::jsonl::{FileWatermark, read_file_watermark};
use crate::external_sessions::{
    EXTERNAL_WATERMARK_FOLLOWUP_MS, EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
    LOCAL_WRITE_SUPPRESSION_MS, refresh_chat_sync_watermark,
    refresh_chat_sync_watermark_if_changed,
};
use crate::time::now_ms;

pub(super) struct ExternalSyncState {
    pub(super) last_local_activity_ms: AtomicU64,
    pub(super) allow_local_watermark_sync: AtomicBool,
    pub(super) monitoring_enabled: AtomicBool,
}

impl ExternalSyncState {
    pub(super) fn new() -> Self {
        Self {
            last_local_activity_ms: AtomicU64::new(0),
            allow_local_watermark_sync: AtomicBool::new(true),
            monitoring_enabled: AtomicBool::new(false),
        }
    }
}

impl ActiveChat {
    pub fn set_allow_local_external_watermark_sync(&self, allow: bool) {
        self.external_sync
            .allow_local_watermark_sync
            .store(allow, Ordering::Relaxed);
    }

    pub fn set_external_sync_monitoring_enabled(&self, enabled: bool) {
        self.external_sync
            .monitoring_enabled
            .store(enabled, Ordering::Relaxed);

        if !enabled {
            self.cancel_external_watermark_followup();
        }
    }

    pub(crate) fn is_external_sync_monitoring_enabled(&self) -> bool {
        self.external_sync
            .monitoring_enabled
            .load(Ordering::Relaxed)
    }

    pub(super) async fn read_external_disk_watermark(&self) -> Option<FileWatermark> {
        let chat_id = self.chat_id.clone();

        let file_path = self
            .db
            .read(move |db| {
                Ok(db
                    .get_chat(&chat_id)?
                    .and_then(|record| record.backend_meta.external_import)
                    .and_then(|meta| meta.file_path))
            })
            .await
            .ok()
            .flatten()?;

        let path_buf = PathBuf::from(file_path);

        spawn_blocking(move || read_file_watermark(&path_buf))
            .await
            .unwrap_or(None)
    }

    pub fn note_local_external_activity(&self) {
        self.external_sync
            .last_local_activity_ms
            .store(now_ms(), Ordering::Relaxed);
    }

    /// Returns `true` while this live chat is actively running, settling background work, or
    /// within the short post-write suppression window so local harness disk writes do not look
    /// like external edits.
    pub fn is_likely_local_external_write(&self, check_now_ms: u64) -> bool {
        let last_activity = self
            .external_sync
            .last_local_activity_ms
            .load(Ordering::Relaxed);

        if last_activity > 0
            && check_now_ms.saturating_sub(last_activity) <= LOCAL_WRITE_SUPPRESSION_MS
        {
            return true;
        }

        let live_busy = {
            let core = self.core.lock();

            core.client.is_some()
                && (core.publisher.slots().phase.is_working()
                    || core.turn_in_flight
                    || core.waiting_for_background_work
                    || core.has_awaited_background_work()
                    || core.publisher.has_in_progress_tool_calls()
                    || core.has_pending_interactions()
                    || core.subagents.has_active())
        };

        if live_busy {
            return true;
        }

        let tasks = self.tasks.lock();

        tasks
            .turn
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
            || tasks
                .reactive_settle
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
    }

    pub async fn record_local_external_write_and_followup(&self, force_enable_sync: bool) {
        if force_enable_sync {
            self.external_sync
                .allow_local_watermark_sync
                .store(true, Ordering::Relaxed);
        }

        if !self.is_external_sync_monitoring_enabled()
            || !self
                .external_sync
                .allow_local_watermark_sync
                .load(Ordering::Relaxed)
        {
            return;
        }

        self.note_local_external_activity();
        self.cancel_external_watermark_followup();

        if !refresh_chat_sync_watermark(&self.db, &self.chat_id, true)
            .await
            .unwrap_or(false)
        {
            return;
        }

        let Some(handle) = self.resolve_tokio_handle() else {
            return;
        };

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let sync_state = Arc::clone(&self.external_sync);

        let task = handle.spawn(async move {
            run_external_watermark_followup_loop(db, chat_id, sync_state).await;
        });

        self.tasks.lock().external_watermark = Some(task);
    }

    pub(super) fn cancel_external_watermark_followup(&self) {
        if let Some(handle) = self.tasks.lock().external_watermark.take() {
            handle.abort();
        }
    }

    pub(crate) fn set_tokio_handle(&self, handle: Option<TokioHandle>) {
        if let Some(handle) = handle {
            *self.tokio_handle.lock() = Some(handle);
        }
    }

    pub(crate) fn claim_host_observer_slot(&self) -> bool {
        !self.host_observer_attached.swap(true, Ordering::AcqRel)
    }

    pub(super) fn resolve_tokio_handle(&self) -> Option<TokioHandle> {
        TokioHandle::try_current()
            .ok()
            .or_else(|| self.tokio_handle.lock().clone())
    }

    pub(super) fn schedule_external_watermark_followup(&self, chat_id: ChatId) {
        self.cancel_external_watermark_followup();

        if !self.is_external_sync_monitoring_enabled()
            || !self
                .external_sync
                .allow_local_watermark_sync
                .load(Ordering::Relaxed)
        {
            return;
        }

        let Some(handle) = self.resolve_tokio_handle() else {
            return;
        };

        let followup_db = self.db.clone();
        let sync_state = Arc::clone(&self.external_sync);

        let task = handle.spawn(async move {
            run_external_watermark_followup_loop(followup_db, chat_id, sync_state).await;
        });

        self.tasks.lock().external_watermark = Some(task);
    }
}

async fn run_external_watermark_followup_loop(
    followup_db: nmd_storage::Database,
    chat_id: ChatId,
    sync_state: Arc<ExternalSyncState>,
) {
    sleep(Duration::from_millis(EXTERNAL_WATERMARK_FOLLOWUP_MS)).await;

    if !sync_state.monitoring_enabled.load(Ordering::Relaxed)
        || !sync_state
            .allow_local_watermark_sync
            .load(Ordering::Relaxed)
    {
        return;
    }

    if refresh_chat_sync_watermark_if_changed(&followup_db, &chat_id, false)
        .await
        .unwrap_or(false)
    {
        sync_state
            .last_local_activity_ms
            .store(now_ms(), Ordering::Relaxed);
    }

    sleep(Duration::from_millis(
        EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
    ))
    .await;

    if !sync_state.monitoring_enabled.load(Ordering::Relaxed)
        || !sync_state
            .allow_local_watermark_sync
            .load(Ordering::Relaxed)
    {
        return;
    }

    let second_changed = refresh_chat_sync_watermark_if_changed(&followup_db, &chat_id, false)
        .await
        .unwrap_or(false);

    if second_changed {
        sync_state
            .last_local_activity_ms
            .store(now_ms(), Ordering::Relaxed);

        sleep(Duration::from_millis(
            EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
        ))
        .await;

        if sync_state.monitoring_enabled.load(Ordering::Relaxed)
            && sync_state
                .allow_local_watermark_sync
                .load(Ordering::Relaxed)
            && refresh_chat_sync_watermark_if_changed(&followup_db, &chat_id, false)
                .await
                .unwrap_or(false)
        {
            sync_state
                .last_local_activity_ms
                .store(now_ms(), Ordering::Relaxed);
        }
    }
}
