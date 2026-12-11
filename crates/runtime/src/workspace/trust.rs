use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use nmd_protocol::id::WorkspaceId;
use nmd_protocol::provider::ProviderKind;
use nmd_protocol::trust::{
    InspectedRepoScriptFile, RepoScriptApprovalMode, RepoScriptFileDigest, RepoScriptFileStatus,
    WorkspaceTrustApproveResult, WorkspaceTrustDisabledReason, WorkspaceTrustPolicy,
    WorkspaceTrustPrepareResult, WorkspaceTrustRecordSummary,
};
use nmd_protocol::workspace::WorkspaceConfig;
use nmd_storage::records::RepoScriptTrustRecord;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use toml_edit::{DocumentMut, Item, Key, Table, value as toml_value};
use tracing::warn;
use uuid::Uuid;

pub const WORKSPACE_PRETRUST_TARGET_KEY: &str = "workspace-pretrust-scripts";
pub const MAX_APPROVED_SCRIPT_HASHES: usize = 20;
pub const MAX_INSPECTED_FILE_BYTES: usize = 256 * 1024;
pub const MAX_PREVIEW_CHARS: usize = 16_000;

/// Repository-local config and hook files that agent CLIs may load or execute automatically
/// once their containing folder is marked trusted.
pub const REPO_SENSITIVE_RELATIVE_PATHS: &[&str] = &[
    ".mcp.json",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".codex/config.toml",
    ".codex/hooks.json",
    ".gemini/settings.json",
    ".gemini/antigravity/settings.json",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentTrustPreset {
    Antigravity,
    Claude,
    Codex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustWriteOutcome {
    Granted,
    Unchanged,
    Skipped,
}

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

pub fn resolve_agent_trust_preset(kind: ProviderKind) -> Option<AgentTrustPreset> {
    match kind {
        ProviderKind::Antigravity => Some(AgentTrustPreset::Antigravity),
        ProviderKind::Claude => Some(AgentTrustPreset::Claude),
        ProviderKind::Codex => Some(AgentTrustPreset::Codex),
        ProviderKind::Dsh | ProviderKind::Acp => None,
    }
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
    root_path: &str,
    additional_dirs: &[String],
    previous_record: Option<&RepoScriptTrustRecord>,
) -> ScannedRepoScripts {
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

        for rel_path in REPO_SENSITIVE_RELATIVE_PATHS {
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

pub fn to_workspace_trust_record_summary(
    record: &RepoScriptTrustRecord,
) -> WorkspaceTrustRecordSummary {
    WorkspaceTrustRecordSummary {
        workspace_id: record.workspace_id.clone(),
        latest_hash: record.latest_hash.clone(),
        approved_hash_count: list_approved_bundle_hashes(Some(record)).len() as u64,
        always_trust: record.always_trust,
        approved_files: record.approved_files.clone(),
        approved_at_ms: record.approved_at_ms,
        updated_at_ms: record.updated_at_ms,
    }
}

/// Evaluates workspace pre-trust eligibility, scans repo-local scripts, and writes native
/// CLI trust entries when clean or already approved.
pub fn prepare_workspace_pre_trust(
    workspace: &WorkspaceConfig,
    provider_kind: ProviderKind,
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

    let Some(preset) = resolve_agent_trust_preset(provider_kind) else {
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

    let pre_trusted_dirs = match grant_workspace_trust_for_preset(preset, &allowed_dirs, options) {
        TrustWriteOutcome::Granted | TrustWriteOutcome::Unchanged => allowed_dirs,
        TrustWriteOutcome::Skipped => {
            warn!(
                ?preset,
                dirs = ?allowed_dirs,
                "Native CLI workspace pre-trust write was skipped or failed"
            );

            skipped_dirs.extend(allowed_dirs);

            Vec::new()
        }
    };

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
    workspace: &WorkspaceConfig,
    provider_kind: Option<ProviderKind>,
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

    let Some(preset) = provider_kind.and_then(resolve_agent_trust_preset) else {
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

    let pre_trusted_dirs = match grant_workspace_trust_for_preset(preset, &allowed_dirs, options) {
        TrustWriteOutcome::Granted | TrustWriteOutcome::Unchanged => allowed_dirs,
        TrustWriteOutcome::Skipped => {
            warn!(
                ?preset,
                dirs = ?allowed_dirs,
                "Native CLI workspace pre-trust write after approval was skipped or failed"
            );

            skipped_dirs.extend(allowed_dirs);

            Vec::new()
        }
    };

    WorkspaceTrustApproveResult {
        approved: true,
        always_trust: next_record.always_trust,
        pre_trusted_dirs,
        skipped_dirs,
    }
}

pub fn grant_workspace_trust_for_preset(
    preset: AgentTrustPreset,
    target_dirs: &[String],
    options: &WorkspaceTrustEnvOptions,
) -> TrustWriteOutcome {
    let agent_home = resolve_agent_home(options);

    match preset {
        AgentTrustPreset::Antigravity => {
            grant_antigravity_workspace_trust(target_dirs, &agent_home)
        }
        AgentTrustPreset::Claude => {
            grant_claude_workspace_trust(target_dirs, &agent_home, &options.env)
        }
        AgentTrustPreset::Codex => {
            grant_codex_workspace_trust(target_dirs, &agent_home, &options.env)
        }
    }
}

pub fn grant_antigravity_workspace_trust(
    target_dirs: &[String],
    agent_home: &Path,
) -> TrustWriteOutcome {
    if target_dirs.is_empty() {
        return TrustWriteOutcome::Unchanged;
    }

    let config_path = agent_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");

    with_path_lock(&config_path, || {
        let mut config: Map<String, Value> = match fs::read_to_string(&config_path) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(map)) => map,
                _ => return TrustWriteOutcome::Skipped,
            },
            Err(err) if err.kind() == ErrorKind::NotFound => Map::new(),
            Err(_) => return TrustWriteOutcome::Skipped,
        };

        let mut existing: Vec<String> = match config.get("trustedWorkspaces") {
            None => Vec::new(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            Some(_) => return TrustWriteOutcome::Skipped,
        };

        let mut existing_keys = HashSet::new();

        for entry in &existing {
            existing_keys.insert(normalize_comparison_key(entry));
            existing_keys.insert(normalize_comparison_key(&canonicalize_trust_path(entry)));
        }

        let mut added = false;

        for dir in target_dirs {
            let canonical = canonicalize_trust_path(dir);
            let key = normalize_comparison_key(&canonical);

            if existing_keys.insert(key) {
                existing.push(canonical);

                added = true;
            }
        }

        if !added {
            return TrustWriteOutcome::Unchanged;
        }

        config.insert(
            "trustedWorkspaces".to_string(),
            Value::Array(existing.into_iter().map(Value::String).collect()),
        );

        let Ok(mut rendered) = serde_json::to_string_pretty(&Value::Object(config)) else {
            return TrustWriteOutcome::Skipped;
        };

        rendered.push('\n');

        if write_file_atomically(&config_path, rendered.as_bytes()).is_ok() {
            TrustWriteOutcome::Granted
        } else {
            TrustWriteOutcome::Skipped
        }
    })
}

pub fn grant_claude_workspace_trust(
    target_dirs: &[String],
    agent_home: &Path,
    env_map: &BTreeMap<String, String>,
) -> TrustWriteOutcome {
    if target_dirs.is_empty() {
        return TrustWriteOutcome::Unchanged;
    }

    let config_file = resolve_claude_global_config_file(agent_home, env_map);

    with_path_lock(&config_file, || {
        // Never fabricate an empty `.claude.json` before Claude initializes its own state.
        let Ok(raw) = fs::read_to_string(&config_file) else {
            return TrustWriteOutcome::Skipped;
        };

        let Ok(Value::Object(mut config)) = serde_json::from_str::<Value>(&raw) else {
            return TrustWriteOutcome::Skipped;
        };

        let mut projects = match config.get("projects") {
            None => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => return TrustWriteOutcome::Skipped,
        };

        let mut mutated = false;

        for dir in target_dirs {
            let keys = claude_trust_keys_for_path(dir);

            if keys.is_empty() {
                continue;
            }

            let already_trusted = keys.iter().any(|key| {
                projects
                    .get(key)
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("hasTrustDialogAccepted"))
                    .and_then(Value::as_bool)
                    == Some(true)
            });

            if already_trusted {
                continue;
            }

            for key in keys {
                let mut entry = projects
                    .get(&key)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();

                entry.insert("hasTrustDialogAccepted".to_string(), Value::Bool(true));
                projects.insert(key, Value::Object(entry));

                mutated = true;
            }
        }

        if !mutated {
            return TrustWriteOutcome::Unchanged;
        }

        config.insert("projects".to_string(), Value::Object(projects));

        let Ok(mut rendered) = serde_json::to_string_pretty(&Value::Object(config)) else {
            return TrustWriteOutcome::Skipped;
        };

        rendered.push('\n');

        if write_file_atomically(&config_file, rendered.as_bytes()).is_ok() {
            TrustWriteOutcome::Granted
        } else {
            TrustWriteOutcome::Skipped
        }
    })
}

pub fn grant_codex_workspace_trust(
    target_dirs: &[String],
    agent_home: &Path,
    env_map: &BTreeMap<String, String>,
) -> TrustWriteOutcome {
    if target_dirs.is_empty() {
        return TrustWriteOutcome::Unchanged;
    }

    let codex_home = env_map
        .get("CODEX_HOME")
        .map(String::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| agent_home.join(".codex"));

    let config_file = codex_home.join("config.toml");

    let canonical_dirs: Vec<String> = target_dirs
        .iter()
        .map(|d| canonicalize_trust_path(d))
        .collect();

    with_path_lock(&config_file, || {
        let initial = match fs::read_to_string(&config_file) {
            Ok(raw) => Some(raw),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(_) => return TrustWriteOutcome::Skipped,
        };

        let existing_str = initial.as_deref().unwrap_or("");

        let mut next = existing_str.to_string();

        for dir in &canonical_dirs {
            next = upsert_codex_project_trust_content(&next, dir);
        }

        if initial.is_some() && next == existing_str {
            return TrustWriteOutcome::Unchanged;
        }

        if write_file_atomically(&config_file, next.as_bytes()).is_ok() {
            TrustWriteOutcome::Granted
        } else {
            TrustWriteOutcome::Skipped
        }
    })
}

/// Surgically inserts or updates `[projects."<path>"]` `trust_level = "trusted"` in
/// Codex `config.toml` using `toml_edit`, preserving comments, multiline strings, BOM, and EOLs.
pub fn upsert_codex_project_trust_content(existing_content: &str, project_path: &str) -> String {
    let (has_bom, existing) = match existing_content.strip_prefix('\u{feff}') {
        Some(rest) => (true, rest),
        None => (false, existing_content),
    };

    let use_crlf = existing.contains("\r\n");
    let clean_project_path = strip_windows_verbatim_prefix(project_path);
    let lookup_key = normalize_comparison_key(&clean_project_path);

    let Ok(mut doc) = existing.parse::<DocumentMut>() else {
        return existing_content.to_string();
    };

    let matching_key = doc
        .get("projects")
        .and_then(Item::as_table_like)
        .and_then(|projects| {
            projects
                .iter()
                .find(|(key, _)| normalize_comparison_key(key) == lookup_key)
                .map(|(key, _)| key.to_string())
        });

    if let Some(existing_key) = matching_key {
        let already_trusted = doc
            .get("projects")
            .and_then(Item::as_table_like)
            .and_then(|projects| projects.get(&existing_key))
            .and_then(Item::as_table_like)
            .and_then(|proj| proj.get("trust_level"))
            .and_then(Item::as_str)
            == Some("trusted");

        if already_trusted {
            return existing_content.to_string();
        }

        if let Some(projects) = doc.get_mut("projects").and_then(Item::as_table_like_mut)
            && let Some(proj) = projects
                .get_mut(&existing_key)
                .and_then(Item::as_table_like_mut)
        {
            proj.insert("trust_level", toml_value("trusted"));
        }
    } else {
        if !doc.contains_key("projects") || !doc["projects"].is_table() {
            let mut projects = Table::new();

            projects.set_implicit(true);

            doc["projects"] = Item::Table(projects);
        }

        if let Some(projects) = doc["projects"].as_table_mut() {
            let mut entry = Table::new();

            entry.insert("trust_level", toml_value("trusted"));

            let quoted = serde_json::to_string(&clean_project_path)
                .unwrap_or_else(|_| format!("\"{clean_project_path}\""));

            let key = quoted
                .parse::<Key>()
                .unwrap_or_else(|_| Key::new(&clean_project_path));

            projects.insert_formatted(&key, Item::Table(entry));
        }
    }

    let mut rendered = doc.to_string();

    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }

    if use_crlf {
        rendered = normalize_to_crlf(&rendered);
    }

    if has_bom {
        format!("\u{feff}{rendered}")
    } else {
        rendered
    }
}

pub fn parse_codex_project_header_path(line: &str) -> Option<String> {
    if line.contains('\n') || line.contains('\r') {
        return None;
    }

    let doc = line.parse::<DocumentMut>().ok()?;
    let projects = doc.get("projects")?.as_table()?;

    if projects.len() != 1 {
        return None;
    }

    let (key, item) = projects.iter().next()?;

    item.as_table().map(|_| key.to_string())
}

fn normalize_to_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut prev_cr = false;

    for ch in text.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }

        out.push(ch);

        prev_cr = ch == '\r';
    }

    out
}

fn resolve_claude_global_config_file(
    agent_home: &Path,
    env_map: &BTreeMap<String, String>,
) -> PathBuf {
    let claude_config_dir = env_map
        .get("CLAUDE_CONFIG_DIR")
        .map(String::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty());

    let legacy_dir = claude_config_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| agent_home.join(".claude"));

    let legacy_file = legacy_dir.join(".config.json");

    if legacy_file.is_file() {
        return legacy_file;
    }

    let suffix = if env_map
        .get("CLAUDE_CODE_CUSTOM_OAUTH_URL")
        .is_some_and(|v| !v.trim().is_empty())
    {
        "-custom-oauth"
    } else {
        ""
    };

    let base_dir = claude_config_dir
        .map(PathBuf::from)
        .unwrap_or_else(|| agent_home.to_path_buf());

    base_dir.join(format!(".claude{suffix}.json"))
}

fn claude_trust_keys_for_path(folder_path: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut seen = HashSet::new();

    for form in collect_path_forms(folder_path) {
        let normalized = clean_posix_path(Path::new(&form));

        if !normalized.is_empty() && seen.insert(normalized.clone()) {
            keys.push(normalized);
        }
    }

    keys
}

fn resolve_agent_home(options: &WorkspaceTrustEnvOptions) -> PathBuf {
    if let Some(ref home) = options.agent_home {
        return home.clone();
    }

    let keys = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };

    for key in keys {
        if let Some(val) = options
            .env
            .get(key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return PathBuf::from(val);
        }
    }

    for key in keys {
        if let Ok(val) = env::var(key)
            && !val.trim().is_empty()
        {
            return PathBuf::from(val);
        }
    }

    PathBuf::from("/")
}

fn collect_local_home_paths(options: &WorkspaceTrustEnvOptions) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    let mut seen = HashSet::new();

    let candidates: Vec<Option<PathBuf>> = vec![
        options.agent_home.clone(),
        options
            .env
            .get("HOME")
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from),
        options
            .env
            .get("USERPROFILE")
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from),
        env::var("HOME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from),
        env::var("USERPROFILE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from),
    ];

    for path in candidates.into_iter().flatten() {
        let key = normalize_comparison_key(&path.to_string_lossy());

        if seen.insert(key) {
            homes.push(path);
        }
    }

    homes
}

/// Removes Windows extended-length verbatim prefixes (`\\?\`, `\\?\UNC\`, `//?/`, `//?/UNC/`)
/// emitted by `fs::canonicalize` so CLI trust config keys match regular user-facing paths.
pub fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..3].eq_ignore_ascii_case("UNC") && rest.as_bytes()[3] == b'\\' {
            return format!(r"\\{}", &rest[4..]);
        }

        return rest.to_string();
    }

    if let Some(rest) = raw.strip_prefix("//?/") {
        if rest.len() >= 4 && rest[..3].eq_ignore_ascii_case("UNC") && rest.as_bytes()[3] == b'/' {
            return format!("//{}", &rest[4..]);
        }

        return rest.to_string();
    }

    raw.to_string()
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

fn canonicalize_trust_path(folder_path: &str) -> String {
    let stripped = strip_windows_verbatim_prefix(folder_path);

    if !should_probe_filesystem_path(&stripped) {
        return stripped;
    }

    fs::canonicalize(&stripped)
        .map(|p| strip_windows_verbatim_prefix(&p.to_string_lossy()))
        .unwrap_or_else(|_| clean_posix_path(Path::new(&stripped)))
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
    let stripped = strip_windows_verbatim_prefix(raw.trim());
    let replaced = stripped.replace('\\', "/");

    if replaced == "/" {
        return "/".to_string();
    }

    let trimmed = replaced.trim_end_matches('/');

    if trimmed.is_empty() && replaced.starts_with('/') {
        return "/".to_string();
    }

    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_string()
    }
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

fn build_additional_dir_labels(dirs: &[String]) -> Vec<String> {
    let names: Vec<String> = dirs
        .iter()
        .map(|d| {
            let trimmed = d.trim_end_matches(['/', '\\']);

            Path::new(trimmed)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(d)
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

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();

    hasher.update(bytes);

    hex::encode(hasher.finalize())
}

fn with_path_lock<T, F>(path: &Path, operation: F) -> T
where
    F: FnOnce() -> T,
{
    static PATH_LOCKS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();

    struct PathLockCleanupGuard {
        locks: &'static Mutex<HashMap<String, Weak<Mutex<()>>>>,
        key: String,
    }

    impl Drop for PathLockCleanupGuard {
        fn drop(&mut self) {
            let mut guard = self.locks.lock();

            if guard
                .get(&self.key)
                .is_some_and(|weak| weak.strong_count() == 0)
            {
                guard.remove(&self.key);
            }
        }
    }

    let locks = PATH_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = normalize_comparison_key(&path.to_string_lossy());

    // Declared before `entry_lock` so Rust's reverse drop order drops `_guard`,
    // then `entry_lock` (releasing the final strong reference), and finally prunes the map.
    let _cleanup = PathLockCleanupGuard {
        locks,
        key: key.clone(),
    };

    let entry_lock = {
        let mut guard = locks.lock();

        if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
            existing
        } else {
            let created = Arc::new(Mutex::new(()));

            guard.insert(key, Arc::downgrade(&created));

            created
        }
    };

    let _guard = entry_lock.lock();

    operation()
}

fn write_file_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let tmp_name = format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("trust"),
        &Uuid::new_v4().to_string()[..8]
    );

    let tmp_path = path.with_file_name(tmp_name);

    {
        let mut file = File::create(&tmp_path)?;

        file.write_all(bytes)?;
        file.sync_all()?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);

        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod path_normalization_tests {
    use super::{
        collect_path_forms, is_unc_path, normalize_comparison_key, strip_windows_verbatim_prefix,
        upsert_codex_project_trust_content,
    };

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

        let initial = upsert_codex_project_trust_content("", r"\\?\C:\Projects\Demo");

        assert!(initial.contains(r#"[projects."C:\\Projects\\Demo"]"#));
        assert!(!initial.contains(r"\\?\"));
        assert_eq!(
            upsert_codex_project_trust_content(&initial, r"C:\Projects\Demo"),
            initial
        );

        let forms = collect_path_forms(r"\\?\C:\Projects\NonExistentRepo");

        assert!(forms.iter().all(|path| !path.contains("?")));
    }

    #[test]
    fn skipped_native_trust_write_is_not_reported_as_pre_trusted() {
        use std::collections::BTreeMap;
        use std::fs;

        use nmd_protocol::id::WorkspaceId;
        use nmd_protocol::provider::ProviderKind;
        use nmd_protocol::trust::{
            RepoScriptApprovalMode, WorkspaceTrustPolicy, WorkspaceTrustPrepareResult,
        };
        use nmd_protocol::workspace::WorkspaceConfig;
        use tempfile::TempDir;

        use super::{
            WorkspaceTrustEnvOptions, approve_workspace_scripts_and_pre_trust,
            prepare_workspace_pre_trust, with_path_lock,
        };

        let temp = TempDir::new().expect("temp dir");
        let fake_home = temp.path().join("home");
        let project = temp.path().join("project");

        fs::create_dir_all(fake_home.join(".gemini/antigravity-cli")).expect("create agy dir");
        fs::create_dir_all(&project).expect("create project");

        // Write invalid JSON so grant_antigravity_workspace_trust returns TrustWriteOutcome::Skipped.
        fs::write(
            fake_home.join(".gemini/antigravity-cli/settings.json"),
            "{not valid json",
        )
        .expect("write corrupt settings");

        let ws = WorkspaceConfig {
            id: WorkspaceId::from("ws-skip-test"),
            name: "Skip Test".to_string(),
            root_path: project.to_string_lossy().to_string(),
            additional_dirs: Vec::new(),
            trust_policy: Some(WorkspaceTrustPolicy::PreTrust),
            default_provider_id: None,
            temporary: false,
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        let env_opts = WorkspaceTrustEnvOptions {
            env: BTreeMap::new(),
            agent_home: Some(fake_home.clone()),
        };

        let prep =
            prepare_workspace_pre_trust(&ws, ProviderKind::Antigravity, true, None, &env_opts);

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
            &ws,
            Some(ProviderKind::Antigravity),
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

        // Verify with_path_lock runs cleanly and normalizes path case.
        let mixed_a = temp.path().join("LockFile.JSON");
        let mixed_b = temp.path().join("lockfile.json");

        let val = with_path_lock(&mixed_a, || {
            with_path_lock(&temp.path().join("other"), || 42)
        });

        assert_eq!(val, 42);

        let val_b = with_path_lock(&mixed_b, || 7);

        assert_eq!(val_b, 7);
    }

    #[test]
    fn codex_toml_trust_upsert_preserves_bom_crlf_comments_and_parses_headers() {
        use super::parse_codex_project_header_path;

        let raw = "\u{feff}# Keep top comment\r\n\r\nnotes = \"\"\"\r\n[projects.\"/fake\"]\r\n\"\"\"\r\n\r\n[projects.\"/existing\"]\r\ntrust_level = \"untrusted\"\r\n";

        let updated = upsert_codex_project_trust_content(raw, "/existing");

        assert!(updated.starts_with('\u{feff}'));
        assert!(updated.contains("# Keep top comment\r\n"));
        assert!(updated.contains("[projects.\"/fake\"]\r\n"));
        assert!(updated.contains("trust_level = \"trusted\"\r\n"));
        assert_eq!(
            upsert_codex_project_trust_content(&updated, "/existing"),
            updated
        );

        assert_eq!(
            parse_codex_project_header_path("[projects.\"/work/app\"] # comment"),
            Some("/work/app".to_string())
        );
        assert_eq!(
            parse_codex_project_header_path("[projects.'C:\\work\\app']"),
            Some(r"C:\work\app".to_string())
        );
        assert_eq!(
            parse_codex_project_header_path("[[projects.\"arr\"]]"),
            None
        );
    }
}
