//! Workspace trust persistence (`config.toml`) and external MCP discovery for Codex.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use nmd_agent_core::harness::{
    DiscoveredExternalMcp, ExternalMcpOrigin, HarnessConfigOps, HarnessWorkspaceIntegration,
};
use nmd_agent_core::time::now_ms;
use nmd_base::path::strip_windows_verbatim_prefix;
use nmd_storage::mcp::McpServerScope;
use toml_edit::{DocumentMut, Item, Key, Table, value as toml_value};

use super::config::CodexConfigOps;
use crate::shared::workspace_helpers::{
    TrustWriteOutcome, canonicalize_trust_path, discover_mcp_toml_file, normalize_comparison_key,
    resolve_agent_home_in_env, with_path_lock, write_trust_file_atomically,
};

const CODEX_SENSITIVE_REPO_PATHS: &[&str] = &[".codex/config.toml", ".codex/hooks.json"];

const CODEX_GLOBAL_MCP_ORIGIN: ExternalMcpOrigin = ExternalMcpOrigin {
    key: "codex-global",
    display_name: "Codex",
    scope: McpServerScope::Global,
};

const CODEX_WORKSPACE_MCP_ORIGIN: ExternalMcpOrigin = ExternalMcpOrigin {
    key: "codex-workspace",
    display_name: "Codex (.codex/config.toml)",
    scope: McpServerScope::Workspace,
};

pub(crate) struct CodexWorkspaceIntegration;

impl HarnessWorkspaceIntegration for CodexWorkspaceIntegration {
    fn sensitive_repo_paths(&self) -> &'static [&'static str] {
        CODEX_SENSITIVE_REPO_PATHS
    }

    fn supports_trust(&self) -> bool {
        true
    }

    fn grant_workspace_trust_blocking(
        &self,
        workspace_dir: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let agent_home = resolve_agent_home_in_env(env);
        let target = workspace_dir.to_string_lossy().into_owned();
        let outcome = grant_codex_workspace_trust(&[target], &agent_home, env);

        match outcome {
            TrustWriteOutcome::Granted | TrustWriteOutcome::Unchanged => Ok(()),
            TrustWriteOutcome::Skipped => {
                Err("Failed writing Codex workspace trust config".to_string())
            }
        }
    }

    fn discover_external_mcp_blocking(
        &self,
        workspace_dir: Option<&Path>,
        env: &BTreeMap<String, String>,
    ) -> Vec<DiscoveredExternalMcp> {
        let mut results = Vec::new();
        let timestamp = now_ms();
        let home_dir = resolve_agent_home_in_env(env);

        if let Some(codex_home) = CodexConfigOps.resolve_home_dir_in_env(env, Some(&home_dir))
            && let Some(entry) = discover_mcp_toml_file(
                CODEX_GLOBAL_MCP_ORIGIN,
                codex_home.join("config.toml"),
                timestamp,
            )
        {
            results.push(entry);
        }

        if let Some(root) = workspace_dir
            && let Some(entry) = discover_mcp_toml_file(
                CODEX_WORKSPACE_MCP_ORIGIN,
                root.join(".codex").join("config.toml"),
                timestamp,
            )
        {
            results.push(entry);
        }

        results
    }
}

pub(crate) fn grant_codex_workspace_trust(
    target_dirs: &[String],
    agent_home: &Path,
    env_map: &BTreeMap<String, String>,
) -> TrustWriteOutcome {
    if target_dirs.is_empty() {
        return TrustWriteOutcome::Unchanged;
    }

    let codex_home = CodexConfigOps
        .resolve_home_dir_in_env(env_map, Some(agent_home))
        .unwrap_or_else(|| agent_home.join(".codex"));
    let config_file = codex_home.join("config.toml");
    let canonical_dirs: Vec<String> = target_dirs
        .iter()
        .map(|dir| canonicalize_trust_path(dir))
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

        if write_trust_file_atomically(&config_file, next.as_bytes()).is_ok() {
            TrustWriteOutcome::Granted
        } else {
            TrustWriteOutcome::Skipped
        }
    })
}

/// Surgically inserts or updates `[projects."<path>"]` `trust_level = "trusted"` in
/// Codex `config.toml` using `toml_edit`, preserving comments, multiline strings, BOM, and EOLs.
pub(crate) fn upsert_codex_project_trust_content(
    existing_content: &str,
    project_path: &str,
) -> String {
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

fn normalize_to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}
