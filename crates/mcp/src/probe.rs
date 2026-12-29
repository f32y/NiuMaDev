//! Shared MCP launch environment, dynamic port placeholder, and async executable probing helpers.

use std::collections::BTreeMap;
use std::path::PathBuf;

use gpui_tokio::spawn_blocking;
use nmd_platform::login_env::{LoginShellEnv, set_env_key};
use nmd_storage::mcp::{McpKeyValueEntry, McpManagedLaunch};

/// Placeholder substituted with a freshly allocated loopback port for managed HTTP/SSE MCP servers.
pub const PORT_PLACEHOLDER: &str = "${PORT}";

/// Returns whether an HTTP/SSE MCP server URL or its managed launch arguments
/// reference [`PORT_PLACEHOLDER`].
pub fn uses_managed_port(raw_url: &str, launch: Option<&McpManagedLaunch>) -> bool {
    raw_url.contains(PORT_PLACEHOLDER)
        || launch.is_some_and(|cfg| cfg.args.iter().any(|arg| arg.contains(PORT_PLACEHOLDER)))
}

/// Applies non-empty MCP environment overrides onto `env` using platform key matching.
pub fn apply_mcp_env_entries(env: &mut BTreeMap<String, String>, env_entries: &[McpKeyValueEntry]) {
    for entry in env_entries {
        let name = entry.name.trim();

        if !name.is_empty() {
            set_env_key(env, name.to_string(), entry.value.clone());
        }
    }
}

/// Resolves the login-shell environment asynchronously and applies MCP-specific overrides.
pub async fn resolve_mcp_launch_env(env_entries: &[McpKeyValueEntry]) -> BTreeMap<String, String> {
    let mut env = LoginShellEnv::resolve_async().await;
    apply_mcp_env_entries(&mut env, env_entries);
    env
}

/// Resolves an MCP executable asynchronously without blocking Tokio workers, honoring
/// `PATH` and other environment overrides from `env_entries`.
pub async fn resolve_mcp_executable(
    command: &str,
    env_entries: &[McpKeyValueEntry],
) -> Option<PathBuf> {
    let trimmed = command.trim();

    if trimmed.is_empty() {
        return None;
    }

    let env = resolve_mcp_launch_env(env_entries).await;
    let cmd = trimmed.to_string();

    spawn_blocking(move || LoginShellEnv::resolve_executable(&cmd, &env))
        .await
        .ok()
        .flatten()
}
