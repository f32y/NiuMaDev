use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::{env, fs, io, process};

use nmd_protocol::chat::{
    BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus, ChatConfigOption,
    ChatConfigOptionType, ConfigSelectOption, ContextUsage, PermissionOption, PermissionOptionKind,
    PermissionPrompt, PlanStep, PlanStepStatus, QuestionField, QuestionFieldKind, QuestionOption,
    QuestionPrompt, QuestionPromptSource, SlashCommand, SlashCommandKind, ToolCallKind,
    ToolCallStatus, ToolDiff, ToolLocation,
};
use nmd_protocol::id::{BackgroundTaskId, ToolCallId};
use nmd_protocol::mcp::{McpServerConfig, McpTransportConfig};
use nmd_protocol::provider::{format_thought_level_label, thought_level_description};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_client::{
    ClientEvent, InlineImageSource, PermissionDecision, PromptSubmission, QuestionDecision,
    TurnUsageMetricsSample, TurnUsageMetricsScope, extract_inline_image_from_block,
};
use crate::diff_builder::build_precomputed_tool_diff;
use crate::mcp_approvals::{
    extract_mcp_target_from_tool_and_input, extract_shell_command_input, format_mcp_tool_display,
};
use crate::provider_ops::parse_shell_args;

pub const DSH_PLAN_MODE_ID: &str = "plan";
pub const DSH_BYPASS_MODE_ID: &str = "danger-full-access";
pub const DSH_DEFAULT_MODE_ID: &str = "workspace-write";
pub const DSH_CUSTOM_MODE_ID: &str = "custom";
pub const DSH_DEFAULT_PROVIDER_ID: &str = "deepseek-official";
pub const DSH_DEFAULT_PACKAGE: &str = "@deepseek-ai/dsh@0.2.2-rc.5";
pub const DSH_DEFAULT_COMMAND: &str = "npx @deepseek-ai/dsh@0.2.2-rc.5";

const MAX_TOOL_OUTPUT_CHARS: usize = 256 * 1024;
const MAX_SERVER_NAME_LEN: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshReasoningEffort {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshModelEntry {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub efforts: Vec<DshReasoningEffort>,
    pub default_effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshModelGroup {
    pub id: String,
    pub name: String,
    pub models: Vec<DshModelEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshModelSelection {
    pub provider: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshModelCatalog {
    pub default: DshModelSelection,
    pub groups: Vec<DshModelGroup>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshPresetOption {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshPermissionCatalog {
    pub options: Vec<DshPresetOption>,
    pub default_preset: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshPermissionSelect {
    pub current_value: String,
    pub options: Vec<DshPresetOption>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DshPlanProjection {
    pub active: bool,
    pub pending: bool,
}

#[derive(Clone, Debug)]
pub struct DshConfigSnapshot {
    pub catalog: Option<DshModelCatalog>,
    pub permission_catalog: Option<DshPermissionCatalog>,
    pub permissions: Option<DshPermissionSelect>,
    pub plan: DshPlanProjection,
    pub fallback_mode_id: String,
    pub current_model_slug: Option<String>,
    pub current_effort: Option<String>,
    pub allow_bypass_permissions: bool,
}

#[derive(Clone, Debug)]
pub struct DshPatchSpec {
    pub yaml: String,
    pub extra_env: BTreeMap<String, String>,
    pub mcp_fingerprint: String,
}

#[derive(Clone, Debug)]
pub struct ParsedDshToolCall {
    pub call_id: String,
    pub name: String,
    pub title: String,
    pub tool_kind: ToolCallKind,
    pub locations: Vec<ToolLocation>,
    pub input_text: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DshToolResultPatch {
    pub tool_call_id: String,
    pub status: ToolCallStatus,
    pub output_text: Option<String>,
    pub diffs: Vec<ToolDiff>,
    pub images: Vec<InlineImageSource>,
    pub exit_code: Option<i32>,
}

#[derive(Clone, Debug)]
pub struct DshQuestionSpec {
    pub id: String,
    pub options: Vec<(String, String)>,
    pub multi_select: bool,
}

pub enum DshNormalizedWaterfall {
    Approval(PermissionPrompt),
    UserQuestions {
        prompt: QuestionPrompt,
        specs: Vec<DshQuestionSpec>,
    },
    Unsupported,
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

pub fn encode_dsh_model_slug(provider: &str, model: &str) -> String {
    format!("{provider}/{model}")
}

pub fn decode_dsh_model_slug(slug: &str, fallback_provider: &str) -> (String, String) {
    let trimmed = slug.trim();

    if let Some((provider, model)) = trimmed.split_once('/')
        && !provider.is_empty()
        && !model.is_empty()
    {
        return (provider.to_string(), model.to_string());
    }

    (fallback_provider.to_string(), trimmed.to_string())
}

pub fn parse_dsh_model_catalog(raw: &Value) -> Option<DshModelCatalog> {
    let obj = raw.as_object()?;
    let default_obj = obj.get("default").and_then(Value::as_object)?;

    let default_provider = default_obj
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(DSH_DEFAULT_PROVIDER_ID)
        .to_string();

    let default_model = default_obj
        .get("model")
        .and_then(Value::as_str)?
        .trim()
        .to_string();

    if default_model.is_empty() {
        return None;
    }

    let default_effort = default_obj
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let mut groups = Vec::new();

    if let Some(raw_groups) = obj.get("groups").and_then(Value::as_array) {
        for group_val in raw_groups {
            let Some(group_obj) = group_val.as_object() else {
                continue;
            };

            let Some(group_id) = group_obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            let group_name = group_obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .unwrap_or(group_id)
                .to_string();

            let mut models = Vec::new();

            if let Some(raw_models) = group_obj.get("models").and_then(Value::as_array) {
                for model_val in raw_models {
                    let Some(m_obj) = model_val.as_object() else {
                        continue;
                    };

                    let Some(model_id) = m_obj
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                    else {
                        continue;
                    };

                    let name = m_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .unwrap_or(model_id)
                        .to_string();

                    let description = m_obj
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string);

                    let reasoning = m_obj.get("reasoning").and_then(Value::as_object);

                    let efforts = reasoning
                        .and_then(|r| r.get("efforts"))
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|e| {
                                    let eo = e.as_object()?;
                                    let id = eo.get("id")?.as_str()?.trim();

                                    if id.is_empty() {
                                        return None;
                                    }

                                    let label = eo
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|v| !v.is_empty())
                                        .unwrap_or(id)
                                        .to_string();

                                    let desc = eo
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|v| !v.is_empty())
                                        .map(str::to_string);

                                    Some(DshReasoningEffort {
                                        id: id.to_string(),
                                        name: label,
                                        description: desc,
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    let model_default_effort = reasoning
                        .and_then(|r| r.get("defaultEffort"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                        .map(str::to_string);

                    models.push(DshModelEntry {
                        id: model_id.to_string(),
                        name,
                        description,
                        efforts,
                        default_effort: model_default_effort,
                    });
                }
            }

            groups.push(DshModelGroup {
                id: group_id.to_string(),
                name: group_name,
                models,
            });
        }
    }

    Some(DshModelCatalog {
        default: DshModelSelection {
            provider: default_provider,
            model: default_model,
            reasoning_effort: default_effort,
        },
        groups,
    })
}

pub fn parse_dsh_permission_catalog(raw: &Value) -> Option<DshPermissionCatalog> {
    let obj = raw.as_object()?;
    let raw_options = obj.get("options")?.as_array()?;
    let options = parse_preset_options(raw_options);

    if options.is_empty() {
        return None;
    }

    let default_preset = obj
        .get("defaultPreset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .unwrap_or(DSH_DEFAULT_MODE_ID)
        .to_string();

    Some(DshPermissionCatalog {
        options,
        default_preset,
    })
}

pub fn parse_dsh_permission_select(raw: &Value) -> Option<DshPermissionSelect> {
    let obj = raw.as_object()?;

    let current_value = obj
        .get("currentValue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())?
        .to_string();

    let options = obj
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| parse_preset_options(arr))
        .unwrap_or_default();

    Some(DshPermissionSelect {
        current_value,
        options,
    })
}

pub fn parse_dsh_plan_projection(raw: &Value) -> Option<DshPlanProjection> {
    let obj = raw.as_object()?;

    Some(DshPlanProjection {
        active: obj.get("active").and_then(Value::as_bool).unwrap_or(false),
        pending: obj.get("pending").and_then(Value::as_bool).unwrap_or(false),
    })
}

pub fn parse_dsh_model_selection(raw: &Value) -> Option<DshModelSelection> {
    let obj = raw.as_object()?;

    let active = obj
        .get("next")
        .and_then(Value::as_object)
        .or_else(|| obj.get("lastUsed").and_then(Value::as_object))
        .unwrap_or(obj);

    let provider = active
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())?;

    let model = active
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())?;

    let reasoning_effort = active
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    Some(DshModelSelection {
        provider: provider.to_string(),
        model: model.to_string(),
        reasoning_effort,
    })
}

pub fn resolve_effective_dsh_mode_id(snapshot: &DshConfigSnapshot) -> String {
    if snapshot.plan.active || snapshot.plan.pending {
        return DSH_PLAN_MODE_ID.to_string();
    }

    let candidate = snapshot
        .permissions
        .as_ref()
        .map(|p| p.current_value.as_str())
        .filter(|val| !val.is_empty())
        .unwrap_or(&snapshot.fallback_mode_id);

    if !snapshot.allow_bypass_permissions && candidate == DSH_BYPASS_MODE_ID {
        return DSH_DEFAULT_MODE_ID.to_string();
    }

    candidate.to_string()
}

pub fn build_dsh_config_options(snapshot: &DshConfigSnapshot) -> Vec<ChatConfigOption> {
    let fallback_presets = default_permission_presets();

    let source_presets: &[DshPresetOption] = if let Some(ref cat) = snapshot.permission_catalog
        && !cat.options.is_empty()
    {
        &cat.options
    } else if let Some(ref perms) = snapshot.permissions
        && !perms.options.is_empty()
    {
        &perms.options
    } else {
        &fallback_presets
    };

    let mut mode_choices = Vec::new();
    let mut seen_modes = HashSet::new();

    for preset in source_presets {
        if preset.value.is_empty()
            || preset.value == DSH_PLAN_MODE_ID
            || !seen_modes.insert(preset.value.clone())
        {
            continue;
        }

        if !snapshot.allow_bypass_permissions && preset.value == DSH_BYPASS_MODE_ID {
            continue;
        }

        mode_choices.push(ConfigSelectOption {
            value: preset.value.clone(),
            name: preset.name.clone(),
            description: preset.description.clone(),
            is_custom: None,
            is_favorite: None,
        });
    }

    mode_choices.push(ConfigSelectOption {
        value: DSH_PLAN_MODE_ID.to_string(),
        name: "Plan".to_string(),
        description: Some(
            "Research and draft an implementation plan before making changes.".to_string(),
        ),
        is_custom: None,
        is_favorite: None,
    });

    let current_mode = resolve_effective_dsh_mode_id(snapshot);

    if !mode_choices
        .iter()
        .any(|choice| choice.value == current_mode)
    {
        mode_choices.insert(
            0,
            ConfigSelectOption {
                value: current_mode.clone(),
                name: if current_mode == DSH_CUSTOM_MODE_ID {
                    "Custom".to_string()
                } else {
                    current_mode.clone()
                },
                description: None,
                is_custom: None,
                is_favorite: None,
            },
        );
    }

    let mut options = vec![ChatConfigOption {
        id: "mode".to_string(),
        name: "Mode".to_string(),
        category: Some("mode".to_string()),
        description: None,
        option_type: ChatConfigOptionType::Select,
        current_value: current_mode,
        options: mode_choices,
    }];

    if let Some(ref catalog) = snapshot.catalog {
        let multi_group = catalog.groups.len() > 1;

        let mut model_choices = Vec::new();
        let mut matched_entry: Option<&DshModelEntry> = None;

        let default_slug = encode_dsh_model_slug(&catalog.default.provider, &catalog.default.model);

        let active_slug = snapshot
            .current_model_slug
            .as_deref()
            .unwrap_or(&default_slug);

        for group in &catalog.groups {
            for model in &group.models {
                let slug = encode_dsh_model_slug(&group.id, &model.id);

                let display_name = if multi_group {
                    format!("{} / {}", group.name, model.name)
                } else {
                    model.name.clone()
                };

                if slug == active_slug {
                    matched_entry = Some(model);
                }

                model_choices.push(ConfigSelectOption {
                    value: slug,
                    name: display_name,
                    description: model.description.clone(),
                    is_custom: None,
                    is_favorite: None,
                });
            }
        }

        if !model_choices.is_empty() {
            let current_model = if model_choices
                .iter()
                .any(|choice| choice.value == active_slug)
            {
                active_slug.to_string()
            } else {
                model_choices[0].value.clone()
            };

            options.push(ChatConfigOption {
                id: "model".to_string(),
                name: "Model".to_string(),
                category: Some("model".to_string()),
                description: None,
                option_type: ChatConfigOptionType::Select,
                current_value: current_model,
                options: model_choices,
            });

            let custom_current_effort = snapshot
                .current_effort
                .as_deref()
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            if let Some(model) = matched_entry
                && (!model.efforts.is_empty() || custom_current_effort.is_some())
            {
                let mut effort_choices: Vec<ConfigSelectOption> = model
                    .efforts
                    .iter()
                    .map(|effort| ConfigSelectOption {
                        value: effort.id.clone(),
                        name: effort.name.clone(),
                        description: effort.description.clone(),
                        is_custom: None,
                        is_favorite: None,
                    })
                    .collect();

                if let Some(ref current) = custom_current_effort
                    && !effort_choices.iter().any(|choice| choice.value == *current)
                {
                    effort_choices.push(ConfigSelectOption {
                        value: current.clone(),
                        name: format_thought_level_label(current),
                        description: thought_level_description(current).map(str::to_string),
                        is_custom: None,
                        is_favorite: None,
                    });
                }

                let current_effort = custom_current_effort
                    .or_else(|| model.default_effort.clone())
                    .or_else(|| model.efforts.first().map(|e| e.id.clone()))
                    .unwrap_or_default();

                options.push(ChatConfigOption {
                    id: "thought_level".to_string(),
                    name: "Reasoning".to_string(),
                    category: Some("thought_level".to_string()),
                    description: None,
                    option_type: ChatConfigOptionType::Select,
                    current_value: current_effort,
                    options: effort_choices,
                });
            }
        }
    }

    options
}

pub fn map_prompt_to_dsh_content(submission: &PromptSubmission) -> Vec<Value> {
    let mut parts = Vec::new();

    if !submission.text.is_empty() {
        parts.push(json!({
            "type": "text",
            "text": submission.text,
        }));
    }

    for image in &submission.images {
        let mime = image.media_type.trim().to_ascii_lowercase();

        if matches!(
            mime.as_str(),
            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
        ) && !image.base64_data.is_empty()
        {
            parts.push(json!({
                "type": "image",
                "mediaType": mime,
                "data": image.base64_data,
            }));
        } else if !image.media_type.is_empty() {
            parts.push(json!({
                "type": "text",
                "text": format!("[Unsupported image attachment omitted: {}]", image.media_type),
            }));
        }
    }

    for reference in &submission.references {
        let label = if reference.relative_path.is_empty() {
            &reference.absolute_path
        } else {
            &reference.relative_path
        };

        let path = if reference.absolute_path.is_empty() {
            &reference.relative_path
        } else {
            &reference.absolute_path
        };

        if !label.is_empty() {
            parts.push(json!({
                "type": "text",
                "text": format!("@{label} ({path})"),
            }));
        }
    }

    parts
}

pub fn normalize_dsh_tool_call(
    call_id: &str,
    name: &str,
    raw_arguments: &str,
) -> ParsedDshToolCall {
    let args = serde_json::from_str::<Value>(raw_arguments)
        .ok()
        .and_then(|val| val.as_object().cloned());

    let lower = name.to_ascii_lowercase();
    let tool_kind = classify_dsh_tool_kind(&lower);

    let mut locations = Vec::new();
    let mut seen = HashSet::new();

    let raw_path = args.as_ref().and_then(|obj| {
        ["file_path", "path", "workdir", "cd", "cwd"]
            .iter()
            .find_map(|key| {
                obj.get(*key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
            })
    });

    if let Some(path) = raw_path
        && seen.insert(path.to_string())
    {
        let line = args
            .as_ref()
            .and_then(|obj| obj.get("offset"))
            .and_then(Value::as_u64)
            .and_then(|val| u32::try_from(val).ok())
            .filter(|&val| val >= 1);

        locations.push(ToolLocation {
            path: path.to_string(),
            line,
        });
    }

    let args_val = args.as_ref().map(|obj| Value::Object(obj.clone()));
    let title = format_dsh_tool_title(name, &lower, tool_kind, args.as_ref(), raw_path);
    let input_text = extract_dsh_tool_input_text(name, &lower, args_val.as_ref());

    ParsedDshToolCall {
        call_id: call_id.to_string(),
        name: name.to_string(),
        title,
        tool_kind,
        locations,
        input_text,
    }
}

pub fn extract_dsh_tool_result_call_id(data: &Value) -> Option<String> {
    let message = data.get("message")?.as_object()?;

    if let Some(id) = message
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
    {
        return Some(id.to_string());
    }

    if let Some(id) = message
        .get("source")
        .and_then(Value::as_object)
        .and_then(|src| src.get("callId"))
        .and_then(Value::as_str)
        .filter(|val| !val.trim().is_empty())
    {
        return Some(id.to_string());
    }

    message
        .get("content")
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks.iter().find_map(|block| {
                let obj = block.as_object()?;

                if obj.get("type").and_then(Value::as_str) == Some("tool-result") {
                    obj.get("toolCallId")
                        .and_then(Value::as_str)
                        .filter(|val| !val.trim().is_empty())
                        .map(str::to_string)
                } else {
                    None
                }
            })
        })
}

pub fn extract_dsh_tool_result_patch(
    data: &Value,
    tool_name: Option<&str>,
) -> Option<DshToolResultPatch> {
    let record = data.as_object()?;
    let message = record.get("message").and_then(Value::as_object);

    let mut tool_call_id = extract_dsh_tool_result_call_id(data).unwrap_or_default();

    let mut is_error = record
        .get("error")
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        || message
            .and_then(|m| m.get("isError"))
            .and_then(Value::as_bool)
            == Some(true);

    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    if let Some(blocks) = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    {
        for block in blocks {
            let Some(obj) = block.as_object() else {
                continue;
            };

            match obj.get("type").and_then(Value::as_str) {
                Some("tool-result") => {
                    if tool_call_id.is_empty()
                        && let Some(id) = obj.get("toolCallId").and_then(Value::as_str)
                    {
                        tool_call_id = id.to_string();
                    }

                    if obj.get("isError").and_then(Value::as_bool) == Some(true) {
                        is_error = true;
                    }

                    if let Some(inner) = obj.get("content").and_then(Value::as_array) {
                        for child in inner {
                            if let Some(image) = extract_inline_image_from_block(Some(child)) {
                                images.push(image);
                            } else if child.get("type").and_then(Value::as_str) == Some("text")
                                && let Some(text) = child.get("text").and_then(Value::as_str)
                            {
                                text_parts.push(text.to_string());
                            }
                        }
                    }
                }
                Some("text") => {
                    if let Some(text) = obj.get("text").and_then(Value::as_str) {
                        text_parts.push(text.to_string());
                    }
                }
                _ => {
                    if let Some(image) = extract_inline_image_from_block(Some(block)) {
                        images.push(image);
                    }
                }
            }
        }
    }

    if tool_call_id.is_empty() {
        return None;
    }

    let raw_output = text_parts.join("\n");

    let output_text = if raw_output.is_empty() {
        None
    } else if raw_output.chars().count() > MAX_TOOL_OUTPUT_CHARS {
        let truncated: String = raw_output.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();

        Some(format!("{truncated}\n... [truncated]"))
    } else {
        Some(raw_output.clone())
    };

    let mut diffs = Vec::new();

    if let Some(raw_diffs) = record
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("diffs"))
        .and_then(Value::as_array)
    {
        for entry in raw_diffs {
            let Some(diff_obj) = entry.as_object() else {
                continue;
            };

            let Some(path) = diff_obj
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            let Some(new_text) = diff_obj.get("newText").and_then(Value::as_str) else {
                continue;
            };

            let old_text = diff_obj.get("oldText").and_then(Value::as_str);

            diffs.push(build_precomputed_tool_diff(
                path.to_string(),
                old_text,
                new_text,
                None,
                false,
            ));
        }
    }

    let mut exit_code = None;

    let lower_tool = tool_name.map(str::to_ascii_lowercase).unwrap_or_default();

    if matches!(lower_tool.as_str(), "bash" | "pwsh" | "shell") {
        if let Some(code) = parse_bracketed_exit_code(&raw_output) {
            exit_code = Some(code);
        } else if !is_error {
            exit_code = Some(0);
        }
    }

    Some(DshToolResultPatch {
        tool_call_id,
        status: if is_error {
            ToolCallStatus::Failed
        } else {
            ToolCallStatus::Completed
        },
        output_text,
        diffs,
        images,
        exit_code,
    })
}

pub fn extract_dsh_assistant_usage_metrics(data: &Value) -> Option<TurnUsageMetricsSample> {
    let record = data.as_object()?;

    if let Some(sample) = record.get("usage").and_then(parse_dsh_token_usage_sample) {
        return Some(sample);
    }

    let stream = record.get("stream").and_then(Value::as_array)?;

    for item in stream.iter().rev() {
        let Some(item_obj) = item.as_object() else {
            continue;
        };

        if item_obj.get("type").and_then(Value::as_str) != Some("chunk") {
            continue;
        }

        let Some(chunk) = item_obj.get("chunk").and_then(Value::as_object) else {
            continue;
        };

        if chunk.get("type").and_then(Value::as_str) == Some("usage")
            && let Some(sample) = chunk.get("usage").and_then(parse_dsh_token_usage_sample)
        {
            return Some(sample);
        }
    }

    None
}

fn parse_dsh_token_usage_sample(raw: &Value) -> Option<TurnUsageMetricsSample> {
    let obj = raw.as_object()?;
    let input_tokens = dsh_u64(obj.get("inputTokens"))?;
    let output_tokens = dsh_u64(obj.get("outputTokens"))?;
    let cached_read_tokens = dsh_u64(obj.get("cacheReadTokens"));
    let cache_write_tokens = dsh_u64(obj.get("cacheWriteTokens"));

    let total_input_tokens = input_tokens
        .saturating_add(cached_read_tokens.unwrap_or(0))
        .saturating_add(cache_write_tokens.unwrap_or(0));

    Some(TurnUsageMetricsSample {
        scope: TurnUsageMetricsScope::Step,
        call_id: None,
        total_input_tokens: Some(total_input_tokens),
        cached_read_tokens,
        cache_write_tokens,
        output_tokens: Some(output_tokens),
        cumulative_output_tokens: None,
        thought_tokens: None,
        api_ttft_ms: None,
    })
}

fn dsh_u64(value: Option<&Value>) -> Option<u64> {
    let raw = value?;

    if let Some(int) = raw.as_u64() {
        return Some(int);
    }

    raw.as_f64()
        .filter(|val| val.is_finite() && *val >= 0.0)
        .map(|val| val.round() as u64)
}

pub fn normalize_dsh_context_pressure(raw: &Value) -> Option<ContextUsage> {
    let obj = raw.as_object()?;

    let used = obj
        .get("projectedTokens")
        .or_else(|| obj.get("pressureTokens"))
        .and_then(Value::as_f64)?;

    let window = obj.get("contextWindow").and_then(Value::as_f64)?;

    if !used.is_finite() || !window.is_finite() || window <= 0.0 {
        return None;
    }

    Some(ContextUsage {
        used_tokens: used.max(0.0).round() as u64,
        window_tokens: window.round() as u64,
    })
}

pub fn normalize_dsh_todos_to_plan(raw: &Value) -> Vec<PlanStep> {
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };

    items
        .iter()
        .filter_map(|entry| {
            let obj = entry.as_object()?;
            let content = obj.get("content")?.as_str()?.trim();

            if content.is_empty() {
                return None;
            }

            let status = match obj.get("status").and_then(Value::as_str) {
                Some("in_progress") => PlanStepStatus::InProgress,
                Some("completed") => PlanStepStatus::Completed,
                _ => PlanStepStatus::Pending,
            };

            Some(PlanStep {
                content: content.to_string(),
                status,
                priority: None,
            })
        })
        .collect()
}

pub fn normalize_dsh_commands_and_skills(
    commands_val: Option<&Value>,
    skills_val: Option<&Value>,
) -> Vec<SlashCommand> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for (source, kind) in [
        (commands_val, SlashCommandKind::Command),
        (skills_val, SlashCommandKind::Skill),
    ] {
        let Some(source) = source else {
            continue;
        };

        let items = source
            .as_array()
            .or_else(|| source.get("items").and_then(Value::as_array))
            .or_else(|| source.get("commands").and_then(Value::as_array))
            .or_else(|| source.get("skills").and_then(Value::as_array));

        let Some(entries) = items else {
            continue;
        };

        for entry in entries {
            let Some(obj) = entry.as_object() else {
                continue;
            };

            let Some(name) = obj
                .get("name")
                .and_then(Value::as_str)
                .map(|raw| raw.trim().trim_start_matches('/').trim())
                .filter(|val| !val.is_empty())
            else {
                continue;
            };

            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }

            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();

            let argument_hint = obj
                .get("argumentHint")
                .or_else(|| obj.get("argument_hint"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            let path = obj
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())
                .map(str::to_string);

            out.push(SlashCommand {
                name: name.to_string(),
                description,
                kind,
                argument_hint,
                path,
            });
        }
    }

    out
}

pub fn extract_dsh_session_title(projections: &Value) -> Option<String> {
    let obj = projections.as_object()?;

    if let Some(title) = obj
        .get("sessionTitle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return Some(title.to_string());
    }

    if let Some(title) = obj
        .get("sessionTitle")
        .and_then(Value::as_object)
        .and_then(|inner| inner.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
    {
        return Some(title.to_string());
    }

    obj.get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

pub fn extract_assistant_stream_record_updates(records: &[Value]) -> Vec<ClientEvent> {
    let mut updates = Vec::new();

    for raw in records {
        let Some(obj) = raw.as_object() else {
            continue;
        };

        match obj.get("type").and_then(Value::as_str) {
            Some("text-chunks") => {
                if let Some(texts) = obj.get("texts").and_then(Value::as_array) {
                    let combined: String = texts.iter().filter_map(Value::as_str).collect();

                    if !combined.is_empty() {
                        updates.push(ClientEvent::AssistantTextDelta { delta: combined });
                    }
                }
            }
            Some("reasoning-chunks") => {
                if let Some(texts) = obj.get("texts").and_then(Value::as_array) {
                    let combined: String = texts.iter().filter_map(Value::as_str).collect();

                    if !combined.is_empty() {
                        updates.push(ClientEvent::ThoughtTextDelta { delta: combined });
                    }
                }
            }
            Some("chunk") => {
                if let Some(chunk_val) = obj.get("chunk")
                    && let Some(chunk) = chunk_val.as_object()
                {
                    let chunk_type = chunk.get("type").and_then(Value::as_str);

                    if let Some(image) = extract_inline_image_from_block(Some(chunk_val)) {
                        updates.push(ClientEvent::AssistantImage(image));
                    } else if let Some(text) = chunk
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if chunk_type == Some("text-delta") {
                            updates.push(ClientEvent::AssistantTextDelta {
                                delta: text.to_string(),
                            });
                        } else if chunk_type == Some("reasoning-delta") {
                            updates.push(ClientEvent::ThoughtTextDelta {
                                delta: text.to_string(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    updates
}

pub fn normalize_dsh_job_view(raw: &Value) -> Option<BackgroundTask> {
    let obj = raw.as_object()?;

    let task_id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())?
        .to_string();

    let kind_str = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    let kind = if kind_str.contains("bash")
        || kind_str.contains("shell")
        || kind_str.contains("command")
        || kind_str.contains("exec")
    {
        BackgroundTaskKind::Command
    } else if kind_str.contains("workflow") {
        BackgroundTaskKind::Workflow
    } else if kind_str.contains("monitor")
        || kind_str.contains("watch")
        || kind_str.contains("cron")
    {
        BackgroundTaskKind::Monitor
    } else {
        BackgroundTaskKind::Unknown
    };

    let status = match obj.get("status").and_then(Value::as_str) {
        Some("running") => BackgroundTaskStatus::Running,
        Some("stopping") => BackgroundTaskStatus::Stopping,
        Some("completed") => BackgroundTaskStatus::Completed,
        Some("killed") => BackgroundTaskStatus::Stopped,
        Some("failed") => BackgroundTaskStatus::Failed,
        _ => BackgroundTaskStatus::Unknown,
    };

    let is_active = matches!(
        status,
        BackgroundTaskStatus::Running | BackgroundTaskStatus::Stopping
    );

    let detail = obj
        .get("detail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    let (summary, error) = if status == BackgroundTaskStatus::Failed {
        (None, detail)
    } else {
        (detail, None)
    };

    let started_at_ms = obj.get("startedAt").and_then(Value::as_u64).unwrap_or(0);
    let settled_at_ms = obj.get("finishedAt").and_then(Value::as_u64);

    Some(BackgroundTask {
        task_id: BackgroundTaskId::from(task_id),
        group_id: "default".to_string(),
        turn: 0,
        task_kind: kind,
        label: obj
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("Background job")
            .to_string(),
        command: None,
        cwd: None,
        status,
        started_at_ms,
        settled_at_ms,
        duration_ms: None,
        exit_code: None,
        progress: obj
            .get("progress")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        summary,
        error,
        output_preview: None,
        output_file: None,
        resource_links: None,
        parent_tool_call_id: None,
        parent_subagent_id: None,
        can_stop: Some(is_active),
        has_output: Some(
            is_active
                || obj
                    .get("output")
                    .and_then(|o| o.get("total"))
                    .and_then(Value::as_u64)
                    .is_some_and(|total| total > 0),
        ),
        is_daemon: None,
    })
}

pub fn normalize_dsh_waterfall_request(
    event: &str,
    event_id: &str,
    request: &Value,
    cached_tool_call: Option<&ParsedDshToolCall>,
) -> DshNormalizedWaterfall {
    let Some(obj) = request.as_object() else {
        return DshNormalizedWaterfall::Unsupported;
    };

    match event {
        "approval/request" => {
            let tool_name = obj
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("tool");

            let tool_call_id = obj
                .get("callId")
                .and_then(Value::as_str)
                .filter(|val| !val.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("approval-{event_id}"));

            let tool_kind = cached_tool_call
                .map(|tc| tc.tool_kind)
                .unwrap_or_else(|| classify_dsh_tool_kind(&tool_name.to_ascii_lowercase()));

            let base_title = cached_tool_call
                .map(|tc| tc.title.as_str())
                .unwrap_or(tool_name);

            let reason = obj
                .get("displayReason")
                .and_then(resolve_localized_text)
                .or_else(|| {
                    obj.get("reason")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                });

            let title = match reason {
                Some(r) => format!("{base_title} - {r}"),
                None => base_title.to_string(),
            };

            let mcp_target = extract_mcp_target_from_tool_and_input(
                tool_name,
                obj.get("arguments").or_else(|| obj.get("input")),
            );

            let prompt = PermissionPrompt {
                permission_request_id: Uuid::new_v4().to_string(),
                tool_call_id: ToolCallId::from(tool_call_id),
                title,
                tool_kind,
                is_question: false,
                raw_input_preview: None,
                options: vec![
                    PermissionOption {
                        option_id: "allow-once".to_string(),
                        name: "Allow once".to_string(),
                        kind: PermissionOptionKind::AllowOnce,
                        warning: None,
                    },
                    PermissionOption {
                        option_id: "reject-once".to_string(),
                        name: "Reject".to_string(),
                        kind: PermissionOptionKind::RejectOnce,
                        warning: None,
                    },
                ],
                subagent_id: None,
                subagent_label: None,
                mcp_target,
            };

            DshNormalizedWaterfall::Approval(prompt)
        }
        "user-questions/request" => parse_dsh_user_questions_request(obj),
        _ => DshNormalizedWaterfall::Unsupported,
    }
}

pub fn build_dsh_approval_outcome(decision: PermissionDecision) -> Value {
    let outcome = match decision {
        PermissionDecision::Selected { option_id } if option_id == "allow-once" => "allowed-once",
        PermissionDecision::Selected { .. } => "rejected",
        PermissionDecision::Cancelled => "cancelled",
    };

    json!({
        "kind": "result",
        "value": outcome,
    })
}

pub fn build_dsh_user_question_outcome(
    decision: QuestionDecision,
    specs: &[DshQuestionSpec],
) -> Value {
    match decision {
        QuestionDecision::Accepted { answers } => {
            let mut answer_items = Vec::new();

            for spec in specs {
                let raw = answers.get(&spec.id);

                let mut selected_labels = Vec::new();
                let mut custom: Option<String> = None;

                if let Some(value) = raw {
                    match value {
                        Value::String(text) => {
                            let trimmed = text.trim();

                            if let Some((_, label)) = spec
                                .options
                                .iter()
                                .find(|(id, lbl)| id == trimmed || lbl == trimmed)
                            {
                                selected_labels.push(label.clone());
                            } else if !trimmed.is_empty() {
                                custom = Some(trimmed.to_string());
                            }
                        }
                        Value::Array(items) => {
                            for item in items {
                                if let Some(s) = item.as_str() {
                                    let trimmed = s.trim();

                                    if let Some((_, label)) = spec
                                        .options
                                        .iter()
                                        .find(|(id, lbl)| id == trimmed || lbl == trimmed)
                                    {
                                        if !selected_labels.contains(label) {
                                            selected_labels.push(label.clone());
                                        }
                                    } else if !trimmed.is_empty() && custom.is_none() {
                                        custom = Some(trimmed.to_string());
                                    }

                                    if !spec.multi_select && !selected_labels.is_empty() {
                                        break;
                                    }
                                }
                            }
                        }
                        other if !other.is_null() => {
                            custom = Some(other.to_string());
                        }
                        _ => {}
                    }
                }

                let mut entry = Map::new();

                entry.insert("id".to_string(), Value::String(spec.id.clone()));

                entry.insert(
                    "selected".to_string(),
                    Value::Array(selected_labels.into_iter().map(Value::String).collect()),
                );

                if let Some(custom_text) = custom {
                    entry.insert("custom".to_string(), Value::String(custom_text));
                }

                answer_items.push(Value::Object(entry));
            }

            json!({
                "kind": "result",
                "value": { "answers": answer_items },
            })
        }
        QuestionDecision::Declined | QuestionDecision::Cancelled => json!({
            "kind": "rejected",
            "error": {
                "name": "UserQuestionError",
                "code": "ASK_CANCELLED",
                "message": "Question cancelled by user",
            },
        }),
    }
}

pub fn is_dsh_auth_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();

    lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("deepseek_api_key")
        || lower.contains("authentication")
        || lower.contains("api key")
}

fn parse_dsh_user_questions_request(obj: &Map<String, Value>) -> DshNormalizedWaterfall {
    let Some(raw_questions) = obj.get("questions").and_then(Value::as_array) else {
        return DshNormalizedWaterfall::Unsupported;
    };

    let mut fields = Vec::new();
    let mut specs = Vec::new();
    let mut top_message = None;

    for raw in raw_questions {
        let Some(item) = raw.as_object() else {
            continue;
        };

        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };

        let intent = item.get("intent").and_then(Value::as_object);
        let intent_kind = intent.and_then(|i| i.get("kind")).and_then(Value::as_str);
        let is_approval = intent_kind == Some("approval");

        let base_prompt = if is_approval {
            intent
                .and_then(|i| i.get("display"))
                .and_then(|d| d.get("question"))
                .and_then(resolve_localized_text)
        } else {
            None
        }
        .or_else(|| {
            item.get("question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        });

        let Some(base_prompt) = base_prompt else {
            continue;
        };

        let detail = item
            .get("detail")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty());

        if intent_kind == Some("plan-review")
            && let Some(d) = detail
            && top_message.is_none()
        {
            top_message = Some(d.to_string());
        }

        let header = item
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or_else(|| match intent_kind {
                Some("plan-review") => Some("Plan Review".to_string()),
                Some("approval") => Some("Approval".to_string()),
                _ => None,
            });

        let mut question_options = Vec::new();
        let mut spec_options = Vec::new();

        if let Some(opts) = item.get("options").and_then(Value::as_array) {
            for (idx, opt) in opts.iter().enumerate() {
                let Some(opt_obj) = opt.as_object() else {
                    continue;
                };

                let Some(label) = opt_obj
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                else {
                    continue;
                };

                let opt_id = format!("opt_{idx}");

                let description = opt_obj
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);

                spec_options.push((opt_id.clone(), label.to_string()));

                question_options.push(QuestionOption {
                    id: opt_id,
                    label: label.to_string(),
                    description,
                    recommended: None,
                });
            }
        }

        let multi_select = !is_approval
            && item.get("multiSelect").and_then(Value::as_bool) == Some(true)
            && !question_options.is_empty();

        let allow_other = !is_approval || question_options.is_empty();

        let input_kind = if question_options.is_empty() {
            QuestionFieldKind::Text
        } else if multi_select {
            QuestionFieldKind::MultiSelect
        } else {
            QuestionFieldKind::SingleSelect
        };

        specs.push(DshQuestionSpec {
            id: id.to_string(),
            options: spec_options,
            multi_select,
        });

        fields.push(QuestionField {
            id: id.to_string(),
            header,
            prompt: base_prompt,
            input_kind,
            options: question_options,
            required: true,
            allow_other,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    if fields.is_empty() {
        return DshNormalizedWaterfall::Unsupported;
    }

    let prompt = QuestionPrompt {
        question_request_id: Uuid::new_v4().to_string(),
        source: QuestionPromptSource::ElicitationForm,
        tool_call_id: None,
        message: top_message,
        questions: fields,
        subagent_id: None,
        subagent_label: None,
    };

    DshNormalizedWaterfall::UserQuestions { prompt, specs }
}

fn resolve_localized_text(val: &Value) -> Option<String> {
    let obj = val.as_object()?;

    if let Some(en) = obj
        .get("en")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return Some(en.to_string());
    }

    obj.values()
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|v| !v.is_empty())
        .map(str::to_string)
}

fn parse_preset_options(raw_options: &[Value]) -> Vec<DshPresetOption> {
    raw_options
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let value = obj.get("value")?.as_str()?.trim();

            if value.is_empty() {
                return None;
            }

            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .unwrap_or(value)
                .to_string();

            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string);

            Some(DshPresetOption {
                value: value.to_string(),
                name,
                description,
            })
        })
        .collect()
}

fn default_permission_presets() -> Vec<DshPresetOption> {
    vec![
        DshPresetOption {
            value: DSH_DEFAULT_MODE_ID.to_string(),
            name: "Workspace Write".to_string(),
            description: Some(
                "Read anywhere in workspace, write within workspace, ask before escalation."
                    .to_string(),
            ),
        },
        DshPresetOption {
            value: "read-only".to_string(),
            name: "Read Only".to_string(),
            description: Some(
                "Read files and inspect workspace without writing or running mutating commands."
                    .to_string(),
            ),
        },
        DshPresetOption {
            value: DSH_BYPASS_MODE_ID.to_string(),
            name: "Full Access".to_string(),
            description: Some(
                "Allow full filesystem and shell execution without approval prompts.".to_string(),
            ),
        },
    ]
}

fn classify_dsh_tool_kind(lower: &str) -> ToolCallKind {
    match lower {
        "read"
        | "read_file"
        | "view_file"
        | "read_image"
        | "office_render"
        | "get_goal"
        | "schedule_list"
        | "schedule_view"
        | "job_list"
        | "job_output"
        | "list_subagent_models" => ToolCallKind::Read,
        "edit" | "write" | "apply_patch" | "multi_edit" | "create_goal" | "update_goal"
        | "schedule_create" | "schedule_edit" | "office_convert" | "office_recalculate"
        | "plugin_manager" | "plugin_market" => ToolCallKind::Edit,
        "delete" | "remove_file" => ToolCallKind::Delete,
        "glob" | "grep" | "search" | "find" => ToolCallKind::Search,
        "bash" | "pwsh" | "shell" | "exec" | "subagent" | "subagent_fork" | "workflow"
        | "job_kill" | "interrupt_agent" | "working_directory" => ToolCallKind::Execute,
        "web_fetch" | "web_search" | "fetch" => ToolCallKind::Fetch,
        "todo_write" | "exit_plan_mode" | "ask_user_question" | "skill" | "send_message"
        | "wait_agent" | "present" => ToolCallKind::Think,
        _ => ToolCallKind::Other,
    }
}

fn format_dsh_tool_title(
    name: &str,
    lower: &str,
    tool_kind: ToolCallKind,
    args: Option<&Map<String, Value>>,
    raw_path: Option<&str>,
) -> String {
    if matches!(lower, "bash" | "pwsh" | "shell")
        && let Some(obj) = args
    {
        if let Some(desc) = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return desc.to_string();
        }

        if let Some(cmd) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return truncate_chars(cmd, 100);
        }
    }

    if let Some(path) = raw_path
        && matches!(
            tool_kind,
            ToolCallKind::Read | ToolCallKind::Edit | ToolCallKind::Delete
        )
    {
        return format!("{name} {path}");
    }

    if matches!(lower, "grep" | "glob")
        && let Some(pattern) = args
            .and_then(|o| o.get("pattern"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        return format!("{name} {pattern}");
    }

    if lower.starts_with("mcp__") {
        let segments: Vec<&str> = name.split("__").collect();

        if segments.len() >= 3 {
            let server = segments[1];
            let tool = segments[2..].join("__");
            let args_val = args.map(|obj| Value::Object(obj.clone()));
            let formatted = format_mcp_tool_display(server, Some(&tool), args_val.as_ref());

            if !formatted.title.is_empty() {
                return formatted.title;
            }

            return format!("{server}/{tool}");
        }
    }

    name.to_string()
}

fn extract_dsh_tool_input_text(name: &str, lower: &str, args: Option<&Value>) -> Option<String> {
    if let Some(target) = extract_mcp_target_from_tool_and_input(name, args) {
        return format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), args)
            .input_text;
    }

    if matches!(lower, "bash" | "pwsh" | "shell" | "exec") {
        return extract_shell_command_input(args);
    }

    None
}

fn parse_bracketed_exit_code(output: &str) -> Option<i32> {
    let lower = output.to_ascii_lowercase();
    let idx = lower.rfind("[exit code:")?;
    let after = &output[idx + "[exit code:".len()..];
    let end = after.find(']')?;

    after[..end].trim().parse::<i32>().ok()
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

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod command_line_tests {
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
        use nmd_protocol::mcp::McpPermissionTarget;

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
