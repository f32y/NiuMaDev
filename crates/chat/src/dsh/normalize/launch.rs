//! DSH CLI command-line parsing, package version pinning, web args, and MCP YAML patch files.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::{env, fs, io, process};

use nmd_storage::mcp::{McpServerConfig, McpTransportConfig};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::MAX_SERVER_NAME_LEN;
use crate::provider_ops::parse_shell_args;

#[derive(Clone, Debug)]
pub struct DshPatchSpec {
    pub yaml: String,
    pub extra_env: BTreeMap<String, String>,
    #[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
    pub mcp_fingerprint: String,
}

/// Parses a `dsh web: http://127.0.0.1:<port>/...` readiness line printed by `dsh --profile web`.
pub fn parse_dsh_launch_url_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("dsh web:")?.trim();

    if rest.starts_with("http://") || rest.starts_with("https://") {
        let url = rest.split_whitespace().next()?;

        return Some(url.to_string());
    }

    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedDshCommandLine {
    pub executable: String,
    pub prefix_args: Vec<String>,
    pub is_npx: bool,
}

fn path_basename(value: &str) -> &str {
    value.rsplit(['/', '\\']).next().unwrap_or(value)
}

fn strip_windows_script_ext(name: &str) -> String {
    let lower = name.to_ascii_lowercase();

    for ext in [".cmd", ".exe", ".bat", ".ps1"] {
        if let Some(stem) = lower.strip_suffix(ext) {
            return stem.to_string();
        }
    }

    lower
}

pub fn is_npx_executable_name(executable: &str) -> bool {
    strip_windows_script_ext(path_basename(executable.trim())) == "npx"
}

fn is_dsh_runner_basename(executable: &str) -> bool {
    matches!(
        strip_windows_script_ext(path_basename(executable.trim())).as_str(),
        "npx" | "pnpx" | "pnpm" | "bunx" | "yarn" | "node"
    )
}

pub fn is_dsh_js_entrypoint(path: &str) -> bool {
    let lower = path.trim().to_ascii_lowercase();

    lower.ends_with(".js") || lower.ends_with(".mjs") || lower.ends_with(".cjs")
}

/// Ensures non-interactive `npx` launches include `-y` unless an explicit confirmation flag is set.
pub fn ensure_npx_yes_arg(args: &[String]) -> Vec<String> {
    for arg in args {
        if arg == "--" {
            break;
        }

        if matches!(arg.as_str(), "-y" | "--yes" | "--no" | "--no-install")
            || arg.starts_with("--yes=")
        {
            return args.to_vec();
        }
    }

    let mut out = Vec::with_capacity(args.len() + 1);

    out.push("-y".to_string());
    out.extend(args.iter().cloned());

    out
}

/// Parses a DSH command string (such as `npx @deepseek-ai/dsh@0.2.2-rc.5`, `dsh`, or a script
/// path) into executable plus leading arguments while preserving unquoted paths with spaces.
pub fn parse_dsh_command_line(raw_command: &str) -> ParsedDshCommandLine {
    let trimmed = raw_command.trim();

    if trimmed.is_empty() {
        return ParsedDshCommandLine {
            executable: String::new(),
            prefix_args: Vec::new(),
            is_npx: false,
        };
    }

    if Path::new(trimmed).exists() {
        return ParsedDshCommandLine {
            executable: trimmed.to_string(),
            prefix_args: Vec::new(),
            is_npx: is_npx_executable_name(trimmed),
        };
    }

    let tokens = parse_shell_args(trimmed);

    if tokens.is_empty() {
        return ParsedDshCommandLine {
            executable: trimmed.to_string(),
            prefix_args: Vec::new(),
            is_npx: is_npx_executable_name(trimmed),
        };
    }

    let first = &tokens[0];
    let rest = &tokens[1..];

    let looks_like_unquoted_path_with_spaces = !rest.is_empty()
        && !trimmed.starts_with('"')
        && !trimmed.starts_with('\'')
        && (trimmed.contains('/') || trimmed.contains('\\'))
        && !is_dsh_runner_basename(first)
        && !rest
            .iter()
            .any(|token| token.starts_with('-') || token.starts_with('@'));

    if looks_like_unquoted_path_with_spaces {
        return ParsedDshCommandLine {
            executable: trimmed.to_string(),
            prefix_args: Vec::new(),
            is_npx: is_npx_executable_name(trimmed),
        };
    }

    ParsedDshCommandLine {
        executable: first.clone(),
        prefix_args: rest.to_vec(),
        is_npx: is_npx_executable_name(first),
    }
}

fn parse_version_from_package_spec(spec: &str) -> Option<String> {
    let trimmed = spec.trim();
    let at_idx = trimmed.rfind('@')?;

    if at_idx == 0 {
        return None;
    }

    let candidate = trimmed[at_idx + 1..].trim_start_matches(['v', 'V']);
    let core = candidate.split(['-', '+']).next()?;

    let mut parts = core.split('.');

    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;

    if parts.next().is_some()
        || major.is_empty()
        || minor.is_empty()
        || patch.is_empty()
        || !major.bytes().all(|b| b.is_ascii_digit())
        || !minor.bytes().all(|b| b.is_ascii_digit())
        || !patch.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    Some(candidate.to_string())
}

/// Extracts a pinned semver version from `npx` package arguments such as
/// `["-y", "@deepseek-ai/dsh@0.2.2-rc.5"]` or `["-p", "@deepseek-ai/dsh@0.2.2-rc.5", "dsh"]`.
pub fn extract_pinned_dsh_package_version(args: &[String]) -> Option<String> {
    let mut idx = 0;

    while idx < args.len() {
        let token = args[idx].as_str();

        if token.is_empty() {
            idx += 1;

            continue;
        }

        if token == "--" {
            return args
                .get(idx + 1)
                .and_then(|next| parse_version_from_package_spec(next));
        }

        if token == "-p" || token == "--package" {
            if let Some(pkg_spec) = args.get(idx + 1)
                && let Some(version) = parse_version_from_package_spec(pkg_spec)
            {
                return Some(version);
            }

            idx += 2;

            continue;
        }

        if let Some(pkg_spec) = token.strip_prefix("--package=") {
            if let Some(version) = parse_version_from_package_spec(pkg_spec) {
                return Some(version);
            }

            idx += 1;

            continue;
        }

        if token.starts_with('-') {
            idx += 1;

            continue;
        }

        return parse_version_from_package_spec(token);
    }

    None
}

/// Builds the CLI flags passed to `dsh` when starting a shared web server, keeping launcher flags
/// (`--profile`, `--patch`, `--from-default-profile`) ordered before app flags.
pub fn build_dsh_web_cli_args(
    patch_file_path: Option<&Path>,
    extra_args: &[String],
) -> Vec<String> {
    let mut profile: Option<String> = None;
    let mut launcher_args: Vec<String> = Vec::new();
    let mut app_args: Vec<String> = Vec::new();
    let mut idx = 0;

    while idx < extra_args.len() {
        let token = extra_args[idx].trim();

        if token.is_empty() {
            idx += 1;

            continue;
        }

        if token == "--" {
            app_args.extend(extra_args[idx..].iter().cloned());

            break;
        }

        if token == "--profile" {
            if let Some(next) = extra_args.get(idx + 1) {
                profile = Some(next.clone());
                idx += 2;
            } else {
                launcher_args.push(token.to_string());

                idx += 1;
            }

            continue;
        }

        if let Some(val) = token.strip_prefix("--profile=") {
            profile = Some(val.to_string());
            idx += 1;

            continue;
        }

        if matches!(token, "--patch" | "--from-default-profile") {
            launcher_args.push(token.to_string());

            if let Some(next) = extra_args.get(idx + 1) {
                launcher_args.push(next.clone());

                idx += 2;
            } else {
                idx += 1;
            }

            continue;
        }

        if token.starts_with("--patch=") || token.starts_with("--from-default-profile=") {
            launcher_args.push(token.to_string());

            idx += 1;

            continue;
        }

        if matches!(
            token,
            "--dump-config" | "--dump-config-schema" | "--dump-default-config"
        ) {
            launcher_args.push(token.to_string());

            idx += 1;

            continue;
        }

        app_args.push(extra_args[idx].clone());

        idx += 1;
    }

    let mut args = vec![
        "--profile".to_string(),
        profile.unwrap_or_else(|| "web".to_string()),
    ];

    if let Some(patch_path) = patch_file_path {
        args.push("--patch".to_string());
        args.push(patch_path.to_string_lossy().to_string());
    }

    args.extend(launcher_args);

    args.push("--host".to_string());
    args.push("127.0.0.1".to_string());
    args.push("--port".to_string());
    args.push("0".to_string());
    args.push("--no-open".to_string());

    args.extend(app_args);

    args
}

/// Computes a deterministic SHA-256 fingerprint for enabled DSH MCP servers.
pub fn compute_dsh_mcp_fingerprint(servers: &[McpServerConfig]) -> String {
    let enabled: Vec<&McpServerConfig> = servers
        .iter()
        .filter(|srv| srv.enabled && !srv.name.trim().is_empty())
        .collect();

    if enabled.is_empty() {
        return String::new();
    }

    let mut hasher = Sha256::new();

    for server in enabled {
        match &server.transport {
            McpTransportConfig::Stdio { command, args, env } => {
                hasher.update(b"stdio\0");
                hasher.update(server.name.as_bytes());
                hasher.update(b"\0");
                hasher.update(command.as_bytes());
                hasher.update(b"\0");

                for arg in args {
                    hasher.update(arg.as_bytes());
                    hasher.update(b"\0");
                }

                hasher.update(b"\x1f");

                for entry in env {
                    hasher.update(entry.name.as_bytes());
                    hasher.update(b"=");
                    hasher.update(entry.value.as_bytes());
                    hasher.update(b"\0");
                }

                hasher.update(b"\x1e");
            }
            McpTransportConfig::Http { url, headers } => {
                hasher.update(b"http\0");
                hasher.update(server.name.as_bytes());
                hasher.update(b"\0");
                hasher.update(url.as_bytes());
                hasher.update(b"\0");

                for header in headers {
                    hasher.update(header.name.as_bytes());
                    hasher.update(b"=");
                    hasher.update(header.value.as_bytes());
                    hasher.update(b"\0");
                }

                hasher.update(b"\x1e");
            }
            McpTransportConfig::Sse { .. } => {}
        }
    }

    hex::encode(hasher.finalize())
}

/// Builds a Cordis `--patch` YAML mounting enabled stdio and Streamable HTTP MCP servers
/// while keeping credential values in private child-process environment variables.
pub fn build_dsh_patch_spec(servers: &[McpServerConfig]) -> DshPatchSpec {
    let mut lines = vec![
        "# Generated by NiuMaDev for dsh --profile web".to_string(),
        "- id: web-runtime".to_string(),
        "  inject: [webStartup]".to_string(),
        "  config:".to_string(),
        "    openBrowser: !!js ctx.webStartup.openBrowser".to_string(),
        "    printUrl: true".to_string(),
        "    publicUrl: !!js ctx.webStartup.publicUrl".to_string(),
        "    surfaceContext: false".to_string(),
    ];

    let mut extra_env = BTreeMap::new();
    let mut insert_lines = Vec::new();
    let mut used_names = HashSet::new();

    for (idx, server) in servers.iter().enumerate() {
        if !server.enabled || server.name.trim().is_empty() {
            continue;
        }

        match &server.transport {
            McpTransportConfig::Stdio { command, args, env } => {
                let server_name = normalize_dsh_server_name(&server.name, &mut used_names, idx);

                insert_lines.push(format!(
                    "    - id: {}",
                    yaml_quote(&format!("niumadev-mcp-{idx}"))
                ));

                insert_lines.push("      name: '@deepseek-ai/dsh-mcp-client'".to_string());
                insert_lines.push("      config:".to_string());
                insert_lines.push(format!("        serverName: {}", yaml_quote(&server_name)));
                insert_lines.push("        transport: stdio".to_string());
                insert_lines.push(format!("        command: {}", yaml_quote(command)));
                insert_lines.push("        failOnStartupError: false".to_string());

                if !args.is_empty() {
                    let quoted: Vec<String> = args.iter().map(|arg| yaml_quote(arg)).collect();

                    insert_lines.push(format!("        args: [{}]", quoted.join(", ")));
                }

                let valid_env: Vec<_> = env
                    .iter()
                    .filter(|entry| !entry.name.trim().is_empty())
                    .collect();

                if !valid_env.is_empty() {
                    insert_lines.push("        env:".to_string());

                    for (env_idx, entry) in valid_env.iter().enumerate() {
                        let secret_var = format!("NIUMADEV_DSH_MCP_{idx}_ENV_{env_idx}");

                        extra_env.insert(secret_var.clone(), entry.value.clone());

                        insert_lines.push(format!(
                            "          {}: !!js process.env.{secret_var}",
                            yaml_quote(&entry.name)
                        ));
                    }
                }
            }
            McpTransportConfig::Http { url, headers } => {
                let server_name = normalize_dsh_server_name(&server.name, &mut used_names, idx);

                insert_lines.push(format!(
                    "    - id: {}",
                    yaml_quote(&format!("niumadev-mcp-{idx}"))
                ));

                insert_lines.push("      name: '@deepseek-ai/dsh-mcp-client'".to_string());
                insert_lines.push("      config:".to_string());
                insert_lines.push(format!("        serverName: {}", yaml_quote(&server_name)));
                insert_lines.push("        transport: streamable-http".to_string());
                insert_lines.push(format!("        url: {}", yaml_quote(url)));
                insert_lines.push("        failOnStartupError: false".to_string());

                let valid_headers: Vec<_> = headers
                    .iter()
                    .filter(|hdr| !hdr.name.trim().is_empty())
                    .collect();

                if !valid_headers.is_empty() {
                    insert_lines.push("        headers:".to_string());

                    for (hdr_idx, hdr) in valid_headers.iter().enumerate() {
                        let secret_var = format!("NIUMADEV_DSH_MCP_{idx}_HDR_{hdr_idx}");

                        extra_env.insert(secret_var.clone(), hdr.value.clone());

                        insert_lines.push(format!(
                            "          {}: !!js process.env.{secret_var}",
                            yaml_quote(&hdr.name)
                        ));
                    }
                }
            }
            McpTransportConfig::Sse { .. } => {}
        }
    }

    if !insert_lines.is_empty() {
        lines.push(String::new());
        lines.push("- insert:".to_string());
        lines.extend(insert_lines);
    }

    let mut yaml = lines.join("\n");

    yaml.push('\n');

    DshPatchSpec {
        yaml,
        extra_env,
        mcp_fingerprint: compute_dsh_mcp_fingerprint(servers),
    }
}

pub fn write_dsh_patch_file(yaml: &str, base_dir: Option<&Path>) -> io::Result<PathBuf> {
    let dir = match base_dir {
        Some(path) => path.join("dsh-patches"),
        None => env::temp_dir().join("niumadev-dsh-patches"),
    };

    fs::create_dir_all(&dir)?;

    let file_name = format!(
        "dsh-patch-{}-{}.yml",
        process::id(),
        &Uuid::new_v4().to_string()[..8]
    );

    let path = dir.join(file_name);

    fs::write(&path, yaml)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }

    Ok(path)
}

pub fn remove_dsh_patch_file(path: &Path) {
    let _ = fs::remove_file(path);
}

fn normalize_dsh_server_name(raw: &str, used: &mut HashSet<String>, index: usize) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();

    let trimmed = cleaned.trim_matches('_');

    let mut base = if trimmed.is_empty() {
        format!("mcp_{}", index + 1)
    } else {
        trimmed.to_string()
    };

    if base.len() > MAX_SERVER_NAME_LEN {
        base.truncate(MAX_SERVER_NAME_LEN);
    }

    if used.insert(base.clone()) {
        return base;
    }

    for suffix in 2..1000 {
        let suffix_text = format!("_{suffix}");
        let max_prefix = MAX_SERVER_NAME_LEN.saturating_sub(suffix_text.len());
        let prefix = &base[..base.len().min(max_prefix)];
        let candidate = format!("{prefix}{suffix_text}");

        if used.insert(candidate.clone()) {
            return candidate;
        }
    }

    let fallback = format!("mcp_{index}");

    used.insert(fallback.clone());

    fallback
}

fn yaml_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

#[cfg(test)]
mod command_line_tests {
    use nmd_protocol::chat::SlashCommandKind;
    use serde_json::json;

    use super::super::{
        DSH_DEFAULT_COMMAND, DSH_DEFAULT_PACKAGE, DshNormalizedWaterfall,
        normalize_dsh_commands_and_skills, normalize_dsh_waterfall_request,
    };
    use super::*;

    #[test]
    fn dsh_default_command_parses_as_pinned_npx_with_yes_flag() {
        let parsed = parse_dsh_command_line(DSH_DEFAULT_COMMAND);

        assert_eq!(parsed.executable, "npx");
        assert_eq!(parsed.prefix_args, vec![DSH_DEFAULT_PACKAGE.to_string()]);
        assert!(parsed.is_npx);

        let args = ensure_npx_yes_arg(&parsed.prefix_args);

        assert_eq!(
            args,
            vec!["-y".to_string(), DSH_DEFAULT_PACKAGE.to_string()]
        );
        assert_eq!(
            extract_pinned_dsh_package_version(&args).as_deref(),
            Some("0.2.2-rc.5")
        );
    }

    #[test]
    fn dsh_command_line_preserves_unquoted_paths_with_spaces() {
        let parsed = parse_dsh_command_line("/Users/test/My Tools/dsh");

        assert_eq!(parsed.executable, "/Users/test/My Tools/dsh");
        assert!(parsed.prefix_args.is_empty());
        assert!(!parsed.is_npx);
    }

    #[test]
    fn dsh_web_cli_args_keep_launcher_flags_before_app_flags() {
        let args = build_dsh_web_cli_args(
            Some(Path::new("/tmp/patch.yml")),
            &[
                "--verbose".to_string(),
                "--from-default-profile".to_string(),
                "custom".to_string(),
            ],
        );

        let patch_idx = args.iter().position(|a| a == "--patch").expect("patch");

        let from_idx = args
            .iter()
            .position(|a| a == "--from-default-profile")
            .expect("from-default-profile");

        let host_idx = args.iter().position(|a| a == "--host").expect("host");
        let verbose_idx = args.iter().position(|a| a == "--verbose").expect("verbose");

        assert!(patch_idx < host_idx);
        assert!(from_idx < host_idx);
        assert!(host_idx < verbose_idx);
    }

    #[test]
    fn normalize_dsh_commands_and_skills_tags_kinds_and_deduplicates() {
        let commands = json!([
            {
                "name": "/compact",
                "description": "Compact history",
                "argumentHint": "[focus]"
            }
        ]);

        let skills = json!({
            "items": [
                {
                    "name": "Compact",
                    "description": "Duplicate name should not shadow command"
                },
                {
                    "name": "review-diff",
                    "description": "Review workspace changes",
                    "path": "/skills/review-diff/SKILL.md"
                }
            ]
        });

        let normalized = normalize_dsh_commands_and_skills(Some(&commands), Some(&skills));

        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].name, "compact");
        assert_eq!(normalized[0].kind, SlashCommandKind::Command);
        assert_eq!(normalized[0].argument_hint.as_deref(), Some("[focus]"));

        assert_eq!(normalized[1].name, "review-diff");
        assert_eq!(normalized[1].kind, SlashCommandKind::Skill);
        assert_eq!(
            normalized[1].path.as_deref(),
            Some("/skills/review-diff/SKILL.md")
        );
    }

    #[test]
    fn normalize_dsh_approval_request_extracts_mcp_target() {
        use nmd_protocol::chat::McpPermissionTarget;

        let parsed = normalize_dsh_waterfall_request(
            "approval/request",
            "ev-mcp-1",
            &json!({
                "callId": "call-mcp-1",
                "toolName": "mcp__renderdoc__open_capture"
            }),
            None,
        );

        match parsed {
            DshNormalizedWaterfall::Approval(prompt) => {
                assert_eq!(
                    prompt.mcp_target,
                    Some(McpPermissionTarget {
                        server_name: "renderdoc".to_string(),
                        tool_name: Some("open_capture".to_string()),
                    })
                );
            }
            _ => panic!("expected DshNormalizedWaterfall::Approval"),
        }
    }
}
