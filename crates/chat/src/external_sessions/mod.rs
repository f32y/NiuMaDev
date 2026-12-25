pub use jsonl::read_file_watermark;
pub use paths::{
    ExternalScanRootsOverride, ResolvedScanRoot, file_uri_to_local_path, is_path_in_workspace,
    normalize_path_for_compare,
};
pub use service::{
    DEFAULT_MAX_FILES_PER_SOURCE, DEFAULT_PREVIEW_MAX_MESSAGES, DiscoveredRemoteChat,
    ExternalScanCacheUpdates, ExternalScanDbSnapshot, MAX_PREVIEW_MESSAGES,
    PreparedExternalChatImport, commit_external_scan_cache_updates, commit_prepared_external_chat,
    hydrate_external_chat_file, import_external_chat, load_external_scan_db_snapshot,
    merge_remote_external_chats, prepare_external_chat_import, preview_external_chat_file,
    resolve_resume_cwd, run_parallel_external_disk_scan, scan_external_chats_on_disk,
};
pub use sync::{
    EXTERNAL_WATERMARK_FOLLOWUP_MS, EXTERNAL_WATERMARK_SECONDARY_FOLLOWUP_MS,
    LOCAL_WRITE_SUPPRESSION_MS, build_local_activity_sync_status, dismiss_chat_external_sync,
    inspect_chat_external_sync, refresh_chat_sync_watermark,
    refresh_chat_sync_watermark_if_changed,
};

pub(crate) mod antigravity;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod images;
pub(crate) mod jsonl;
pub(crate) mod paths;
pub(crate) mod replay;
pub(crate) mod service;
pub(crate) mod sync;

#[cfg(test)]
mod tests;
