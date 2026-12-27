//! Workspace trust persistence (`settings.json`) and repo script paths for Antigravity.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use nmd_agent_core::harness::{HarnessWorkspaceIntegration, TrustWriteOutcome};
use nmd_agent_core::provider_env::{remove_env_key, set_env_key};
use serde_json::Value;

use crate::antigravity::paths::resolve_antigravity_roots;
use crate::shared::workspace_helpers::{
    canonicalize_trust_path, mutate_json_trust_config, normalize_comparison_key,
    resolve_agent_home_in_env,
};

const ANTIGRAVITY_SENSITIVE_REPO_PATHS: &[&str] = &[".gemini/antigravity/settings.json"];

pub(crate) struct AntigravityWorkspaceIntegration;

impl HarnessWorkspaceIntegration for AntigravityWorkspaceIntegration {
    fn sensitive_repo_paths(&self) -> &'static [&'static str] {
        ANTIGRAVITY_SENSITIVE_REPO_PATHS
    }

    fn supports_trust(&self) -> bool {
        true
    }

    fn grant_workspace_trust_blocking(
        &self,
        workspace_dir: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<TrustWriteOutcome, String> {
        let agent_home = resolve_agent_home_in_env(env);
        let target = workspace_dir.to_string_lossy().into_owned();

        Ok(grant_antigravity_workspace_trust(
            &[target],
            &agent_home,
            env,
        ))
    }
}

fn resolve_antigravity_trust_config_path(
    agent_home: &Path,
    env_map: &BTreeMap<String, String>,
) -> PathBuf {
    let mut effective_env = env_map.clone();
    let home_str = agent_home.to_string_lossy().into_owned();
    set_env_key(&mut effective_env, "HOME", &home_str);
    set_env_key(&mut effective_env, "USERPROFILE", &home_str);
    remove_env_key(&mut effective_env, "HOMEDRIVE");
    remove_env_key(&mut effective_env, "HOMEPATH");

    let root = resolve_antigravity_roots(&effective_env)
        .into_iter()
        .next()
        .unwrap_or_else(|| agent_home.join(".gemini").join("antigravity-cli"));

    root.join("settings.json")
}

pub(crate) fn grant_antigravity_workspace_trust(
    target_dirs: &[String],
    agent_home: &Path,
    env_map: &BTreeMap<String, String>,
) -> TrustWriteOutcome {
    if target_dirs.is_empty() {
        return TrustWriteOutcome::Unchanged;
    }

    let config_path = resolve_antigravity_trust_config_path(agent_home, env_map);

    mutate_json_trust_config(&config_path, true, |config| {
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

        TrustWriteOutcome::Granted
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn antigravity_trust_creates_settings_honors_home_overrides_and_avoids_verbatim_prefix() {
        let dir = TempDir::new().expect("temp dir");
        let fake_home = dir.path().join("home");
        let project = dir.path().join("repo-ag");
        fs::create_dir_all(&fake_home).expect("create fake home");
        fs::create_dir_all(&project).expect("create project");

        let targets = vec![project.to_string_lossy().to_string()];
        let empty_env = BTreeMap::new();

        assert_eq!(
            grant_antigravity_workspace_trust(&targets, &fake_home, &empty_env),
            TrustWriteOutcome::Granted
        );
        assert_eq!(
            grant_antigravity_workspace_trust(&targets, &fake_home, &empty_env),
            TrustWriteOutcome::Unchanged
        );

        let default_settings = fake_home.join(".gemini/antigravity-cli/settings.json");
        let raw = fs::read_to_string(&default_settings).expect("read default settings");
        assert!(!raw.contains(r"\\?\"));
        assert!(!raw.contains("//?/"));

        let custom_ag_home = dir.path().join("custom-ag-home");
        let override_env = BTreeMap::from([(
            "ANTIGRAVITY_HOME".to_string(),
            custom_ag_home.to_string_lossy().to_string(),
        )]);

        assert_eq!(
            grant_antigravity_workspace_trust(&targets, &fake_home, &override_env),
            TrustWriteOutcome::Granted
        );
        assert!(custom_ag_home.join("settings.json").is_file());
    }
}
