//! Two-stage external session archive scanning, previewing, and full transcript loading interfaces.

use std::path::{Path, PathBuf};

use nmd_base::id::{ExternalChatId, ProviderId};
use nmd_protocol::chat::TranscriptItem;
use nmd_protocol::provider::HarnessType;
use nmd_protocol::workspace::{ExternalChatCandidate, ExternalChatPreview};
use nmd_storage::blob_store::BlobStore;
use nmd_storage::provider::ProviderConfig;

use crate::jsonl::FileWatermark;

/// Static capabilities describing how a harness exposes importable external sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HarnessArchiveSpec {
    pub source: HarnessType,
    pub display_name: &'static str,
    pub supports_disk_scan: bool,
    pub supports_remote_list: bool,
    pub requires_cwd_match: bool,
}

/// Summary extracted from a local external session file for SQLite watermark caching and listing.
#[derive(Clone, Debug)]
pub struct ParsedExternalSummary {
    pub source: HarnessType,
    pub provider_type: HarnessType,
    pub external_chat_id: ExternalChatId,
    pub file_path: String,
    pub watermark: FileWatermark,
    pub cwd: Option<String>,
    pub title: String,
    pub preview_snippet: Option<String>,
    pub model: Option<String>,
    pub git_branch: Option<String>,
    pub message_count: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub skipped: bool,
}

/// First-stage scan root produced by [`HarnessSessionArchive::discover_roots_blocking`].
///
/// The host external-session service reconciles `files()` against the SQLite watermark cache
/// and dispatches only cache-miss files to [`Self::parse_summary_blocking`] on the shared
/// longest-processing-time worker pool.
pub trait PreparedArchiveRoot: Send + Sync {
    /// Configured provider IDs associated with this scan root.
    fn provider_ids(&self) -> &[ProviderId];

    /// Candidate session log files and their current filesystem watermarks.
    fn files(&self) -> &[(PathBuf, FileWatermark)];

    /// Summaries synthesized from sidecar metadata stores without a backing log file on disk.
    fn synthetic_summaries(&self) -> &[ParsedExternalSummary] {
        &[]
    }

    /// Refreshes title or cwd fields on a SQLite cache hit using latest sidecar index metadata.
    fn enrich_cached(&self, _path: &Path, _summary: &mut ParsedExternalSummary) -> bool {
        false
    }

    /// Parses one cache-miss session log file into a summary on a blocking worker thread.
    fn parse_summary_blocking(
        &self,
        path: &Path,
        watermark: FileWatermark,
    ) -> Option<ParsedExternalSummary>;
}

/// Optional external session archive discovery, preview, and full transcript loading interface.
///
/// All `_blocking` methods perform filesystem or SQLite I/O and must run off the UI thread.
pub trait HarnessSessionArchive: Send + Sync {
    /// Returns static source metadata governing disk scan, remote listing, and CWD filtering.
    fn archive_spec(&self) -> HarnessArchiveSpec;

    /// Discovers local archive roots and candidate log files bounded to `max_files`.
    fn discover_roots_blocking(
        &self,
        providers: &[ProviderConfig],
        overrides: Option<&[PathBuf]>,
        max_files: usize,
    ) -> Vec<Box<dyn PreparedArchiveRoot>>;

    /// Reads a bounded preview of an external session candidate for the import modal.
    fn preview_file_blocking(
        &self,
        candidate: &ExternalChatCandidate,
        max_messages: usize,
    ) -> Option<ExternalChatPreview>;

    /// Decodes the full transcript of an external session candidate into persisted items.
    fn load_full_file_blocking(
        &self,
        candidate: &ExternalChatCandidate,
        blobs: &BlobStore,
    ) -> Vec<TranscriptItem>;
}
