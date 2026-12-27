//! Workspace trust persistence (`~/.claude.json`) and global MCP discovery for Claude Code.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use nmd_agent_core::harness::{
    DiscoveredExternalMcp, ExternalMcpOrigin, HarnessConfigOps, HarnessWorkspaceIntegration,
    TrustWriteOutcome,
};
use nmd_agent_core::provider_env::get_env_value;
use nmd_agent_core::time::now_ms;
use nmd_storage::mcp::McpServerScope;
use serde_json::{Map, Value};

use crate::claude::config::ClaudeConfigOps;
use crate::shared::workspace_helpers::{
    clean_posix_path, collect_path_forms, discover_mcp_servers_key_file, mutate_json_trust_config,
    resolve_agent_home_in_env,
};

const CLAUDE_SENSITIVE_REPO_PATHS: &[&str] =
    &[".claude/settings.json", ".claude/settings.local.json"];

const CLAUDE_GLOBAL_MCP_ORIGIN: ExternalMcpOrigin = ExternalMcpOrigin {
    key: "claude-global",
    display_name: "Claude Code (~/.claude.json)",
    scope: McpServerScope::Global,
};

pub(crate) struct ClaudeWorkspaceIntegration;

impl HarnessWorkspaceIntegration for ClaudeWorkspaceIntegration {
    fn sensitive_repo_paths(&self) -> &'static [&'static str] {
        CLAUDE_SENSITIVE_REPO_PATHS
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
        Ok(grant_claude_workspace_trust(&[target], &agent_home, env))
    }

    fn discover_external_mcp_blocking(
        &self,
        _workspace_dir: Option<&Path>,
        env: &BTreeMap<String, String>,
    ) -> Vec<DiscoveredExternalMcp> {
        let mut results = Vec::new();
        let timestamp = now_ms();
        let home = resolve_agent_home_in_env(env);
        let config_path = resolve_claude_global_config_file(&home, env);

        if let Some(entry) =
            discover_mcp_servers_key_file(CLAUDE_GLOBAL_MCP_ORIGIN, config_path, timestamp)
        {
            results.push(entry);
        }

        results
    }
}

pub(crate) fn resolve_claude_global_config_file(
    agent_home: &Path,
    env_map: &BTreeMap<String, String>,
) -> PathBuf {
    let legacy_dir = ClaudeConfigOps
        .resolve_home_dir_in_env(env_map, Some(agent_home))
        .unwrap_or_else(|| agent_home.join(".claude"));
    let legacy_file = legacy_dir.join(".config.json");

    if legacy_file.is_file() {
        return legacy_file;
    }

    let suffix = if get_env_value(env_map, "CLAUDE_CODE_CUSTOM_OAUTH_URL")
        .is_some_and(|val| !val.trim().is_empty())
    {
        "-custom-oauth"
    } else {
        ""
    };

    let base_dir = get_env_value(env_map, "CLAUDE_CONFIG_DIR")
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| agent_home.to_path_buf());

    base_dir.join(format!(".claude{suffix}.json"))
}

pub(crate) fn grant_claude_workspace_trust(
    target_dirs: &[String],
    agent_home: &Path,
    env_map: &BTreeMap<String, String>,
) -> TrustWriteOutcome {
    if target_dirs.is_empty() {
        return TrustWriteOutcome::Unchanged;
    }

    let config_file = resolve_claude_global_config_file(agent_home, env_map);

    // Avoid fabricating an empty `.claude.json` before Claude initializes its own state.
    mutate_json_trust_config(&config_file, false, |config| {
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
                    .and_then(|entry| entry.get("hasTrustDialogAccepted"))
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

        TrustWriteOutcome::Granted
    })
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

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn claude_trust_skips_missing_file_grants_once_present_and_avoids_verbatim_prefix() {
        let dir = TempDir::new().expect("temp dir");
        let fake_home = dir.path().join("home");
        let project = dir.path().join("repo-claude");
        fs::create_dir_all(&fake_home).expect("create fake home");
        fs::create_dir_all(&project).expect("create project");

        let env_map = BTreeMap::new();
        let targets = vec![project.to_string_lossy().to_string()];

        assert_eq!(
            grant_claude_workspace_trust(&targets, &fake_home, &env_map),
            TrustWriteOutcome::Skipped
        );

        let claude_json = fake_home.join(".claude.json");
        fs::write(&claude_json, "{\"theme\":\"dark\"}\n").expect("seed claude json");

        assert_eq!(
            grant_claude_workspace_trust(&targets, &fake_home, &env_map),
            TrustWriteOutcome::Granted
        );
        assert_eq!(
            grant_claude_workspace_trust(&targets, &fake_home, &env_map),
            TrustWriteOutcome::Unchanged
        );

        let raw = fs::read_to_string(&claude_json).expect("read claude json");
        assert!(raw.contains("\"hasTrustDialogAccepted\": true"));
        assert!(!raw.contains(r"\\?\"));
        assert!(!raw.contains("//?/"));
    }

    #[test]
    fn claude_mcp_discovery_honors_claude_config_dir_env() {
        let dir = TempDir::new().expect("temp dir");
        let custom_dir = dir.path().join("claude-profile");
        fs::create_dir_all(&custom_dir).expect("create custom dir");

        fs::write(
            custom_dir.join(".claude.json"),
            "{\"mcpServers\":{\"custom_claude\":{\"command\":\"claude-mcp\"}}}",
        )
        .expect("write claude json");

        let env_map = BTreeMap::from([
            ("HOME".to_string(), dir.path().to_string_lossy().to_string()),
            (
                "CLAUDE_CONFIG_DIR".to_string(),
                custom_dir.to_string_lossy().to_string(),
            ),
        ]);

        let discovered = ClaudeWorkspaceIntegration.discover_external_mcp_blocking(None, &env_map);
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].origin.key, "claude-global");
        assert_eq!(discovered[0].servers.len(), 1);
        assert_eq!(discovered[0].servers[0].name, "custom_claude");
    }
}
