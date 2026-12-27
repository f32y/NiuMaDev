pub use nmd_agent_core::harness::TrustWriteOutcome;
pub use nmd_base::path::strip_windows_verbatim_prefix;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use nmd_agent_core::harness::{HarnessRegistry, HarnessWorkspaceIntegration};
use nmd_agent_core::provider_env::{get_env_value, remove_env_key, set_env_key};
use nmd_base::id::WorkspaceId;
use nmd_platform::path::{
    normalize_path_for_compare, resolve_home_dir, resolve_home_dir_from_lookup,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::trust::{
    InspectedRepoScriptFile, RepoScriptApprovalMode, RepoScriptFileDigest, RepoScriptFileStatus,
    WorkspaceTrustApproveResult, WorkspaceTrustDisabledReason, WorkspaceTrustPolicy,
    WorkspaceTrustPrepareResult,
};
use nmd_storage::records::{RepoScriptTrustRecord, WorkspaceConfig};
use nmd_storage::utils::sha256_hex;
use tracing::warn;

use super::build_additional_dir_labels;

pub const WORKSPACE_PRETRUST_TARGET_KEY: &str = "workspace-pretrust-scripts";
pub const MAX_APPROVED_SCRIPT_HASHES: usize = 20;
pub const MAX_INSPECTED_FILE_BYTES: usize = 256 * 1024;
pub const MAX_PREVIEW_CHARS: usize = 16_000;

/// Harness-agnostic repository-local config files inspected alongside harness-declared paths
/// before automatic folder trust is granted.
pub const GENERIC_SENSITIVE_REPO_PATHS: &[&str] = &[".mcp.json"];

#[derive(Clone, Debug)]
pub struct ScannedRepoScripts {
    pub bundle_hash: Option<String>,
    pub files: Vec<InspectedRepoScriptFile>,
}

#[derive(Clone, Debug, Default)]
pub struct WorkspaceTrustEnvOptions {
    pub agent_home: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
}

/// Returns whether the registered harness for `ty` supports native workspace pre-trust writes.
pub fn harness_supports_workspace_trust(harnesses: &HarnessRegistry, ty: ProviderType) -> bool {
    harnesses
        .get(ty)
        .and_then(|harness| harness.workspace())
        .is_some_and(HarnessWorkspaceIntegration::supports_trust)
}

/// Collects deduplicated repository-relative sensitive paths across generic MCP configs
/// and all registered harnesses.
pub fn collect_sensitive_repo_paths(harnesses: &HarnessRegistry) -> Vec<&'static str> {
    let mut paths: Vec<&'static str> = GENERIC_SENSITIVE_REPO_PATHS.to_vec();

    for path in harnesses.collect_sensitive_repo_paths() {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    paths
}

pub fn should_pre_trust_workspace(
    global_enabled: bool,
    policy: Option<WorkspaceTrustPolicy>,
) -> bool {
    global_enabled && policy != Some(WorkspaceTrustPolicy::AgentAsks)
}

/// Rejects filesystem roots, user home directories, and any ancestor of a home directory
/// so agents inheriting folder trust down the tree cannot silently trust the whole machine.
pub fn is_too_broad_to_pre_trust(folder_path: &str, home_paths: &[PathBuf]) -> bool {
    let raw_key = normalize_comparison_key(folder_path);

    if raw_key.is_empty() || is_filesystem_root(&raw_key) {
        return true;
    }

    let mut home_keys = HashSet::new();

    for home in home_paths {
        let home_str = home.to_string_lossy();

        if home_str.trim().is_empty() {
            continue;
        }

        for form in collect_path_forms(&home_str) {
            home_keys.insert(normalize_comparison_key(&form));
        }
    }

    for form in collect_path_forms(folder_path) {
        let key = normalize_comparison_key(&form);

        if key.is_empty() || is_filesystem_root(&key) {
            return true;
        }

        let prefix = if key.ends_with('/') {
            key.clone()
        } else {
            format!("{key}/")
        };

        for home_key in &home_keys {
            if home_key == &key || home_key.starts_with(&prefix) {
                return true;
            }
        }
    }

    false
}

pub fn partition_workspace_trust_dirs(
    dirs: &[String],
    home_paths: &[PathBuf],
) -> (Vec<String>, Vec<String>) {
    let mut seen = HashSet::new();
    let mut allowed = Vec::new();
    let mut skipped = Vec::new();

    for raw in dirs {
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            continue;
        }

        let dedup_key = normalize_comparison_key(trimmed);

        if !seen.insert(dedup_key) {
            continue;
        }

        if is_too_broad_to_pre_trust(trimmed, home_paths) {
            skipped.push(trimmed.to_string());
        } else {
            allowed.push(trimmed.to_string());
        }
    }

    (allowed, skipped)
}

pub fn normalize_script_content(content: &str) -> String {
    content.replace("\r\n", "\n").trim().to_string()
}

pub fn compute_bundle_hash(files: &[RepoScriptFileDigest]) -> Option<String> {
    if files.is_empty() {
        return None;
    }

    let mut sorted: Vec<&RepoScriptFileDigest> = files.iter().collect();
    sorted.sort_by(|a, b| a.display_path.cmp(&b.display_path));
    let canonical: Vec<[&str; 2]> = sorted
        .into_iter()
        .map(|entry| [entry.display_path.as_str(), entry.sha256.as_str()])
        .collect();
    let encoded = serde_json::to_string(&canonical).ok()?;
    Some(sha256_hex(encoded.as_bytes()))
}

pub fn scan_workspace_repo_scripts(
    harnesses: &HarnessRegistry,
    root_path: &str,
    additional_dirs: &[String],
    previous_record: Option<&RepoScriptTrustRecord>,
) -> ScannedRepoScripts {
    let sensitive_paths = collect_sensitive_repo_paths(harnesses);
    let mut previous_by_path: HashMap<&str, &str> = HashMap::new();

    if let Some(rec) = previous_record {
        for entry in &rec.approved_files {
            previous_by_path.insert(entry.display_path.as_str(), entry.sha256.as_str());
        }
    }

    let has_prior_approval = previous_record
        .is_some_and(|rec| rec.latest_hash.is_some() || !rec.approved_files.is_empty());
    let mut roots: Vec<(PathBuf, String)> = vec![(PathBuf::from(root_path), String::new())];
    let labels = build_additional_dir_labels(additional_dirs);

    for (dir, label) in additional_dirs.iter().zip(labels) {
        if !dir.trim().is_empty() {
            roots.push((PathBuf::from(dir), format!("{label}/")));
        }
    }

    let mut files = Vec::new();

    for (root_dir, prefix) in roots {
        // Avoid triggering synchronous SMB network I/O on Windows UNC paths during script scans.
        if is_unc_path(&root_dir.to_string_lossy()) {
            continue;
        }

        for rel_path in &sensitive_paths {
            let mut abs_path = root_dir.clone();

            for seg in rel_path.split('/') {
                abs_path.push(seg);
            }

            let Some((raw_content, byte_size, read_truncated)) =
                read_bounded_regular_file(&abs_path)
            else {
                continue;
            };

            let normalized = normalize_script_content(&raw_content);

            if normalized.is_empty() {
                continue;
            }

            let hash_input = if read_truncated {
                format!("{normalized}\n__nmt_oversized__:{byte_size}")
            } else {
                normalized
            };

            let sha256 = sha256_hex(hash_input.as_bytes());
            let display_path = format!("{prefix}{rel_path}");

            let status = if has_prior_approval {
                match previous_by_path.get(display_path.as_str()) {
                    None => RepoScriptFileStatus::New,
                    Some(&prev) if prev == sha256 => RepoScriptFileStatus::Unchanged,
                    Some(_) => RepoScriptFileStatus::Modified,
                }
            } else {
                RepoScriptFileStatus::New
            };

            let char_count = raw_content.chars().count();
            let preview_truncated = read_truncated || char_count > MAX_PREVIEW_CHARS;

            let preview_content = if char_count > MAX_PREVIEW_CHARS {
                raw_content.chars().take(MAX_PREVIEW_CHARS).collect()
            } else {
                raw_content
            };

            files.push(InspectedRepoScriptFile {
                display_path,
                absolute_path: abs_path.to_string_lossy().to_string(),
                sha256,
                status,
                content: preview_content,
                truncated: preview_truncated,
                byte_size,
            });
        }
    }

    files.sort_by(|a, b| a.display_path.cmp(&b.display_path));

    let digests: Vec<RepoScriptFileDigest> = files
        .iter()
        .map(|file| RepoScriptFileDigest {
            display_path: file.display_path.clone(),
            sha256: file.sha256.clone(),
        })
        .collect();

    ScannedRepoScripts {
        bundle_hash: compute_bundle_hash(&digests),
        files,
    }
}

pub fn list_approved_bundle_hashes(record: Option<&RepoScriptTrustRecord>) -> Vec<String> {
    let Some(rec) = record else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for candidate in rec.latest_hash.iter().chain(rec.previous_hashes.iter()) {
        if !candidate.is_empty() && candidate.len() <= 128 && seen.insert(candidate.clone()) {
            out.push(candidate.clone());
            if out.len() >= MAX_APPROVED_SCRIPT_HASHES {
                break;
            }
        }
    }

    out
}

pub fn is_workspace_bundle_approved(
    record: Option<&RepoScriptTrustRecord>,
    bundle_hash: Option<&str>,
) -> bool {
    let Some(hash) = bundle_hash else {
        return true;
    };
    let Some(rec) = record else {
        return false;
    };
    if rec.always_trust {
        return true;
    }

    list_approved_bundle_hashes(Some(rec))
        .iter()
        .any(|existing| existing == hash)
}

pub fn build_approved_repo_script_trust_record(
    existing: Option<&RepoScriptTrustRecord>,
    workspace_id: WorkspaceId,
    bundle_hash: String,
    mut files: Vec<RepoScriptFileDigest>,
    mode: RepoScriptApprovalMode,
    now_ms: u64,
) -> RepoScriptTrustRecord {
    let existing_hashes = list_approved_bundle_hashes(existing);

    let previous_hashes: Vec<String> = existing_hashes
        .into_iter()
        .filter(|h| h != &bundle_hash)
        .take(MAX_APPROVED_SCRIPT_HASHES.saturating_sub(1))
        .collect();

    files.sort_by(|a, b| a.display_path.cmp(&b.display_path));
    let always_trust =
        mode == RepoScriptApprovalMode::Always || existing.is_some_and(|rec| rec.always_trust);

    RepoScriptTrustRecord {
        workspace_id,
        target_key: WORKSPACE_PRETRUST_TARGET_KEY.to_string(),
        latest_hash: Some(bundle_hash),
        previous_hashes,
        always_trust,
        approved_files: files,
        approved_at_ms: now_ms,
        updated_at_ms: now_ms,
    }
}

/// Evaluates workspace pre-trust eligibility, scans repo-local scripts, and writes native
/// CLI trust entries when clean or already approved.
pub fn prepare_workspace_pre_trust(
    harnesses: &HarnessRegistry,
    workspace: &WorkspaceConfig,
    provider_kind: ProviderType,
    global_auto_pre_trust: bool,
    stored_trust: Option<&RepoScriptTrustRecord>,
    options: &WorkspaceTrustEnvOptions,
) -> WorkspaceTrustPrepareResult {
    if !global_auto_pre_trust {
        return WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::GlobalOff,
        };
    }
    if !should_pre_trust_workspace(global_auto_pre_trust, workspace.trust_policy) {
        return WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::WorkspaceAgentAsks,
        };
    }

    let Some(ws_integration) = harnesses
        .get(provider_kind)
        .and_then(|harness| harness.workspace())
        .filter(|integration| integration.supports_trust())
    else {
        return WorkspaceTrustPrepareResult::Disabled {
            reason: WorkspaceTrustDisabledReason::UnsupportedHarness,
        };
    };

    let home_paths = collect_local_home_paths(options);
    let mut all_dirs = vec![workspace.root_path.clone()];
    all_dirs.extend(workspace.additional_dirs.clone());
    let (allowed_dirs, skipped_dirs) = partition_workspace_trust_dirs(&all_dirs, &home_paths);

    if allowed_dirs.is_empty() {
        return WorkspaceTrustPrepareResult::TooBroad { skipped_dirs };
    }

    let scanned = scan_workspace_repo_scripts(
        harnesses,
        &workspace.root_path,
        &workspace.additional_dirs,
        stored_trust,
    );

    if let Some(ref bundle_hash) = scanned.bundle_hash
        && !is_workspace_bundle_approved(stored_trust, Some(bundle_hash))
    {
        let previously_approved = stored_trust
            .is_some_and(|rec| rec.latest_hash.is_some() || !rec.previous_hashes.is_empty());

        return WorkspaceTrustPrepareResult::NeedsApproval {
            workspace_id: workspace.id.clone(),
            workspace_name: workspace.name.clone(),
            backend_id: provider_kind.as_str().to_string(),
            target_dirs: allowed_dirs,
            skipped_dirs,
            bundle_hash: bundle_hash.clone(),
            previously_approved,
            files: scanned.files,
        };
    }

    let mut skipped_dirs = skipped_dirs;

    let pre_trusted_dirs = apply_workspace_trust_grants(
        ws_integration,
        provider_kind,
        allowed_dirs,
        options,
        &mut skipped_dirs,
    );

    WorkspaceTrustPrepareResult::Trusted {
        pre_trusted_dirs,
        skipped_dirs,
        bundle_hash: scanned.bundle_hash,
        file_count: scanned.files.len() as u64,
    }
}

/// Records the user's script approval and writes native CLI trust after re-verifying the
/// on-disk bundle hash (TOCTOU protection) unless `Always` was selected.
#[allow(clippy::too_many_arguments)]
pub fn approve_workspace_scripts_and_pre_trust<F>(
    harnesses: &HarnessRegistry,
    workspace: &WorkspaceConfig,
    provider_kind: Option<ProviderType>,
    global_auto_pre_trust: bool,
    existing_record: Option<&RepoScriptTrustRecord>,
    bundle_hash: String,
    files: Vec<RepoScriptFileDigest>,
    mode: RepoScriptApprovalMode,
    now_ms: u64,
    save_record: F,
    options: &WorkspaceTrustEnvOptions,
) -> WorkspaceTrustApproveResult
where
    F: FnOnce(&RepoScriptTrustRecord),
{
    let next_record = build_approved_repo_script_trust_record(
        existing_record,
        workspace.id.clone(),
        bundle_hash,
        files,
        mode,
        now_ms,
    );
    save_record(&next_record);

    let Some(ty) = provider_kind else {
        return WorkspaceTrustApproveResult {
            approved: true,
            always_trust: next_record.always_trust,
            pre_trusted_dirs: Vec::new(),
            skipped_dirs: Vec::new(),
        };
    };

    let Some(ws_integration) = harnesses
        .get(ty)
        .and_then(|harness| harness.workspace())
        .filter(|integration| integration.supports_trust())
    else {
        return WorkspaceTrustApproveResult {
            approved: true,
            always_trust: next_record.always_trust,
            pre_trusted_dirs: Vec::new(),
            skipped_dirs: Vec::new(),
        };
    };

    if !should_pre_trust_workspace(global_auto_pre_trust, workspace.trust_policy) {
        return WorkspaceTrustApproveResult {
            approved: true,
            always_trust: next_record.always_trust,
            pre_trusted_dirs: Vec::new(),
            skipped_dirs: Vec::new(),
        };
    }

    let home_paths = collect_local_home_paths(options);
    let mut all_dirs = vec![workspace.root_path.clone()];
    all_dirs.extend(workspace.additional_dirs.clone());
    let (allowed_dirs, skipped_dirs) = partition_workspace_trust_dirs(&all_dirs, &home_paths);

    if allowed_dirs.is_empty() {
        return WorkspaceTrustApproveResult {
            approved: true,
            always_trust: next_record.always_trust,
            pre_trusted_dirs: Vec::new(),
            skipped_dirs,
        };
    }

    // Re-verify disk hash before writing trust unless the user chose Always Trust.
    if !next_record.always_trust {
        let current = scan_workspace_repo_scripts(
            harnesses,
            &workspace.root_path,
            &workspace.additional_dirs,
            Some(&next_record),
        );

        if !is_workspace_bundle_approved(Some(&next_record), current.bundle_hash.as_deref()) {
            return WorkspaceTrustApproveResult {
                approved: false,
                always_trust: false,
                pre_trusted_dirs: Vec::new(),
                skipped_dirs,
            };
        }
    }

    let mut skipped_dirs = skipped_dirs;

    let pre_trusted_dirs =
        apply_workspace_trust_grants(ws_integration, ty, allowed_dirs, options, &mut skipped_dirs);

    WorkspaceTrustApproveResult {
        approved: true,
        always_trust: next_record.always_trust,
        pre_trusted_dirs,
        skipped_dirs,
    }
}

fn apply_workspace_trust_grants(
    ws_integration: &dyn HarnessWorkspaceIntegration,
    provider_kind: ProviderType,
    allowed_dirs: Vec<String>,
    options: &WorkspaceTrustEnvOptions,
    skipped_dirs: &mut Vec<String>,
) -> Vec<String> {
    let effective_env = build_trust_env(options);
    let mut pre_trusted_dirs = Vec::with_capacity(allowed_dirs.len());

    for dir in allowed_dirs {
        match ws_integration.grant_workspace_trust_blocking(Path::new(&dir), &effective_env) {
            Ok(TrustWriteOutcome::Granted | TrustWriteOutcome::Unchanged) => {
                pre_trusted_dirs.push(dir);
            }
            Ok(TrustWriteOutcome::Skipped) => {
                warn!(
                    ?provider_kind,
                    dir = %dir,
                    "Native CLI workspace pre-trust write was skipped"
                );
                skipped_dirs.push(dir);
            }
            Err(err) => {
                warn!(
                    ?provider_kind,
                    dir = %dir,
                    error = %err,
                    "Native CLI workspace pre-trust write failed"
                );

                skipped_dirs.push(dir);
            }
        }
    }

    pre_trusted_dirs
}

fn build_trust_env(options: &WorkspaceTrustEnvOptions) -> BTreeMap<String, String> {
    let mut effective_env = options.env.clone();

    if let Some(ref home) = options.agent_home {
        let home_str = home.to_string_lossy().into_owned();
        set_env_key(&mut effective_env, "HOME", &home_str);
        set_env_key(&mut effective_env, "USERPROFILE", &home_str);
        remove_env_key(&mut effective_env, "HOMEDRIVE");
        remove_env_key(&mut effective_env, "HOMEPATH");
    }

    effective_env
}

fn collect_local_home_paths(options: &WorkspaceTrustEnvOptions) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    let mut seen = HashSet::new();

    let candidates: Vec<Option<PathBuf>> = vec![
        options.agent_home.clone(),
        get_env_value(&options.env, "HOME")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        get_env_value(&options.env, "USERPROFILE")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        resolve_home_dir_from_lookup(|key| get_env_value(&options.env, key).map(str::to_string)),
        resolve_home_dir(),
    ];

    for path in candidates.into_iter().flatten() {
        let key = normalize_comparison_key(&path.to_string_lossy());
        if seen.insert(key) {
            homes.push(path);
        }
    }

    homes
}

/// Returns whether `raw` denotes a Windows UNC network share path (`\\server\share` or `//server/share`).
pub fn is_unc_path(raw: &str) -> bool {
    let trimmed = raw.trim();

    if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        return rest.len() >= 4
            && rest[..3].eq_ignore_ascii_case("UNC")
            && rest.as_bytes()[3] == b'\\';
    }
    if let Some(rest) = trimmed.strip_prefix("//?/") {
        return rest.len() >= 4
            && rest[..3].eq_ignore_ascii_case("UNC")
            && rest.as_bytes()[3] == b'/';
    }
    if let Some(rest) = trimmed.strip_prefix(r"\\") {
        return !rest.is_empty()
            && !rest.starts_with('?')
            && !rest.starts_with('.')
            && !rest.starts_with('\\');
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        return !rest.is_empty()
            && !rest.starts_with('?')
            && !rest.starts_with('.')
            && !rest.starts_with('/');
    }

    false
}

fn should_probe_filesystem_path(raw_path: &str) -> bool {
    if is_unc_path(raw_path) {
        return false;
    }
    let key = normalize_comparison_key(raw_path);
    !key.is_empty() && !key.starts_with("//") && !is_filesystem_root(&key)
}

fn collect_path_forms(folder_path: &str) -> Vec<String> {
    let mut forms = Vec::new();
    let mut seen = HashSet::new();
    let stripped = strip_windows_verbatim_prefix(folder_path);

    if seen.insert(stripped.clone()) {
        forms.push(stripped.clone());
    }

    let cleaned = clean_posix_path(Path::new(&stripped));

    if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
        forms.push(cleaned);
    }

    if should_probe_filesystem_path(&stripped)
        && let Ok(canon) = fs::canonicalize(&stripped)
    {
        let canon_str = strip_windows_verbatim_prefix(&canon.to_string_lossy());

        if seen.insert(canon_str.clone()) {
            forms.push(canon_str.clone());
        }

        let canon_posix = canon_str.replace('\\', "/");

        if seen.insert(canon_posix.clone()) {
            forms.push(canon_posix);
        }
    }

    forms
}

fn clean_posix_path(path: &Path) -> String {
    let raw = strip_windows_verbatim_prefix(&path.to_string_lossy());

    if is_unc_path(&raw) {
        let normalized = raw.replace('\\', "/");
        let rest = normalized.trim_start_matches('/');
        let mut segments: Vec<&str> = Vec::new();

        for seg in rest.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }

            if seg == ".." {
                if segments.len() > 2 {
                    segments.pop();
                }
            } else {
                segments.push(seg);
            }
        }

        return format!("//{}", segments.join("/"));
    }

    let stripped_path = PathBuf::from(&raw);

    let abs = if stripped_path.is_absolute() {
        stripped_path
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(&stripped_path))
            .unwrap_or(stripped_path)
    };

    let mut out = PathBuf::new();

    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }

    strip_windows_verbatim_prefix(&out.to_string_lossy()).replace('\\', "/")
}

fn normalize_comparison_key(raw: &str) -> String {
    normalize_path_for_compare(raw)
}

fn is_filesystem_root(key: &str) -> bool {
    if key == "/" {
        return true;
    }

    // Windows drive root (`c:` or `c:/`) or UNC share root (`//server` or `//server/share`).
    let bytes = key.as_bytes();

    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || (bytes.len() == 3 && bytes[2] == b'/'))
    {
        return true;
    }

    if let Some(unc) = key.strip_prefix("//") {
        let segs: Vec<&str> = unc.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() <= 2 {
            return true;
        }
    }

    false
}

fn read_bounded_regular_file(path: &Path) -> Option<(String, u64, bool)> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;

    if !meta.is_file() {
        return None;
    }

    let byte_size = meta.len();

    if byte_size == 0 {
        return None;
    }

    let to_read = (byte_size as usize).min(MAX_INSPECTED_FILE_BYTES);
    let mut buf = Vec::with_capacity(to_read);
    file.take(to_read as u64).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).to_string();
    Some((text, byte_size, byte_size > MAX_INSPECTED_FILE_BYTES as u64))
}

#[cfg(test)]
mod path_normalization_tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use nmd_agent_core::harness::{
        HarnessRegistry, HarnessWorkspaceIntegration, MockHarness, TrustWriteOutcome,
    };
    use nmd_base::id::WorkspaceId;
    use nmd_protocol::provider::ProviderType;
    use nmd_protocol::trust::{
        RepoScriptApprovalMode, WorkspaceTrustPolicy, WorkspaceTrustPrepareResult,
    };
    use nmd_protocol::workspace::WorkspaceType;
    use nmd_storage::records::WorkspaceConfig;
    use tempfile::TempDir;

    use super::{
        WorkspaceTrustEnvOptions, approve_workspace_scripts_and_pre_trust, collect_path_forms,
        is_unc_path, normalize_comparison_key, prepare_workspace_pre_trust,
        strip_windows_verbatim_prefix,
    };

    struct SkippingWorkspace;

    impl HarnessWorkspaceIntegration for SkippingWorkspace {
        fn supports_trust(&self) -> bool {
            true
        }

        fn grant_workspace_trust_blocking(
            &self,
            _workspace_dir: &Path,
            _env: &BTreeMap<String, String>,
        ) -> Result<TrustWriteOutcome, String> {
            Ok(TrustWriteOutcome::Skipped)
        }
    }

    #[test]
    fn strips_windows_verbatim_and_unc_prefixes_cleanly() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Projects\Demo"),
            r"C:\Projects\Demo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("//?/C:/Projects/Demo"),
            "C:/Projects/Demo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\fileserver\share\repo"),
            r"\\fileserver\share\repo"
        );
        assert!(is_unc_path(r"\\fileserver\share\repo"));
        assert!(is_unc_path("//fileserver/share/repo"));
        assert!(!is_unc_path(r"C:\Projects\Demo"));

        assert_eq!(
            normalize_comparison_key(r"\\?\C:\Projects\Demo"),
            normalize_comparison_key(r"C:\Projects\Demo")
        );
        assert_eq!(
            normalize_comparison_key(r"\\?\UNC\fileserver\share\repo"),
            normalize_comparison_key(r"\\fileserver\share\repo")
        );

        let forms = collect_path_forms(r"\\?\C:\Projects\NonExistentRepo");
        assert!(forms.iter().all(|path| !path.contains('?')));
    }

    #[test]
    fn skipped_native_trust_write_is_not_reported_as_pre_trusted() {
        let temp = TempDir::new().expect("temp dir");
        let fake_home = temp.path().join("home");
        let project = temp.path().join("project");
        fs::create_dir_all(&fake_home).expect("create home");
        fs::create_dir_all(&project).expect("create project");

        let harnesses = HarnessRegistry::from_harnesses(vec![Arc::new(
            MockHarness::new(ProviderType::Antigravity).with_workspace(Arc::new(SkippingWorkspace)),
        )]);

        let ws = WorkspaceConfig {
            id: WorkspaceId::from("ws-skip-test"),
            name: "Skip Test".to_string(),
            root_path: project.to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: Some(WorkspaceTrustPolicy::PreTrust),
            default_provider_id: None,
            workspace_type: WorkspaceType::Standard,
            bot_id: None,
            temporary: false,
            pinned: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        let env_opts = WorkspaceTrustEnvOptions {
            env: BTreeMap::new(),
            agent_home: Some(fake_home),
        };

        let prep = prepare_workspace_pre_trust(
            &harnesses,
            &ws,
            ProviderType::Antigravity,
            true,
            None,
            &env_opts,
        );

        match prep {
            WorkspaceTrustPrepareResult::Trusted {
                pre_trusted_dirs,
                skipped_dirs,
                ..
            } => {
                assert!(
                    pre_trusted_dirs.is_empty(),
                    "failed native trust write must not report dirs as pre-trusted"
                );
                assert_eq!(skipped_dirs.len(), 1);
            }
            other => panic!("expected Trusted with skipped_dirs, got {other:?}"),
        }

        let approve = approve_workspace_scripts_and_pre_trust(
            &harnesses,
            &ws,
            Some(ProviderType::Antigravity),
            true,
            None,
            "hash-1".to_string(),
            Vec::new(),
            RepoScriptApprovalMode::Always,
            100,
            |_| {},
            &env_opts,
        );

        assert!(approve.approved);
        assert!(approve.pre_trusted_dirs.is_empty());
        assert_eq!(approve.skipped_dirs.len(), 1);
    }
}
