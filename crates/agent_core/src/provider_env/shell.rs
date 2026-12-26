use std::mem;

use nmd_storage::provider::{
    ProviderConfig, ProviderEnvVar, ProviderOptions, is_valid_provider_env_name,
};

use super::env::{PreviewEnvValue, resolve_preview_provider_env};
use crate::drivers::driver_for_kind;

/// Returns `(command, driver_prefix_args)` resolved with driver and ACP preset defaults.
pub fn resolve_provider_command(options: &ProviderOptions) -> (String, Vec<String>) {
    let spec = driver_for_kind(options.ty()).build_launch_spec(options);
    (spec.command, spec.args)
}

/// Builds a human-readable shell launch preview with sensitive values masked.
pub fn build_command_preview(provider: &ProviderConfig, global_env: &[ProviderEnvVar]) -> String {
    build_command_preview_for_platform(provider, global_env, cfg!(windows))
}

/// Builds a shell launch preview directly from `options` and `provider_env` without requiring a
/// full `ProviderConfig` clone (skipping unrelated model catalogs and metadata).
pub fn build_command_preview_from_parts(
    options: &ProviderOptions,
    provider_env: &[ProviderEnvVar],
    global_env: &[ProviderEnvVar],
) -> String {
    build_command_preview_parts_for_platform(options, provider_env, global_env, cfg!(windows))
}

pub fn build_command_preview_for_platform(
    provider: &ProviderConfig,
    global_env: &[ProviderEnvVar],
    windows_shell: bool,
) -> String {
    build_command_preview_parts_for_platform(
        &provider.options,
        &provider.env,
        global_env,
        windows_shell,
    )
}

fn build_command_preview_parts_for_platform(
    options: &ProviderOptions,
    provider_env: &[ProviderEnvVar],
    global_env: &[ProviderEnvVar],
    windows_shell: bool,
) -> String {
    let env_entries =
        resolve_preview_provider_env(options, provider_env, global_env, windows_shell);

    let (command, args) = resolve_provider_command(options);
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

/// Splits a shell-style argument string supporting single quotes, double quotes, and escapes.
/// On Windows, unquoted backslashes stay literal path separators unless escaping whitespace or quotes.
pub fn parse_shell_args(raw: &str) -> Vec<String> {
    parse_shell_args_for_platform(raw, cfg!(windows))
}

pub fn parse_shell_args_for_platform(raw: &str, windows_paths: bool) -> Vec<String> {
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

#[cfg(test)]
mod tests {
    use nmd_storage::provider::{
        AcpProviderOptions, AntigravityProviderOptions, ClaudeProviderOptions,
        CodexProviderOptions, DshProviderOptions, ProviderApiConfig, ProviderEnvVar,
        ProviderOptions,
    };

    use super::build_command_preview_parts_for_platform;

    fn plain_env(id: &str, name: &str, value: &str) -> ProviderEnvVar {
        ProviderEnvVar {
            id: id.to_string(),
            name: name.to_string(),
            value: value.to_string(),
            enabled: true,
            sensitive: false,
            unset: None,
            redacted: None,
        }
    }

    fn unset_env(id: &str, name: &str) -> ProviderEnvVar {
        ProviderEnvVar {
            id: id.to_string(),
            name: name.to_string(),
            value: String::new(),
            enabled: true,
            sensitive: false,
            unset: Some(true),
            redacted: None,
        }
    }

    #[test]
    fn command_preview_includes_custom_api_endpoint_and_redacted_key() {
        let claude_opts = ProviderOptions::Claude(ClaudeProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example/anthropic",
                "sk-ant-super-secret",
            )),
            ..ClaudeProviderOptions::default()
        });
        let unix_preview = build_command_preview_parts_for_platform(&claude_opts, &[], &[], false);

        assert!(
            unix_preview.contains("ANTHROPIC_BASE_URL=https://proxy.example/anthropic"),
            "preview={unix_preview}"
        );
        assert!(
            unix_preview.contains("ANTHROPIC_API_KEY=***"),
            "preview={unix_preview}"
        );
        assert!(
            !unix_preview.contains("sk-ant-super-secret"),
            "preview leaked secret: {unix_preview}"
        );

        let codex_opts = ProviderOptions::Codex(CodexProviderOptions {
            custom_api: Some(ProviderApiConfig::redacted(
                "https://proxy.example/openai/v1",
                true,
            )),
            ..CodexProviderOptions::default()
        });
        let codex_preview = build_command_preview_parts_for_platform(&codex_opts, &[], &[], false);
        assert!(codex_preview.contains("OPENAI_BASE_URL=https://proxy.example/openai/v1"));
        assert!(codex_preview.contains("OPENAI_API_KEY=***"));

        let dsh_opts = ProviderOptions::Dsh(DshProviderOptions {
            custom_api: Some(ProviderApiConfig::redacted(
                "https://proxy.example/deepseek",
                true,
            )),
            ..DshProviderOptions::default()
        });
        let dsh_preview = build_command_preview_parts_for_platform(&dsh_opts, &[], &[], false);
        assert!(dsh_preview.contains("DSH_BASE_URL=https://proxy.example/deepseek"));
        assert!(dsh_preview.contains("DEEPSEEK_API_KEY=***"));

        let agy_opts = ProviderOptions::Antigravity(AntigravityProviderOptions {
            custom_api: Some(ProviderApiConfig::redacted(
                "https://proxy.example/agy",
                true,
            )),
            ..AntigravityProviderOptions::default()
        });
        let agy_preview = build_command_preview_parts_for_platform(&agy_opts, &[], &[], false);
        assert!(agy_preview.contains("GEMINI_API_KEY=***"));

        let gemini_acp = ProviderOptions::Acp(AcpProviderOptions {
            preset: Some("gemini-cli".to_string()),
            custom_api: Some(ProviderApiConfig::redacted(
                "https://proxy.example/gemini",
                true,
            )),
            ..AcpProviderOptions::default()
        });
        let gemini_preview = build_command_preview_parts_for_platform(&gemini_acp, &[], &[], false);
        assert!(gemini_preview.contains("GOOGLE_GEMINI_BASE_URL=https://proxy.example/gemini"));
        assert!(gemini_preview.contains("GEMINI_API_KEY=***"));
    }

    #[test]
    fn command_preview_honors_case_insensitive_overrides_on_windows() {
        let global = vec![
            plain_env("g1", "anthropic_base_url", "https://stale.example"),
            plain_env("g2", "drop_me", "from-global"),
        ];
        let provider_env = vec![unset_env("p1", "DROP_ME")];

        let opts = ProviderOptions::Claude(ClaudeProviderOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://fresh.example",
                "sk-secret-key",
            )),
            ..ClaudeProviderOptions::default()
        });

        let win_preview =
            build_command_preview_parts_for_platform(&opts, &provider_env, &global, true);

        assert!(
            win_preview.contains("$env:ANTHROPIC_BASE_URL=https://fresh.example"),
            "win_preview={win_preview}"
        );
        assert!(
            win_preview.contains("$env:ANTHROPIC_API_KEY=***"),
            "win_preview={win_preview}"
        );
        assert!(
            win_preview.contains("Remove-Item Env:DROP_ME"),
            "win_preview={win_preview}"
        );
        assert!(
            !win_preview.contains("anthropic_base_url"),
            "stale lowercase key remained: {win_preview}"
        );
        assert!(
            !win_preview.contains("https://stale.example"),
            "stale value remained: {win_preview}"
        );
        assert!(
            !win_preview.contains("drop_me"),
            "unset lowercase key remained: {win_preview}"
        );
        assert!(!win_preview.contains("sk-secret-key"));

        let unix_preview =
            build_command_preview_parts_for_platform(&opts, &provider_env, &global, false);
        assert!(unix_preview.contains("anthropic_base_url=https://stale.example"));
        assert!(unix_preview.contains("ANTHROPIC_BASE_URL=https://fresh.example"));
    }
}
