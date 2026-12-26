pub use crate::database::{
    CoalesceKey, DEFAULT_BOT_AUTOMATION_RUNS_RETENTION, DEFAULT_BOT_MEMORY_HISTORY_RETENTION,
    Database, DbRead, DbWrite, RecapBackfillProgress, TemporaryWorkspacePurge,
    migrate_file_if_needed, normalize_workspace_path_key,
};
pub use crate::error::{DatabaseErrorType, StorageError};
pub use crate::migrations::CURRENT_SCHEMA_VERSION;
pub use crate::records::TranscriptStorageTarget;

pub mod blob_store;
pub mod error;
pub mod external_db;
pub mod html_render_store;
pub mod mcp;
pub mod preferences;
pub mod provider;
pub mod records;
pub mod secret_cipher;
pub mod theme;
pub mod theme_store;
pub mod utils;

mod cas;
mod database;
mod migrations;
mod recap_extract;
mod search_extract;
