//! Generic workspace path matching and scan-root override helpers for external session discovery.

pub use nmd_agent_core::harness::ParsedExternalSummary;
pub use nmd_platform::path::normalize_path_for_compare;

use std::collections::BTreeMap;
use std::path::PathBuf;

use nmd_base::path::{is_windows_drive_path, parse_file_uri_to_local_path};
use nmd_protocol::provider::HarnessType;
use nmd_storage::records::WorkspaceConfig;

/// Optional test/sandbox override mapping each [`HarnessType`] to explicit scan root directories.
#[derive(Clone, Debug, Default)]
pub struct ExternalScanRootsOverride {
    pub dirs_by_harness: BTreeMap<HarnessType, Vec<PathBuf>>,
}

impl ExternalScanRootsOverride {
    /// Creates an empty override map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers custom scan root directories for `ty`.
    pub fn with_roots(mut self, ty: HarnessType, dirs: Vec<PathBuf>) -> Self {
        self.dirs_by_harness.insert(ty, dirs);
        self
    }

    /// Returns overridden root directories for `ty` when configured.
    ///
    /// When at least one override is set on this struct, unmentioned harness types receive an
    /// empty slice so isolated tests do not scan host home directories unexpectedly.
    pub fn dirs_for(&self, ty: HarnessType) -> Option<&[PathBuf]> {
        if self.dirs_by_harness.is_empty() {
            return None;
        }

        Some(self.dirs_by_harness.get(&ty).map_or(&[], Vec::as_slice))
    }
}

/// Returns true when `candidate_cwd` matches `workspace.root_path` or any `additional_dirs`
/// (exact directory or nested subdirectory).
pub fn is_path_in_workspace(candidate_cwd: Option<&str>, workspace: &WorkspaceConfig) -> bool {
    let Some(raw) = candidate_cwd else {
        return false;
    };

    let candidate = normalize_path_for_compare(raw);

    if candidate.is_empty() {
        return false;
    }

    let mut roots = Vec::with_capacity(1 + workspace.additional_dirs.len());
    roots.push(workspace.root_path.as_str());

    for dir in &workspace.additional_dirs {
        roots.push(dir.as_str());
    }

    for root in roots {
        let base = normalize_path_for_compare(root);

        if base.is_empty() {
            continue;
        }
        if candidate == base {
            return true;
        }

        let prefix = if base.ends_with('/') {
            base
        } else {
            format!("{base}/")
        };

        if candidate.starts_with(&prefix) {
            return true;
        }
    }

    false
}

/// Converts a `file://` URI into a local filesystem path, handling Windows drive letters
/// and percent-encoded UTF-8 sequences.
pub fn file_uri_to_local_path(uri: &str) -> Option<String> {
    let decoded = parse_file_uri_to_local_path(uri)?;
    if cfg!(windows) && is_windows_drive_path(&decoded) {
        return Some(decoded.replace('/', "\\"));
    }
    Some(decoded)
}
