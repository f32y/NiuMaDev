pub use nmd_base::shell::{format_shell_args, parse_shell_args, parse_shell_args_for_platform};

use std::collections::BTreeMap;

use nmd_base::shell::quote_shell_token;
use nmd_storage::provider::{
    HarnessOptions, ProviderConfig, ProviderEnvVar, is_valid_provider_env_name,
};

use crate::harness::Harness;
use crate::provider_env::env::{PreviewEnvValue, resolve_preview_provider_env_with_harness};

/// Builds a human-readable shell launch preview with sensitive values masked using `harness`.
pub fn build_command_preview_with_harness(
    harness: &dyn Harness,
    provider: &ProviderConfig,
    global_env: &[ProviderEnvVar],
) -> String {
    build_command_preview_for_platform_with_harness(harness, provider, global_env, cfg!(windows))
}

/// Builds a shell launch preview directly from `options` and `provider_env` using `harness`.
pub fn build_command_preview_from_parts_with_harness(
    harness: &dyn Harness,
    options: &HarnessOptions,
    provider_env: &[ProviderEnvVar],
    global_env: &[ProviderEnvVar],
) -> String {
    build_command_preview_parts_for_platform_with_harness(
        harness,
        options,
        provider_env,
        global_env,
        cfg!(windows),
    )
}

pub fn build_command_preview_for_platform_with_harness(
    harness: &dyn Harness,
    provider: &ProviderConfig,
    global_env: &[ProviderEnvVar],
    windows_shell: bool,
) -> String {
    build_command_preview_parts_for_platform_with_harness(
        harness,
        &provider.options,
        &provider.env,
        global_env,
        windows_shell,
    )
}

fn build_command_preview_parts_for_platform_with_harness(
    harness: &dyn Harness,
    options: &HarnessOptions,
    provider_env: &[ProviderEnvVar],
    global_env: &[ProviderEnvVar],
    windows_shell: bool,
) -> String {
    let env_entries = resolve_preview_provider_env_with_harness(
        harness,
        options,
        provider_env,
        global_env,
        windows_shell,
    );

    let spec = harness.config_ops().build_launch_spec(options);
    format_command_preview(env_entries, spec.command, spec.args, windows_shell)
}

fn format_command_preview(
    env_entries: BTreeMap<String, PreviewEnvValue>,
    command: String,
    args: Vec<String>,
    windows_shell: bool,
) -> String {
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
    use nmd_protocol::provider::{ProviderApiProtocol, ProviderType};
    use nmd_storage::provider::{HarnessOptions, ProviderApiConfig, ProviderEnvVar};

    use super::build_command_preview_parts_for_platform_with_harness;
    use crate::harness::{CustomApiEnvSpec, MockHarness};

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

    fn anthropic_mock_harness() -> MockHarness {
        MockHarness::new(ProviderType::Claude).with_custom_api_spec(CustomApiEnvSpec {
            endpoint_env: Some("ANTHROPIC_BASE_URL"),
            api_key_env: Some("ANTHROPIC_API_KEY"),
            extra_endpoint_envs: &[],
            extra_api_key_envs: &[],
            bearer_token_envs: &[],
            cloud_backend_envs: &[],
            endpoint_placeholder: "https://api.anthropic.com",
            endpoint_target: None,
            default_protocol: ProviderApiProtocol::Anthropic,
        })
    }

    #[test]
    fn command_preview_includes_custom_api_endpoint_and_redacted_key() {
        let harness = anthropic_mock_harness();

        let claude_opts = HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://proxy.example/anthropic",
                "sk-ant-super-secret",
            )),
            ..HarnessOptions::default_for(ProviderType::Claude)
        };

        let unix_preview = build_command_preview_parts_for_platform_with_harness(
            &harness,
            &claude_opts,
            &[],
            &[],
            false,
        );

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
    }

    #[test]
    fn command_preview_honors_case_insensitive_overrides_on_windows() {
        let harness = anthropic_mock_harness();
        let global = vec![
            plain_env("g1", "anthropic_base_url", "https://stale.example"),
            plain_env("g2", "drop_me", "from-global"),
        ];
        let provider_env = vec![unset_env("p1", "DROP_ME")];

        let opts = HarnessOptions {
            custom_api: Some(ProviderApiConfig::with_plaintext_key(
                "https://fresh.example",
                "sk-secret-key",
            )),
            ..HarnessOptions::default_for(ProviderType::Claude)
        };

        let win_preview = build_command_preview_parts_for_platform_with_harness(
            &harness,
            &opts,
            &provider_env,
            &global,
            true,
        );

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

        let unix_preview = build_command_preview_parts_for_platform_with_harness(
            &harness,
            &opts,
            &provider_env,
            &global,
            false,
        );
        assert!(unix_preview.contains("anthropic_base_url=https://stale.example"));
        assert!(unix_preview.contains("ANTHROPIC_BASE_URL=https://fresh.example"));
    }
}
