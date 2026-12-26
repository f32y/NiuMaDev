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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use nmd_storage::mcp::{McpKeyValueEntry, McpManagedLaunch};
    use tempfile::TempDir;

    use super::{
        PORT_PLACEHOLDER, apply_mcp_env_entries, resolve_mcp_executable, uses_managed_port,
    };

    #[test]
    fn uses_managed_port_detects_placeholder_in_url_and_launch_args() {
        let url_with_port = format!("http://127.0.0.1:{PORT_PLACEHOLDER}/mcp");
        assert!(uses_managed_port(&url_with_port, None));

        let launch_with_port = McpManagedLaunch {
            command: "npx".to_string(),
            args: vec![
                "server".to_string(),
                "--port".to_string(),
                PORT_PLACEHOLDER.to_string(),
            ],
            env: Vec::new(),
        };

        assert!(uses_managed_port(
            "http://127.0.0.1:8080/mcp",
            Some(&launch_with_port)
        ));

        let launch_without_port = McpManagedLaunch {
            command: "npx".to_string(),
            args: vec![
                "server".to_string(),
                "--port".to_string(),
                "8080".to_string(),
            ],
            env: Vec::new(),
        };

        assert!(!uses_managed_port(
            "http://127.0.0.1:8080/mcp",
            Some(&launch_without_port)
        ));
        assert!(!uses_managed_port("http://127.0.0.1:8080/mcp", None));
    }

    #[tokio::test]
    async fn resolve_mcp_executable_honors_custom_path_override() {
        let dir = TempDir::new().expect("temp dir");

        let bin_name = if cfg!(windows) {
            "nmd-fake-mcp-tool.cmd"
        } else {
            "nmd-fake-mcp-tool"
        };

        let bin_path = dir.path().join(bin_name);
        fs::write(&bin_path, "#!/bin/sh\necho ok\n").expect("write stub binary");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755))
                .expect("chmod executable");
        }

        let env_entries = vec![McpKeyValueEntry {
            name: "PATH".to_string(),
            value: dir.path().to_string_lossy().to_string(),
        }];

        let mut env_check = BTreeMap::new();
        apply_mcp_env_entries(&mut env_check, &env_entries);
        assert_eq!(
            env_check.get("PATH").map(String::as_str),
            Some(dir.path().to_string_lossy().as_ref())
        );

        let resolved = resolve_mcp_executable("nmd-fake-mcp-tool", &env_entries).await;
        assert_eq!(resolved, Some(bin_path));
    }
}
