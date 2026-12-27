//! Shared provider mode presets, CLI command parsers, and tool metadata helpers.

use std::path::Path;

use nmd_protocol::chat::{
    QuestionField, QuestionFieldType, QuestionOption, ToolCallType, ToolLocation,
};
use serde_json::Value;

use super::{classify_common_tool_name, extract_tool_locations_from_object, truncate_single_line};
use crate::mcp_approvals::{
    extract_mcp_target_from_tool_and_input, extract_shell_command_input, format_mcp_tool_display,
};
use crate::provider_env::parse_shell_args;

// ---------------------------------------------------------------------------
// Claude shared mode presets and tool helpers
// ---------------------------------------------------------------------------

pub const CLAUDE_FULL_ACCESS_UI_MODE: &str = "full-access";
pub const CLAUDE_DEFAULT_PERMISSION_MODE: &str = "auto";

pub const CLAUDE_MODE_PRESETS: &[(&str, &str, &str)] = &[
    (
        "auto",
        "Auto",
        "Classifier approves safe actions and prompts when uncertain.",
    ),
    (
        "default",
        "Ask",
        "Prompt for confirmation before sensitive tool actions.",
    ),
    (
        "acceptEdits",
        "Accept edits",
        "Auto-approve file edits and prompt for other actions.",
    ),
    (
        "plan",
        "Plan",
        "Read-only planning mode without editing files or running shell commands.",
    ),
    (
        "dontAsk",
        "Don't ask",
        "Only execute pre-approved tools and deny everything else.",
    ),
    (
        CLAUDE_FULL_ACCESS_UI_MODE,
        "Full access",
        "Bypass all permission checks.",
    ),
];

pub fn classify_claude_tool_kind(tool_name: &str) -> ToolCallType {
    let lower = tool_name.to_ascii_lowercase();
    classify_common_tool_name(&lower).unwrap_or(ToolCallType::Other)
}

pub fn format_claude_tool_title(tool_name: &str, input: Option<&Value>) -> String {
    if let Some(target) = extract_mcp_target_from_tool_and_input(tool_name, input) {
        let formatted =
            format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input);
        if !formatted.title.is_empty() {
            return formatted.title;
        }
    }

    let Some(obj) = input.and_then(Value::as_object) else {
        return tool_name.to_string();
    };

    match tool_name.to_ascii_lowercase().as_str() {
        "bash" => obj
            .get("description")
            .or_else(|| obj.get("command"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(|val| format!("Bash: {}", truncate_single_line(val, 80)))
            .unwrap_or_else(|| tool_name.to_string()),
        "read" | "edit" | "write" | "multiedit" => obj
            .get("file_path")
            .or_else(|| obj.get("path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(|path| format!("{tool_name} {path}"))
            .unwrap_or_else(|| tool_name.to_string()),
        "grep" | "glob" => obj
            .get("pattern")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(|pat| format!("{tool_name} {pat}"))
            .unwrap_or_else(|| tool_name.to_string()),
        _ => tool_name.to_string(),
    }
}

pub fn extract_claude_tool_input_text(tool_name: &str, input: Option<&Value>) -> Option<String> {
    if let Some(target) = extract_mcp_target_from_tool_and_input(tool_name, input) {
        return format_mcp_tool_display(&target.server_name, target.tool_name.as_deref(), input)
            .input_text;
    }
    if tool_name.eq_ignore_ascii_case("bash") {
        return extract_shell_command_input(input);
    }

    None
}

pub fn extract_claude_tool_locations(input: Option<&Value>) -> Vec<ToolLocation> {
    let Some(obj) = input.and_then(Value::as_object) else {
        return Vec::new();
    };

    extract_tool_locations_from_object(
        obj,
        &["file_path", "path", "notebook_path"],
        &["line", "offset"],
        false,
    )
    .into_iter()
    .take(1)
    .collect()
}

// ---------------------------------------------------------------------------
// Codex shared mode presets and async question helpers
// ---------------------------------------------------------------------------

pub const CODEX_FULL_ACCESS_UI_MODE: &str = "full-access";
pub const CODEX_DEFAULT_MODE_ID: &str = "auto";
pub const CODEX_BYPASS_PERMISSIONS_FLAG: &str = "--dangerously-bypass-approvals-and-sandbox";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodexModePreset {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub approval_policy: &'static str,
    pub approvals_reviewer: &'static str,
    pub sandbox_mode: &'static str,
    pub collaboration_mode: &'static str,
}

pub const CODEX_MODE_PRESETS: &[CodexModePreset] = &[
    CodexModePreset {
        id: "auto",
        name: "Auto",
        description: "Workspace-write sandbox with automatic approval review for safe actions.",
        approval_policy: "on-request",
        approvals_reviewer: "auto_review",
        sandbox_mode: "workspace-write",
        collaboration_mode: "default",
    },
    CodexModePreset {
        id: "ask",
        name: "Ask",
        description: "Workspace-write sandbox that asks you before escalated actions.",
        approval_policy: "on-request",
        approvals_reviewer: "user",
        sandbox_mode: "workspace-write",
        collaboration_mode: "default",
    },
    CodexModePreset {
        id: "read-only",
        name: "Read-only",
        description: "Read-only sandbox without file edits or unrestricted shell writes.",
        approval_policy: "on-request",
        approvals_reviewer: "user",
        sandbox_mode: "read-only",
        collaboration_mode: "default",
    },
    CodexModePreset {
        id: "plan",
        name: "Plan",
        description: "Collaborative planning mode to design changes before execution.",
        approval_policy: "on-request",
        approvals_reviewer: "auto_review",
        sandbox_mode: "workspace-write",
        collaboration_mode: "plan",
    },
    CodexModePreset {
        id: CODEX_FULL_ACCESS_UI_MODE,
        name: "Full access",
        description: "Bypass sandbox and approval prompts.",
        approval_policy: "never",
        approvals_reviewer: "user",
        sandbox_mode: "danger-full-access",
        collaboration_mode: "default",
    },
];

/// Parses Codex `request_user_input_async` `questions` payloads (`[{ title, options? }]`) into
/// normalized `QuestionField`s. Returns `None` if empty or malformed.
pub fn parse_codex_async_question_fields(raw_questions: &Value) -> Option<Vec<QuestionField>> {
    let entries = raw_questions.as_array()?;

    if entries.is_empty() {
        return None;
    }

    let mut fields = Vec::with_capacity(entries.len());

    for (idx, entry) in entries.iter().enumerate() {
        let obj = entry.as_object()?;

        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .filter(|val| !val.trim().is_empty())?
            .to_string();

        let options = match obj.get("options") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(raw_opts)) => {
                if raw_opts.is_empty() {
                    return None;
                }

                let mut parsed = Vec::with_capacity(raw_opts.len().min(32));

                for opt in raw_opts.iter().take(32) {
                    let label = opt
                        .as_str()
                        .map(str::trim)
                        .filter(|val| !val.is_empty())?
                        .to_string();

                    parsed.push(QuestionOption {
                        id: label.clone(),
                        label,
                        description: None,
                        recommended: None,
                    });
                }

                parsed
            }
            Some(_) => return None,
        };

        let input_kind = if options.is_empty() {
            QuestionFieldType::Text
        } else {
            QuestionFieldType::SingleSelect
        };

        fields.push(QuestionField {
            id: format!("q_{idx}"),
            header: None,
            prompt: title,
            input_type: input_kind,
            options,
            required: true,
            allow_other: true,
            other_field_id: None,
            other_placeholder: None,
            default_value: None,
            min_length: None,
            min_items: None,
            max_items: None,
        });
    }

    Some(fields)
}

/// Formats normalized async `QuestionField`s into Codex's standard fallback message text.
pub fn format_codex_async_question_fields_text(fields: &[QuestionField]) -> String {
    fields
        .iter()
        .map(|field| {
            let mut lines = vec![field.prompt.clone()];
            for opt in &field.options {
                lines.push(format!("- {}", opt.label));
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

// ---------------------------------------------------------------------------
// DSH shared constants and command-line launch helpers
// ---------------------------------------------------------------------------

pub const DSH_PLAN_MODE_ID: &str = "plan";
pub const DSH_BYPASS_MODE_ID: &str = "danger-full-access";
pub const DSH_DEFAULT_MODE_ID: &str = "workspace-write";
pub const DSH_CUSTOM_MODE_ID: &str = "custom";
pub const DSH_DEFAULT_PROVIDER_ID: &str = "deepseek-official";
pub const DSH_CUSTOM_PROVIDER_ID: &str = "niumadev-custom";
pub const DSH_DEFAULT_PACKAGE: &str = "@deepseek-ai/dsh@0.2.2-rc.5";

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

/// Pure string-only variant of [`parse_dsh_command_line`] performing zero filesystem I/O.
pub fn parse_dsh_command_line_pure(raw_command: &str) -> ParsedDshCommandLine {
    let trimmed = raw_command.trim();

    if trimmed.is_empty() {
        return ParsedDshCommandLine {
            executable: String::new(),
            prefix_args: Vec::new(),
            is_npx: false,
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

/// Parses a DSH command string (such as `npx @deepseek-ai/dsh@0.2.2-rc.5`, `dsh`, or a script
/// path) into executable plus leading arguments while preserving unquoted paths with spaces.
pub fn parse_dsh_command_line(raw_command: &str) -> ParsedDshCommandLine {
    let trimmed = raw_command.trim();

    if !trimmed.is_empty() && Path::new(trimmed).exists() {
        return ParsedDshCommandLine {
            executable: trimmed.to_string(),
            prefix_args: Vec::new(),
            is_npx: is_npx_executable_name(trimmed),
        };
    }

    parse_dsh_command_line_pure(trimmed)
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
