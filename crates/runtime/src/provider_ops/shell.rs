use std::collections::BTreeMap;
use std::mem;

use nmd_protocol::provider::{
    ACP_PRESETS, ProviderConfig, ProviderEnvVar, ProviderOptions, is_valid_provider_env_name,
};

use super::env::antigravity_args_have_endpoint;
use crate::codex::normalize::CODEX_BYPASS_PERMISSIONS_FLAG;
use crate::dsh::normalize::{
    DSH_DEFAULT_COMMAND, build_dsh_web_cli_args, ensure_npx_yes_arg, parse_dsh_command_line,
};

/// Returns `(command, driver_prefix_args)` resolved with driver and ACP preset defaults.
pub fn resolve_provider_command(options: &ProviderOptions) -> (String, Vec<String>) {
    match options {
        ProviderOptions::Antigravity(opts) => {
            let cmd = if opts.binary_path.trim().is_empty() {
                "agy".to_string()
            } else {
                opts.binary_path.trim().to_string()
            };

            let mut args = vec!["acp".to_string()];

            let endpoint = options.custom_api_endpoint();

            if !endpoint.is_empty() && !antigravity_args_have_endpoint(&opts.extra_args) {
                args.push("--cloud_code_endpoint".to_string());
                args.push(endpoint.to_string());
            }

            args.extend(opts.extra_args.iter().cloned());

            (cmd, args)
        }
        ProviderOptions::Claude(opts) => {
            let cmd = if opts.binary_path.trim().is_empty() {
                "claude".to_string()
            } else {
                opts.binary_path.trim().to_string()
            };

            let mut args = vec!["--allow-dangerously-skip-permissions".to_string()];

            args.extend(opts.extra_args.iter().cloned());

            (cmd, args)
        }
        ProviderOptions::Codex(opts) => {
            let cmd = if opts.binary_path.trim().is_empty() {
                "codex".to_string()
            } else {
                opts.binary_path.trim().to_string()
            };

            let mut args = vec![
                CODEX_BYPASS_PERMISSIONS_FLAG.to_string(),
                "app-server".to_string(),
                "--stdio".to_string(),
            ];

            args.extend(opts.extra_args.iter().cloned());

            (cmd, args)
        }
        ProviderOptions::Dsh(opts) => {
            let raw = if opts.binary_path.trim().is_empty() {
                DSH_DEFAULT_COMMAND
            } else {
                opts.binary_path.trim()
            };

            let parsed = parse_dsh_command_line(raw);

            let mut args = if parsed.is_npx {
                ensure_npx_yes_arg(&parsed.prefix_args)
            } else {
                parsed.prefix_args
            };

            args.extend(build_dsh_web_cli_args(None, &opts.extra_args));

            (parsed.executable, args)
        }
        ProviderOptions::Acp(opts) => {
            let preset = opts
                .preset
                .as_deref()
                .and_then(|id| ACP_PRESETS.iter().find(|entry| entry.id == id));

            let cmd = if opts.command.trim().is_empty() {
                preset
                    .map(|entry| entry.default_command.to_string())
                    .unwrap_or_default()
            } else {
                opts.command.trim().to_string()
            };

            let args = if opts.args.is_empty() {
                preset
                    .map(|entry| {
                        entry
                            .default_args
                            .iter()
                            .map(|arg| (*arg).to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                opts.args.clone()
            };

            (cmd, args)
        }
    }
}

/// Builds a human-readable shell launch preview with sensitive values masked.
pub fn build_command_preview(provider: &ProviderConfig, global_env: &[ProviderEnvVar]) -> String {
    build_command_preview_for_platform(provider, global_env, cfg!(windows))
}

pub(super) fn build_command_preview_for_platform(
    provider: &ProviderConfig,
    global_env: &[ProviderEnvVar],
    windows_shell: bool,
) -> String {
    let mut env_entries: BTreeMap<String, PreviewEnvValue> = BTreeMap::new();

    for entry in global_env {
        let name = entry.name.trim();

        if !entry.enabled || name.is_empty() {
            continue;
        }

        if entry.unset == Some(true) {
            env_entries.insert(name.to_string(), PreviewEnvValue::Unset);
        } else if entry.sensitive {
            env_entries.insert(name.to_string(), PreviewEnvValue::Masked);
        } else {
            env_entries.insert(
                name.to_string(),
                PreviewEnvValue::Plain(entry.value.clone()),
            );
        }
    }

    for entry in &provider.env {
        let name = entry.name.trim();

        if !entry.enabled || name.is_empty() {
            continue;
        }

        if entry.unset == Some(true) {
            env_entries.insert(name.to_string(), PreviewEnvValue::Unset);
        } else if entry.sensitive {
            env_entries.insert(name.to_string(), PreviewEnvValue::Masked);
        } else {
            env_entries.insert(
                name.to_string(),
                PreviewEnvValue::Plain(entry.value.clone()),
            );
        }
    }

    match &provider.options {
        ProviderOptions::Claude(opts) if !opts.config_dir.trim().is_empty() => {
            env_entries.insert(
                "CLAUDE_CONFIG_DIR".to_string(),
                PreviewEnvValue::Plain(opts.config_dir.trim().to_string()),
            );
        }
        ProviderOptions::Codex(opts) if !opts.home_path.trim().is_empty() => {
            env_entries.insert(
                "CODEX_HOME".to_string(),
                PreviewEnvValue::Plain(opts.home_path.trim().to_string()),
            );
        }
        ProviderOptions::Dsh(opts) if !opts.home_path.trim().is_empty() => {
            env_entries.insert(
                "DSH_HOME".to_string(),
                PreviewEnvValue::Plain(opts.home_path.trim().to_string()),
            );
        }
        _ => {}
    }

    let (command, args) = resolve_provider_command(&provider.options);
    let mut cmd_parts: Vec<String> = Vec::new();

    if command.is_empty() {
        cmd_parts.push("<command>".to_string());
    } else {
        cmd_parts.push(quote_shell_token(&command));
    }

    for arg in args {
        let trimmed = arg.trim();

        if !trimmed.is_empty() {
            cmd_parts.push(quote_shell_token(trimmed));
        }
    }

    if windows_shell {
        let mut statements: Vec<String> = Vec::new();

        for (name, value) in env_entries {
            match value {
                PreviewEnvValue::Unset => statements.push(format!("Remove-Item Env:{name}")),
                PreviewEnvValue::Masked => statements.push(format!("$env:{name}=***")),
                PreviewEnvValue::Plain(val) => {
                    statements.push(format!("$env:{name}={}", quote_shell_token(&val)));
                }
            }
        }

        statements.push(cmd_parts.join(" "));

        return statements.join("; ");
    }

    let mut parts: Vec<String> = Vec::new();
    let mut unset_names: Vec<String> = Vec::new();
    let mut set_pairs: Vec<String> = Vec::new();

    for (name, value) in env_entries {
        match value {
            PreviewEnvValue::Unset => unset_names.push(name),
            PreviewEnvValue::Masked => set_pairs.push(format!("{name}=***")),
            PreviewEnvValue::Plain(val) => {
                set_pairs.push(format!("{name}={}", quote_shell_token(&val)));
            }
        }
    }

    if !unset_names.is_empty() {
        parts.push("env".to_string());

        for name in unset_names {
            parts.push("-u".to_string());
            parts.push(name);
        }
    }

    parts.extend(set_pairs);
    parts.extend(cmd_parts);

    parts.join(" ")
}

enum PreviewEnvValue {
    Plain(String),
    Masked,
    Unset,
}

/// Splits a shell-style argument string supporting single quotes, double quotes, and escapes.
/// On Windows, unquoted backslashes stay literal path separators unless escaping whitespace or quotes.
pub fn parse_shell_args(raw: &str) -> Vec<String> {
    parse_shell_args_for_platform(raw, cfg!(windows))
}

pub(super) fn parse_shell_args_for_platform(raw: &str, windows_paths: bool) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }

            continue;
        }

        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
                    {
                        current.push(chars.next().unwrap_or(ch));
                    } else {
                        current.push(ch);
                    }
                }
                _ => current.push(ch),
            }

            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            '\\' => {
                in_token = true;

                if windows_paths {
                    if let Some(&next) = chars.peek()
                        && (next.is_whitespace() || matches!(next, '"' | '\''))
                    {
                        current.push(chars.next().unwrap_or(ch));
                    } else {
                        current.push(ch);
                    }
                } else if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    args.push(mem::take(&mut current));

                    in_token = false;
                }
            }
            _ => {
                in_token = true;

                current.push(ch);
            }
        }
    }

    if in_token {
        args.push(current);
    }

    args
}

/// Formats CLI arguments back into a single shell-escaped string.
pub fn format_shell_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_shell_token(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_shell_token(token: &str) -> String {
    if token.is_empty() {
        return "\"\"".to_string();
    }

    let needs_quotes = token
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | '$' | '`'));

    if !needs_quotes {
        return token.to_string();
    }

    let escaped = token.replace('\\', "\\\\").replace('"', "\\\"");

    format!("\"{escaped}\"")
}

/// Parses `.env` text lines into `(name, value)` pairs, ignoring comments and invalid keys.
pub fn parse_dotenv(raw: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let stripped = trimmed
            .strip_prefix("export ")
            .or_else(|| trimmed.strip_prefix("export\t"))
            .map(str::trim_start)
            .unwrap_or(trimmed);

        let Some((raw_key, raw_val)) = stripped.split_once('=') else {
            continue;
        };

        let key = raw_key.trim();

        if !is_valid_provider_env_name(key) {
            continue;
        }

        let val_trimmed = raw_val.trim();

        let value =
            if val_trimmed.len() >= 2 && val_trimmed.starts_with('"') && val_trimmed.ends_with('"')
            {
                unescape_double_quoted(&val_trimmed[1..val_trimmed.len() - 1])
            } else if val_trimmed.len() >= 2
                && val_trimmed.starts_with('\'')
                && val_trimmed.ends_with('\'')
            {
                val_trimmed[1..val_trimmed.len() - 1].to_string()
            } else {
                strip_inline_comment(val_trimmed).to_string()
            };

        entries.push((key.to_string(), value));
    }

    entries
}

fn unescape_double_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }

    out
}

fn strip_inline_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();

    for idx in 0..bytes.len() {
        if bytes[idx] == b'#' && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) {
            return raw[..idx].trim_end();
        }
    }

    raw
}
