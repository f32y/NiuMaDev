//! External session file watermark tracking, local-write suppression, and delayed sync follow-ups.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use gpui_tokio::spawn_blocking;
use nmd_base::id::ChatId;
use nmd_protocol::chat::ChatBackendMeta;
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

/// Updates an imported chat's `external_import` watermark metadata after a local write and
/// returns `true` when the chat is backed by an external transcript file on disk.
pub(super) fn stamp_external_import_watermark(
    meta: &mut ChatBackendMeta,
    disk_watermark: Option<FileWatermark>,
    write_now_ms: u64,
) -> bool {
    let Some(import_meta) = meta.external_import.as_mut() else {
        return false;
    };

    import_meta.last_local_write_at_ms = Some(write_now_ms);

    if import_meta.file_path.is_none() {
        return false;
    }

    if let Some(disk) = disk_watermark {
        import_meta.synced_mtime_ms = Some(disk.mtime_ms);
        import_meta.synced_size_bytes = Some(disk.size_bytes);
        import_meta.dismissed_mtime_ms = None;
        import_meta.dismissed_size_bytes = None;
    }

    true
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

    pub(super) fn should_sync_external_watermark(&self) -> bool {
        self.is_external_sync_monitoring_enabled()
            && self
                .external_sync
                .allow_local_watermark_sync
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

        self.status_rx.borrow().busy_for_external_sync || self.supervisor_flags.is_active()
    }

    pub async fn record_local_external_write_and_followup(&self, force_enable_sync: bool) {
        if force_enable_sync {
            self.set_allow_local_external_watermark_sync(true);
        }

        if !self.should_sync_external_watermark() {
            return;
        }

        self.note_local_external_activity();
        self.cancel_external_watermark_followup();

        if refresh_chat_sync_watermark(&self.db, &self.chat_id, true)
            .await
            .unwrap_or(false)
        {
            self.schedule_external_watermark_followup(self.chat_id.clone());
        }
    }

    pub(super) fn cancel_external_watermark_followup(&self) {
        self.run_on_supervisor(|local| local.cancel_external_watermark());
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
        if !self.should_sync_external_watermark() {
            self.cancel_external_watermark_followup();
            return;
        }

        self.send_supervisor(SupervisorCmd::ScheduleExternalWatermark { chat_id });
    }
}
