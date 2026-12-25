//! External session file watermark tracking, local-write suppression, and delayed sync follow-ups.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use gpui_tokio::spawn_blocking;
use nmd_base::id::ChatId;
use tokio::runtime::Handle as TokioHandle;

use super::ActiveChat;
use super::supervisor::{SupervisorBoot, SupervisorCmd};
use crate::external_sessions::jsonl::{FileWatermark, read_file_watermark};
use crate::external_sessions::{LOCAL_WRITE_SUPPRESSION_MS, refresh_chat_sync_watermark};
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

        if self.status_rx.borrow().busy_for_external_sync {
            return true;
        }

        self.supervisor_flags.is_active()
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

        self.schedule_external_watermark_followup(self.chat_id.clone());
    }

    pub(super) fn cancel_external_watermark_followup(&self) {
        self.send_supervisor(SupervisorCmd::CancelExternalWatermark);
    }

    pub(crate) fn set_tokio_handle(&self, handle: Option<TokioHandle>) {
        if let Some(handle) = handle {
            SupervisorBoot::set_handle(&self.supervisor_boot, handle);
        }
    }

    pub(crate) fn claim_host_observer_slot(&self) -> bool {
        !self.host_observer_attached.swap(true, Ordering::AcqRel)
    }

    pub(super) fn resolve_tokio_handle(&self) -> Option<TokioHandle> {
        SupervisorBoot::ensure_started(&self.supervisor_boot)
    }

    pub(super) fn schedule_external_watermark_followup(&self, chat_id: ChatId) {
        if !self.is_external_sync_monitoring_enabled()
            || !self
                .external_sync
                .allow_local_watermark_sync
                .load(Ordering::Relaxed)
        {
            self.cancel_external_watermark_followup();
            return;
        }

        self.send_supervisor(SupervisorCmd::ScheduleExternalWatermark { chat_id });
    }
}
