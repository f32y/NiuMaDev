pub use external_mcp::{
    DiscoveredExternalMcp, ExternalMcpOrigin, McpImportConflictStrategy, McpImportReport,
    ParsedMcpImport, WORKSPACE_MCP_JSON_ORIGIN, discover_external_mcp_configs,
    discover_external_mcp_configs_with_env, extract_http_host_port, import_mcp_servers_into_db,
    normalize_mcp_key_value_entries, parse_mcp_config_json, resolve_effective_mcp_servers,
    sort_mcp_servers, validate_mcp_http_url,
};
pub use file_index::{
    DEFAULT_CACHE_TTL, DEFAULT_MAX_CACHED_WORKSPACES, DEFAULT_MAX_INDEX_ENTRIES,
    DEFAULT_MAX_INDEX_FILES, WorkspaceFileIndex, WorkspaceFileIndexOptions,
    WorkspaceFileSearchResult,
};
pub use git_branch::{
    GitBranchReader, ParsedGitHead, parse_git_head_content, read_git_branch_for_dir,
    resolve_git_dir,
};
pub use trust::{
    GENERIC_SENSITIVE_REPO_PATHS, MAX_APPROVED_SCRIPT_HASHES, MAX_INSPECTED_FILE_BYTES,
    MAX_PREVIEW_CHARS, ScannedRepoScripts, TrustWriteOutcome, WORKSPACE_PRETRUST_TARGET_KEY,
    WorkspaceTrustEnvOptions, approve_workspace_scripts_and_pre_trust,
    build_approved_repo_script_trust_record, collect_sensitive_repo_paths, compute_bundle_hash,
    harness_supports_workspace_trust, is_too_broad_to_pre_trust, is_unc_path,
    is_workspace_bundle_approved, list_approved_bundle_hashes, normalize_script_content,
    partition_workspace_trust_dirs, prepare_workspace_pre_trust, scan_workspace_repo_scripts,
    should_pre_trust_workspace, strip_windows_verbatim_prefix,
};

mod external_mcp;
mod file_index;
mod git_branch;
mod singleflight_cache;
mod trust;

use std::collections::HashMap;
use std::path::Path;

/// Builds bracketed display prefixes (`[leaf]` or disambiguated `[leaf#1]`, `[leaf#2]`)
/// for a workspace's `additional_dirs` slice in index order.
pub fn build_additional_dir_labels(dirs: &[String]) -> Vec<String> {
    let names: Vec<String> = dirs
        .iter()
        .map(|dir| {
            let trimmed = dir.trim().trim_end_matches(['/', '\\']);

            Path::new(trimmed)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(dir)
                .to_string()
        })
        .collect();

    let mut counts: HashMap<&str, usize> = HashMap::new();

    for name in &names {
        *counts.entry(name.as_str()).or_insert(0) += 1;
    }

    let mut seen: HashMap<&str, usize> = HashMap::new();

    names
        .iter()
        .map(|name| {
            if counts.get(name.as_str()).copied().unwrap_or(0) <= 1 {
                format!("[{name}]")
            } else {
                let next = seen.entry(name.as_str()).or_insert(0);
                *next += 1;
                format!("[{name}#{next}]")
            }
        })
        .collect()
}
