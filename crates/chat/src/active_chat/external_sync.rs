//! External session file watermark tracking, local-write suppression, and delayed sync follow-ups.

use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use gpui_tokio::spawn_blocking;
use nmd_base::id::ChatId;
use nmd_protocol::chat::ChatBackendMeta;
use nmd_storage::Database;
use tokio::sync::oneshot;
use tokio::time::{Sleep, sleep};

use super::supervisor::{InternalEvent, SessionSupervisor};
use crate::external_sessions::jsonl::{FileWatermark, read_file_watermark};
use crate::external_sessions::{
    EXTERNAL_WATERMARK_FOLLOWUP_MS, EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
    refresh_chat_sync_watermark, refresh_chat_sync_watermark_if_changed,
};

#[derive(Clone, Copy)]
pub(super) enum WatermarkStage {
    Primary,
    Secondary,
    Tertiary,
}

pub(super) struct WatermarkFollowup {
    pub(super) stage: WatermarkStage,
    pub(super) timer: Pin<Box<Sleep>>,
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

pub(super) async fn read_external_disk_watermark(
    db: &Database,
    chat_id: &ChatId,
) -> Option<FileWatermark> {
    let chat_id = chat_id.clone();

    let file_path = db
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

impl SessionSupervisor {
    pub(super) fn should_sync_external_watermark(&self) -> bool {
        self.checkpoint.external_sync_monitoring && self.checkpoint.allow_local_watermark_sync
    }

    pub(super) fn schedule_external_watermark(&mut self) {
        if !self.should_sync_external_watermark() {
            self.cancel_external_watermark();
            return;
        }

        self.watermark_followup = Some(WatermarkFollowup {
            stage: WatermarkStage::Primary,
            timer: Box::pin(sleep(Duration::from_millis(EXTERNAL_WATERMARK_FOLLOWUP_MS))),
        });
    }

    pub(super) fn cancel_external_watermark(&mut self) {
        self.watermark_followup = None;
    }

    pub(super) fn handle_watermark_timer_fired(&mut self, followup: WatermarkFollowup) {
        if !self.should_sync_external_watermark() {
            return;
        }

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let internal_tx = self.internal_tx.clone();
        let stage = followup.stage;

        tokio::spawn(async move {
            let changed = refresh_chat_sync_watermark_if_changed(&db, &chat_id, false)
                .await
                .unwrap_or(false);
            let _ = internal_tx.send(InternalEvent::WatermarkFollowupChecked { stage, changed });
        });
    }

    pub(super) fn handle_watermark_followup_checked(
        &mut self,
        stage: WatermarkStage,
        changed: bool,
    ) {
        if changed {
            self.note_local_external_activity();
        }

        if !self.should_sync_external_watermark() {
            return;
        }

        let next_stage = match stage {
            WatermarkStage::Primary => Some(WatermarkStage::Secondary),
            WatermarkStage::Secondary if changed => Some(WatermarkStage::Tertiary),
            WatermarkStage::Secondary | WatermarkStage::Tertiary => None,
        };

        if let Some(stage) = next_stage {
            self.watermark_followup = Some(WatermarkFollowup {
                stage,
                timer: Box::pin(sleep(Duration::from_millis(
                    EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
                ))),
            });
        }
    }

    pub(super) fn handle_record_local_external_write(
        &mut self,
        force_enable_sync: bool,
        reply: oneshot::Sender<()>,
    ) {
        if force_enable_sync {
            self.checkpoint.allow_local_watermark_sync = true;
        }

        if !self.should_sync_external_watermark() {
            let _ = reply.send(());
            return;
        }

        self.note_local_external_activity();
        self.cancel_external_watermark();

        let db = self.db.clone();
        let chat_id = self.chat_id.clone();
        let internal_tx = self.internal_tx.clone();

        tokio::spawn(async move {
            let refreshed = refresh_chat_sync_watermark(&db, &chat_id, true)
                .await
                .unwrap_or(false);
            let _ =
                internal_tx.send(InternalEvent::LocalExternalWriteRecorded { refreshed, reply });
        });
    }
}
