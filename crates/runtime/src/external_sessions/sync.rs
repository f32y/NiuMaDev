use std::path::Path;

use nmt_protocol::id::ChatId;
use nmt_protocol::workspace::{ExternalChatSyncState, ExternalChatSyncStatus};
use nmt_storage::database::SqliteDatabase;
use nmt_storage::error::StorageError;
use nmt_storage::records::{ChatRecord, ChatRecordPatch};

use super::jsonl::read_file_watermark;
use super::paths::now_ms;

/// Suppresses external change detection right after NiumaTerm writes to the same session.
pub const LOCAL_WRITE_SUPPRESSION_MS: u64 = 2_000;

/// Delay after a local turn finishes before refreshing the disk sync watermark.
pub const EXTERNAL_WATERMARK_FOLLOWUP_MS: u64 = 1_500;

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
pub fn refresh_chat_sync_watermark(
    db: &SqliteDatabase,
    chat_id: &ChatId,
    mark_local_write: bool,
) -> Result<bool, StorageError> {
    let Some(mut record) = db.get_chat(chat_id)? else {
        return Ok(false);
    };

    let Some(import_meta) = record.backend_meta.external_import.as_mut() else {
        return Ok(false);
    };

    if mark_local_write {
        import_meta.last_local_write_at_ms = Some(now_ms());
    }

    if let Some(file_path) = import_meta.file_path.as_deref()
        && let Some(disk) = read_file_watermark(Path::new(file_path))
    {
        import_meta.synced_mtime_ms = Some(disk.mtime_ms);
        import_meta.synced_size_bytes = Some(disk.size_bytes);
        import_meta.dismissed_mtime_ms = None;
        import_meta.dismissed_size_bytes = None;
    }

    db.update_chat(
        chat_id,
        &ChatRecordPatch {
            backend_meta: Some(record.backend_meta),
            ..ChatRecordPatch::default()
        },
    )?;

    Ok(true)
}

/// Records the current disk watermark as dismissed so the sync banner stays hidden
/// until the external log file is modified again.
pub fn dismiss_chat_external_sync(
    db: &SqliteDatabase,
    chat_id: &ChatId,
) -> Result<Option<ExternalChatSyncStatus>, StorageError> {
    let Some(mut record) = db.get_chat(chat_id)? else {
        return Ok(None);
    };

    let Some(import_meta) = record.backend_meta.external_import.as_mut() else {
        return Ok(Some(inspect_chat_external_sync(&record, now_ms())));
    };

    if let Some(file_path) = import_meta.file_path.as_deref()
        && let Some(disk) = read_file_watermark(Path::new(file_path))
    {
        import_meta.dismissed_mtime_ms = Some(disk.mtime_ms);
        import_meta.dismissed_size_bytes = Some(disk.size_bytes);
    }

    db.update_chat(
        chat_id,
        &ChatRecordPatch {
            backend_meta: Some(record.backend_meta.clone()),
            ..ChatRecordPatch::default()
        },
    )?;

    Ok(Some(inspect_chat_external_sync(&record, now_ms())))
}
