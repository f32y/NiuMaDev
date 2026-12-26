pub use nmd_agent_core::normalize_common::{
    extract_tool_input_text, extract_tool_locations, infer_tool_kind_and_title,
};
pub use nmd_agent_core::time::{parse_rfc3339_ms, parse_timestamp_ms};
pub use nmd_platform::path::normalize_path_for_compare;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use nmd_agent_core::antigravity_paths::resolve_antigravity_roots;
use nmd_agent_core::drivers::driver_for_kind;
use nmd_agent_core::provider_env::EffectiveProviderEnv;
use nmd_base::format::{collapse_whitespace_truncated, truncate_chars_ascii_ellipsis};
use nmd_base::id::{ExternalChatId, ProviderId};
use nmd_base::path::{is_windows_drive_path, parse_file_uri_to_local_path};
use nmd_platform::path::resolve_home_dir;
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::ExternalChatSource;
use nmd_storage::provider::{ProviderConfig, ProviderOptions};
use nmd_storage::records::WorkspaceConfig;

use super::jsonl::FileWatermark;

/// Summary extracted from a local external session file for caching and listing.
#[derive(Clone, Debug)]
pub struct ParsedExternalSummary {
    pub source: ExternalChatSource,
    pub provider_type: ProviderType,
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

/// Disk root directory discovered from default paths or provider-specific config overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedScanRoot {
    pub path: PathBuf,
    pub provider_ids: Vec<ProviderId>,
}

/// Optional test/sandbox override for user home directories during external session scans.
#[derive(Clone, Debug, Default)]
pub struct ExternalScanRootsOverride {
    pub claude_dirs: Option<Vec<PathBuf>>,
    pub codex_dirs: Option<Vec<PathBuf>>,
    pub antigravity_dirs: Option<Vec<PathBuf>>,
}

pub fn default_home_dir() -> Option<PathBuf> {
    resolve_home_dir()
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

fn provider_env_value<'a>(provider: &'a ProviderConfig, key: &str) -> Option<&'a str> {
    EffectiveProviderEnv::resolve_env_value_in_layers(&[&provider.env], key)
}

fn push_root(
    map: &mut HashMap<String, usize>,
    roots: &mut Vec<ResolvedScanRoot>,
    path: PathBuf,
    provider_id: Option<&ProviderId>,
) {
    let key = normalize_path_for_compare(&path.to_string_lossy());

    if key.is_empty() {
        return;
    }
    if let Some(&existing_idx) = map.get(&key) {
        if let Some(pid) = provider_id
            && !roots[existing_idx].provider_ids.contains(pid)
        {
            roots[existing_idx].provider_ids.push(pid.clone());
        }

        return;
    }

    let mut provider_ids = Vec::new();

    if let Some(pid) = provider_id {
        provider_ids.push(pid.clone());
    }

    map.insert(key, roots.len());

    roots.push(ResolvedScanRoot { path, provider_ids });
}

fn resolve_provider_scan_roots(
    kind: ProviderType,
    providers: &[ProviderConfig],
    custom_override: Option<&[PathBuf]>,
) -> Vec<ResolvedScanRoot> {
    if let Some(custom) = custom_override {
        return custom
            .iter()
            .cloned()
            .map(|path| ResolvedScanRoot {
                path,
                provider_ids: providers
                    .iter()
                    .filter(|p| p.ty() == kind)
                    .map(|p| p.id.clone())
                    .collect(),
            })
            .collect();
    }

    let driver = driver_for_kind(kind);
    let default_dir = driver.resolve_default_home_dir();
    let mut map = HashMap::new();
    let mut roots = Vec::new();

    for provider in providers {
        if provider.ty() == kind
            && let Some(dir) = driver.resolve_provider_home_dir(provider, default_dir.as_deref())
        {
            push_root(&mut map, &mut roots, dir, Some(&provider.id));
        }
    }

    if let Some(dir) = default_dir {
        push_root(&mut map, &mut roots, dir, None);
    }

    roots
}

/// Resolves all unique Claude Code configuration directories across configured providers
/// and default environment locations.
pub fn resolve_claude_scan_roots(
    providers: &[ProviderConfig],
    overrides: Option<&ExternalScanRootsOverride>,
) -> Vec<ResolvedScanRoot> {
    resolve_provider_scan_roots(
        ProviderType::Claude,
        providers,
        overrides.and_then(|o| o.claude_dirs.as_deref()),
    )
}

/// Resolves all unique Codex home directories across configured providers and defaults.
pub fn resolve_codex_scan_roots(
    providers: &[ProviderConfig],
    overrides: Option<&ExternalScanRootsOverride>,
) -> Vec<ResolvedScanRoot> {
    resolve_provider_scan_roots(
        ProviderType::Codex,
        providers,
        overrides.and_then(|o| o.codex_dirs.as_deref()),
    )
}

/// Resolves all unique Antigravity CLI and Desktop state directories across configured providers
/// and default environment locations.
pub fn resolve_antigravity_scan_roots(
    providers: &[ProviderConfig],
    overrides: Option<&ExternalScanRootsOverride>,
) -> Vec<ResolvedScanRoot> {
    if let Some(custom) = overrides.and_then(|o| o.antigravity_dirs.as_ref()) {
        return custom
            .iter()
            .cloned()
            .map(|path| ResolvedScanRoot {
                path,
                provider_ids: providers
                    .iter()
                    .filter(|p| matches!(p.options, ProviderOptions::Antigravity(_)))
                    .map(|p| p.id.clone())
                    .collect(),
            })
            .collect();
    }

    let mut map = HashMap::new();
    let mut roots = Vec::new();

    for provider in providers {
        if matches!(provider.options, ProviderOptions::Antigravity(_)) {
            let mut env_overrides = BTreeMap::new();

            for key in [
                "AG_HOME",
                "ANTIGRAVITY_HOME",
                "HOME",
                "USERPROFILE",
                "HOMEDRIVE",
                "HOMEPATH",
            ] {
                if let Some(val) = provider_env_value(provider, key) {
                    env_overrides.insert(key.to_string(), val.to_string());
                }
            }

            for root in resolve_antigravity_roots(&env_overrides) {
                push_root(&mut map, &mut roots, root, Some(&provider.id));
            }
        }
    }

    for root in resolve_antigravity_roots(&BTreeMap::new()) {
        push_root(&mut map, &mut roots, root, None);
    }

    roots
}

/// Collapses whitespace into a single line and truncates to `max_chars` characters.
pub fn single_line_truncate(raw: &str, max_chars: usize) -> String {
    collapse_whitespace_truncated(raw, max_chars)
}

/// Truncates text to at most `max_chars` Unicode scalar values, preserving valid UTF-8 boundaries.
pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    truncate_chars_ascii_ellipsis(raw, max_chars)
}

/// Returns the filename stem of `path` as a fallback identifier.
pub fn file_stem_lossy(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use nmd_storage::provider::{AntigravityProviderOptions, ProviderEnvVar};

    use super::*;

    #[test]
    fn resolve_antigravity_scan_roots_honors_ag_home_and_antigravity_home() {
        let mut provider = ProviderConfig::test("p-ag", "Antigravity", ProviderType::Antigravity);
        provider.options = ProviderOptions::Antigravity(AntigravityProviderOptions::default());

        provider.env = vec![
            ProviderEnvVar {
                id: "e1".to_string(),
                name: "AG_HOME".to_string(),
                value: "/custom/ag-home".to_string(),
                enabled: true,
                sensitive: false,
                unset: None,
                redacted: None,
            },
            ProviderEnvVar {
                id: "e2".to_string(),
                name: "ANTIGRAVITY_HOME".to_string(),
                value: "/custom/antigravity-home".to_string(),
                enabled: true,
                sensitive: false,
                unset: None,
                redacted: None,
            },
        ];

        let roots = resolve_antigravity_scan_roots(&[provider], None);
        assert!(roots.iter().any(|r| {
            r.path == Path::new("/custom/ag-home")
                && r.provider_ids.contains(&ProviderId::from("p-ag"))
        }));
        assert!(roots.iter().any(|r| {
            r.path == Path::new("/custom/antigravity-home")
                && r.provider_ids.contains(&ProviderId::from("p-ag"))
        }));
    }
}
