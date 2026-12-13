use std::path::{Path, PathBuf};

use nmd_protocol::id::ChatId;
use nmd_protocol::workspace::{ExternalChatSyncState, ExternalChatSyncStatus};
use nmd_storage::records::{ChatRecord, ChatRecordPatch};
use nmd_storage::{Database, StorageError};

use super::jsonl::read_file_watermark;
use crate::time::now_ms;

/// Suppresses external change detection right after NiuMaDev writes to the same session.
pub const LOCAL_WRITE_SUPPRESSION_MS: u64 = 5_000;

/// Initial delay after a local write finishes before refreshing the disk sync watermark.
pub const EXTERNAL_WATERMARK_FOLLOWUP_MS: u64 = 1_500;

/// Secondary follow-up delay to absorb slower asynchronous CLI log flushes.
pub const EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS: u64 = 3_000;

/// Builds an `UpToDate` status for an imported chat whose log file is actively managed by a
/// live NiuMaDev session.
pub fn build_local_activity_sync_status(record: &ChatRecord) -> ExternalChatSyncStatus {
    let Some(import_meta) = record.backend_meta.external_import.as_ref() else {
        return ExternalChatSyncStatus {
            chat_id: record.chat_id.clone(),
            imported: false,
            source: None,
            file_path: None,
            status: ExternalChatSyncState::NotImported,
            current_mtime_ms: None,
            current_size_bytes: None,
            synced_mtime_ms: None,
            synced_size_bytes: None,
            size_delta_bytes: None,
        };
    };

    ExternalChatSyncStatus {
        chat_id: record.chat_id.clone(),
        imported: true,
        source: Some(import_meta.source),
        file_path: import_meta.file_path.clone(),
        status: ExternalChatSyncState::UpToDate,
        current_mtime_ms: import_meta.synced_mtime_ms,
        current_size_bytes: import_meta.synced_size_bytes,
        synced_mtime_ms: import_meta.synced_mtime_ms,
        synced_size_bytes: import_meta.synced_size_bytes,
        size_delta_bytes: Some(0),
    }
}

/// Evaluates whether an imported chat's underlying external log file changed on disk.
pub fn inspect_chat_external_sync(
    record: &ChatRecord,
    check_now_ms: u64,
) -> ExternalChatSyncStatus {
    let Some(import_meta) = record.backend_meta.external_import.as_ref() else {
        return ExternalChatSyncStatus {
            chat_id: record.chat_id.clone(),
            imported: false,
            source: None,
            file_path: None,
            status: ExternalChatSyncState::NotImported,
            current_mtime_ms: None,
            current_size_bytes: None,
            synced_mtime_ms: None,
            synced_size_bytes: None,
            size_delta_bytes: None,
        };
    };

    let Some(file_path) = import_meta.file_path.as_deref() else {
        return ExternalChatSyncStatus {
            chat_id: record.chat_id.clone(),
            imported: true,
            source: Some(import_meta.source),
            file_path: None,
            status: ExternalChatSyncState::Unavailable,
            current_mtime_ms: None,
            current_size_bytes: None,
            synced_mtime_ms: import_meta.synced_mtime_ms,
            synced_size_bytes: import_meta.synced_size_bytes,
            size_delta_bytes: None,
        };
    };

    let Some(disk) = read_file_watermark(Path::new(file_path)) else {
        return ExternalChatSyncStatus {
            chat_id: record.chat_id.clone(),
            imported: true,
            source: Some(import_meta.source),
            file_path: Some(file_path.to_string()),
            status: ExternalChatSyncState::MissingSource,
            current_mtime_ms: None,
            current_size_bytes: None,
            synced_mtime_ms: import_meta.synced_mtime_ms,
            synced_size_bytes: import_meta.synced_size_bytes,
            size_delta_bytes: None,
        };
    };

    let within_local_suppression = import_meta
        .last_local_write_at_ms
        .is_some_and(|written| check_now_ms.saturating_sub(written) <= LOCAL_WRITE_SUPPRESSION_MS);

    let matches_dismissed = import_meta.dismissed_mtime_ms == Some(disk.mtime_ms)
        && import_meta.dismissed_size_bytes == Some(disk.size_bytes);

    let size_delta_bytes = import_meta
        .synced_size_bytes
        .map(|synced| disk.size_bytes as i64 - synced as i64);

    let is_modified = if within_local_suppression || matches_dismissed {
        false
    } else if let (Some(synced_mtime), Some(synced_size)) =
        (import_meta.synced_mtime_ms, import_meta.synced_size_bytes)
    {
        disk.mtime_ms != synced_mtime || disk.size_bytes != synced_size
    } else {
        disk.mtime_ms
            > record
                .updated_at_ms
                .saturating_add(LOCAL_WRITE_SUPPRESSION_MS)
    };

    ExternalChatSyncStatus {
        chat_id: record.chat_id.clone(),
        imported: true,
        source: Some(import_meta.source),
        file_path: Some(file_path.to_string()),
        status: if is_modified {
            ExternalChatSyncState::Modified
        } else {
            ExternalChatSyncState::UpToDate
        },
        current_mtime_ms: Some(disk.mtime_ms),
        current_size_bytes: Some(disk.size_bytes),
        synced_mtime_ms: import_meta.synced_mtime_ms,
        synced_size_bytes: import_meta.synced_size_bytes,
        size_delta_bytes,
    }
}

/// Refreshes the persisted external file watermark after local writes or reload.
pub async fn refresh_chat_sync_watermark(
    db: &Database,
    chat_id: &ChatId,
    mark_local_write: bool,
) -> Result<bool, StorageError> {
    refresh_chat_sync_watermark_inner(db, chat_id, mark_local_write, false).await
}

/// Refreshes the persisted external file watermark only when disk metadata changed (or when
/// `mark_local_write` is set). Returns `true` when the disk file watermark advanced.
pub async fn refresh_chat_sync_watermark_if_changed(
    db: &Database,
    chat_id: &ChatId,
    mark_local_write: bool,
) -> Result<bool, StorageError> {
    refresh_chat_sync_watermark_inner(db, chat_id, mark_local_write, true).await
}

async fn refresh_chat_sync_watermark_inner(
    db: &Database,
    chat_id: &ChatId,
    mark_local_write: bool,
    only_when_disk_changed: bool,
) -> Result<bool, StorageError> {
    let chat_id_read = chat_id.clone();

    let Some(record) = db.read(move |db| db.get_chat(&chat_id_read)).await? else {
        return Ok(false);
    };

    let Some(import_meta) = record.backend_meta.external_import.as_ref() else {
        return Ok(false);
    };

    let disk = match import_meta.file_path.as_deref() {
        Some(file_path) => {
            let path = PathBuf::from(file_path);

            nmd_platform::blocking::spawn_blocking(move || read_file_watermark(&path))
                .await
                .unwrap_or(None)
        }
        None => None,
    };

    let disk_changed = disk.is_some_and(|wm| {
        import_meta.synced_mtime_ms != Some(wm.mtime_ms)
            || import_meta.synced_size_bytes != Some(wm.size_bytes)
    });

    if only_when_disk_changed && !disk_changed && !mark_local_write {
        return Ok(false);
    }

    let chat_id_write = chat_id.clone();

    let updated = db
        .write(move |db| {
            let Some(mut fresh) = db.read().get_chat(&chat_id_write)? else {
                return Ok(false);
            };

            let Some(meta) = fresh.backend_meta.external_import.as_mut() else {
                return Ok(false);
            };

            if mark_local_write || disk_changed {
                meta.last_local_write_at_ms = Some(now_ms());
            }

            if let Some(disk) = disk {
                meta.synced_mtime_ms = Some(disk.mtime_ms);
                meta.synced_size_bytes = Some(disk.size_bytes);
                meta.dismissed_mtime_ms = None;
                meta.dismissed_size_bytes = None;
            }

            db.update_chat(
                &chat_id_write,
                &ChatRecordPatch {
                    backend_meta: Some(fresh.backend_meta),
                    ..ChatRecordPatch::default()
                },
            )?;

            Ok(true)
        })
        .await?;

    if !updated {
        return Ok(false);
    }

    Ok(if only_when_disk_changed {
        disk_changed
    } else {
        true
    })
}

/// Records the current disk watermark as dismissed so the sync banner stays hidden
/// until the external log file is modified again.
pub async fn dismiss_chat_external_sync(
    db: &Database,
    chat_id: &ChatId,
) -> Result<Option<ExternalChatSyncStatus>, StorageError> {
    let chat_id_read = chat_id.clone();

    let Some(record) = db.read(move |db| db.get_chat(&chat_id_read)).await? else {
        return Ok(None);
    };

    let Some(import_meta) = record.backend_meta.external_import.as_ref() else {
        return Ok(Some(inspect_chat_external_sync(&record, now_ms())));
    };

    let disk = match import_meta.file_path.as_deref() {
        Some(file_path) => {
            let path = PathBuf::from(file_path);

            nmd_platform::blocking::spawn_blocking(move || read_file_watermark(&path))
                .await
                .unwrap_or(None)
        }
        None => None,
    };

    let chat_id_write = chat_id.clone();

    let updated = db
        .write(move |db| {
            let Some(mut fresh) = db.read().get_chat(&chat_id_write)? else {
                return Ok(None);
            };

            if let Some(meta) = fresh.backend_meta.external_import.as_mut()
                && let Some(disk) = disk
            {
                meta.dismissed_mtime_ms = Some(disk.mtime_ms);
                meta.dismissed_size_bytes = Some(disk.size_bytes);
            }

            db.update_chat(
                &chat_id_write,
                &ChatRecordPatch {
                    backend_meta: Some(fresh.backend_meta.clone()),
                    ..ChatRecordPatch::default()
                },
            )?;

            Ok(Some(fresh))
        })
        .await?;

    Ok(updated.map(|rec| inspect_chat_external_sync(&rec, now_ms())))
}
